// SPDX-License-Identifier: GPL-3.0-or-later
//
// Touchpad gesture parsing, discrete/live capture policy, and event routing.

use smithay::backend::input::InputBackend;
use smithay::input::pointer::{
    GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent, GesturePinchEndEvent,
    GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent, GestureSwipeUpdateEvent,
};
use smithay::utils::SERIAL_COUNTER;

use super::Action;
use crate::state::ViewportState;

const SWIPE_THRESHOLD: f64 = 120.0;
const PINCH_OUT_THRESHOLD: f64 = 1.2;
const PINCH_IN_THRESHOLD: f64 = 0.8;

/// The finger count a hold-and-drag is for.
///
/// Three, because that is the count a swipe binding is already written for:
/// the shell sends `swipe:3:left` to the next workspace, so the same hand on
/// the same touchpad has to be able to mean either "next workspace" or "move
/// this window". Only how long it rested before it moved tells them apart.
pub const HOLD_DRAG_FINGERS: u32 = 3;

/// Milliseconds three fingers must rest before the motion that follows drags
/// the focused window rather than running a swipe binding.
///
/// The config's `hold_drag_ms`; this is what absence means. 180 ms is
/// libinput's own default hold timeout for three or more fingers — the delay
/// after which it calls a still hand a *hold* rather than the start of a
/// motion — so the default reads as "the hand had already stopped moving".
///
/// It is a real trade-off and not a detail: every three-finger swipe starts
/// with a hold, because libinput cannot know what the fingers are about to do.
/// Rest longer than this and the motion that follows drags; flick and it stays
/// a workspace gesture. The knob exists because touchpads differ in how long
/// their own disambiguation takes.
pub const HOLD_DRAG_DEFAULT_MS: u32 = 180;

/// Three fingers resting on a touchpad: the first half of a hold-and-drag.
///
/// Kept outside [`GestureState`] because the hold itself is not a captured
/// sequence — it carries no motion, so nothing can be dragged yet, and the
/// client may still be the one that ends up with the gesture when the hand
/// turns out to have been flicking rather than resting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldArm {
    /// Fingers that went down. Only [`HOLD_DRAG_FINGERS`] is ever armed, and
    /// the swipe that follows must match: a hold that began with three
    /// fingers and a swipe of four is not the same interaction.
    pub fingers: u32,
    /// Event time of the hold begin, in milliseconds.
    pub since: u32,
}

impl HoldArm {
    /// How long the fingers had been down when the given event arrived.
    ///
    /// Wrapping, because the timestamp is a millisecond counter that the
    /// kernel wraps; the difference is what matters and it is small.
    pub fn rested_ms(&self, now: u32) -> u32 {
        now.wrapping_sub(self.since)
    }

    /// Whether motion arriving at `now` is the drag this arm was waiting for.
    pub fn becomes_drag(&self, fingers: u32, now: u32, hold_ms: u32) -> bool {
        hold_ms > 0 && self.fingers == fingers && self.rested_ms(now) >= hold_ms
    }
}

/// What a hold end leaves behind: an arm that outlives its hold when the
/// fingers kept moving, nothing when they were lifted.
///
/// A cancelled hold is libinput saying "these fingers are doing something
/// else" — for three of them, the swipe that begins next. That swipe is the
/// drag, so the arm has to survive the end that cancels it. Lifting the fingers
/// ends the story: no motion followed, so there is nothing to drag.
fn hold_after_end(arm: Option<HoldArm>, cancelled: bool) -> Option<HoldArm> {
    if cancelled {
        arm
    } else {
        None
    }
}

/// One step of a gesture drag: whole pixels to send now, and the fraction to
/// keep for the next update.
///
/// Kept rather than truncated every time for the reason the pointer drag keeps
/// its own: a hand moving slowly reports fractions, and rounding each one to
/// zero is a window that does not move until the fingers are thrown across the
/// touchpad.
fn drag_step(pending: (f64, f64)) -> ((i32, i32), (f64, f64)) {
    let dx = pending.0.trunc();
    let dy = pending.1.trunc();
    ((dx as i32, dy as i32), (pending.0 - dx, pending.1 - dy))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GestureKind {
    Swipe,
    Pinch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GestureDirection {
    Left,
    Right,
    Up,
    Down,
    In,
    Out,
}

/// One configured discrete touchpad gesture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GestureBinding {
    kind: GestureKind,
    fingers: u32,
    direction: GestureDirection,
    action: crate::binding::Action,
}

/// A gesture captured at begin. Once captured, no part reaches a client.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GestureState {
    Swipe {
        fingers: u32,
        dx: f64,
        dy: f64,
    },
    Pinch {
        fingers: u32,
        scale: f64,
    },
    LiveSwipe {
        dx: f64,
        dy: f64,
    },
    LivePinch {
        dx: f64,
        dy: f64,
        scale: f64,
        rotation: f64,
    },
    /// Three fingers rested and are now moving: the focused window follows.
    ///
    /// The deltas are the swipe's own — on a touchpad the pointer does not
    /// move, so the gesture's reported travel is the only motion there is.
    /// `pending` is the sub-pixel part not yet sent.
    HoldDrag {
        id: u32,
        pending: (f64, f64),
    },
    /// A captured sequence cancelled mid-flight (lock taken, device
    /// removed): its trailing update/end must not reach a client, so the
    /// tombstone swallows everything for its kind until the matching end
    /// arrives and clears it.
    Tombstoned {
        kind: GestureKind,
    },
}

/// Parse `swipe:3:left` or `pinch:2:out` with an ordinary binding action.
pub fn parse_gesture(spec: &str, action: &str) -> Option<GestureBinding> {
    let mut parts = spec.split(':');
    let kind = match parts.next()? {
        "swipe" => GestureKind::Swipe,
        "pinch" => GestureKind::Pinch,
        _ => return None,
    };
    let fingers = parts.next()?.parse().ok()?;
    if fingers == 0 {
        return None;
    }
    let direction = match (kind, parts.next()?) {
        (GestureKind::Swipe, "left") => GestureDirection::Left,
        (GestureKind::Swipe, "right") => GestureDirection::Right,
        (GestureKind::Swipe, "up") => GestureDirection::Up,
        (GestureKind::Swipe, "down") => GestureDirection::Down,
        (GestureKind::Pinch, "in") => GestureDirection::In,
        (GestureKind::Pinch, "out") => GestureDirection::Out,
        _ => return None,
    };
    if parts.next().is_some() || action.trim().is_empty() {
        return None;
    }
    Some(GestureBinding {
        kind,
        fingers,
        direction,
        action: crate::binding::parse_action(action.trim()),
    })
}

fn captures_gesture(bindings: &[GestureBinding], kind: GestureKind, fingers: u32) -> bool {
    bindings
        .iter()
        .any(|binding| binding.kind == kind && binding.fingers == fingers)
}

fn captures_live_gesture(
    captures: &[viewport_ipc::GestureCaptureSpec],
    kind: GestureKind,
    fingers: u32,
) -> bool {
    let kind = match kind {
        GestureKind::Swipe => viewport_ipc::GestureKind::Swipe,
        GestureKind::Pinch => viewport_ipc::GestureKind::Pinch,
    };
    captures
        .iter()
        .any(|capture| capture.kind == kind && capture.fingers == fingers)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GestureCapture {
    Discrete,
    Live,
    Client,
    /// Behind the lock screen: nobody gets this sequence. Not the shell
    /// (its captures are refused while locked) and not a client either —
    /// a begin delivered to a client whose updates and end the locked
    /// paths then drop leaves it holding a gesture that never closes.
    Dropped,
}

fn gesture_capture(
    bindings: &[GestureBinding],
    captures: &[viewport_ipc::GestureCaptureSpec],
    kind: GestureKind,
    fingers: u32,
    locked: bool,
) -> GestureCapture {
    if locked {
        GestureCapture::Dropped
    } else if captures_gesture(bindings, kind, fingers) {
        GestureCapture::Discrete
    } else if captures_live_gesture(captures, kind, fingers) {
        GestureCapture::Live
    } else {
        GestureCapture::Client
    }
}

fn finish_gesture(
    state: GestureState,
    bindings: &[GestureBinding],
    cancelled: bool,
) -> Option<crate::binding::Action> {
    if cancelled {
        return None;
    }
    let (kind, fingers, direction) = match state {
        GestureState::Swipe {
            fingers, dx, dy, ..
        } => {
            let direction = if dx.abs() >= SWIPE_THRESHOLD && dx.abs() > dy.abs() {
                if dx < 0.0 {
                    GestureDirection::Left
                } else {
                    GestureDirection::Right
                }
            } else if dy.abs() >= SWIPE_THRESHOLD && dy.abs() > dx.abs() {
                if dy < 0.0 {
                    GestureDirection::Up
                } else {
                    GestureDirection::Down
                }
            } else {
                return None;
            };
            (GestureKind::Swipe, fingers, direction)
        }
        GestureState::Pinch { fingers, scale, .. } => {
            let direction = if scale >= PINCH_OUT_THRESHOLD {
                GestureDirection::Out
            } else if scale <= PINCH_IN_THRESHOLD {
                GestureDirection::In
            } else {
                return None;
            };
            (GestureKind::Pinch, fingers, direction)
        }
        GestureState::LiveSwipe { .. }
        | GestureState::LivePinch { .. }
        | GestureState::HoldDrag { .. }
        | GestureState::Tombstoned { .. } => return None,
    };
    bindings
        .iter()
        .find(|binding| {
            binding.kind == kind && binding.fingers == fingers && binding.direction == direction
        })
        .map(|binding| binding.action.clone())
}

fn cancelled_live_gesture(state: GestureState) -> Option<viewport_ipc::Event> {
    let kind = match state {
        GestureState::LiveSwipe { .. } => viewport_ipc::GestureKind::Swipe,
        GestureState::LivePinch { .. } => viewport_ipc::GestureKind::Pinch,
        GestureState::Swipe { .. }
        | GestureState::Pinch { .. }
        | GestureState::HoldDrag { .. }
        | GestureState::Tombstoned { .. } => return None,
    };
    Some(viewport_ipc::Event::GestureEnd {
        kind,
        cancelled: true,
    })
}

impl ViewportState {
    /// The start of a touchpad swipe gesture.
    pub(super) fn on_gesture_swipe_begin<
        E: smithay::backend::input::GestureSwipeBeginEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        // The hold that preceded this swipe, if it was claimed. Taken before
        // `cancel_gesture`, which drops an interrupted sequence's arm along
        // with the sequence itself.
        let arm = self.hold_arm.take();
        self.cancel_gesture();
        // Three fingers that rested and then moved are dragging the focused
        // window, not asking for another workspace. Decided here, at the
        // moment the motion is unambiguous, because that is the first time
        // both halves are known: how long the hand rested, and that it moved
        // at all.
        if let Some(id) = arm
            .filter(|arm| {
                arm.becomes_drag(event.fingers(), event.time().millis(), self.hold_drag_ms)
            })
            .and_then(|_| self.hold_drag_target())
        {
            self.gesture = Some(GestureState::HoldDrag {
                id,
                pending: (0.0, 0.0),
            });
            // Captured: the drag is the compositor's from here. The shell's
            // workspace gesture never sees it, and neither does a client —
            // the window moves under the hand instead.
            return;
        }
        match gesture_capture(
            &self.gestures,
            &self.live_gestures,
            GestureKind::Swipe,
            event.fingers(),
            self.locked,
        ) {
            GestureCapture::Discrete => {
                self.gesture = Some(GestureState::Swipe {
                    fingers: event.fingers(),
                    dx: 0.0,
                    dy: 0.0,
                });
                return;
            }
            GestureCapture::Live => {
                self.gesture = Some(GestureState::LiveSwipe { dx: 0.0, dy: 0.0 });
                self.notify(&viewport_ipc::Event::GestureBegin {
                    kind: viewport_ipc::GestureKind::Swipe,
                    fingers: event.fingers(),
                });
                return;
            }
            GestureCapture::Client => {}
            // Locked: the sequence goes nowhere. Forwarding the begin to a
            // client here would open a gesture its locked updates and end
            // then refuse to close.
            GestureCapture::Dropped => return,
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_swipe_begin(
                self,
                &GestureSwipeBeginEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    fingers: event.fingers(),
                },
            );
        }
    }

    /// A touchpad swipe gesture's motion.
    pub(super) fn on_gesture_swipe_update<
        E: smithay::backend::input::GestureSwipeUpdateEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        // Explicit gate, not incidental safety from a lock-time grab
        // removal: while locked nothing is forwarded, and a tombstoned
        // (cancelled-while-captured) sequence swallows its trailing
        // updates until its end.
        if self.locked {
            return;
        }
        if matches!(
            self.gesture,
            Some(GestureState::Tombstoned {
                kind: GestureKind::Swipe
            })
        ) {
            return;
        }
        if let Some(GestureState::HoldDrag { id, pending }) = self.gesture.as_mut() {
            pending.0 += event.delta().x;
            pending.1 += event.delta().y;
            let ((dx, dy), rest) = drag_step(*pending);
            *pending = rest;
            let id = *id;
            if dx != 0 || dy != 0 {
                self.drag_move(id, dx, dy);
            }
            return;
        }
        if let Some(GestureState::Swipe { dx, dy, .. }) = self.gesture.as_mut() {
            *dx += event.delta().x;
            *dy += event.delta().y;
            return;
        }
        if let Some(GestureState::LiveSwipe { dx, dy }) = self.gesture.as_mut() {
            *dx += event.delta().x;
            *dy += event.delta().y;
            let (dx, dy) = (*dx, *dy);
            self.pending_gesture = Some(viewport_ipc::Event::GestureUpdate {
                kind: viewport_ipc::GestureKind::Swipe,
                dx,
                dy,
                scale: None,
                rotation: None,
            });
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_swipe_update(
                self,
                &GestureSwipeUpdateEvent {
                    time: event.time(),
                    delta: event.delta(),
                },
            );
        }
    }

    /// The end of a touchpad swipe gesture.
    pub(super) fn on_gesture_swipe_end<
        E: smithay::backend::input::GestureSwipeEndEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        // Peeked, not taken: `self.gesture.take()` in the pattern would
        // remove *whatever* sequence is live — a captured swipe, a live
        // swipe, a hold-drag — and throw it away on the mismatch, then fall
        // through and send the client an end for a begin it never got. The
        // take is only for the tombstone itself.
        if matches!(
            self.gesture,
            Some(GestureState::Tombstoned {
                kind: GestureKind::Swipe
            })
        ) {
            self.gesture.take();
            return;
        }
        if self.locked {
            // A sequence that began captured is finished above (it
            // stays in `gesture` across the lock and is tombstoned by
            // `cancel_gesture`); a client sequence's trailing end
            // behind the lock is dropped like its updates.
            if self.gesture.is_none() {
                return;
            }
        }
        // The arms below match on a *copy* of the state and clear it only
        // inside the arm that owns it. A cascade of
        // `if let … = self.gesture.take()` instead removes whatever
        // sequence is live on the first mismatched pattern — a discrete
        // swipe or a live swipe dies inside the hold-drag check, which
        // is why neither ever fired or notified — and a sequence of the
        // other kind (a running pinch, its tombstone) must survive this
        // handler untouched for its own end.
        if let Some(GestureState::HoldDrag { .. }) = self.gesture {
            self.gesture = None;
            // The fingers came up: the window stays where the hand left it,
            // and the layout settles it there. A cancelled end is the same
            // code path — a drag the touchpad gave up on is still a drag
            // that is over.
            self.drag_end();
            return;
        }
        if let Some(state @ GestureState::Swipe { .. }) = self.gesture {
            self.gesture = None;
            if !self.locked {
                if let Some(action) = finish_gesture(state, &self.gestures, event.cancelled()) {
                    self.handle_action(Action::Bound(action));
                }
            }
            return;
        }
        if let Some(GestureState::LiveSwipe { .. }) = self.gesture {
            self.gesture = None;
            self.notify(&viewport_ipc::Event::GestureEnd {
                kind: viewport_ipc::GestureKind::Swipe,
                cancelled: event.cancelled() || self.locked,
            });
            return;
        }
        // Whatever is still there is not a swipe's to finish — a pinch
        // sequence or its tombstone — and, untouched, it stays for its
        // own end. Behind the lock nothing is forwarded either: the end
        // is dropped like the updates were.
        if self.locked {
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_swipe_end(
                self,
                &GestureSwipeEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    // A gesture the touchpad gave up on is not a
                    // gesture that finished, and a client that is told
                    // it finished acts on it.
                    cancelled: event.cancelled(),
                },
            );
        }
    }

    /// The start of a touchpad pinch gesture.
    pub(super) fn on_gesture_pinch_begin<
        E: smithay::backend::input::GesturePinchBeginEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        self.cancel_gesture();
        match gesture_capture(
            &self.gestures,
            &self.live_gestures,
            GestureKind::Pinch,
            event.fingers(),
            self.locked,
        ) {
            GestureCapture::Discrete => {
                self.gesture = Some(GestureState::Pinch {
                    fingers: event.fingers(),
                    scale: 1.0,
                });
                return;
            }
            GestureCapture::Live => {
                self.gesture = Some(GestureState::LivePinch {
                    dx: 0.0,
                    dy: 0.0,
                    scale: 1.0,
                    rotation: 0.0,
                });
                self.notify(&viewport_ipc::Event::GestureBegin {
                    kind: viewport_ipc::GestureKind::Pinch,
                    fingers: event.fingers(),
                });
                return;
            }
            GestureCapture::Client => {}
            // Locked: dropped whole, as on the swipe begin.
            GestureCapture::Dropped => return,
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_pinch_begin(
                self,
                &GesturePinchBeginEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    fingers: event.fingers(),
                },
            );
        }
    }

    /// A touchpad pinch gesture's motion.
    pub(super) fn on_gesture_pinch_update<
        E: smithay::backend::input::GesturePinchUpdateEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        if self.locked {
            return;
        }
        if matches!(
            self.gesture,
            Some(GestureState::Tombstoned {
                kind: GestureKind::Pinch
            })
        ) {
            return;
        }
        if let Some(GestureState::Pinch { scale, .. }) = self.gesture.as_mut() {
            *scale = event.scale();
            return;
        }
        if let Some(GestureState::LivePinch {
            dx,
            dy,
            scale,
            rotation,
        }) = self.gesture.as_mut()
        {
            *dx += event.delta().x;
            *dy += event.delta().y;
            *scale = event.scale();
            *rotation += event.rotation();
            let (dx, dy, scale, rotation) = (*dx, *dy, *scale, *rotation);
            self.pending_gesture = Some(viewport_ipc::Event::GestureUpdate {
                kind: viewport_ipc::GestureKind::Pinch,
                dx,
                dy,
                scale: Some(scale),
                rotation: Some(rotation),
            });
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_pinch_update(
                self,
                &GesturePinchUpdateEvent {
                    time: event.time(),
                    delta: event.delta(),
                    scale: event.scale(),
                    rotation: event.rotation(),
                },
            );
        }
    }

    /// The end of a touchpad pinch gesture.
    pub(super) fn on_gesture_pinch_end<
        E: smithay::backend::input::GesturePinchEndEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        // Peeked, not taken — as on the swipe end, a `take()` here would
        // destroy the live captured/live sequence it was never meant for.
        if matches!(
            self.gesture,
            Some(GestureState::Tombstoned {
                kind: GestureKind::Pinch
            })
        ) {
            self.gesture.take();
            return;
        }
        if self.locked && self.gesture.is_none() {
            return;
        }
        // Copy-matched like the swipe end, for the same reason: a
        // `take()` in the first pattern destroyed a live pinch before
        // the arm that notifies it could ever run, and would equally
        // destroy a running swipe, hold-drag or their tombstones.
        if let Some(state @ GestureState::Pinch { .. }) = self.gesture {
            self.gesture = None;
            if !self.locked {
                if let Some(action) = finish_gesture(state, &self.gestures, event.cancelled()) {
                    self.handle_action(Action::Bound(action));
                }
            }
            return;
        }
        if let Some(GestureState::LivePinch { .. }) = self.gesture {
            self.gesture = None;
            self.notify(&viewport_ipc::Event::GestureEnd {
                kind: viewport_ipc::GestureKind::Pinch,
                cancelled: event.cancelled() || self.locked,
            });
            return;
        }
        // Whatever is still there is not a pinch's to finish and stays
        // for its own end; behind the lock nothing is forwarded either.
        if self.locked {
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_pinch_end(
                self,
                &GesturePinchEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    cancelled: event.cancelled(),
                },
            );
        }
    }

    /// Fingers resting on a touchpad.
    pub(super) fn on_gesture_hold_begin<
        E: smithay::backend::input::GestureHoldBeginEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        if self.locked || self.gesture.is_some() {
            return;
        }
        // Three fingers resting on a touchpad may be the front half of a
        // window drag, and there is no way to know until the hand either
        // moves or lifts. Claimed here, while it is still a hold, because the
        // halves cannot be told apart afterwards: libinput reports every
        // three-finger swipe as a hold that was cancelled when the fingers
        // moved, so a compositor that only listens for swipes has already
        // lost the chance to say which it was.
        //
        // Claimed only when there is a window to drag. With none, a hold is
        // nothing this compositor does, and the client keeps it.
        if event.fingers() == HOLD_DRAG_FINGERS
            && self.hold_drag_ms > 0
            && self.hold_drag_target().is_some()
        {
            self.hold_arm = Some(HoldArm {
                fingers: event.fingers(),
                since: event.time().millis(),
            });
            return;
        }
        // Anything else keeps the old meaning of a hold beginning, and the
        // arm from an earlier interaction is not that interaction's any more.
        self.hold_arm = None;
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_hold_begin(
                self,
                &GestureHoldBeginEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    fingers: event.fingers(),
                },
            );
        }
    }

    /// The end of a touchpad hold.
    pub(super) fn on_gesture_hold_end<
        E: smithay::backend::input::GestureHoldEndEvent<I>,
        I: InputBackend,
    >(
        &mut self,
        event: E,
    ) {
        // A hold begun before a lock or interleaved with a captured
        // swipe/pinch is dropped, never synthesised for a client: the
        // swallowed begin has no end to pair with, and an unmatched
        // end is worse than none.
        if self.locked || self.gesture.is_some() {
            return;
        }
        // A claimed hold ends here one of two ways. Cancelled: the fingers
        // kept moving, and the swipe that begins next is the drag this arm
        // was waiting for — so the arm outlives its hold. Lifted: nothing
        // followed, there is nothing to drag, and the arm goes.
        if let Some(arm) = self.hold_arm.take() {
            self.hold_arm = hold_after_end(Some(arm), event.cancelled());
            // The begin was claimed, so the client was never told about this
            // gesture and gets no end for it either.
            return;
        }
        if let Some(pointer) = self.seat.get_pointer() {
            pointer.gesture_hold_end(
                self,
                &GestureHoldEndEvent {
                    serial: SERIAL_COUNTER.next_serial(),
                    time: event.time(),
                    cancelled: event.cancelled(),
                },
            );
        }
    }

    /// Drop an interrupted compositor-owned gesture. Live shell sequences need
    /// an explicit cancelled end because their state lives in another process.
    ///
    /// A cancelled captured sequence is tombstoned rather than forgotten:
    /// its trailing update/end still arrive on the same touchpad and must
    /// not reach a client (or fire a binding) as if the capture had never
    /// happened. The tombstone is cleared by the matching end.
    pub(crate) fn cancel_gesture(&mut self) {
        // An interrupted hold is not half a drag any more. Dropped here so a
        // later swipe cannot pair itself with a hold from an earlier
        // interaction — the time between the two is what tells them apart,
        // and a stale arm would measure the wrong interval.
        self.hold_arm = None;
        // A coalesced `GestureUpdate` queued for the next flush must not
        // outlive the sequence it belongs to: flushed after the cancelled
        // end, the shell would see motion for a gesture already over.
        // Cleared before the end below is sent, so the flush inside that
        // `notify` finds nothing to overtake it with.
        self.pending_gesture = None;
        match self.gesture.take() {
            Some(state @ (GestureState::Swipe { .. } | GestureState::Pinch { .. })) => {
                let kind = match state {
                    GestureState::Swipe { .. } => GestureKind::Swipe,
                    _ => GestureKind::Pinch,
                };
                self.gesture = Some(GestureState::Tombstoned { kind });
            }
            Some(state @ (GestureState::LiveSwipe { .. } | GestureState::LivePinch { .. })) => {
                let kind = match state {
                    GestureState::LiveSwipe { .. } => GestureKind::Swipe,
                    _ => GestureKind::Pinch,
                };
                if let Some(event) = cancelled_live_gesture(state) {
                    self.notify(&event);
                }
                // Tombstoned like a discrete capture: the shell has its
                // cancelled end, and the sequence's trailing updates must
                // not fall through to a client that never got its begin.
                self.gesture = Some(GestureState::Tombstoned { kind });
            }
            // A drag in progress is already the compositor's, so there is no
            // capture to tombstone — but the shell is holding a window under
            // the hand and has to be told the hand is gone, or the window
            // stays glued to a drag that will never send another delta.
            // Tombstoned as a swipe all the same, so its trailing updates
            // are swallowed rather than forwarded as a client swipe with no
            // begin behind it.
            Some(GestureState::HoldDrag { .. }) => {
                self.drag_end();
                self.gesture = Some(GestureState::Tombstoned {
                    kind: GestureKind::Swipe,
                });
            }
            _ => {}
        }
    }

    /// The window a hold-and-drag would move: the focused one, and only while
    /// it is on screen to be moved.
    ///
    /// The focused window rather than the one under the pointer, because on a
    /// touchpad the pointer is wherever the last mouse left it: three fingers
    /// on the pad have not aimed at anything. That is also why the gesture is
    /// refused outright when nothing is focused — there would be no window to
    /// give the motion to.
    ///
    /// The overview draws windows as thumbnails at a scale, so a drag there is
    /// not a move of the window but of its picture; refused for the same
    /// reason `Mod4` drags are refused while it is up.
    fn hold_drag_target(&self) -> Option<u32> {
        if self.overview || self.locked {
            return None;
        }
        let id = self.focused;
        if id == crate::views::NO_VIEW {
            return None;
        }
        self.views
            .iter()
            .find(|view| view.id == id && view.mapped && view.visible)
            .map(|view| view.id)
    }

    /// Hand the shell one whole-pixel step of a gesture drag.
    fn drag_move(&mut self, id: u32, dx: i32, dy: i32) {
        self.notify(&viewport_ipc::Event::ShellCommand {
            command: "layout.move.delta".to_owned(),
            args: vec![id.to_string(), dx.to_string(), dy.to_string()],
        });
    }

    /// Tell the shell a gesture drag is over, so the layout settles the window
    /// where the hand left it.
    fn drag_end(&mut self) {
        self.notify(&viewport_ipc::Event::ShellCommand {
            command: "layout.drag.end".to_owned(),
            args: Vec::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gesture_specs_use_binding_actions() {
        let swipe = parse_gesture("swipe:3:left", "shell workspace.next").unwrap();
        assert_eq!(swipe.kind, GestureKind::Swipe);
        assert_eq!(swipe.fingers, 3);
        assert_eq!(swipe.direction, GestureDirection::Left);
        assert_eq!(
            swipe.action,
            crate::binding::Action::Shell("workspace.next".to_owned())
        );
        assert!(parse_gesture("pinch:0:in", "close").is_none());
        assert!(parse_gesture("pinch:2:left", "close").is_none());
        assert!(parse_gesture("swipe:3:left:extra", "close").is_none());
    }

    #[test]
    fn live_capture_matches_exact_kind_and_finger_count() {
        let captures = [viewport_ipc::GestureCaptureSpec {
            kind: viewport_ipc::GestureKind::Swipe,
            fingers: 3,
        }];
        assert!(captures_live_gesture(&captures, GestureKind::Swipe, 3));
        assert!(!captures_live_gesture(&captures, GestureKind::Swipe, 4));
        assert!(!captures_live_gesture(&captures, GestureKind::Pinch, 3));

        let bindings = [parse_gesture("swipe:3:left", "close").unwrap()];
        assert_eq!(
            gesture_capture(&bindings, &captures, GestureKind::Swipe, 3, false),
            GestureCapture::Discrete,
            "configured discrete gestures have first priority"
        );
        assert_eq!(
            gesture_capture(&[], &captures, GestureKind::Swipe, 3, false),
            GestureCapture::Live
        );
        assert_eq!(
            gesture_capture(&[], &captures, GestureKind::Pinch, 2, false),
            GestureCapture::Client
        );
        assert_eq!(
            gesture_capture(&[], &captures, GestureKind::Swipe, 3, true),
            GestureCapture::Dropped,
            "while locked the sequence goes nowhere: not the shell's, and not \
             a client's either — a client begin whose updates and end are \
             dropped by the locked paths would never close"
        );
    }

    #[test]
    fn interrupted_live_gestures_emit_a_cancelled_end() {
        assert_eq!(
            cancelled_live_gesture(GestureState::LiveSwipe { dx: 4.0, dy: 2.0 }),
            Some(viewport_ipc::Event::GestureEnd {
                kind: viewport_ipc::GestureKind::Swipe,
                cancelled: true,
            })
        );
        assert_eq!(
            cancelled_live_gesture(GestureState::LivePinch {
                dx: 1.0,
                dy: 2.0,
                scale: 0.8,
                rotation: 0.1,
            }),
            Some(viewport_ipc::Event::GestureEnd {
                kind: viewport_ipc::GestureKind::Pinch,
                cancelled: true,
            })
        );
        assert_eq!(
            cancelled_live_gesture(GestureState::Swipe {
                fingers: 3,
                dx: 0.0,
                dy: 0.0,
            }),
            None
        );
    }

    // ---- The end and cancel handlers, driven for real ----
    //
    // The pure-helper tests above cannot see the failure these guard: an
    // end handler written as a cascade of `if let … = self.gesture.take()`
    // removes *whatever* sequence is live on the first mismatched pattern
    // and drops it, so a discrete swipe never fires its binding, a live
    // swipe/pinch never sends its end, and a stray end of the other kind
    // silently destroys the sequence that was actually running. Each case
    // below puts a sequence in `state.gesture`, feeds the handler a fake
    // end event, and reads the outcome off the state:
    //
    // - a fired discrete binding: the `mode swept` action lands in
    //   `binding_mode`, the `magnify in` pinch action in the zoom;
    // - a notified end (live/hold-drag): `notify` flushes the coalesced
    //   `pending_gesture` before posting anything else, so a queued update
    //   is drained by a notifying path and left queued by a silent one;
    // - a preserved sequence: `state.gesture` still holds it, untouched,
    //   for its own end to finish.

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct FakeDevice;

    impl smithay::backend::input::Device for FakeDevice {
        fn id(&self) -> String {
            "fake".into()
        }
        fn name(&self) -> String {
            "fake".into()
        }
        fn has_capability(&self, _capability: smithay::backend::input::DeviceCapability) -> bool {
            true
        }
        fn usb_id(&self) -> Option<(u32, u32)> {
            None
        }
        fn syspath(&self) -> Option<std::path::PathBuf> {
            None
        }
    }

    struct FakeSwipeEnd {
        cancelled: bool,
    }

    impl smithay::backend::input::Event<FakeBackend> for FakeSwipeEnd {
        fn time(&self) -> smithay::backend::input::InputTime {
            smithay::backend::input::InputTime::now()
        }
        fn device(&self) -> FakeDevice {
            FakeDevice
        }
    }

    impl smithay::backend::input::GestureEndEvent<FakeBackend> for FakeSwipeEnd {
        fn cancelled(&self) -> bool {
            self.cancelled
        }
    }

    impl smithay::backend::input::GestureSwipeEndEvent<FakeBackend> for FakeSwipeEnd {}

    struct FakePinchEnd {
        cancelled: bool,
    }

    impl smithay::backend::input::Event<FakeBackend> for FakePinchEnd {
        fn time(&self) -> smithay::backend::input::InputTime {
            smithay::backend::input::InputTime::now()
        }
        fn device(&self) -> FakeDevice {
            FakeDevice
        }
    }

    impl smithay::backend::input::GestureEndEvent<FakeBackend> for FakePinchEnd {
        fn cancelled(&self) -> bool {
            self.cancelled
        }
    }

    impl smithay::backend::input::GesturePinchEndEvent<FakeBackend> for FakePinchEnd {}

    struct FakeBackend;

    impl InputBackend for FakeBackend {
        type Device = FakeDevice;
        type KeyboardKeyEvent = smithay::backend::input::UnusedEvent;
        type PointerAxisEvent = smithay::backend::input::UnusedEvent;
        type PointerButtonEvent = smithay::backend::input::UnusedEvent;
        type PointerMotionEvent = smithay::backend::input::UnusedEvent;
        type PointerMotionAbsoluteEvent = smithay::backend::input::UnusedEvent;
        type GestureSwipeBeginEvent = smithay::backend::input::UnusedEvent;
        type GestureSwipeUpdateEvent = smithay::backend::input::UnusedEvent;
        type GestureSwipeEndEvent = FakeSwipeEnd;
        type GesturePinchBeginEvent = smithay::backend::input::UnusedEvent;
        type GesturePinchUpdateEvent = smithay::backend::input::UnusedEvent;
        type GesturePinchEndEvent = FakePinchEnd;
        type GestureHoldBeginEvent = smithay::backend::input::UnusedEvent;
        type GestureHoldEndEvent = smithay::backend::input::UnusedEvent;
        type TouchDownEvent = smithay::backend::input::UnusedEvent;
        type TouchUpEvent = smithay::backend::input::UnusedEvent;
        type TouchMotionEvent = smithay::backend::input::UnusedEvent;
        type TouchCancelEvent = smithay::backend::input::UnusedEvent;
        type TouchFrameEvent = smithay::backend::input::UnusedEvent;
        type TabletToolAxisEvent = smithay::backend::input::UnusedEvent;
        type TabletToolProximityEvent = smithay::backend::input::UnusedEvent;
        type TabletToolTipEvent = smithay::backend::input::UnusedEvent;
        type TabletToolButtonEvent = smithay::backend::input::UnusedEvent;
        type TabletPadButtonEvent = smithay::backend::input::UnusedEvent;
        type TabletPadRingEvent = smithay::backend::input::UnusedEvent;
        type TabletPadStripEvent = smithay::backend::input::UnusedEvent;
        type SwitchToggleEvent = smithay::backend::input::UnusedEvent;
        type SpecialEvent = smithay::backend::input::UnusedEvent;
    }

    /// A compositor state with one swipe binding whose firing is visible
    /// (`mode swept` sets `binding_mode`) and one pinch binding whose
    /// firing is visible (`magnify in` raises the zoom off 1.0).
    fn end_state() -> ViewportState {
        let mut event_loop =
            smithay::reexports::calloop::EventLoop::<ViewportState>::try_new().expect("event loop");
        let display =
            smithay::reexports::wayland_server::Display::<ViewportState>::new().expect("display");
        let mut state = ViewportState::new(&mut event_loop, display, None, false).expect("state");
        state.gestures = vec![
            parse_gesture("swipe:3:left", "mode swept").unwrap(),
            parse_gesture("pinch:2:out", "magnify in").unwrap(),
        ];
        state
    }

    /// Queue a coalesced update the way a live update handler does, as the
    /// marker for whether an end path notifies: `notify` flushes it first.
    fn queue_update(state: &mut ViewportState) {
        state.pending_gesture = Some(viewport_ipc::Event::GestureUpdate {
            kind: viewport_ipc::GestureKind::Swipe,
            dx: 1.0,
            dy: 0.0,
            scale: None,
            rotation: None,
        });
    }

    #[test]
    fn swipe_end_fires_its_binding_only_for_a_clean_unlocked_crossing() {
        // A crossing, uncancelled, unlocked: the binding runs.
        let mut state = end_state();
        state.gesture = Some(GestureState::Swipe {
            fingers: 3,
            dx: -200.0,
            dy: 0.0,
        });
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
        assert_eq!(state.binding_mode, "swept", "the swipe binding fired");
        assert_eq!(state.gesture, None);

        // Cancelled: the touchpad gave up on it, so nothing runs.
        let mut state = end_state();
        state.gesture = Some(GestureState::Swipe {
            fingers: 3,
            dx: -200.0,
            dy: 0.0,
        });
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: true });
        assert_eq!(state.binding_mode, "", "a cancelled swipe never acts");
        assert_eq!(state.gesture, None);

        // Short of the threshold: nothing runs, and the sequence is over.
        let mut state = end_state();
        state.gesture = Some(GestureState::Swipe {
            fingers: 3,
            dx: -10.0,
            dy: 0.0,
        });
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
        assert_eq!(state.binding_mode, "", "a short swipe never acts");
        assert_eq!(state.gesture, None);

        // Behind the lock: the sequence is finished silently, like its
        // updates.
        let mut state = end_state();
        state.locked = true;
        state.gesture = Some(GestureState::Swipe {
            fingers: 3,
            dx: -200.0,
            dy: 0.0,
        });
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
        assert_eq!(state.binding_mode, "", "no binding fires while locked");
        assert_eq!(state.gesture, None, "the sequence is still finished");
    }

    #[test]
    fn swipe_end_notifies_for_live_and_hold_drag_sequences() {
        // Live swipe: a GestureEnd is posted (draining the queued update
        // ahead of it) and the sequence clears.
        let mut state = end_state();
        queue_update(&mut state);
        state.gesture = Some(GestureState::LiveSwipe { dx: 5.0, dy: 0.0 });
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
        assert_eq!(state.gesture, None);
        assert!(
            state.pending_gesture.is_none(),
            "the end was notified, flushing the queued update first"
        );
        assert_eq!(state.binding_mode, "", "a live swipe is no binding's");

        // Live swipe behind the lock: still notified (as cancelled — the
        // flag itself needs an IPC client to observe; the flush and the
        // clear are what this state can prove).
        let mut state = end_state();
        state.locked = true;
        queue_update(&mut state);
        state.gesture = Some(GestureState::LiveSwipe { dx: 5.0, dy: 0.0 });
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
        assert_eq!(state.gesture, None);
        assert!(state.pending_gesture.is_none(), "the end was notified");

        // Hold-drag: the fingers came up, the layout is told the drag is
        // over (again the flush), and no binding runs for a drag that
        // already acted on its motion.
        let mut state = end_state();
        queue_update(&mut state);
        state.gesture = Some(GestureState::HoldDrag {
            id: 7,
            pending: (0.0, 0.0),
        });
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
        assert_eq!(state.gesture, None);
        assert!(state.pending_gesture.is_none(), "the drag end was notified");
        assert_eq!(state.binding_mode, "");
    }

    #[test]
    fn swipe_end_swallows_its_tombstone_and_leaves_other_sequences_alone() {
        // Its own tombstone: cleared silently — no binding, no notify, so
        // the queued update marker is still sitting there.
        let mut state = end_state();
        queue_update(&mut state);
        state.gesture = Some(GestureState::Tombstoned {
            kind: GestureKind::Swipe,
        });
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
        assert_eq!(state.gesture, None, "the tombstone is cleared by its end");
        assert!(
            state.pending_gesture.is_some(),
            "a swallowed end notifies nothing"
        );
        assert_eq!(state.binding_mode, "");

        // A captured pinch running when a swipe end arrives: the pinch is
        // not this handler's to finish. It survives untouched and its own
        // end fires it afterwards — the `take()`-in-a-pattern failure
        // destroyed it here and forwarded an unmatched client end instead.
        let mut state = end_state();
        queue_update(&mut state);
        state.gesture = Some(GestureState::Pinch {
            fingers: 2,
            scale: 1.5,
        });
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
        assert_eq!(
            state.gesture,
            Some(GestureState::Pinch {
                fingers: 2,
                scale: 1.5
            }),
            "the pinch sequence survives a swipe end"
        );
        assert!(state.pending_gesture.is_some(), "nothing was notified");
        assert!(
            (state.magnifier.zoom() - 1.0).abs() < f64::EPSILON,
            "the pinch did not fire early"
        );
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
        assert!(
            state.magnifier.zoom() > 1.0,
            "…and its own end fires it: {:?}",
            state.magnifier.zoom()
        );
        assert_eq!(state.gesture, None);

        // A live pinch and a pinch tombstone likewise survive a swipe end.
        for running in [
            GestureState::LivePinch {
                dx: 1.0,
                dy: 2.0,
                scale: 0.9,
                rotation: 0.1,
            },
            GestureState::Tombstoned {
                kind: GestureKind::Pinch,
            },
        ] {
            let mut state = end_state();
            queue_update(&mut state);
            state.gesture = Some(running);
            state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
            assert_eq!(
                state.gesture,
                Some(running),
                "a swipe end leaves {running:?} for its own end"
            );
            assert!(state.pending_gesture.is_some(), "nothing was notified");
        }

        // No sequence at all: locked or not, nothing is left behind and
        // nothing is notified. (Unlocked, the end forwards to a pointer;
        // a fresh test state has none, so all that can be proved here is
        // that the state is untouched.)
        for locked in [false, true] {
            let mut state = end_state();
            state.locked = locked;
            queue_update(&mut state);
            state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
            assert_eq!(state.gesture, None);
            assert!(state.pending_gesture.is_some());
        }
    }

    #[test]
    fn pinch_end_fires_its_binding_only_for_a_clean_unlocked_crossing() {
        let mut state = end_state();
        state.gesture = Some(GestureState::Pinch {
            fingers: 2,
            scale: 1.5,
        });
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
        assert!(
            state.magnifier.zoom() > 1.0,
            "the pinch binding fired: {:?}",
            state.magnifier.zoom()
        );
        assert_eq!(state.gesture, None);

        let mut state = end_state();
        state.gesture = Some(GestureState::Pinch {
            fingers: 2,
            scale: 1.5,
        });
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: true });
        assert!(
            (state.magnifier.zoom() - 1.0).abs() < f64::EPSILON,
            "a cancelled pinch never acts"
        );
        assert_eq!(state.gesture, None);

        let mut state = end_state();
        state.gesture = Some(GestureState::Pinch {
            fingers: 2,
            scale: 1.1,
        });
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
        assert!(
            (state.magnifier.zoom() - 1.0).abs() < f64::EPSILON,
            "a pinch short of the threshold never acts"
        );
        assert_eq!(state.gesture, None);

        let mut state = end_state();
        state.locked = true;
        state.gesture = Some(GestureState::Pinch {
            fingers: 2,
            scale: 1.5,
        });
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
        assert!(
            (state.magnifier.zoom() - 1.0).abs() < f64::EPSILON,
            "no binding fires while locked"
        );
        assert_eq!(state.gesture, None, "the sequence is still finished");
    }

    #[test]
    fn pinch_end_notifies_for_live_swallow_its_tombstone_and_leaves_swipes_alone() {
        // Live pinch: notified end (queued update flushed), sequence cleared.
        let mut state = end_state();
        queue_update(&mut state);
        state.gesture = Some(GestureState::LivePinch {
            dx: 1.0,
            dy: 2.0,
            scale: 0.9,
            rotation: 0.1,
        });
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
        assert_eq!(state.gesture, None);
        assert!(state.pending_gesture.is_none(), "the end was notified");

        // Behind the lock the live end is still the shell's (cancelled).
        let mut state = end_state();
        state.locked = true;
        queue_update(&mut state);
        state.gesture = Some(GestureState::LivePinch {
            dx: 1.0,
            dy: 2.0,
            scale: 0.9,
            rotation: 0.1,
        });
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
        assert_eq!(state.gesture, None);
        assert!(state.pending_gesture.is_none(), "the end was notified");

        // Its own tombstone: cleared silently.
        let mut state = end_state();
        queue_update(&mut state);
        state.gesture = Some(GestureState::Tombstoned {
            kind: GestureKind::Pinch,
        });
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
        assert_eq!(state.gesture, None);
        assert!(
            state.pending_gesture.is_some(),
            "a swallowed end notifies nothing"
        );

        // A captured swipe running when a pinch end arrives survives it,
        // and its own end fires it afterwards.
        let mut state = end_state();
        queue_update(&mut state);
        state.gesture = Some(GestureState::Swipe {
            fingers: 3,
            dx: -200.0,
            dy: 0.0,
        });
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
        assert_eq!(
            state.gesture,
            Some(GestureState::Swipe {
                fingers: 3,
                dx: -200.0,
                dy: 0.0
            }),
            "the swipe sequence survives a pinch end"
        );
        assert!(state.pending_gesture.is_some(), "nothing was notified");
        assert_eq!(state.binding_mode, "", "the swipe did not fire early");
        state.on_gesture_swipe_end(FakeSwipeEnd { cancelled: false });
        assert_eq!(state.binding_mode, "swept", "…and its own end fires it");
        assert_eq!(state.gesture, None);

        // A live swipe, a hold-drag and a swipe tombstone likewise survive
        // a pinch end: none of them is a pinch's to finish or destroy.
        for running in [
            GestureState::LiveSwipe { dx: 5.0, dy: 0.0 },
            GestureState::HoldDrag {
                id: 7,
                pending: (0.0, 0.0),
            },
            GestureState::Tombstoned {
                kind: GestureKind::Swipe,
            },
        ] {
            let mut state = end_state();
            queue_update(&mut state);
            state.gesture = Some(running);
            state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
            assert_eq!(
                state.gesture,
                Some(running),
                "a pinch end leaves {running:?} for its own end"
            );
            assert!(state.pending_gesture.is_some(), "nothing was notified");
        }

        // No sequence behind the lock: the trailing end is dropped.
        let mut state = end_state();
        state.locked = true;
        queue_update(&mut state);
        state.on_gesture_pinch_end(FakePinchEnd { cancelled: false });
        assert_eq!(state.gesture, None);
        assert!(state.pending_gesture.is_some());
    }

    /// `cancel_gesture` tombstones every tracked sequence it interrupts
    /// and leaves nothing queued behind any of them: a coalesced update
    /// still pending when the sequence is cancelled must not flush after
    /// the cancelled end, and a hold arm from the interrupted interaction
    /// must not pair itself with a later swipe.
    #[test]
    fn cancel_gesture_tombstones_tracked_sequences_and_queues_nothing() {
        for (running, tombstone) in [
            (
                GestureState::Swipe {
                    fingers: 3,
                    dx: -50.0,
                    dy: 0.0,
                },
                GestureKind::Swipe,
            ),
            (
                GestureState::Pinch {
                    fingers: 2,
                    scale: 1.1,
                },
                GestureKind::Pinch,
            ),
            (
                GestureState::LiveSwipe { dx: 5.0, dy: 0.0 },
                GestureKind::Swipe,
            ),
            (
                GestureState::LivePinch {
                    dx: 1.0,
                    dy: 2.0,
                    scale: 0.9,
                    rotation: 0.1,
                },
                GestureKind::Pinch,
            ),
            (
                GestureState::HoldDrag {
                    id: 7,
                    pending: (0.0, 0.0),
                },
                GestureKind::Swipe,
            ),
        ] {
            let mut state = end_state();
            queue_update(&mut state);
            state.hold_arm = Some(HoldArm {
                fingers: 3,
                since: 100,
            });
            state.gesture = Some(running);
            state.cancel_gesture();
            assert_eq!(
                state.gesture,
                Some(GestureState::Tombstoned { kind: tombstone }),
                "cancelling {running:?} tombstones it for its trailing events"
            );
            assert!(
                state.pending_gesture.is_none(),
                "cancelling {running:?} queues no update behind it"
            );
            assert_eq!(state.hold_arm, None, "the interrupted hold arm goes too");
        }
    }

    #[test]
    fn swipe_requires_threshold_and_dominant_direction() {
        let bindings = [parse_gesture("swipe:3:left", "close").unwrap()];
        assert!(captures_gesture(&bindings, GestureKind::Swipe, 3));
        assert!(!captures_gesture(&bindings, GestureKind::Swipe, 4));
        assert_eq!(
            finish_gesture(
                GestureState::Swipe {
                    fingers: 3,
                    dx: -120.0,
                    dy: 30.0,
                },
                &bindings,
                false,
            ),
            Some(crate::binding::Action::Close)
        );
        for state in [
            GestureState::Swipe {
                fingers: 3,
                dx: -119.9,
                dy: 0.0,
            },
            GestureState::Swipe {
                fingers: 3,
                dx: -130.0,
                dy: 130.0,
            },
        ] {
            assert_eq!(finish_gesture(state, &bindings, false), None);
        }
        assert_eq!(
            finish_gesture(
                GestureState::Swipe {
                    fingers: 3,
                    dx: -200.0,
                    dy: 0.0,
                },
                &bindings,
                true,
            ),
            None,
            "cancelled gestures never act"
        );
    }

    #[test]
    fn pinch_uses_cumulative_scale_thresholds() {
        let bindings = [
            parse_gesture("pinch:2:out", "magnify in").unwrap(),
            parse_gesture("pinch:2:in", "magnify out").unwrap(),
        ];
        assert_eq!(
            finish_gesture(
                GestureState::Pinch {
                    fingers: 2,
                    scale: 1.2,
                },
                &bindings,
                false,
            ),
            Some(crate::binding::Action::Magnify(crate::magnify::Step::In))
        );
        assert_eq!(
            finish_gesture(
                GestureState::Pinch {
                    fingers: 2,
                    scale: 0.8,
                },
                &bindings,
                false,
            ),
            Some(crate::binding::Action::Magnify(crate::magnify::Step::Out))
        );
        assert_eq!(
            finish_gesture(
                GestureState::Pinch {
                    fingers: 2,
                    scale: 1.19,
                },
                &bindings,
                false,
            ),
            None
        );
    }

    /// The whole point of the arm: three fingers that rested and then moved
    /// are a drag, three that were still moving when the swipe began are not.
    #[test]
    fn three_finger_hold_arms_a_drag_only_after_the_threshold() {
        let armed = HoldArm {
            fingers: 3,
            since: 1_000,
        };
        assert_eq!(armed.rested_ms(1_000), 0);
        assert!(
            !armed.becomes_drag(3, 1_100, HOLD_DRAG_DEFAULT_MS),
            "a flick"
        );
        assert!(
            !armed.becomes_drag(3, 1_179, HOLD_DRAG_DEFAULT_MS),
            "one millisecond short of a hold is still a flick"
        );
        assert!(
            armed.becomes_drag(3, 1_180, HOLD_DRAG_DEFAULT_MS),
            "the threshold itself is a hold"
        );
        assert!(armed.becomes_drag(3, 1_900, HOLD_DRAG_DEFAULT_MS), "a rest");
        assert!(
            armed.becomes_drag(3, 0, HOLD_DRAG_DEFAULT_MS),
            "the millisecond counter wraps, and a wrapped interval is still an \
             interval"
        );
    }

    #[test]
    fn hold_drag_needs_the_same_fingers_and_a_threshold_above_zero() {
        let three = HoldArm {
            fingers: 3,
            since: 500,
        };
        assert!(
            !three.becomes_drag(4, 2_000, HOLD_DRAG_DEFAULT_MS),
            "a hold that began with three fingers and a swipe of four is not \
             the same interaction"
        );
        assert!(
            !three.becomes_drag(2, 2_000, HOLD_DRAG_DEFAULT_MS),
            "and neither is a pinch"
        );
        let two = HoldArm {
            fingers: 2,
            since: 500,
        };
        assert!(
            !two.becomes_drag(3, 2_000, HOLD_DRAG_DEFAULT_MS),
            "a two-finger hold cannot become a three-finger drag"
        );
        // Zero is the off switch in the config: the gesture is not armed at
        // all, and this is the check that makes a zero reach it safely if one
        // ever does.
        assert!(!three.becomes_drag(3, 9_999, 0));
    }

    #[test]
    fn a_cancelled_hold_leaves_its_arm_for_the_swipe_that_follows() {
        let arm = Some(HoldArm {
            fingers: 3,
            since: 400,
        });
        assert_eq!(
            hold_after_end(arm, true),
            arm,
            "cancelled means the fingers moved: the swipe that begins next is \
             the drag this arm was waiting for"
        );
        assert_eq!(
            hold_after_end(arm, false),
            None,
            "the fingers came up, so nothing followed and there is nothing to \
             drag"
        );
        assert_eq!(hold_after_end(None, true), None);
    }

    #[test]
    fn hold_drag_keeps_subpixel_travel() {
        // A slow hand reports fractions; each one rounds to nothing, and the
        // remainder has to survive or the window never moves.
        let ((dx, dy), rest) = drag_step((0.4, -0.6));
        assert_eq!((dx, dy), (0, 0));
        assert_eq!(rest, (0.4, -0.6));

        let ((dx, dy), rest) = drag_step((rest.0 + 0.7, rest.1 - 0.6));
        assert_eq!((dx, dy), (1, -1), "the whole pixels are sent now");
        assert!(
            (rest.0 - 0.1).abs() < 1e-9 && (rest.1 + 0.2).abs() < 1e-9,
            "and only the fraction waits: {rest:?}"
        );

        // A delta too large for an i32 saturates rather than wrapping the
        // window to the other side of the desk.
        let ((dx, _), _) = drag_step((1.0e30, 0.0));
        assert_eq!(dx, i32::MAX);
    }

    /// A quick three-finger swipe is still the workspace gesture it was, and a
    /// hold-and-drag is never one of the discrete bindings — it moves the
    /// window instead, so it must not also run an action on release.
    #[test]
    fn a_quick_swipe_still_runs_its_binding_and_a_drag_runs_none() {
        let bindings = [parse_gesture("swipe:3:left", "close").unwrap()];
        let armed = HoldArm {
            fingers: 3,
            since: 10_000,
        };
        let quick_at = 10_050;
        assert!(
            !armed.becomes_drag(3, quick_at, HOLD_DRAG_DEFAULT_MS),
            "a flick past the touchpad is not a hold"
        );
        assert_eq!(
            finish_gesture(
                GestureState::Swipe {
                    fingers: 3,
                    dx: -180.0,
                    dy: 0.0,
                },
                &bindings,
                false,
            ),
            Some(crate::binding::Action::Close),
            "the quick swipe still fires its binding"
        );
        assert_eq!(
            finish_gesture(
                GestureState::HoldDrag {
                    id: 7,
                    pending: (0.0, 0.0),
                },
                &bindings,
                false,
            ),
            None,
            "a drag has already acted on its motion; releasing it must not \
             also close the window"
        );
    }
}
