// SPDX-License-Identifier: GPL-3.0-or-later
//
// windowsOut: the last frame of a closing window, faded out by the compositor.
//
// Every other window animation is the shell's — it sends `view.opacity` and
// `view.layout` a frame at a time and the compositor draws what it is told. A
// close cannot be: the client destroys its surface before the shell hears the
// window is gone (`toplevel_destroyed` unmaps and removes before it notifies
// `view.removed`), so there is nothing left for the page to animate. The
// compositor keeps the last frame it drew of the window instead, and fades
// that out itself. This module is the part that needs no renderer: the kept
// frame's description, the motion it fades under, and the arithmetic of the
// fade. Rendering it is `render::build`; taking the snapshot is the render
// pass, which is where a renderer lives.

use std::time::{Duration, Instant};

use smithay::backend::allocator::Fourcc;
use smithay::backend::renderer::element::memory::MemoryRenderBuffer;
use smithay::backend::renderer::element::Id;
use smithay::utils::{Logical, Physical, Point, Rectangle, Size, Transform};

/// How a closing window leaves. The entrance-only styles (`popin`, `gnomed`)
/// are not here: a window leaving fades, slides, zooms, or slides and fades.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutStyle {
    #[default]
    Fade,
    Slide,
    Slidefade,
    Zoom,
}

impl OutStyle {
    fn named(name: &str) -> Option<Self> {
        match name {
            "fade" => Some(Self::Fade),
            "slide" => Some(Self::Slide),
            "slidefade" => Some(Self::Slidefade),
            "zoom" => Some(Self::Zoom),
            _ => None,
        }
    }

    fn fades(self) -> bool {
        matches!(self, Self::Fade | Self::Slidefade | Self::Zoom)
    }

    fn slides(self) -> bool {
        matches!(self, Self::Slide | Self::Slidefade)
    }

    fn zooms(self) -> bool {
        matches!(self, Self::Zoom)
    }
}

/// The curve the fade runs under. A spring overrides the duration the way it
/// does for the shell's animations; the bezier and linear curves run over it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Curve {
    Linear,
    Bezier([f64; 4]),
    Spring {
        mass: f64,
        stiffness: f64,
        damping: f64,
    },
}

/// The motion one ghost fades under, resolved from the `windows_out` leaf and
/// its inheritance (`windows`, then the block's own pace and curve).
#[derive(Debug, Clone, Copy)]
pub struct GhostMotion {
    pub duration: Duration,
    pub style: OutStyle,
    pub curve: Curve,
}

impl Default for GhostMotion {
    fn default() -> Self {
        Self {
            duration: Duration::from_millis(200),
            style: OutStyle::Fade,
            curve: Curve::Linear,
        }
    }
}

/// Resolve the close motion from the validated config event, inheriting the
/// way the shell's tree does: a field the `windows_out` leaf does not name
/// comes from `windows`, then from the block's root. Absent everywhere is the
/// default — a fifth of a second, fading, linear.
pub fn resolve_motion(motion: Option<&viewport_ipc::event::Motion>) -> GhostMotion {
    let Some(motion) = motion else {
        return GhostMotion::default();
    };
    if motion.enabled == Some(false) {
        // Motion off is no animation at all: a zero duration expires the ghost
        // on its first sample, which is the instant removal it asks for.
        return GhostMotion {
            duration: Duration::ZERO,
            ..GhostMotion::default()
        };
    }
    let leaf = motion.windows_out.as_ref();
    let umbrella = motion.windows.as_ref();

    let style = leaf
        .and_then(|l| l.style.as_deref())
        .and_then(OutStyle::named)
        .or_else(|| {
            umbrella
                .and_then(|l| l.style.as_deref())
                .and_then(OutStyle::named)
        })
        .unwrap_or_default();

    let duration_ms = leaf
        .and_then(|l| l.duration)
        .or_else(|| umbrella.and_then(|l| l.duration))
        .or(motion.duration)
        .filter(|v| v.is_finite() && *v >= 0.0 && Duration::try_from_secs_f64(*v / 1000.0).is_ok())
        .unwrap_or(200.0);

    // A spring named on the leaf (or the umbrella) wins over the curve, as it
    // does for the shell. Only a physical one counts; the validation upstream
    // has already dropped the rest, but a spring inherited from `windows`
    // arrives here as numbers and is checked again for the same reason.
    let spring = leaf
        .and_then(|l| l.spring)
        .or_else(|| umbrella.and_then(|l| l.spring));
    let curve = if let Some(s) = spring {
        if s.mass.is_finite()
            && s.stiffness.is_finite()
            && s.damping.is_finite()
            && s.mass > 0.0
            && s.stiffness > 0.0
            && s.damping >= 0.0
        {
            Curve::Spring {
                mass: s.mass,
                stiffness: s.stiffness,
                damping: s.damping,
            }
        } else {
            bezier_or_linear(leaf, umbrella, motion)
        }
    } else {
        bezier_or_linear(leaf, umbrella, motion)
    };

    GhostMotion {
        duration: Duration::try_from_secs_f64(duration_ms / 1000.0)
            .unwrap_or_else(|_| Duration::from_millis(200)),
        style,
        curve,
    }
}

fn bezier_or_linear(
    leaf: Option<&viewport_ipc::event::MotionCategory>,
    umbrella: Option<&viewport_ipc::event::MotionCategory>,
    motion: &viewport_ipc::event::Motion,
) -> Curve {
    leaf.and_then(|l| l.bezier)
        .or_else(|| umbrella.and_then(|l| l.bezier))
        .or(motion.bezier)
        .map(Curve::Bezier)
        .unwrap_or(Curve::Linear)
}

/// Resolve a fade leaf (`fadeDim`, `fadePopups`) to its duration and curve.
/// These inherit from the block's root rather than from `windows`, and absent
/// is a fifth of a second linear. Motion off is a zero duration, which
/// `fade_progress` reads as "already there" — the snap it asks for.
pub fn resolve_fade(
    motion: Option<&viewport_ipc::event::Motion>,
    leaf: Option<&viewport_ipc::event::MotionCategory>,
) -> (Duration, Curve) {
    let Some(motion) = motion else {
        return (Duration::from_millis(200), Curve::Linear);
    };
    if motion.enabled == Some(false) {
        return (Duration::ZERO, Curve::Linear);
    }
    let duration_ms = leaf
        .and_then(|l| l.duration)
        .or(motion.duration)
        .filter(|v| v.is_finite() && *v >= 0.0 && Duration::try_from_secs_f64(*v / 1000.0).is_ok())
        .unwrap_or(200.0);
    let bezier = leaf
        .and_then(|l| l.bezier)
        .or(motion.bezier)
        .map(Curve::Bezier)
        .unwrap_or(Curve::Linear);
    let curve = match leaf.and_then(|l| l.spring) {
        Some(s)
            if s.mass.is_finite()
                && s.stiffness.is_finite()
                && s.damping.is_finite()
                && s.mass > 0.0
                && s.stiffness > 0.0
                && s.damping >= 0.0 =>
        {
            Curve::Spring {
                mass: s.mass,
                stiffness: s.stiffness,
                damping: s.damping,
            }
        }
        _ => bezier,
    };
    (
        Duration::try_from_secs_f64(duration_ms / 1000.0)
            .unwrap_or_else(|_| Duration::from_millis(200)),
        curve,
    )
}

/// How far a fade has run, 0 at the start to 1 at the duration. A zero
/// duration is 1 at once — no animation, the value it would reach.
pub fn fade_progress(duration: Duration, curve: Curve, elapsed: Duration) -> f32 {
    if duration.is_zero() || elapsed >= duration {
        return 1.0;
    }
    let t = elapsed.as_secs_f64() / duration.as_secs_f64();
    let p = match curve {
        Curve::Linear => t,
        Curve::Bezier(b) => cubic_bezier(b, t),
        Curve::Spring {
            mass,
            stiffness,
            damping,
        } => spring_progress(mass, stiffness, damping, elapsed.as_secs_f64()),
    };
    let p = if p.is_finite() {
        p.clamp(0.0, 1.0)
    } else {
        1.0
    };
    p as f32
}

/// The most pixel bytes the kept close frames may hold at once.
///
/// A ghost is a full-window `W*H*4` allocation that lives until its fade is
/// spent, so a burst of closes — a workspace closing twenty windows at once —
/// would otherwise pin as many full-window copies as it drew. The newest ghost
/// is kept even when it alone is over budget: a single close still fades.
pub const GHOST_BUDGET_BYTES: usize = 64 << 20;

/// The most ghosts kept at once, so a flurry of small windows cannot pile up
/// on the count axis either.
pub const GHOST_MAX: usize = 16;

fn pixel_bytes(width: i32, height: i32) -> usize {
    (width.max(0) as usize)
        .saturating_mul(height.max(0) as usize)
        .saturating_mul(4)
}

/// The pixel bytes a layout box pins at four bytes a pixel: the figure both
/// the kept-frame budget above and the closing-queue bound
/// (`state::ghost::trim_closing_views`) read, so the two count the same
/// thing.
///
/// In saturating `usize` arithmetic, so a hostile `view.layout` box cannot
/// overflow it on any target: the same wide-edge discipline as
/// `views::clip_covers`, for the same reason.
pub fn closing_box_bytes(box_: viewport_ipc::geometry::Box) -> usize {
    pixel_bytes(box_.width, box_.height)
}

/// How many of the oldest kept frames in `sizes` (oldest first) have to go for
/// the rest to fit `budget` bytes and `max` entries. The newest is always kept.
pub fn ghosts_to_evict(sizes: &[usize], budget: usize, max: usize) -> usize {
    let mut total: usize = sizes.iter().sum();
    let mut keep = sizes.len();
    let mut evicted = 0;
    while keep > 1 && (keep > max || total > budget) {
        total = total.saturating_sub(sizes[evicted]);
        evicted += 1;
        keep -= 1;
    }
    evicted
}

/// One closing window's kept frame, and where and how it fades.
pub struct Ghost {
    /// The window's own surface tree as the compositor last drew it, in
    /// physical pixels at scale 1 — the same picture `read_window_pixels`
    /// produces for a window share.
    pub buffer: MemoryRenderBuffer,
    /// Where the window's box sat, in global logical coordinates. The frame
    /// builder makes it output-relative and physical, the way it does a
    /// window's, so a ghost on a second monitor lands on that monitor.
    pub location: Point<f64, Logical>,
    /// The box's logical size: the buffer is drawn into it, so a window on a
    /// scaled output shrinks its physical pixels back to the size it showed.
    pub size: Size<i32, Logical>,
    /// The whole buffer, in its own logical coordinates (scale 1).
    pub src: Rectangle<f64, Logical>,
    /// The pixel bytes this ghost keeps alive, which is what the budget above
    /// counts.
    pub bytes: usize,
    /// Stable for the ghost's life, so the damage tracker follows one element
    /// rather than a fresh one each frame.
    pub id: Id,
    /// When the window closed: the instant the fade is owed from.
    ///
    /// The photograph is taken on a later render pass — `snapshot_closing_views`
    /// spreads a burst of closes over frames — so dating the fade from the
    /// photograph gave a window that closed while the pass was busy a full
    /// extra fade, and one whose motion already ran out while waiting for its
    /// turn a fresh one. The state layer hands the close time in at
    /// construction (`ClosingView::queued_at`); tests construct at `now`.
    pub started: Instant,
    pub motion: GhostMotion,
    /// How far a slide carries the ghost, in logical pixels, signed toward the
    /// nearer side of the output it was on. Zero for a style that does not
    /// slide.
    pub slide_dx: f64,
}

/// What a ghost looks like `elapsed` into its fade. `None` once it is spent.
pub struct Sample {
    pub alpha: f32,
    /// Multiplier on the drawn size, about the ghost's own centre.
    pub scale: f64,
    /// Physical pixels to shift along x.
    pub dx: f64,
}

impl Ghost {
    /// A ghost of a window that closed at `started`.
    ///
    /// The fade clock runs from the close, not from the photograph: the
    /// snapshot can land frames after the close (a burst of closes is
    /// spread over passes), and dating the fade from the photograph would
    /// show a window that has already been gone for most of its motion at
    /// full opacity for a whole extra fade. `started` is the close time
    /// the state layer recorded when the close was queued.
    pub fn new_at(
        pixels: &[u8],
        size: Size<i32, Physical>,
        location: Point<f64, Logical>,
        drawn: Size<i32, Logical>,
        motion: GhostMotion,
        slide_dx: f64,
        started: Instant,
    ) -> Self {
        let buffer = MemoryRenderBuffer::from_slice(
            pixels,
            Fourcc::Xrgb8888,
            (size.w, size.h),
            1,
            Transform::Normal,
            None,
        );
        Self {
            buffer,
            location,
            size: drawn,
            src: Rectangle::from_size((size.w as f64, size.h as f64).into()),
            bytes: pixel_bytes(size.w, size.h),
            id: Id::new(),
            started,
            motion,
            slide_dx,
        }
    }

    /// A ghost whose window closed now.
    pub fn new(
        pixels: &[u8],
        size: Size<i32, Physical>,
        location: Point<f64, Logical>,
        drawn: Size<i32, Logical>,
        motion: GhostMotion,
        slide_dx: f64,
    ) -> Self {
        Self::new_at(
            pixels,
            size,
            location,
            drawn,
            motion,
            slide_dx,
            Instant::now(),
        )
    }

    /// The ghost at `elapsed`, or `None` once the fade is over. A zero
    /// duration (motion off) is spent immediately.
    pub fn sample(&self, elapsed: Duration) -> Option<Sample> {
        let duration = self.motion.duration;
        if duration.is_zero() || elapsed >= duration {
            return None;
        }
        let secs = elapsed.as_secs_f64();
        let p = match self.motion.curve {
            Curve::Linear => (secs / duration.as_secs_f64()).clamp(0.0, 1.0),
            Curve::Bezier(b) => cubic_bezier(b, secs / duration.as_secs_f64()),
            Curve::Spring {
                mass,
                stiffness,
                damping,
            } => spring_progress(mass, stiffness, damping, secs),
        };
        let p = if p.is_finite() {
            p.clamp(0.0, 1.0)
        } else {
            1.0
        };
        let alpha = if self.motion.style.fades() {
            (1.0 - p) as f32
        } else {
            1.0
        };
        let scale = if self.motion.style.zooms() {
            1.0 - 0.15 * p
        } else {
            1.0
        };
        let dx = if self.motion.style.slides() && self.slide_dx.is_finite() {
            self.slide_dx * p
        } else {
            0.0
        };
        Some(Sample { alpha, scale, dx })
    }
}

/// The y of a cubic bezier whose x is `x`, the CSS timing-function shape: the
/// curve is parametric, so the parameter is found by bisection on x and then y
/// is read at it. `x` is clamped to [0, 1]; the control points' y may overshoot
/// (an ease-back does), which is the point of letting them.
fn cubic_bezier([x1, y1, x2, y2]: [f64; 4], x: f64) -> f64 {
    let x = x.clamp(0.0, 1.0);
    let bez = |a: f64, b: f64, t: f64| {
        let u = 1.0 - t;
        3.0 * u * u * t * a + 3.0 * u * t * t * b + t * t * t
    };
    let mut lo = 0.0;
    let mut hi = 1.0;
    let mut t = x;
    for _ in 0..24 {
        let at = bez(x1, x2, t);
        if (at - x).abs() < 1e-5 {
            break;
        }
        if at < x {
            lo = t;
        } else {
            hi = t;
        }
        t = (lo + hi) / 2.0;
    }
    bez(y1, y2, t)
}

/// A damped spring released from rest at 0 toward 1, closed form. Under- and
/// critically-damped both converge without a numeric integrator; an
/// over-damped one (ζ > 1) is the slower sum of two decays. The shell's
/// reference integrator is the same physics, sampled per frame rather than
/// solved.
fn spring_progress(mass: f64, stiffness: f64, damping: f64, t: f64) -> f64 {
    let omega = (stiffness / mass).sqrt();
    let zeta = damping / (2.0 * (stiffness * mass).sqrt());
    if zeta < 1.0 {
        let wd = omega * (1.0 - zeta * zeta).sqrt();
        let decay = (-zeta * omega * t).exp();
        1.0 - decay * ((wd * t).cos() + (zeta * omega / wd) * (wd * t).sin())
    } else if (zeta - 1.0).abs() < 1e-9 {
        let decay = (-omega * t).exp();
        1.0 - decay * (1.0 + omega * t)
    } else {
        let root = (zeta * zeta - 1.0).sqrt();
        let r1 = -omega * (zeta - root);
        let r2 = -omega * (zeta + root);
        let a = r2 / (r2 - r1);
        let b = -r1 / (r2 - r1);
        1.0 - (a * (r1 * t).exp() + b * (r2 * t).exp())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_linear_fade_runs_from_opaque_to_nothing() {
        let motion = GhostMotion {
            duration: Duration::from_millis(200),
            style: OutStyle::Fade,
            curve: Curve::Linear,
        };
        let ghost = Ghost::new(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
        );
        // Sampled relative to its own start, so the test does not race clock.
        let at = |ms: u64| {
            let elapsed = Duration::from_millis(ms);
            ghost.sample(elapsed)
        };
        assert_eq!(at(0).unwrap().alpha, 1.0);
        assert!((at(100).unwrap().alpha - 0.5).abs() < 1e-6);
        assert!(at(200).is_none(), "the fade is spent at its duration");
        assert!(at(500).is_none());
    }

    /// A window photographed a second after it closed is halfway through a
    /// two-second fade, not at its start: the fade clock runs from the
    /// close (`started`), which `new_at` takes explicitly, not from the
    /// photograph. The state layer passes `ClosingView::queued_at`; this
    /// is that handoff, pinned.
    #[test]
    fn the_fade_clock_runs_from_the_close_not_the_photograph() {
        let motion = GhostMotion {
            duration: Duration::from_secs(2),
            style: OutStyle::Fade,
            curve: Curve::Linear,
        };
        let closed = Instant::now() - Duration::from_secs(1);
        let ghost = Ghost::new_at(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
            closed,
        );
        assert_eq!(
            ghost.started, closed,
            "the clock is the close time handed in"
        );
        let elapsed = ghost.started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(900),
            "a second has already run: {elapsed:?}"
        );
        let alpha = ghost.sample(elapsed).expect("a 2s fade is live").alpha;
        assert!(
            (alpha - 0.5).abs() < 0.05,
            "half the fade is gone by close+1s: alpha {alpha:.3}"
        );

        // And a close whose motion already ran out while waiting for its
        // photograph turn is spent the moment it is taken, not given a
        // fresh fade: `snapshot_closing_views` drops it before this, but the
        // sampled state is the same one `expire_ghosts` reads.
        let spent = Ghost::new_at(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
            Instant::now() - Duration::from_secs(3),
        );
        assert!(
            spent.sample(spent.started.elapsed()).is_none(),
            "a ghost photographed past its motion draws nothing"
        );
    }

    #[test]
    fn motion_off_is_spent_at_once() {
        let motion = GhostMotion {
            duration: Duration::ZERO,
            ..GhostMotion::default()
        };
        let ghost = Ghost::new(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
        );
        assert!(ghost.sample(Duration::ZERO).is_none());
    }

    #[test]
    fn a_slide_keeps_its_opacity_and_moves() {
        let motion = GhostMotion {
            duration: Duration::from_millis(100),
            style: OutStyle::Slide,
            curve: Curve::Linear,
        };
        let ghost = Ghost::new(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            1920.0,
        );
        let half = ghost.sample(Duration::from_millis(50)).unwrap();
        assert_eq!(half.alpha, 1.0, "a pure slide does not fade");
        assert!((half.dx - 960.0).abs() < 1e-6);
    }

    #[test]
    fn a_bezier_curve_eases_the_fade() {
        // ease-out: fast at the start, slow at the end — more than half faded
        // by the midpoint.
        let motion = GhostMotion {
            duration: Duration::from_millis(200),
            style: OutStyle::Fade,
            curve: Curve::Bezier([0.0, 0.0, 0.58, 1.0]),
        };
        let ghost = Ghost::new(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
        );
        let half = ghost.sample(Duration::from_millis(100)).unwrap();
        assert!(half.alpha < 0.5, "ease-out is past half at the midpoint");
    }

    #[test]
    fn a_critically_damped_spring_converges_without_overshoot() {
        // ζ = 1: c = 2√(km).
        let m = 1.0_f64;
        let k = 400.0_f64;
        let c = 2.0 * (k * m).sqrt();
        let mut prev = 0.0;
        for ms in (0..1000).step_by(10) {
            let p = spring_progress(m, k, c, ms as f64 / 1000.0);
            assert!(p >= prev - 1e-9, "critically damped never overshoots");
            assert!(p <= 1.0 + 1e-9);
            prev = p;
        }
        assert!(prev > 0.99, "and converges within a second");
    }

    #[test]
    fn resolution_inherits_the_windows_umbrella() {
        let motion = viewport_ipc::event::Motion {
            duration: Some(90.0),
            windows: Some(viewport_ipc::event::MotionCategory {
                duration: Some(120.0),
                ..Default::default()
            }),
            windows_out: Some(viewport_ipc::event::MotionCategory {
                style: Some("slidefade".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let resolved = resolve_motion(Some(&motion));
        assert_eq!(resolved.style, OutStyle::Slidefade);
        assert_eq!(resolved.duration, Duration::from_millis(120));
    }

    #[test]
    fn resolution_defaults_when_nothing_is_named() {
        let resolved = resolve_motion(None);
        assert_eq!(resolved.style, OutStyle::Fade);
        assert_eq!(resolved.duration, Duration::from_millis(200));
        assert_eq!(resolved.curve, Curve::Linear);
    }

    #[test]
    fn a_fade_leaf_inherits_the_root_not_windows() {
        let motion = viewport_ipc::event::Motion {
            duration: Some(300.0),
            windows: Some(viewport_ipc::event::MotionCategory {
                duration: Some(120.0),
                ..Default::default()
            }),
            fade_dim: Some(viewport_ipc::event::MotionCategory {
                duration: Some(150.0),
                ..Default::default()
            }),
            ..Default::default()
        };
        // The leaf's own duration wins.
        let (dur, _) = resolve_fade(Some(&motion), motion.fade_dim.as_ref());
        assert_eq!(dur, Duration::from_millis(150));
        // An absent leaf takes the root's, not the windows umbrella's.
        let (dur, _) = resolve_fade(Some(&motion), motion.fade_popups.as_ref());
        assert_eq!(dur, Duration::from_millis(300));
        // Nothing named is the default fifth of a second.
        let (dur, _) = resolve_fade(None, None);
        assert_eq!(dur, Duration::from_millis(200));
    }

    #[test]
    fn motion_off_is_a_zero_duration_fade() {
        let motion = viewport_ipc::event::Motion {
            enabled: Some(false),
            duration: Some(300.0),
            ..Default::default()
        };
        let (dur, _) = resolve_fade(Some(&motion), None);
        assert_eq!(dur, Duration::ZERO);
        // A zero duration is already there — the snap motion off asks for.
        assert_eq!(
            fade_progress(Duration::ZERO, Curve::Linear, Duration::ZERO),
            1.0
        );
    }

    #[test]
    fn fade_progress_runs_zero_to_one() {
        let d = Duration::from_millis(200);
        assert_eq!(fade_progress(d, Curve::Linear, Duration::ZERO), 0.0);
        assert!((fade_progress(d, Curve::Linear, Duration::from_millis(100)) - 0.5).abs() < 1e-6);
        assert_eq!(
            fade_progress(d, Curve::Linear, Duration::from_millis(200)),
            1.0
        );
        assert_eq!(
            fade_progress(d, Curve::Linear, Duration::from_millis(500)),
            1.0
        );
        // An ease-out curve is past half at the midpoint.
        let ease_out = Curve::Bezier([0.0, 0.0, 0.58, 1.0]);
        assert!(fade_progress(d, ease_out, Duration::from_millis(100)) > 0.5);
    }

    #[test]
    fn overflowing_motion_duration_and_extreme_curves_do_not_panic_or_leak_nan() {
        let motion = viewport_ipc::event::Motion {
            duration: Some(1e30),
            ..Default::default()
        };
        let resolved = resolve_motion(Some(&motion));
        assert_eq!(resolved.duration, Duration::from_millis(200));
        let (fade_dur, _) = resolve_fade(Some(&motion), None);
        assert_eq!(fade_dur, Duration::from_millis(200));

        // Extreme bezier control points that yield `inf - inf = NaN` and extreme
        // underdamped spring parameters must clamp to finite progress.
        let bad_bezier = Curve::Bezier([0.5, 1e308, 0.5, -1e308]);
        let bad_spring = Curve::Spring {
            mass: 1e-300,
            stiffness: 1e300,
            damping: 1.0,
        };
        for curve in [bad_bezier, bad_spring] {
            let p = fade_progress(
                Duration::from_millis(200),
                curve,
                Duration::from_millis(100),
            );
            assert!(p.is_finite() && (0.0..=1.0).contains(&p));

            let ghost = Ghost::new(
                &[0; 4],
                (1, 1).into(),
                (0.0, 0.0).into(),
                (1, 1).into(),
                GhostMotion {
                    duration: Duration::from_millis(200),
                    style: OutStyle::Slidefade,
                    curve,
                },
                50.0,
            );
            let sample = ghost
                .sample(Duration::from_millis(100))
                .expect("midway sample");
            assert!(sample.alpha.is_finite() && (0.0..=1.0).contains(&sample.alpha));
            assert!(sample.scale.is_finite());
            assert!(sample.dx.is_finite());
        }
    }

    fn test_ghost(style: OutStyle, curve: Curve, duration: Duration) -> Ghost {
        Ghost::new(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            GhostMotion {
                duration,
                style,
                curve,
            },
            100.0,
        )
    }

    /// The budget counts what a ghost actually pins, so a full-window kept
    /// frame has to report the full window: four bytes a pixel, whatever the
    /// logical size it is drawn back into.
    #[test]
    fn a_kept_frame_reports_the_bytes_it_pins() {
        let ghost = Ghost::new(
            &[0; 32 * 8 * 4],
            (32, 8).into(),
            (0.0, 0.0).into(),
            (32, 8).into(),
            GhostMotion::default(),
            0.0,
        );
        assert_eq!(ghost.bytes, 32 * 8 * 4);
        assert_eq!(ghost.bytes, pixel_bytes(32, 8));
    }

    #[test]
    fn pixel_bytes_saturates_and_clamps_negative_dimensions() {
        assert_eq!(pixel_bytes(0, 100), 0);
        assert_eq!(pixel_bytes(-10, 20), 0);
        assert_eq!(pixel_bytes(20, -10), 0);
        assert_eq!(pixel_bytes(1920, 1080), 1920 * 1080 * 4);
        let expected_huge = (i32::MAX as usize)
            .saturating_mul(i32::MAX as usize)
            .saturating_mul(4);
        assert_eq!(pixel_bytes(i32::MAX, i32::MAX), expected_huge);

        // Guard Ghost::new_at against regressing to unchecked `*`.
        let source = include_str!("ghost.rs");
        let source = source.split("#[cfg(test)]").next().unwrap_or(source);
        let start = source.find("pub fn new_at(").expect("Ghost::new_at");
        let body = &source[start..];
        let end = body
            .find("\n    pub fn new(")
            .expect("end of Ghost::new_at");
        let new_at = &body[..end];
        assert!(
            new_at.contains("pixel_bytes(size.w, size.h)") || new_at.contains("saturating_mul"),
            "Ghost::new_at must compute bytes with saturating arithmetic"
        );
    }

    /// A queued close reports the box it will pin once photographed, in the
    /// same four-bytes-a-pixel arithmetic the kept frame uses, so the queue
    /// bound and the ghost bound count the same thing. The box is the
    /// view's, which is what `defer_close_for_fade` stamps; the figure
    /// itself is pinned beside the queue it bounds, in `state/ghost.rs`.
    #[test]
    fn a_queued_close_reports_the_bytes_its_box_will_pin() {
        let box_ = viewport_ipc::geometry::Box {
            x: 10,
            y: 20,
            width: 200,
            height: 150,
        };
        assert_eq!(closing_box_bytes(box_), 200 * 150 * 4);
        // A hostile box cannot overflow the figure the budget reads.
        let huge = viewport_ipc::geometry::Box {
            x: 0,
            y: 0,
            width: i32::MAX,
            height: i32::MAX,
        };
        assert_eq!(
            closing_box_bytes(huge),
            (i32::MAX as usize) * (i32::MAX as usize) * 4
        );
    }

    /// The cap a burst of closes runs into: the oldest kept frames go first,
    /// which are the ones closest to the end of their fade, and the newest is
    /// kept even when it is the reason the list is over budget.
    #[test]
    fn eviction_is_oldest_first_and_never_drops_the_newest() {
        // Under both caps nothing goes.
        assert_eq!(ghosts_to_evict(&[4, 4, 4], 1 << 20, 16), 0);
        // Past the count cap, exactly the oldest down to it.
        assert_eq!(ghosts_to_evict(&[4; 20], 1 << 20, 4), 16);
        // Past the byte budget: ten 10-byte frames, a 45-byte budget keeps
        // four of them.
        assert_eq!(ghosts_to_evict(&[10; 10], 45, 16), 6);
        // A close bigger than the whole budget still fades: it is the newest,
        // so everything before it goes and it stays.
        assert_eq!(ghosts_to_evict(&[10, 1 << 20], 45, 16), 1);
        assert_eq!(ghosts_to_evict(&[1 << 20], 45, 16), 0);
        // Nothing kept has nothing to drop.
        assert_eq!(ghosts_to_evict(&[], 0, 0), 0);
    }

    #[test]
    fn a_ghost_expires_exactly_once_at_its_duration() {
        let duration = Duration::from_millis(200);
        let styles = [
            OutStyle::Fade,
            OutStyle::Slide,
            OutStyle::Slidefade,
            OutStyle::Zoom,
        ];
        let curves = [
            Curve::Linear,
            Curve::Bezier([0.0, 0.0, 0.58, 1.0]),
            Curve::Bezier([0.34, 1.56, 0.64, 1.0]),
            Curve::Spring {
                mass: 1.0,
                stiffness: 400.0,
                damping: 5.0,
            },
            Curve::Spring {
                mass: 1.0,
                stiffness: 400.0,
                damping: 40.0,
            },
        ];
        // Live strictly before the duration — including a nanosecond shy of
        // it — and spent at it, never to be sampled again after.
        let live: Vec<Duration> = (0..200)
            .map(Duration::from_millis)
            .chain([duration - Duration::from_nanos(1)])
            .collect();
        let spent = [
            duration,
            duration + Duration::from_millis(1),
            Duration::from_secs(1),
        ];
        for style in styles {
            for curve in curves {
                let ghost = test_ghost(style, curve, duration);
                let start = ghost.sample(Duration::ZERO).expect("a fresh ghost draws");
                assert_eq!(start.alpha, 1.0, "{style:?} starts opaque");
                assert_eq!(start.scale, 1.0, "{style:?} starts unscaled");
                assert_eq!(start.dx, 0.0, "{style:?} starts unmoved");
                for elapsed in &live {
                    assert!(
                        ghost.sample(*elapsed).is_some(),
                        "{style:?}/{curve:?} must still draw at {elapsed:?}"
                    );
                }
                for elapsed in spent {
                    assert!(
                        ghost.sample(elapsed).is_none(),
                        "{style:?}/{curve:?} is spent at {elapsed:?} and stays spent"
                    );
                }
            }
        }

        // The styles the earlier cases do not pin: a zoom shrinks halfway by
        // half its travel, a slidefade does both halves at once.
        let zoom = test_ghost(OutStyle::Zoom, Curve::Linear, duration);
        let half = zoom.sample(Duration::from_millis(100)).unwrap();
        assert!((half.alpha - 0.5).abs() < 1e-6);
        assert!((half.scale - 0.925).abs() < 1e-6);
        assert_eq!(half.dx, 0.0, "a zoom does not slide");
        let slidefade = test_ghost(OutStyle::Slidefade, Curve::Linear, duration);
        let half = slidefade.sample(Duration::from_millis(100)).unwrap();
        assert!((half.alpha - 0.5).abs() < 1e-6);
        assert_eq!(half.scale, 1.0, "a slidefade does not zoom");
        assert!((half.dx - 50.0).abs() < 1e-6);
    }

    #[test]
    fn a_zero_duration_close_draws_no_frames() {
        for style in [
            OutStyle::Fade,
            OutStyle::Slide,
            OutStyle::Slidefade,
            OutStyle::Zoom,
        ] {
            for curve in [
                Curve::Linear,
                Curve::Bezier([0.34, 1.56, 0.64, 1.0]),
                Curve::Spring {
                    mass: 1.0,
                    stiffness: 400.0,
                    damping: 5.0,
                },
            ] {
                let ghost = test_ghost(style, curve, Duration::ZERO);
                for elapsed in [
                    Duration::ZERO,
                    Duration::from_millis(1),
                    Duration::from_secs(1),
                ] {
                    assert!(
                        ghost.sample(elapsed).is_none(),
                        "{style:?} with a zero duration must never draw"
                    );
                }
            }
        }
        // Through the resolver: motion off resolves to the zero duration that
        // makes the close draw nothing at all.
        let resolved = resolve_motion(Some(&viewport_ipc::event::Motion {
            enabled: Some(false),
            ..Default::default()
        }));
        assert_eq!(resolved.duration, Duration::ZERO);
        let ghost = Ghost::new(
            &[0; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            resolved,
            0.0,
        );
        assert!(ghost.sample(Duration::ZERO).is_none());
    }

    #[test]
    fn fade_progress_clamps_overshooting_curves_at_both_ends() {
        let duration = Duration::from_millis(200);
        // Curves whose raw progress leaves [0, 1]: ease-out-back and a
        // both-ends overshoot bezier, an underdamped spring that rings past
        // its target, and an undamped one that never settles.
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
            assert_eq!(
                fade_progress(duration, curve, Duration::ZERO),
                0.0,
                "{curve:?} starts at zero"
            );
            let mut hit_top_early = false;
            let mut hit_bottom_late = false;
            for ms in 0..=200u64 {
                let elapsed = Duration::from_millis(ms);
                let p = fade_progress(duration, curve, elapsed);
                assert!(
                    (0.0..=1.0).contains(&p),
                    "{curve:?} escaped [0, 1] at {ms}ms: {p}"
                );
                hit_top_early |= p == 1.0 && elapsed < duration;
                hit_bottom_late |= p == 0.0 && elapsed > Duration::ZERO && elapsed < duration;
            }
            assert_eq!(
                fade_progress(duration, curve, duration),
                1.0,
                "{curve:?} ends at one"
            );
            assert_eq!(
                fade_progress(duration, curve, Duration::from_secs(1)),
                1.0,
                "{curve:?} stays at one past the end"
            );
            assert_eq!(
                fade_progress(Duration::ZERO, curve, Duration::ZERO),
                1.0,
                "{curve:?} with no duration is already done"
            );
            // The clamp is exercised, not vacuous: overshooting curves pin
            // against the ends before the duration runs out.
            match curve {
                Curve::Bezier([0.34, 1.56, 0.64, 1.0])
                | Curve::Bezier([0.5, -0.5, 0.5, 1.5])
                | Curve::Spring { damping: 5.0, .. }
                | Curve::Spring { damping: 0.0, .. } => {
                    assert!(hit_top_early, "{curve:?} never overshoots in the sweep");
                }
                _ => {}
            }
            if curve == Curve::Bezier([0.5, -0.5, 0.5, 1.5]) {
                assert!(
                    hit_bottom_late,
                    "the undershooting bezier never dips below zero"
                );
            }
        }
    }

    #[test]
    fn ghost_samples_stay_in_range_under_overshooting_curves() {
        let duration = Duration::from_millis(200);
        let curves = [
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
            for style in [OutStyle::Zoom, OutStyle::Slidefade] {
                let ghost = test_ghost(style, curve, duration);
                for ms in 0..200u64 {
                    let sample = ghost
                        .sample(Duration::from_millis(ms))
                        .expect("before the duration a ghost draws");
                    assert!(
                        (0.0..=1.0).contains(&sample.alpha),
                        "{style:?}/{curve:?} alpha escaped at {ms}ms"
                    );
                    assert!(
                        (0.84..=1.0).contains(&sample.scale),
                        "{style:?}/{curve:?} scale escaped at {ms}ms"
                    );
                    assert!(
                        sample.dx >= -1e-9 && sample.dx <= 100.0 + 1e-9,
                        "{style:?}/{curve:?} dx escaped at {ms}ms"
                    );
                }
            }
        }
    }

    /// Read a buffer's kept pixels back through its own render context, so a
    /// test can tell one buffer from another by its contents.
    fn buffer_pixels(buffer: &mut MemoryRenderBuffer) -> Vec<u8> {
        let mut pixels = Vec::new();
        buffer
            .render()
            .draw(|mem| {
                pixels = mem.to_vec();
                Ok::<_, ()>(Vec::new())
            })
            .unwrap();
        pixels
    }

    fn ghost_pixels(ghost: &mut Ghost) -> Vec<u8> {
        buffer_pixels(&mut ghost.buffer)
    }

    #[test]
    fn a_buffer_replaced_mid_fade_is_the_only_one_drawn() {
        let duration = Duration::from_millis(200);
        let motion = GhostMotion {
            duration,
            style: OutStyle::Fade,
            curve: Curve::Linear,
        };
        let mut first = Ghost::new(
            &[7u8; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
        );
        let second = Ghost::new(
            &[9u8; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
        );
        let first_id = first.id.clone();
        // A handle the caller keeps, standing in for a frame built before the
        // replacement: it must not be what the live ghost draws from.
        let mut old_handle = first.buffer.clone();
        let mut frame: Vec<Ghost> = Vec::new();
        // The old ghost is mid-fade when the replacement arrives.
        assert!(first.sample(Duration::from_millis(100)).is_some());
        let first_pixels = ghost_pixels(&mut first);
        assert_eq!(first_pixels, vec![7u8; 4]);
        frame.push(first);

        frame[0] = second;
        assert_eq!(
            frame.len(),
            1,
            "the replacement does not stack a second ghost"
        );
        assert_ne!(frame[0].id, first_id, "the previous ghost is gone");
        assert!(frame[0].sample(Duration::from_millis(100)).is_some());
        assert_eq!(
            ghost_pixels(&mut frame[0]),
            vec![9u8; 4],
            "the frame draws the replacement's buffer"
        );

        // The kept handle is a separate allocation, not a second reference the
        // ghost still reads through: writing to it leaves the drawn buffer alone.
        old_handle
            .render()
            .draw(|mem| {
                mem.fill(0);
                Ok::<_, ()>(Vec::new())
            })
            .unwrap();
        assert_eq!(
            ghost_pixels(&mut frame[0]),
            vec![9u8; 4],
            "the replaced buffer is not aliased by the live ghost"
        );
    }

    #[test]
    fn a_frame_built_before_expiry_keeps_its_picture_after_the_ghost_goes() {
        // A frame holds its own copy of the buffer and the id, the way
        // `ghosts_for` fills `GhostDraw` for the pass it is drawing. The ghost
        // itself leaves `ghosts` the moment its fade is spent, so a draw built
        // for the frame it was still in has to keep the picture and identity it
        // was built with — not go blank, and not adopt whatever closes next.
        let duration = Duration::from_millis(200);
        let motion = GhostMotion {
            duration,
            style: OutStyle::Fade,
            curve: Curve::Linear,
        };
        let ghost = Ghost::new(
            &[3u8; 4],
            (1, 1).into(),
            (0.0, 0.0).into(),
            (1, 1).into(),
            motion,
            0.0,
        );
        let id = ghost.id.clone();
        let drawn = ghost
            .sample(Duration::from_millis(100))
            .expect("midway a ghost draws");
        assert!((drawn.alpha - 0.5).abs() < 1e-6);

        // What the frame builder keeps for the pass it is drawing.
        let mut built = ghost.buffer.clone();
        assert_eq!(buffer_pixels(&mut built), vec![3u8; 4]);

        // Spent: `expire_ghosts` drops it on this sample.
        assert!(ghost.sample(duration).is_none());
        drop(ghost);

        assert_eq!(
            buffer_pixels(&mut built),
            vec![3u8; 4],
            "the frame's picture outlives the ghost expired out of it"
        );
        let successor = test_ghost(OutStyle::Fade, Curve::Linear, duration);
        assert_ne!(
            successor.id, id,
            "a successor does not inherit the expired ghost's identity"
        );
    }
}
