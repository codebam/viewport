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
}

fn gesture_capture(
    bindings: &[GestureBinding],
    captures: &[viewport_ipc::GestureCaptureSpec],
    kind: GestureKind,
    fingers: u32,
    locked: bool,
) -> GestureCapture {
    if !locked && captures_gesture(bindings, kind, fingers) {
        GestureCapture::Discrete
    } else if !locked && captures_live_gesture(captures, kind, fingers) {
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
        self.cancel_gesture();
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
        if let Some(GestureState::Tombstoned {
            kind: GestureKind::Swipe,
        }) = self.gesture.take()
        {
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
        if let Some(state @ GestureState::Swipe { .. }) = self.gesture.take() {
            if !self.locked {
                if let Some(action) = finish_gesture(state, &self.gestures, event.cancelled()) {
                    self.handle_action(Action::Bound(action));
                }
            }
            return;
        }
        if let Some(GestureState::LiveSwipe { .. }) = self.gesture.take() {
            self.notify(&viewport_ipc::Event::GestureEnd {
                kind: viewport_ipc::GestureKind::Swipe,
                cancelled: event.cancelled() || self.locked,
            });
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
        if let Some(GestureState::Tombstoned {
            kind: GestureKind::Pinch,
        }) = self.gesture.take()
        {
            return;
        }
        if self.locked && self.gesture.is_none() {
            return;
        }
        if let Some(state @ GestureState::Pinch { .. }) = self.gesture.take() {
            if !self.locked {
                if let Some(action) = finish_gesture(state, &self.gestures, event.cancelled()) {
                    self.handle_action(Action::Bound(action));
                }
            }
            return;
        }
        if let Some(GestureState::LivePinch { .. }) = self.gesture.take() {
            self.notify(&viewport_ipc::Event::GestureEnd {
                kind: viewport_ipc::GestureKind::Pinch,
                cancelled: event.cancelled() || self.locked,
            });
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
        match self.gesture.take() {
            Some(state @ (GestureState::Swipe { .. } | GestureState::Pinch { .. })) => {
                let kind = match state {
                    GestureState::Swipe { .. } => GestureKind::Swipe,
                    _ => GestureKind::Pinch,
                };
                self.gesture = Some(GestureState::Tombstoned { kind });
            }
            Some(state @ (GestureState::LiveSwipe { .. } | GestureState::LivePinch { .. })) => {
                if let Some(event) = cancelled_live_gesture(state) {
                    self.notify(&event);
                }
            }
            _ => {}
        }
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
            GestureCapture::Client,
            "the shell cannot capture gestures while locked"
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
}
