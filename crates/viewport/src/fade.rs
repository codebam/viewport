// SPDX-License-Identifier: GPL-3.0-or-later
//
// fadeDim and fadePopups — the motion leaves that ease a value rather than
// snap it. Hyprland's fadeDim animates the dimming of an inactive window;
// fadePopups animates a popup arriving. Both are the compositor's to draw
// here: the dimming is an opacity multiplier it applies, and popups are
// compositor-drawn surfaces, so neither is a transition the shell can run on
// a live element the way it does windowsIn.
//
// The arithmetic is `crate::ghost`'s — the same curve and spring the close
// fade uses — over a from/to pair rather than a kept frame.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay::desktop::{PopupKind, Window};
use smithay::reexports::wayland_server::backend::ObjectId;
use smithay::utils::{Logical, Point, Rectangle};
use viewport_ipc::event::Motion;

use crate::ghost::{fade_progress, resolve_fade, Curve};

/// One value easing from `from` to `to` since `start`.
#[derive(Debug, Clone, Copy)]
pub struct Fade {
    pub from: f32,
    pub to: f32,
    pub start: Instant,
}

impl Fade {
    fn value(self, now: Instant, duration: Duration, curve: Curve) -> f32 {
        let p = fade_progress(duration, curve, now.duration_since(self.start));
        self.from + (self.to - self.from) * p
    }
}

/// Per-window opacity fades (`fadeDim`) and popup arrival fades (`fadePopups`).
///
/// `fadeDim` is keyed by the compositor's own view id, which it mints. The
/// popup map is keyed by the popup surface's [`ObjectId`]: a `wl_surface`
/// `protocol_id()` is only unique within one client, and every client numbers
/// its objects from 1 — so two clients' first popups both carry protocol id 1
/// and would share one fade, each restarting the other's. `ObjectId` is the
/// identity Wayland itself hands out: it carries the client and the object's
/// serial, so it is unique across the whole desk and survives id reuse.
#[derive(Debug, Default)]
pub struct FadeTracker {
    dim_anims: HashMap<u32, Fade>,
    popup_fades: HashMap<ObjectId, Instant>,
    /// A popup surface has committed since the last popup walk. Only a
    /// commit can map a popup, move it, or change its tree, so without this
    /// flag a settled popup keeps the per-round walk alive for nothing.
    popup_dirty: bool,
}

/// One window as the presented round's snapshot saw it.
///
/// The space, popup footprint and popup offsets are resolved once here,
/// before any output's frame is built, instead of per output per frame:
/// `Space::element_geometry`/`element_bbox` are linear scans and
/// `Window::bbox_with_popups` walks every popup's surface tree on each call.
#[derive(Debug, Clone)]
pub struct RoundWindow {
    pub window: Window,
    /// The window's rectangle as the space placed it, in layout coordinates.
    pub layout: Rectangle<i32, Logical>,
    /// The window's surface origin (`window.geometry().loc`), which turns its
    /// footprint into layout coordinates.
    pub origin: Point<i32, Logical>,
    /// The window's whole surface tree and its popups, relative to its origin.
    pub footprint: Rectangle<i32, Logical>,
    /// The same footprint in layout coordinates — what `Space::element_bbox`
    /// answers — for redaction bounds.
    pub space_bbox: Rectangle<i32, Logical>,
    /// The window's live popups and their offsets from it, walked once.
    pub popups: Vec<(PopupKind, Point<i32, Logical>)>,
}

/// One presented round's eased values, sampled once by
/// `ViewportState::advance_fades` and read by every frame build in the round.
///
/// `dim` holds an entry per live view while a fadeDim can be in flight (the
/// eased opacity, which may equal the target); empty means every window is
/// drawn at its target. `popups` holds only the popups still fading in
/// (alpha < 1.0), keyed by the popup surface's `ObjectId`; a missing key is
/// fully drawn, which is the renderer's rule for `Frame::popup_alphas` and the
/// reason the empty snapshot is the right answer before the first presented
/// round. It is shared as an `Arc` so every frame built from this snapshot
/// reuses one allocation instead of cloning the map per output.
#[derive(Debug, Default, Clone)]
pub struct FadeSnapshot {
    pub dim: HashMap<u32, f32>,
    pub popups: Arc<HashMap<ObjectId, f32>>,
    /// Every mapped window as this round saw it, front to back. Filled once
    /// by `advance_fades`; every `frame_for` build in the round reads it.
    pub windows: Vec<RoundWindow>,
}

impl FadeTracker {
    /// fadeDim: a window's opacity eased toward its target rather than snapped.
    /// Returns `(opacity, needs_render)` so callers can build frames without a
    /// whole-state mutable borrow during window enumeration.
    pub(crate) fn animated_dim_opacity(
        &mut self,
        view_id: u32,
        target: f32,
        motion: Option<&Motion>,
    ) -> (f32, bool) {
        let (duration, curve) = resolve_fade(motion, motion.and_then(|m| m.fade_dim.as_ref()));
        if duration.is_zero() {
            self.dim_anims.remove(&view_id);
            return (target, false);
        }
        let now = Instant::now();
        let (from, to, start) = match self.dim_anims.get(&view_id).copied() {
            // The target moved: fade on from the value reached so far.
            Some(a) if (a.to - target).abs() > f32::EPSILON => {
                (a.value(now, duration, curve), target, now)
            }
            Some(a) => (a.from, a.to, a.start),
            // First sight of the window: it appears at its target, no fade.
            None => (target, target, now),
        };
        if (to - from).abs() <= f32::EPSILON {
            self.dim_anims.remove(&view_id);
            return (to, false);
        }
        self.dim_anims.insert(view_id, Fade { from, to, start });
        let elapsed = now.duration_since(start);
        if elapsed >= duration {
            self.dim_anims.remove(&view_id);
            return (to, false);
        }
        (
            from + (to - from) * fade_progress(duration, curve, elapsed),
            true,
        )
    }

    /// fadePopups: how opaque a popup first seen at `start` is now, plus
    /// whether the fade is still active and needs another frame.
    ///
    /// `popup_id` is the popup surface's `ObjectId`, not its `protocol_id()`:
    /// every client numbers its own objects from 1, so a numeric id is shared
    /// by a popup on each client and one's fade would restart the other's.
    pub(crate) fn popup_fade_alpha(
        &mut self,
        popup_id: ObjectId,
        motion: Option<&Motion>,
    ) -> (f32, bool) {
        let (duration, curve) = resolve_fade(motion, motion.and_then(|m| m.fade_popups.as_ref()));
        if duration.is_zero() {
            self.popup_fades.remove(&popup_id);
            return (1.0, false);
        }
        let now = Instant::now();
        let start = *self.popup_fades.entry(popup_id).or_insert(now);
        let elapsed = now.duration_since(start);
        if elapsed >= duration {
            // Settled: fully drawn, and the entry stays. Removing it here made
            // the next frame record a fresh arrival and fade in again — a menu
            // blinking in and out on every fade period.
            return (1.0, false);
        }
        (fade_progress(duration, curve, elapsed), true)
    }

    /// Whether `fadeDim` can put anything in the frame but the target: the
    /// motion is on with a non-zero duration, or a fade that started before it
    /// was turned off is still in flight. When this is false every window is
    /// drawn at its target, so the frame builder can read `effective_opacity`
    /// itself instead of building a per-view map of identities.
    pub(crate) fn dim_active(&self, motion: Option<&Motion>) -> bool {
        let (duration, _) = resolve_fade(motion, motion.and_then(|m| m.fade_dim.as_ref()));
        !self.dim_anims.is_empty() || !duration.is_zero()
    }

    /// Whether the fadeDim walk has anything it could change.
    ///
    /// A fade can only be in flight for a view already in `dim_anims`; a
    /// view with no entry is drawn at its target, and a target change with
    /// no entry snaps. So an empty map is the whole walk skipped, even under
    /// the default 200ms motion — which is the case `dim_active` alone never
    /// let the skip take, walking every view and building an identity map
    /// for nothing on an idle desk.
    pub(crate) fn dim_needs_walk(&self, motion: Option<&Motion>) -> bool {
        self.dim_active(motion) && !self.dim_anims.is_empty()
    }

    /// The same question for `fadePopups`. False means every popup is fully
    /// drawn, so the popup walk, its live set and the prune that goes with it
    /// have nothing to do.
    pub(crate) fn popups_active(&self, motion: Option<&Motion>) -> bool {
        let (duration, _) = resolve_fade(motion, motion.and_then(|m| m.fade_popups.as_ref()));
        !self.popup_fades.is_empty() || !duration.is_zero()
    }

    /// Whether the fadePopups walk can change anything this round: a popup
    /// committed since the last walk (a new arrival, a move, a dismissal), an
    /// arrival still mid-fade, or motion turned off with entries left to
    /// snap away. A desk whose popups have all settled and whose last commit
    /// carried no popup skips the walk — under the default 200ms motion
    /// `popups_active` alone stays true for ever and defeats the skip.
    pub(crate) fn popups_need_walk(&self, motion: Option<&Motion>, now: Instant) -> bool {
        if !self.popups_active(motion) {
            return false;
        }
        if self.popup_dirty {
            return true;
        }
        let (duration, _) = resolve_fade(motion, motion.and_then(|m| m.fade_popups.as_ref()));
        if duration.is_zero() {
            return !self.popup_fades.is_empty();
        }
        self.popup_fades
            .values()
            .any(|start| now.duration_since(*start) < duration)
    }

    /// Notice that a popup surface committed: its tree or offsets may have
    /// changed, so the next presented round refreshes the popup fades.
    pub(crate) fn note_popup_commit(&mut self) {
        self.popup_dirty = true;
    }

    /// Consume the popup-commit notice once the round's walk has looked.
    pub(crate) fn take_popup_dirty(&mut self) -> bool {
        std::mem::replace(&mut self.popup_dirty, false)
    }

    /// Forget the fades of windows that are gone, so the map does not grow with
    /// every window ever opened. Called from the frame builder, against the
    /// views it just walked.
    pub(crate) fn prune_dim(&mut self, mut is_live_view: impl FnMut(u32) -> bool) {
        self.dim_anims.retain(|id, _| is_live_view(*id));
    }

    /// Forget the fades of popups that are gone. Same contract as `prune_dim`,
    /// against every view's popups rather than one output's.
    pub(crate) fn prune_popups(&mut self, mut is_live_popup: impl FnMut(&ObjectId) -> bool) {
        self.popup_fades.retain(|id, _| is_live_popup(id));
    }

    /// Whether a `fadeDim` or `fadePopups` fade is still in flight — mid-ease,
    /// not merely present in the map.
    ///
    /// A settled popup keeps its entry for the life of the popup (see
    /// `popup_fade_alpha`), and a dim entry is gone the moment it settles, so
    /// presence is not progress: a settled popup must not keep the pacing
    /// timer re-armed forever, and an unsettled one must not be missed because
    /// its map entry looks settled at a glance. This is the one question the
    /// fade pacing timer asks, answered against the same durations the
    /// sampling above resolves.
    pub(crate) fn any_in_flight(&self, motion: Option<&Motion>, now: Instant) -> bool {
        let (dim_duration, _) = resolve_fade(motion, motion.and_then(|m| m.fade_dim.as_ref()));
        if !dim_duration.is_zero()
            && self
                .dim_anims
                .values()
                .any(|fade| now.duration_since(fade.start) < dim_duration)
        {
            return true;
        }
        let (popup_duration, _) = resolve_fade(motion, motion.and_then(|m| m.fade_popups.as_ref()));
        !popup_duration.is_zero()
            && self
                .popup_fades
                .values()
                .any(|start| now.duration_since(*start) < popup_duration)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    use smithay::reexports::wayland_server::backend::protocol::Message;
    use smithay::reexports::wayland_server::backend::{ClientId, Handle, ObjectData};
    use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
    use smithay::reexports::wayland_server::{Display, Resource as _};

    /// Object data for the throwaway surfaces below. Nothing is ever
    /// dispatched to them: they exist only to mint ids.
    struct Unused;

    impl ObjectData<()> for Unused {
        fn request(
            self: Arc<Self>,
            _: &Handle,
            _: &mut (),
            _: ClientId,
            _: Message<ObjectId, OwnedFd>,
        ) -> Option<Arc<dyn ObjectData<()>>> {
            None
        }

        fn destroyed(self: Arc<Self>, _: &Handle, _: &mut (), _: ClientId, _: ObjectId) {}
    }

    /// Popup surface ids, one per client. Each client's first object is its
    /// `wl_surface`, so every one of them carries the same numeric
    /// `protocol_id()` — which is exactly the collision `ObjectId` fixes:
    /// `protocol_id()` numbers an object within one client, and every client
    /// numbers from 1.
    ///
    /// The display and the surfaces are held beside the ids because a dropped
    /// resource invalidates the id it minted.
    struct PopupIds {
        _display: Display<()>,
        _surfaces: Vec<WlSurface>,
        ids: Vec<ObjectId>,
    }

    impl PopupIds {
        fn on_clients(count: usize) -> Self {
            let display = Display::<()>::new().expect("a Wayland display");
            let mut handle = display.handle();
            let mut surfaces = Vec::with_capacity(count);
            let mut ids = Vec::with_capacity(count);
            for _ in 0..count {
                let (server, _client) = UnixStream::pair().expect("a socketpair");
                let client = handle
                    .insert_client(server, Arc::new(()))
                    .expect("a client");
                let surface = client
                    .create_resource_from_objdata::<WlSurface, ()>(&handle, 1, Arc::new(Unused))
                    .expect("a wl_surface");
                ids.push(surface.id());
                surfaces.push(surface);
            }
            Self {
                _display: display,
                _surfaces: surfaces,
                ids,
            }
        }
    }

    fn fade_popups_motion(millis: f64) -> Motion {
        Motion {
            enabled: Some(true),
            fade_popups: Some(viewport_ipc::event::MotionCategory {
                duration: Some(millis),
                ease: Some("linear".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn fade_value_interpolates_and_clamps_to_endpoints() {
        let start = Instant::now();
        let duration = Duration::from_millis(200);
        let curve = Curve::Linear;
        let fade = Fade {
            from: 0.4,
            to: 1.0,
            start,
        };

        assert!((fade.value(start, duration, curve) - 0.4).abs() < 1e-5);
        assert!(
            (fade.value(start + Duration::from_millis(100), duration, curve) - 0.7).abs() < 1e-5
        );
        assert!(
            (fade.value(start + Duration::from_millis(200), duration, curve) - 1.0).abs() < 1e-5
        );
        assert!(
            (fade.value(start + Duration::from_millis(500), duration, curve) - 1.0).abs() < 1e-5
        );

        // Decreasing fade (dimming an unfocused window) eases downwards.
        let dim = Fade {
            from: 1.0,
            to: 0.5,
            start,
        };
        assert!(
            (dim.value(start + Duration::from_millis(100), duration, curve) - 0.75).abs() < 1e-5
        );
        assert!(
            (dim.value(start + Duration::from_millis(200), duration, curve) - 0.5).abs() < 1e-5
        );

        // Zero duration snaps immediately to the target, and a sample taken
        // before the fade started clamps to its origin rather than panicking.
        assert!((dim.value(start, Duration::ZERO, curve) - 0.5).abs() < 1e-5);
        let future = Fade {
            from: 0.4,
            to: 1.0,
            start: start + Duration::from_millis(50),
        };
        assert!((future.value(start, duration, curve) - 0.4).abs() < 1e-5);
        assert!(
            (future.value(start + Duration::from_millis(49), duration, curve) - 0.4).abs() < 1e-5
        );
    }

    #[test]
    fn tracker_starts_reverses_and_prunes_fades() {
        let mut tracker = FadeTracker::default();
        let popups = PopupIds::on_clients(2);
        let motion = Motion {
            enabled: Some(true),
            fade_dim: Some(viewport_ipc::event::MotionCategory {
                enabled: Some(true),
                duration: Some(150.0),
                ease: Some("linear".to_owned()),
                ..Default::default()
            }),
            fade_popups: Some(viewport_ipc::event::MotionCategory {
                enabled: Some(true),
                duration: Some(150.0),
                ease: Some("linear".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };

        // First sight swaps directly without starting a fade; reversing an
        // in-flight fade smoothly restarts from its interpolated value.
        assert_eq!(
            tracker.animated_dim_opacity(1, 1.0, Some(&motion)),
            (1.0, false)
        );
        tracker.dim_anims.insert(
            1,
            Fade {
                from: 1.0,
                to: 0.2,
                start: Instant::now(),
            },
        );
        let (_, needs_render) = tracker.animated_dim_opacity(1, 0.5, Some(&motion));
        assert!(needs_render);

        let (alpha, popup_needs_render) =
            tracker.popup_fade_alpha(popups.ids[0].clone(), Some(&motion));
        assert!(alpha <= 1.0);
        assert!(popup_needs_render);
        tracker.popup_fade_alpha(popups.ids[1].clone(), Some(&motion));

        // Pruning keeps only live views and popups.
        tracker.prune_dim(|id| id == 1);
        tracker.prune_popups(|id| id == &popups.ids[0]);
        assert!(tracker.dim_anims.contains_key(&1));
        assert!(tracker.popup_fades.contains_key(&popups.ids[0]));
        assert!(!tracker.popup_fades.contains_key(&popups.ids[1]));

        tracker.prune_dim(|_| false);
        tracker.prune_popups(|_| false);
        assert!(tracker.dim_anims.is_empty());
        assert!(tracker.popup_fades.is_empty());
    }

    /// The frame builder skips the fadeDim map and the whole fadePopups walk
    /// when these say nothing can be in flight, so they must be false exactly
    /// when the eased value is the target — and true the moment either a
    /// duration or a leftover fade could make it differ.
    #[test]
    fn fades_report_themselves_idle_only_when_nothing_can_move() {
        let mut tracker = FadeTracker::default();
        let popup = PopupIds::on_clients(1);
        let off = Motion {
            enabled: Some(false),
            ..Default::default()
        };
        let zero = Motion {
            enabled: Some(true),
            fade_dim: Some(viewport_ipc::event::MotionCategory {
                duration: Some(0.0),
                ..Default::default()
            }),
            fade_popups: Some(viewport_ipc::event::MotionCategory {
                duration: Some(0.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        let on = Motion {
            enabled: Some(true),
            ..Default::default()
        };

        // Motion off: a zero duration, so both are the snap and there is
        // nothing to walk. Absent motion is *not* off — it is the 200ms
        // default — so the walks still happen.
        assert!(!tracker.dim_active(Some(&off)));
        assert!(!tracker.popups_active(Some(&off)));
        assert!(!tracker.dim_active(Some(&zero)));
        assert!(!tracker.popups_active(Some(&zero)));
        assert!(tracker.dim_active(Some(&on)));
        assert!(tracker.popups_active(Some(&on)));
        assert!(tracker.dim_active(None) && tracker.popups_active(None));

        // An entry left over from before motion was switched off still has to
        // be advanced (and cleared) so the window does not stay stuck
        // mid-fade.
        tracker.dim_anims.insert(
            1,
            Fade {
                from: 1.0,
                to: 0.5,
                start: Instant::now(),
            },
        );
        tracker
            .popup_fades
            .insert(popup.ids[0].clone(), Instant::now());
        assert!(tracker.dim_active(Some(&off)));
        assert!(tracker.popups_active(Some(&off)));
        // And the snap path drops them, leaving both idle again.
        assert_eq!(
            tracker.animated_dim_opacity(1, 0.5, Some(&off)),
            (0.5, false)
        );
        assert_eq!(
            tracker.popup_fade_alpha(popup.ids[0].clone(), Some(&off)),
            (1.0, false)
        );
        assert!(!tracker.dim_active(Some(&off)));
        assert!(!tracker.popups_active(Some(&off)));
    }

    #[test]
    fn a_dim_fade_retargeted_mid_flight_keeps_one_entry_and_starts_from_reached_value() {
        let motion = Motion {
            enabled: Some(true),
            fade_dim: Some(viewport_ipc::event::MotionCategory {
                duration: Some(200.0),
                ease: Some("linear".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut tracker = FadeTracker::default();
        // Halfway from 1.0 toward 0.2: the value reached is 0.6.
        tracker.dim_anims.insert(
            7,
            Fade {
                from: 1.0,
                to: 0.2,
                start: Instant::now() - Duration::from_millis(100),
            },
        );
        let (opacity, needs_render) = tracker.animated_dim_opacity(7, 0.0, Some(&motion));
        assert!(needs_render);
        assert!(
            (opacity - 0.6).abs() < 1e-3,
            "continues from 0.6, got {opacity}"
        );
        assert_eq!(tracker.dim_anims.len(), 1, "the superseded fade is dropped");
        let entry = tracker.dim_anims[&7];
        assert!((entry.from - 0.6).abs() < 1e-3);
        assert_eq!(entry.to, 0.0);
        // Retargeting again replaces the entry rather than accumulating one.
        let (opacity, needs_render) = tracker.animated_dim_opacity(7, 0.5, Some(&motion));
        assert!(needs_render);
        assert_eq!(tracker.dim_anims.len(), 1);
        assert!((opacity - 0.6).abs() < 1e-3);
        assert_eq!(tracker.dim_anims[&7].to, 0.5);
    }

    #[test]
    fn a_finished_or_zero_duration_dim_fade_leaves_no_entry() {
        let motion = Motion {
            enabled: Some(true),
            fade_dim: Some(viewport_ipc::event::MotionCategory {
                duration: Some(200.0),
                ease: Some("linear".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut tracker = FadeTracker::default();
        tracker.dim_anims.insert(
            1,
            Fade {
                from: 1.0,
                to: 0.5,
                start: Instant::now() - Duration::from_millis(500),
            },
        );
        // Past its duration the fade snaps to the target and forgets itself.
        assert_eq!(
            tracker.animated_dim_opacity(1, 0.5, Some(&motion)),
            (0.5, false)
        );
        assert!(!tracker.dim_anims.contains_key(&1));

        // A zero-duration motion is the snap motion off asks for, and it also
        // drops any fade already in flight.
        let off = Motion {
            enabled: Some(false),
            ..Default::default()
        };
        tracker.dim_anims.insert(
            2,
            Fade {
                from: 1.0,
                to: 0.5,
                start: Instant::now(),
            },
        );
        assert_eq!(
            tracker.animated_dim_opacity(2, 0.25, Some(&off)),
            (0.25, false)
        );
        assert!(!tracker.dim_anims.contains_key(&2));
    }

    #[test]
    fn a_settled_popup_keeps_its_entry_so_it_does_not_fade_again() {
        let motion = fade_popups_motion(150.0);
        let mut tracker = FadeTracker::default();
        let popup = PopupIds::on_clients(1);
        let id = popup.ids[0].clone();
        // First sight starts the fade at its beginning.
        let (alpha, needs_render) = tracker.popup_fade_alpha(id.clone(), Some(&motion));
        assert!(alpha < 0.5 && needs_render);
        // Started long ago: settled at full opacity, no further frame, and the
        // entry stays so the next frame does not treat it as a new arrival.
        tracker
            .popup_fades
            .insert(id.clone(), Instant::now() - Duration::from_secs(1));
        assert_eq!(
            tracker.popup_fade_alpha(id.clone(), Some(&motion)),
            (1.0, false)
        );
        assert!(tracker.popup_fades.contains_key(&id));
        assert_eq!(
            tracker.popup_fade_alpha(id.clone(), Some(&motion)),
            (1.0, false)
        );

        // Motion off snaps to full opacity and forgets the popup.
        let off = Motion {
            enabled: Some(false),
            ..Default::default()
        };
        assert_eq!(
            tracker.popup_fade_alpha(id.clone(), Some(&off)),
            (1.0, false)
        );
        assert!(!tracker.popup_fades.contains_key(&id));
    }

    #[test]
    fn a_fade_stays_inside_its_endpoints_under_overshooting_curves() {
        // The opacity a window is drawn at is `from + (to - from) * p`, so the
        // clamp in `fade_progress` is the only thing keeping an ease-back or a
        // ringing spring from pushing the window past the endpoints it is
        // easing between. Sweep both directions, since a dim runs downwards.
        let start = Instant::now();
        let duration = Duration::from_millis(200);
        let curves = [
            Curve::Linear,
            Curve::Bezier([0.34, 1.56, 0.64, 1.0]),
            Curve::Bezier([0.5, -0.5, 0.5, 1.5]),
            Curve::Spring {
                mass: 1.0,
                stiffness: 400.0,
                damping: 5.0,
            },
            Curve::Spring {
                mass: 1.0,
                stiffness: 400.0,
                damping: 0.0,
            },
        ];
        for curve in curves {
            let up = Fade {
                from: 0.4,
                to: 1.0,
                start,
            };
            let down = Fade {
                from: 1.0,
                to: 0.4,
                start,
            };
            for ms in 0..=200u64 {
                let at = start + Duration::from_millis(ms);
                let v = up.value(at, duration, curve);
                assert!(
                    (0.4 - 1e-6..=1.0 + 1e-6).contains(&v),
                    "{curve:?} eased the dim past 1.0 at {ms}ms: {v}"
                );
                let v = down.value(at, duration, curve);
                assert!(
                    (0.4 - 1e-6..=1.0 + 1e-6).contains(&v),
                    "{curve:?} eased the dim below its target at {ms}ms: {v}"
                );
            }
            // Past the duration it rests on the target, whichever way it ran.
            assert!(
                (up.value(start + Duration::from_secs(1), duration, curve) - 1.0).abs() < 1e-5,
                "{curve:?} did not settle at its upper endpoint"
            );
            assert!(
                (down.value(start + Duration::from_secs(1), duration, curve) - 0.4).abs() < 1e-5,
                "{curve:?} did not settle at its lower endpoint"
            );
            // A zero duration is the snap, even under a curve that overshoots.
            assert!((up.value(start, Duration::ZERO, curve) - 1.0).abs() < 1e-5);
            assert!((down.value(start, Duration::ZERO, curve) - 0.4).abs() < 1e-5);
        }
    }

    /// `any_in_flight` is the pacing timer's question, and its answer must
    /// track the sampling, not the map's occupancy: a settled popup keeps its
    /// entry for as long as it lives, so presence would pace a still desk for
    /// ever, while a dim fade that has run out is gone from the map and a
    /// live one is still in flight. Motion off is a zero duration, which is
    /// the snap, so nothing is ever in flight under it.
    #[test]
    fn any_in_flight_tracks_the_ease_and_not_the_map() {
        let motion = Motion {
            enabled: Some(true),
            fade_dim: Some(viewport_ipc::event::MotionCategory {
                duration: Some(150.0),
                ease: Some("linear".to_owned()),
                ..Default::default()
            }),
            fade_popups: Some(viewport_ipc::event::MotionCategory {
                duration: Some(150.0),
                ease: Some("linear".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let off = Motion {
            enabled: Some(false),
            ..Default::default()
        };
        let now = Instant::now();
        let mut tracker = FadeTracker::default();
        let popup = PopupIds::on_clients(1);
        assert!(
            !tracker.any_in_flight(Some(&motion), now),
            "an empty tracker"
        );

        // A dim fade mid-flight, and one already past its duration.
        tracker.dim_anims.insert(
            1,
            Fade {
                from: 1.0,
                to: 0.5,
                start: now,
            },
        );
        assert!(tracker.any_in_flight(Some(&motion), now), "a live dim ease");
        assert!(
            !tracker.any_in_flight(Some(&motion), now + Duration::from_secs(1)),
            "past its duration the ease has settled"
        );
        tracker.dim_anims.clear();

        // A popup arrival mid-fade, and the same entry settled: the entry
        // stays (see `a_settled_popup_keeps_its_entry...`) but the ease is
        // done, so pacing must stop.
        tracker.popup_fades.insert(popup.ids[0].clone(), now);
        assert!(
            tracker.any_in_flight(Some(&motion), now),
            "a live popup fade"
        );
        assert!(
            !tracker.any_in_flight(Some(&motion), now + Duration::from_secs(1)),
            "a settled popup's kept entry is not progress"
        );

        // Motion off snaps both: nothing is in flight even with entries left.
        assert!(!tracker.any_in_flight(Some(&off), now));
    }

    /// Two popups on different clients carry the same numeric protocol id —
    /// every client numbers its own objects from 1 — so keying the fade map by
    /// `protocol_id()` made them one entry: the second menu's arrival restarted
    /// the first's fade from zero, and whichever settled first decided when the
    /// other stopped easing. Keyed by `ObjectId`, each keeps its own arrival.
    #[test]
    fn popups_on_different_clients_do_not_share_a_fade() {
        let motion = fade_popups_motion(150.0);
        let popups = PopupIds::on_clients(2);
        let (first, second) = (popups.ids[0].clone(), popups.ids[1].clone());
        assert_eq!(
            first.protocol_id(),
            second.protocol_id(),
            "the two clients' first objects share a numeric protocol id, \
             which is the collision this test is about"
        );
        assert_ne!(first, second, "but they are different objects");

        let mut tracker = FadeTracker::default();
        let (alpha, in_flight) = tracker.popup_fade_alpha(first.clone(), Some(&motion));
        assert!(in_flight && alpha < 1.0, "the first popup starts fading in");
        let (alpha, in_flight) = tracker.popup_fade_alpha(second.clone(), Some(&motion));
        assert!(in_flight && alpha < 1.0, "so does the second");
        assert_eq!(
            tracker.popup_fades.len(),
            2,
            "one entry each: a shared key would leave one"
        );

        // Let the first settle while the second is still young. Under one
        // shared key the first's settle time would have been the second's too,
        // so the second would already be fully drawn here.
        tracker
            .popup_fades
            .insert(first.clone(), Instant::now() - Duration::from_secs(1));
        assert_eq!(
            tracker.popup_fade_alpha(first.clone(), Some(&motion)),
            (1.0, false),
            "the first popup has settled"
        );
        let (alpha, in_flight) = tracker.popup_fade_alpha(second.clone(), Some(&motion));
        assert!(
            in_flight && alpha < 1.0,
            "the other client's popup is still fading in"
        );

        // The live set is per object, so pruning one leaves the other.
        tracker.prune_popups(|id| id == &second);
        assert!(!tracker.popup_fades.contains_key(&first));
        assert!(tracker.popup_fades.contains_key(&second));
    }

    /// `FadeSnapshot::popups` is an `Arc` so every output frame built from one
    /// snapshot shares the same map without cloning it per output.
    #[test]
    fn fade_snapshot_clone_shares_the_popups_allocation() {
        let mut popups = HashMap::new();
        popups.insert(ObjectId::null(), 0.5_f32);
        let snapshot = FadeSnapshot {
            dim: HashMap::new(),
            popups: Arc::new(popups),
            windows: Vec::new(),
        };
        let cloned = snapshot.clone();
        assert!(Arc::ptr_eq(&snapshot.popups, &cloned.popups));
        assert_eq!(snapshot.popups.get(&ObjectId::null()), Some(&0.5_f32));
        assert_eq!(Arc::strong_count(&snapshot.popups), 2);
        assert!(FadeSnapshot::default().popups.is_empty());
        assert!(FadeSnapshot::default().windows.is_empty());
    }

    /// Under the default 200ms motion a dim walk can still be skipped when
    /// no view has a fade entry: a missing entry is drawn at its target and
    /// a target change with no entry snaps. With an entry present the walk
    /// runs — including when motion was turned off, so the entry is cleared.
    #[test]
    fn the_dim_walk_is_skipped_while_no_fade_is_tracked() {
        let mut tracker = FadeTracker::default();
        let off = Motion {
            enabled: Some(false),
            ..Default::default()
        };
        assert!(
            !tracker.dim_needs_walk(None),
            "default motion on an empty tracker has no fade to advance"
        );
        assert!(!tracker.dim_needs_walk(Some(&off)));

        tracker.dim_anims.insert(
            1,
            Fade {
                from: 1.0,
                to: 0.5,
                start: Instant::now(),
            },
        );
        assert!(tracker.dim_needs_walk(None));
        assert!(
            tracker.dim_needs_walk(Some(&off)),
            "a motion-off walk is how leftover entries are cleared"
        );
    }

    /// The popup fade walk is only owed when a popup committed (a new
    /// arrival, a move, or a dismissal), an arrival is still mid-fade, or
    /// motion was turned off with entries left to snap away. Settled popup
    /// entries keep their map entries but do not keep the walk alive.
    #[test]
    fn the_popup_walk_skips_settled_entries_until_another_popup_commits() {
        let motion = fade_popups_motion(150.0);
        let off = Motion {
            enabled: Some(false),
            ..Default::default()
        };
        let now = Instant::now();
        let mut tracker = FadeTracker::default();
        let popup = PopupIds::on_clients(1);
        let id = popup.ids[0].clone();

        assert!(
            !tracker.popups_need_walk(None, now),
            "an idle desk with no popup fade in flight skips the popup walk"
        );
        assert!(!tracker.popups_need_walk(Some(&off), now));

        // A popup commit is what wakes the walk; the notice is consumed once.
        tracker.note_popup_commit();
        assert!(tracker.popups_need_walk(None, now));
        assert!(tracker.take_popup_dirty());
        assert!(!tracker.take_popup_dirty());
        assert!(!tracker.popups_need_walk(None, now));

        // Mid-fade, the walk runs while the elapsed time is under the leaf's
        // duration; once settled the kept entry no longer demands a walk.
        tracker.popup_fades.insert(id.clone(), now);
        assert!(tracker.popups_need_walk(Some(&motion), now));
        assert!(!tracker.popups_need_walk(Some(&motion), now + Duration::from_secs(1)));

        // Motion off with entries left is the snap path and must walk to
        // clear them.
        assert!(tracker.popups_need_walk(Some(&off), now));
        tracker.popup_fades.clear();
        assert!(!tracker.popups_need_walk(Some(&off), now));
    }
}
