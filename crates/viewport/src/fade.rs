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
use std::time::{Duration, Instant};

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
#[derive(Debug, Default)]
pub struct FadeTracker {
    dim_anims: HashMap<u32, Fade>,
    popup_fades: HashMap<u32, Instant>,
}

/// One presented round's eased values, sampled once by
/// `ViewportState::advance_fades` and read by every frame build in the round.
///
/// `dim` holds an entry per live view while a fadeDim can be in flight (the
/// eased opacity, which may equal the target); empty means every window is
/// drawn at its target. `popups` holds only the popups still fading in
/// (alpha < 1.0); a missing key is fully drawn, which is the renderer's rule
/// for `Frame::popup_alphas` and the reason the empty snapshot is the right
/// answer before the first presented round.
#[derive(Debug, Default, Clone)]
pub struct FadeSnapshot {
    pub dim: HashMap<u32, f32>,
    pub popups: HashMap<u32, f32>,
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
    pub(crate) fn popup_fade_alpha(
        &mut self,
        popup_id: u32,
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

    /// The same question for `fadePopups`. False means every popup is fully
    /// drawn, so the popup walk, its live set and the prune that goes with it
    /// have nothing to do.
    pub(crate) fn popups_active(&self, motion: Option<&Motion>) -> bool {
        let (duration, _) = resolve_fade(motion, motion.and_then(|m| m.fade_popups.as_ref()));
        !self.popup_fades.is_empty() || !duration.is_zero()
    }

    /// Forget the fades of windows that are gone, so the map does not grow with
    /// every window ever opened. Called from the frame builder, against the
    /// views it just walked.
    pub(crate) fn prune_dim(&mut self, mut is_live_view: impl FnMut(u32) -> bool) {
        self.dim_anims.retain(|id, _| is_live_view(*id));
    }

    /// Forget the fades of popups that are gone. Same contract as `prune_dim`,
    /// against every view's popups rather than one output's.
    pub(crate) fn prune_popups(&mut self, mut is_live_popup: impl FnMut(u32) -> bool) {
        self.popup_fades.retain(|id, _| is_live_popup(*id));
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

        let (alpha, popup_needs_render) = tracker.popup_fade_alpha(10, Some(&motion));
        assert!(alpha <= 1.0);
        assert!(popup_needs_render);
        tracker.popup_fade_alpha(11, Some(&motion));

        // Pruning keeps only live views and popups.
        tracker.prune_dim(|id| id == 1);
        tracker.prune_popups(|id| id == 10);
        assert!(tracker.dim_anims.contains_key(&1));
        assert!(tracker.popup_fades.contains_key(&10));
        assert!(!tracker.popup_fades.contains_key(&11));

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
        tracker.popup_fades.insert(2, Instant::now());
        assert!(tracker.dim_active(Some(&off)));
        assert!(tracker.popups_active(Some(&off)));
        // And the snap path drops them, leaving both idle again.
        assert_eq!(
            tracker.animated_dim_opacity(1, 0.5, Some(&off)),
            (0.5, false)
        );
        assert_eq!(tracker.popup_fade_alpha(2, Some(&off)), (1.0, false));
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
        let motion = Motion {
            enabled: Some(true),
            fade_popups: Some(viewport_ipc::event::MotionCategory {
                duration: Some(150.0),
                ease: Some("linear".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let mut tracker = FadeTracker::default();
        // First sight starts the fade at its beginning.
        let (alpha, needs_render) = tracker.popup_fade_alpha(10, Some(&motion));
        assert!(alpha < 0.5 && needs_render);
        // Started long ago: settled at full opacity, no further frame, and the
        // entry stays so the next frame does not treat it as a new arrival.
        tracker
            .popup_fades
            .insert(10, Instant::now() - Duration::from_secs(1));
        assert_eq!(tracker.popup_fade_alpha(10, Some(&motion)), (1.0, false));
        assert!(tracker.popup_fades.contains_key(&10));
        assert_eq!(tracker.popup_fade_alpha(10, Some(&motion)), (1.0, false));

        // Motion off snaps to full opacity and forgets the popup.
        let off = Motion {
            enabled: Some(false),
            ..Default::default()
        };
        assert_eq!(tracker.popup_fade_alpha(10, Some(&off)), (1.0, false));
        assert!(!tracker.popup_fades.contains_key(&10));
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
        tracker.popup_fades.insert(2, now);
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
}
