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

    /// Forget the fades of windows and popups that are gone, so the maps do
    /// not grow with every window ever opened. Called from the frame builder.
    pub(crate) fn prune(
        &mut self,
        mut is_live_view: impl FnMut(u32) -> bool,
        mut is_live_popup: impl FnMut(u32) -> bool,
    ) {
        self.dim_anims.retain(|id, _| is_live_view(*id));
        self.popup_fades.retain(|id, _| is_live_popup(*id));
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

        // Zero duration snaps immediately to the target.
        assert!((dim.value(start, Duration::ZERO, curve) - 0.5).abs() < 1e-5);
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
        tracker.prune(|id| id == 1, |id| id == 10);
        assert!(tracker.dim_anims.contains_key(&1));
        assert!(tracker.popup_fades.contains_key(&10));
        assert!(!tracker.popup_fades.contains_key(&11));

        tracker.prune(|_| false, |_| false);
        assert!(tracker.dim_anims.is_empty());
        assert!(tracker.popup_fades.is_empty());
    }
}
