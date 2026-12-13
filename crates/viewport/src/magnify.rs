// SPDX-License-Identifier: GPL-3.0-or-later
//
// The screen magnifier.
//
// A region of one real output, drawn larger and following the pointer. This is
// not `canvas.zoom`, which is a layout the shell draws at a scale and whose own
// header records that a click only reaches the pixel it appears to at 1.0 —
// that is the opposite of what a magnifier is for, because the entire point of
// magnifying a screen is to be able to use what is on it.
//
// So the whole design turns on one decision, and it is the decision that
// magnifiers get wrong:
//
// **The pointer's position is not magnified. The picture is.**
//
// The compositor's cursor lives at a real place in the layout, exactly where
// it would be with the magnifier off. What changes is where that place is
// *drawn*: the region under the cursor is blown up about the output's corner,
// and the cursor is drawn through the same transform as everything else, so it
// lands on top of the same content it was on top of before. Hit testing,
// focus-follows-mouse, drags, resize edges, the shell's own `:hover` — none of
// them are told the magnifier exists, and none of them can therefore disagree
// with it. A magnifier that instead moved the pointer would have to correct
// every one of those, and the first one anybody forgot would be a click
// landing a few hundred pixels from where it was aimed.
//
// The exception is input that arrives as a *place on the glass* rather than as
// a movement: a touchscreen, a tablet in absolute mode, and a remote pointer or
// finger, which is pointed at the picture the operator is watching just as
// surely as a pen is aimed at the panel. Those name a physical spot on the
// glass, and what is at that spot is magnified content — so those, and only
// those, are mapped back through [`View::to_content`] before anything else sees
// them. That asymmetry is the whole of the input half, and it is why
// `to_content` and `to_screen` are inverses that are tested as such rather than
// two separate pieces of arithmetic.
//
// A capture — a screenshot, a screen share, a recording — comes out magnified,
// because every one of them composites the same element list this transform is
// applied to. That is the right answer rather than a leak: a capture of the
// screen is a capture of what is on it, and a share where the person talking
// is looking at 4x and everybody else is looking at 1x is a share where
// nothing anybody points at is where they say it is.
//
// One more consequence worth stating, because it looks like an oversight: only
// the output the pointer is on is magnified. Magnifying all of them would mean
// choosing a region for a screen the pointer is nowhere near, and every answer
// to that is wrong in a different way — clamped to a corner it drifts to the
// edge and stays there, centred it shows the middle of a screen nobody is
// looking at. The pointer is the thing being followed, and it is on one
// screen at a time.

use smithay::utils::{Logical, Physical, Point, Rectangle};

/// The largest zoom that can be configured, whatever `magnify.max` says.
///
/// Not a taste limit. Every element on the output is scaled about a point, and
/// at a large enough factor the scaled geometry of a full-screen surface
/// overflows the `i32` physical rectangles the damage tracker works in — which
/// does not fail loudly, it wraps, and the screen fills with garbage. Thirty-
/// two is far past any useful magnification (a 24pt line becomes eight inches
/// tall) and far short of the point where a 4K surface's width stops fitting.
pub const ZOOM_CEILING: f64 = 32.0;

/// The smallest step that is worth having.
///
/// A step below this rounds to no visible change on one press, so the chord
/// looks dead; a configuration file that asks for one is more likely to be a
/// typo than a preference.
pub const MIN_STEP: f64 = 0.05;

/// The default step and maximum, when the config file says nothing.
///
/// 0.5 and 8.0 are what Orca and GNOME's own magnifier settle around: a step
/// small enough that the second press is still readable and large enough that
/// getting to a useful size is two or three presses rather than a dozen.
pub const DEFAULT_STEP: f64 = 0.5;
pub const DEFAULT_MAX: f64 = 8.0;

/// How far off 1.0 still counts as off.
///
/// Floating-point steps do not land back on exactly 1.0 — 1.0 + 0.3 - 0.3 is
/// 0.9999999999999998 — and a magnifier that is "on" at 0.9999999999999998
/// costs a full-screen rescale of every element, every frame, for a picture
/// nobody can tell from the unmagnified one.
const OFF: f64 = 1e-6;

/// The magnifier's setting for the session.
///
/// One zoom, not one per output: it is a property of the person looking at the
/// screen rather than of any screen, and a desk where the left monitor is
/// magnified and the right one is not is a desk where half the chords appear
/// not to work.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Magnifier {
    /// 1.0 is off. Never below 1.0: a magnifier that could shrink the screen
    /// is a different feature with the same key, and one that nobody would
    /// find by pressing zoom-out one time too many.
    zoom: f64,
    /// What one press of zoom-in adds, from `magnify.step`.
    step: f64,
    /// The largest zoom the chords will reach, from `magnify.max`.
    max: f64,
}

impl Default for Magnifier {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            step: DEFAULT_STEP,
            max: DEFAULT_MAX,
        }
    }
}

impl Magnifier {
    /// Apply `magnify.step` and `magnify.max` from a config file.
    ///
    /// Returns whether the zoom in force changed, which it does when a reload
    /// lowers the maximum below where the screen currently is: the setting is
    /// a bound and not a suggestion, so the picture comes back down to meet
    /// it rather than staying somewhere the config file says is not allowed.
    ///
    /// Nonsense is clamped rather than refused. A `max` below 1.0 would be a
    /// magnifier that cannot magnify, and a negative `step` would be a
    /// zoom-in chord that zooms out; both are configuration mistakes, and the
    /// useful response to one is a working compositor with a sane setting
    /// rather than a refusal to start.
    ///
    /// A field left out (`None`) is not nonsense, though: it means the
    /// caller did not name it, so the live value stands — exactly as the
    /// cursor and lid blocks in `config_apply` treat an absent field.
    /// Resetting an unnamed field to the factory default on every reload
    /// would silently throw away a runtime `config.magnify` the moment any
    /// other part of the file was reloaded. A field that *is* named but
    /// non-finite still falls back to the default, as before.
    pub fn configure(&mut self, step: Option<f64>, max: Option<f64>) -> bool {
        self.step = match step {
            None => self.step,
            Some(s) if s.is_finite() => s.max(MIN_STEP),
            Some(_) => DEFAULT_STEP,
        };
        self.max = match max {
            None => self.max,
            Some(m) if m.is_finite() => m.clamp(1.0, ZOOM_CEILING),
            Some(_) => DEFAULT_MAX,
        };
        let clamped = self.zoom.min(self.max);
        let changed = (clamped - self.zoom).abs() > f64::EPSILON;
        self.zoom = clamped;
        changed
    }

    /// The zoom in force. 1.0 when the magnifier is off.
    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    /// What one press of zoom-in adds, as configured.
    pub fn step(&self) -> f64 {
        self.step
    }

    /// The largest zoom the chords will reach, as configured.
    pub fn max(&self) -> f64 {
        self.max
    }

    pub fn is_on(&self) -> bool {
        self.zoom > 1.0 + OFF
    }

    /// One press of zoom-in, zoom-out or off. Returns whether anything moved,
    /// so the caller only repaints when there is something new to see.
    pub fn apply(&mut self, step: Step) -> bool {
        let was = self.zoom;
        self.zoom = match step {
            Step::In => (self.zoom + self.step).min(self.max),
            // Snapped to exactly 1.0 rather than left a step above it, because
            // the last press of zoom-out is the one that has to turn the
            // feature off — and `1.0 + step - step` is not 1.0. Without this
            // the magnifier stays on forever at a zoom nobody can see, paying
            // for a rescale of every element on every frame.
            Step::Out => {
                let next = self.zoom - self.step;
                if next <= 1.0 + self.step / 2.0 {
                    1.0
                } else {
                    next
                }
            }
            Step::Off => 1.0,
        };
        (self.zoom - was).abs() > f64::EPSILON
    }
}

/// What a magnifier chord does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    In,
    Out,
    /// Straight back to 1.0. Worth a chord of its own for the reason
    /// `canvas.home` is: at 8x, finding the zoom-out key by looking at the
    /// screen means finding it through the part of the screen that is on it.
    Off,
}

/// What one output shows while the magnifier is on.
///
/// Everything here is in the layout's own logical coordinates — the same
/// coordinates the pointer, the windows and the hit test are in — because the
/// whole property being preserved is that those are unchanged. Physical
/// pixels appear once, in [`View::origin_physical`], which is the only place
/// the renderer needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct View {
    /// The output being magnified, in layout coordinates.
    pub output: Rectangle<i32, Logical>,
    pub zoom: f64,
    /// The top-left of the region the output shows, in layout coordinates.
    ///
    /// Always inside the output: the region is clamped so that magnifying near
    /// an edge slides it along rather than running off, which is what stops
    /// the magnifier from showing a strip of the neighbouring monitor along
    /// one side and nothing at all along the other.
    pub origin: Point<f64, Logical>,
}

impl View {
    /// The region this output shows with the pointer where it is.
    ///
    /// Centred on the pointer and clamped to the output. Clamped and not
    /// scrolled-at-the-edges (the "focus tracking" a lot of magnifiers do)
    /// because the pointer here is the compositor's real cursor: it cannot
    /// leave the screen, so a region that stayed centred on it would need to
    /// show pixels that are not on any monitor, and the honest answer at an
    /// edge is that there is nothing further that way.
    pub fn new(output: Rectangle<i32, Logical>, zoom: f64, pointer: Point<f64, Logical>) -> Self {
        let zoom = if zoom.is_finite() {
            zoom.clamp(1.0, ZOOM_CEILING)
        } else {
            1.0
        };
        let width = f64::from(output.size.w.max(0)) / zoom;
        let height = f64::from(output.size.h.max(0)) / zoom;
        let left = f64::from(output.loc.x);
        let top = f64::from(output.loc.y);
        let px = if pointer.x.is_finite() {
            pointer.x
        } else {
            left
        };
        let py = if pointer.y.is_finite() {
            pointer.y
        } else {
            top
        };
        // `max(left)` after the min, so an output narrower than the region —
        // which cannot happen for zoom >= 1 but can for a zero-sized output
        // during a mode set — clamps to the corner instead of producing a
        // negative range and an origin outside the screen.
        let x = (px - width / 2.0)
            .min(left + f64::from(output.size.w.max(0)) - width)
            .max(left);
        let y = (py - height / 2.0)
            .min(top + f64::from(output.size.h.max(0)) - height)
            .max(top);
        Self {
            output,
            zoom,
            origin: (x, y).into(),
        }
    }

    /// Where a point in the layout is drawn on the screen.
    ///
    /// The forward transform, and the one the renderer performs on every
    /// element. Nothing calls it in the input path — that is the point — but
    /// it is what `to_content` is the inverse of, and the tests below check
    /// the pair rather than either alone.
    pub fn to_screen(self, at: Point<f64, Logical>) -> Point<f64, Logical> {
        let x = f64::from(self.output.loc.x) + (at.x - self.origin.x) * self.zoom;
        let y = f64::from(self.output.loc.y) + (at.y - self.origin.y) * self.zoom;
        (x, y).into()
    }

    /// What is under a physical spot on the glass.
    ///
    /// The inverse, and the only transform the input path performs. It is for
    /// a touchscreen, a tablet in absolute mode and a remote pointer or
    /// finger, which all name a place on the panel; a mouse names a movement,
    /// and a movement of the cursor is unaffected by what the screen is doing
    /// with the picture.
    pub fn to_content(self, at: Point<f64, Logical>) -> Point<f64, Logical> {
        let x = self.origin.x + (at.x - f64::from(self.output.loc.x)) / self.zoom;
        let y = self.origin.y + (at.y - f64::from(self.output.loc.y)) / self.zoom;
        (x, y).into()
    }

    /// The origin as the renderer needs it: output-local, in physical pixels.
    ///
    /// Output-local because every element in a [`crate::render::Frame`] is
    /// already positioned relative to its output's corner, and physical
    /// because that is the space the damage tracker composites in. The
    /// output's `transform` does not appear here and must not: a rotation is
    /// applied by the damage tracker to the finished element list, after these
    /// positions, so applying it here as well would rotate the magnified
    /// region twice.
    pub fn origin_physical(&self, scale: f64) -> Point<i32, Physical> {
        // The same sanitising every other renderer path applies: a scale
        // that is not finite and positive means 1.0. Passed straight
        // through, 0.0 would collapse the origin to the corner and a
        // negative scale would mirror it, so the magnified picture would
        // be pushed to the wrong corner while the pointer tracking said
        // everything was fine.
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        let local = Point::<f64, Logical>::from((
            self.origin.x - f64::from(self.output.loc.x),
            self.origin.y - f64::from(self.output.loc.y),
        ));
        local.to_physical(scale).to_i32_round()
    }

    /// How far the magnified picture has to be pushed back after being scaled
    /// about the output's corner, in output-local physical pixels.
    ///
    /// Smithay's `RescaleRenderElement` scales about a point and leaves that
    /// point fixed, which is not the transform wanted here: the region's
    /// origin must end up at the *corner of the output*, not where it started.
    /// Scaling about the corner and then translating by this is that
    /// transform, and it is done in two elements rather than by choosing a
    /// clever origin because the origin that would do it in one is
    /// `origin * zoom / (zoom - 1)`, which is a division by zero at the exact
    /// moment the magnifier is switched off.
    pub fn offset_physical(&self, scale: f64) -> Point<i32, Physical> {
        let origin = self.origin_physical(scale);
        Point::from((
            crate::render::clamp_f64_i32(-(f64::from(origin.x) * self.zoom).round()),
            crate::render::clamp_f64_i32(-(f64::from(origin.y) * self.zoom).round()),
        ))
    }
}

/// The region an output is showing, if it is the magnified one.
///
/// The one gate both halves consult: the renderer asks it what to draw, and
/// the touch path asks it what a spot on the glass is over — if those two ever
/// answered differently a finger would land somewhere other than where it was
/// put. Nothing is magnified while the magnifier is off, and only the output
/// the pointer is on is magnified at all: the region follows the pointer, and
/// the pointer is on one screen at a time. See the header above.
///
/// Split out of the state so the rule can be exercised without a compositor;
/// the state's own wrapper only supplies the pointer and the live geometries.
pub fn view_for(
    magnifier: &Magnifier,
    output: Rectangle<i32, Logical>,
    pointer: Option<Point<f64, Logical>>,
) -> Option<View> {
    if !magnifier.is_on() {
        return None;
    }
    let at = pointer?;
    if !output.to_f64().contains(at) {
        return None;
    }
    Some(View::new(output, magnifier.zoom(), at))
}

/// What is under a place on the glass, given the outputs that exist.
///
/// The whole of the input-path transform's dependence on the state: which
/// screen the place is on, whether that screen is the magnified one, and
/// whether there is a screen under it at all. Every one of those that is not
/// "on the magnified output" answers with the place unchanged, because a
/// screen that is not magnified shows what it looks like, and a place on no
/// screen (past the edge of the layout, or on a monitor that has just been
/// unplugged) has no picture to undo. The pointer is `None` when the seat has
/// none, which magnifies nothing for the same reason `view_for` says.
///
/// Only a touchscreen, a tablet in absolute mode and a libei client's
/// absolute pointer or touch may come through here; see [`View::to_content`]
/// and the header above for why a mouse must not.
pub fn glass_to_content(
    magnifier: &Magnifier,
    outputs: impl IntoIterator<Item = Rectangle<i32, Logical>>,
    pointer: Option<Point<f64, Logical>>,
    at: Point<f64, Logical>,
) -> Point<f64, Logical> {
    let Some(output) = outputs
        .into_iter()
        .find(|output| output.to_f64().contains(at))
    else {
        // Past the edge of the layout, or on a monitor that is no longer in
        // it. There is no picture to undo.
        return at;
    };
    match view_for(magnifier, output, pointer) {
        Some(view) => view.to_content(at),
        // The place is on a screen that is not the magnified one, so what is
        // on it is what it looks like.
        None => at,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output() -> Rectangle<i32, Logical> {
        Rectangle::new((0, 0).into(), (1920, 1080).into())
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// The property the whole feature rests on: a click lands where it looks
    /// like it lands.
    ///
    /// Under magnification the cursor is drawn at `to_screen(pointer)`. What
    /// is at that spot on the glass is `to_content` of it — and if that is not
    /// the pointer again, to the last fraction of a pixel, then a touch on the
    /// drawn cursor hits something the cursor is not on. The two transforms
    /// are each other's inverse or the feature is a lie.
    #[test]
    fn the_cursor_is_over_what_it_appears_to_be_over() {
        for zoom in [1.0, 1.5, 2.5, 4.0, 8.0, 31.999] {
            for pointer in [
                Point::<f64, Logical>::from((0.0, 0.0)),
                (960.0, 540.0).into(),
                (1919.0, 1079.0).into(),
                (37.5, 902.25).into(),
            ] {
                let view = View::new(output(), zoom, pointer);
                let drawn = view.to_screen(pointer);
                let back = view.to_content(drawn);
                assert!(
                    (back.x - pointer.x).abs() < 1e-9 && (back.y - pointer.y).abs() < 1e-9,
                    "zoom {zoom} pointer {pointer:?} came back as {back:?}"
                );
            }
        }
    }

    /// And the same for a point that is not the pointer: a window's corner, a
    /// button, the edge of a text field. Magnifying the screen must not change
    /// which surface-local pixel a given layout position is.
    #[test]
    fn a_surface_local_position_is_the_same_at_every_zoom() {
        // A window at an awkward place, and a point inside it.
        let window = Point::<f64, Logical>::from((613.0, 271.0));
        let inside = Point::<f64, Logical>::from((742.5, 480.0));
        let expected = (inside.x - window.x, inside.y - window.y);

        let pointer = inside;
        for zoom in [1.0, 2.5, 7.0] {
            let view = View::new(output(), zoom, pointer);
            // The compositor hit-tests the pointer's own position, which the
            // magnifier never touches, so the surface-local coordinate it
            // produces is arithmetic on numbers this module did not change.
            let local = (pointer.x - window.x, pointer.y - window.y);
            assert_eq!(local, expected, "zoom {zoom} moved a surface-local point");
            // And the touch path, which does go through the transform, must
            // arrive at the same place when it is aimed at the drawn cursor.
            let touched = view.to_content(view.to_screen(pointer));
            let touched_local = (touched.x - window.x, touched.y - window.y);
            assert!(
                (touched_local.0 - expected.0).abs() < 1e-9
                    && (touched_local.1 - expected.1).abs() < 1e-9,
                "zoom {zoom}: a touch on the cursor came out at {touched_local:?}"
            );
        }
    }

    /// An output that is not at the origin, is scaled, and is rotated.
    ///
    /// The second monitor of a two-monitor desk, at 1.5x, on its side. None of
    /// those may leak into the logical transform: the scale belongs to the
    /// renderer and the rotation is applied by the damage tracker after these
    /// positions, so a magnifier that consulted either here would apply it
    /// twice.
    #[test]
    fn a_scaled_rotated_output_off_the_origin_maps_the_same_way() {
        // Rotated, so the logical size is the panel's the other way round —
        // which the compositor has already resolved by the time this sees the
        // geometry, and is exactly why nothing here asks about the transform.
        let output = Rectangle::<i32, Logical>::new((2560, -240).into(), (1080, 1920).into());
        let pointer = Point::<f64, Logical>::from((2900.0, 700.0));
        let view = View::new(output, 2.5, pointer);

        let back = view.to_content(view.to_screen(pointer));
        assert!((back.x - pointer.x).abs() < 1e-9 && (back.y - pointer.y).abs() < 1e-9);

        // The region is inside the output it belongs to, and nowhere near the
        // one at the origin.
        assert!(view.origin.x >= f64::from(output.loc.x));
        assert!(view.origin.y >= f64::from(output.loc.y));
        assert!(view.origin.x + f64::from(output.size.w) / 2.5 <= f64::from(output.loc.x + 1080));

        // The physical origin is output-local: the layout offset is gone, and
        // only the scale is left.
        let physical = view.origin_physical(1.5);
        let expected_x = ((view.origin.x - f64::from(output.loc.x)) * 1.5).round() as i32;
        let expected_y = ((view.origin.y - f64::from(output.loc.y)) * 1.5).round() as i32;
        assert_eq!(physical, Point::from((expected_x, expected_y)));
    }

    /// The region stays on the screen at every zoom and from every corner.
    ///
    /// A magnifier that let the region run off the edge shows a band of
    /// whatever is laid out next to this monitor down one side, which on a
    /// single-monitor desk is nothing at all — a black stripe that moves when
    /// the pointer does.
    #[test]
    fn the_region_never_leaves_the_output() {
        let out = output();
        for zoom in [1.25, 2.0, 6.0] {
            for pointer in [
                Point::<f64, Logical>::from((0.0, 0.0)),
                (1920.0, 1080.0).into(),
                (-500.0, 3000.0).into(),
                (960.0, 540.0).into(),
            ] {
                let view = View::new(out, zoom, pointer);
                let w = f64::from(out.size.w) / zoom;
                let h = f64::from(out.size.h) / zoom;
                assert!(view.origin.x >= f64::from(out.loc.x) - 1e-9, "zoom {zoom}");
                assert!(view.origin.y >= f64::from(out.loc.y) - 1e-9, "zoom {zoom}");
                assert!(view.origin.x + w <= f64::from(out.loc.x + out.size.w) + 1e-9);
                assert!(view.origin.y + h <= f64::from(out.loc.y + out.size.h) + 1e-9);
            }
        }
    }

    /// Scaling about the output's corner and then translating puts the
    /// region's own origin exactly at that corner, which is what makes the
    /// magnified picture start at the top-left of the screen rather than
    /// wherever the region happened to be.
    #[test]
    fn the_region_is_drawn_from_the_corner_of_the_output() {
        let view = View::new(output(), 2.5, (1200.0, 300.0).into());
        let scale = 2.0;
        let origin = view.origin_physical(scale);
        let offset = view.offset_physical(scale);
        // What the two render elements do to the region's own top-left: scale
        // about (0, 0), then translate.
        let drawn_x = (f64::from(origin.x) * view.zoom).round() as i32 + offset.x;
        let drawn_y = (f64::from(origin.y) * view.zoom).round() as i32 + offset.y;
        assert_eq!((drawn_x, drawn_y), (0, 0));
    }

    /// Zoom-out has to reach exactly 1.0, or the magnifier never switches off
    /// and every frame pays for a rescale of the whole screen.
    #[test]
    fn zooming_out_lands_on_off() {
        let mut m = Magnifier::default();
        m.configure(Some(0.3), Some(8.0));
        for _ in 0..7 {
            m.apply(Step::In);
        }
        assert!(m.is_on());
        for _ in 0..7 {
            m.apply(Step::Out);
        }
        assert_eq!(m.zoom(), 1.0);
        assert!(!m.is_on());
        // And it does not go below.
        assert!(
            !m.apply(Step::Out),
            "zooming out past off changed something"
        );
        assert_eq!(m.zoom(), 1.0);
    }

    /// The maximum is a bound, not a suggestion: pressing zoom-in past it does
    /// nothing rather than creeping past.
    #[test]
    fn the_maximum_holds_and_a_reload_can_lower_it() {
        let mut m = Magnifier::default();
        m.configure(Some(1.0), Some(3.0));
        for _ in 0..10 {
            m.apply(Step::In);
        }
        assert_eq!(m.zoom(), 3.0);
        assert!(!m.apply(Step::In));

        // A reload that lowers the maximum brings the picture down with it,
        // and says so, because the screen has to be repainted.
        assert!(m.configure(Some(1.0), Some(2.0)));
        assert_eq!(m.zoom(), 2.0);
        assert!(!m.configure(Some(1.0), Some(2.0)));
    }

    /// Nonsense in the config file is clamped rather than obeyed. A negative
    /// step is a zoom-in chord that zooms out, and a maximum below 1.0 is a
    /// magnifier that cannot magnify.
    #[test]
    fn a_broken_config_still_gives_a_working_magnifier() {
        let mut m = Magnifier::default();
        m.configure(Some(-2.0), Some(0.25));
        assert!(
            !m.apply(Step::In),
            "a maximum clamped to 1.0 is a magnifier that stays off"
        );
        assert_eq!(m.zoom(), 1.0);

        m.configure(Some(f64::NAN), Some(f64::INFINITY));
        assert!(m.apply(Step::In));
        assert_eq!(m.zoom(), 1.0 + DEFAULT_STEP);

        m.configure(Some(1000.0), Some(1000.0));
        m.apply(Step::In);
        assert!(m.zoom() <= ZOOM_CEILING);

        let view = View::new(output(), f64::NAN, Point::from((f64::NAN, f64::INFINITY)));
        assert!(view.zoom.is_finite() && view.origin.x.is_finite() && view.origin.y.is_finite());
        let off = view.offset_physical(1.5);
        assert_eq!(off, Point::from((0, 0)));
    }

    /// Exact origins at each edge and corner, not just inside-ness.
    ///
    /// The region is `output / zoom` large. Centred on the pointer, it must
    /// stop with its own edges flush to the output's: at zoom 2 on a
    /// 1920x1080 output the region is 960x540, so the right-hand origins are
    /// `1920 - 960 = 960` and `1080 - 540 = 540`, and a pointer anywhere past
    /// the centre line in that direction lands on exactly those, never one
    /// logical pixel further.
    #[test]
    fn each_edge_and_corner_clamps_flush() {
        let out = output();
        // (pointer, expected origin) at zoom 2: region 960x540.
        let cases: &[(f64, f64, f64, f64)] = &[
            // Left edge, vertically centred: x flush left, y centred.
            (0.0, 540.0, 0.0, 270.0),
            // Right edge: x flush right.
            (1920.0, 540.0, 960.0, 270.0),
            // Top edge.
            (960.0, 0.0, 480.0, 0.0),
            // Bottom edge.
            (960.0, 1080.0, 480.0, 540.0),
            // Corners.
            (0.0, 0.0, 0.0, 0.0),
            (1920.0, 0.0, 960.0, 0.0),
            (0.0, 1080.0, 0.0, 540.0),
            (1920.0, 1080.0, 960.0, 540.0),
            // One logical pixel inside each far edge still clamps flush:
            // the centred region would poke exactly one pixel out.
            (1919.0, 1079.0, 960.0, 540.0),
            // Centre: unclamped, centred on the pointer.
            (960.0, 540.0, 480.0, 270.0),
        ];
        for &(px, py, ex, ey) in cases {
            let view = View::new(out, 2.0, (px, py).into());
            assert_eq!(
                view.origin,
                Point::from((ex, ey)),
                "pointer ({px}, {py}) at zoom 2"
            );
        }

        // Zoom 4: region 480x270, far origins 1440 and 810.
        let view = View::new(out, 4.0, (1919.0, 1079.0).into());
        assert_eq!(view.origin, Point::from((1440.0, 810.0)));
        // Zoom 1: the region is the whole output, so every pointer in or out
        // of it gives the corner, and the picture is unchanged.
        for pointer in [(0.0, 0.0), (960.0, 540.0), (5000.0, -5000.0)] {
            let view = View::new(out, 1.0, pointer.into());
            assert_eq!(view.origin, Point::from((0.0, 0.0)), "pointer {pointer:?}");
            assert_eq!(view.offset_physical(1.5), Point::from((0, 0)));
        }

        // Off-origin output: the same flush stops, offset by the corner.
        let second = rect(1920, 0, 1920, 1080);
        let view = View::new(second, 2.0, (1920.0, 540.0).into());
        assert_eq!(view.origin, Point::from((1920.0, 270.0)));
        let view = View::new(second, 2.0, (3839.0, 1080.0).into());
        assert_eq!(view.origin, Point::from((2880.0, 540.0)));
    }

    /// In the interior the region is centred on the pointer; at an edge the
    /// pointer sits off-centre, between its true place and the flushed edge,
    /// but never outside the region — the cursor is always on the picture
    /// that contains it.
    #[test]
    fn centre_tracking_and_the_off_centre_pointer_at_edges() {
        let out = output();
        // Interior: region centre == pointer, for assorted zooms.
        for zoom in [1.5, 2.0, 3.0, 8.0] {
            let pointer = Point::<f64, Logical>::from((960.0, 540.0));
            let view = View::new(out, zoom, pointer);
            let cx = view.origin.x + f64::from(out.size.w) / zoom / 2.0;
            let cy = view.origin.y + f64::from(out.size.h) / zoom / 2.0;
            assert!(
                (cx - pointer.x).abs() < 1e-9 && (cy - pointer.y).abs() < 1e-9,
                "zoom {zoom}: region centre ({cx}, {cy})"
            );
        }

        // Sweeping right: the origin follows the pointer 1:1 while the
        // centred region fits, then pins flush and the pointer drifts off
        // centre toward the right edge of the glass. It never leaves.
        let mut previous = f64::NEG_INFINITY;
        for step in 0..=20 {
            let px = f64::from(step) * 96.0; // 0 ..= 1920
            let view = View::new(out, 2.0, (px, 540.0).into());
            assert!(
                view.origin.x >= previous - 1e-9,
                "origin moved backwards at px {px}"
            );
            previous = view.origin.x;
            assert!(
                view.origin.x <= px && px <= view.origin.x + 960.0,
                "px {px} outside region at origin {}",
                view.origin.x
            );
            // The drawn pointer is inside the glass (doors at the far edge
            // are measure-zero: the pointer clamp keeps it strictly inside).
            let drawn = view.to_screen((px, 540.0).into());
            assert!(
                drawn.x >= 0.0 && drawn.x <= 1920.0,
                "px {px} drawn at {drawn:?}"
            );
            assert!(drawn.y >= 0.0 && drawn.y <= 1080.0);
        }
        assert_eq!(previous, 960.0);

        // Pointer motion at the extreme zooms: a 1px output at the ceiling
        // still centres, and a pointer past the last pixel still contains
        // itself in the clamped region.
        let view = View::new(rect(0, 0, 1, 1), ZOOM_CEILING, (1.0, 1.0).into());
        assert_eq!(view.origin.x + 1.0 / ZOOM_CEILING, 1.0);
        assert_eq!(view.origin.y + 1.0 / ZOOM_CEILING, 1.0);
    }

    /// Zoom is bounded at both ends whatever arrives: below 1 and non-finite
    /// read as off, above the ceiling reads as the ceiling. The region at
    /// the ceiling is the output divided by exactly that ceiling.
    #[test]
    fn view_zoom_is_bounded_at_both_ends() {
        let out = output();
        for (given, want) in [
            (0.0, 1.0),
            (0.5, 1.0),
            (-3.0, 1.0),
            (f64::NAN, 1.0),
            (f64::INFINITY, 1.0),
            (f64::NEG_INFINITY, 1.0),
            (1.0, 1.0),
            (ZOOM_CEILING, ZOOM_CEILING),
            (ZOOM_CEILING + 1.0, ZOOM_CEILING),
            (1e308, ZOOM_CEILING),
        ] {
            let view = View::new(out, given, (960.0, 540.0).into());
            assert_eq!(view.zoom, want, "zoom {given}");
        }
        let view = View::new(out, ZOOM_CEILING, (960.0, 540.0).into());
        assert_eq!(view.origin.x, 960.0 - 1920.0 / ZOOM_CEILING / 2.0);
        assert_eq!(view.origin.y, 540.0 - 1080.0 / ZOOM_CEILING / 2.0);
    }

    /// A zero-sized output (a mode set in flight) yields a degenerate region
    /// on that axis at its corner: finite origin, no extent pushed outside
    /// the screen, and the inverse pair still round-trips. The healthy axis
    /// is unaffected — at zoom 2 a 1080-tall axis centred on y=500 starts at
    /// 230, corner or not. (A negative size cannot be built at all: Smithay's
    /// `Size` refuses it, so the clamp here only ever sees zero.)
    #[test]
    fn a_degenerate_output_clamps_to_its_corner() {
        for (w, h, ex, ey) in [
            (0, 1080, 100.0, 230.0),
            (1920, 0, 100.0, 200.0),
            (0, 0, 100.0, 200.0),
        ] {
            let out = rect(100, 200, w, h);
            let view = View::new(out, 2.0, (500.0, 500.0).into());
            assert!(view.origin.x.is_finite() && view.origin.y.is_finite());
            assert_eq!(view.origin.x, ex, "size ({w}, {h})");
            assert_eq!(view.origin.y, ey, "size ({w}, {h})");
            let pointer = Point::<f64, Logical>::from((500.0, 500.0));
            let back = view.to_content(view.to_screen(pointer));
            assert!(
                (back.x - pointer.x).abs() < 1e-9 && (back.y - pointer.y).abs() < 1e-9,
                "size ({w}, {h}) round-trip {back:?}"
            );
        }
    }

    /// Two adjacent outputs: the shared edge belongs to the right-hand one
    /// (`Rectangle::contains` is exclusive at the far edge, which is the gate
    /// `magnified_view` uses), the region on each side stops at its own
    /// monitor, and only the output under the pointer is ever magnified.
    #[test]
    fn the_shared_edge_belongs_to_one_output_and_regions_stay_home() {
        let left = rect(0, 0, 1920, 1080);
        let right = rect(1920, 0, 1920, 1080);
        let edge = Point::<f64, Logical>::from((1920.0, 540.0));
        assert!(
            !left.to_f64().contains(edge),
            "edge pixels are the next monitor's"
        );
        assert!(right.to_f64().contains(edge));

        // On the left monitor near its right edge the region stops at 1920 —
        // it never shows a strip of the right-hand monitor.
        let view = View::new(left, 2.0, (1919.0, 540.0).into());
        assert_eq!(view.origin.x + 960.0, 1920.0);
        // On the right monitor at the shared edge the region starts there.
        let view = View::new(right, 2.0, edge);
        assert_eq!(view.origin.x, 1920.0);
        assert_eq!(view.origin.y, 270.0);
        // And `to_screen` is output-local in both: the same layout point
        // drawn through the right-hand view lands at its own left edge area,
        // offset by that output's corner only in layout space.
        assert_eq!(view.to_screen(edge), edge);
    }

    /// The output under the cursor is removed (unplugged, or a mode set that
    /// has not landed): the pointer is now over nothing, or over a surviving
    /// neighbour. `View` itself is never built for a gone output — the state
    /// gate (`magnified_view`) finds no output containing the pointer and
    /// magnifies nothing — but the geometry that remains must still be sane:
    /// a view rebuilt for a surviving output with the pointer where the dead
    /// one left it clamps flush to that survivor, and touch mapping through
    /// it stays the exact inverse of drawing.
    #[test]
    fn a_pointer_left_over_by_a_removed_output_clamps_to_a_survivor() {
        let survivor = rect(0, 0, 1920, 1080);
        // The pointer sits where the removed right-hand monitor was.
        for pointer in [
            Point::<f64, Logical>::from((2500.0, 540.0)),
            (3840.0, 540.0).into(),
            (1920.0, 540.0).into(),
            (-800.0, -300.0).into(),
        ] {
            let view = View::new(survivor, 2.0, pointer);
            assert!(view.origin.x >= 0.0 && view.origin.x <= 960.0);
            assert!(view.origin.y >= 0.0 && view.origin.y <= 540.0);
            assert!(view.origin.x + 960.0 <= 1920.0);
            assert!(view.origin.y + 540.0 <= 1080.0);
            let back = view.to_content(view.to_screen(pointer));
            assert!(
                (back.x - pointer.x).abs() < 1e-9 && (back.y - pointer.y).abs() < 1e-9,
                "pointer {pointer:?} through survivor view"
            );
        }
        // Exact stops: past the right edge flush right, past the top-left
        // flush to the corner.
        assert_eq!(
            View::new(survivor, 2.0, (2500.0, 540.0).into()).origin.x,
            960.0
        );
        assert_eq!(
            View::new(survivor, 2.0, (-800.0, -300.0).into()).origin,
            Point::from((0.0, 0.0))
        );
        // No outputs at all is the state's business (`magnified_view` is
        // `None` there); a degenerate empty rectangle still yields a finite,
        // clamped origin rather than NaN.
        let view = View::new(rect(0, 0, 0, 0), 4.0, (10.0, 10.0).into());
        assert!(view.origin.x.is_finite() && view.origin.y.is_finite());
    }

    /// The physical origin honours the same scale contract as the rest of
    /// the renderer: a scale that is not finite and positive means 1.0
    /// (`frame_for` sanitises before it stores `Frame::scale`, and
    /// `origin_physical` must not undo that for a stray caller). A zero or
    /// negative scale used to collapse the origin to zero — or mirror it —
    /// so the magnified picture was pushed to the wrong corner while the
    /// pointer tracking said everything was fine.
    #[test]
    fn a_bogus_scale_means_unit_scale() {
        // Pointer well inside: at zoom 2 the origin is (480, 270) logical.
        let view = View::new(output(), 2.0, (960.0, 540.0).into());
        assert_eq!(view.origin, Point::from((480.0, 270.0)));
        for bogus in [0.0, -1.0, -0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                view.origin_physical(bogus),
                Point::from((480, 270)),
                "scale {bogus}"
            );
            assert_eq!(
                view.offset_physical(bogus),
                Point::from((-960, -540)),
                "scale {bogus}"
            );
        }
        // Genuine scales still scale.
        assert_eq!(view.origin_physical(1.5), Point::from((720, 405)));
        assert_eq!(view.origin_physical(2.0), Point::from((960, 540)));
    }

    /// A field a reload leaves out keeps the live value, like the cursor and
    /// lid blocks either side of this one in `config_apply`: `None` means
    /// "not named", never "back to the factory default". Resetting on every
    /// reload silently threw away a runtime `config.magnify` the moment any
    /// other part of the file was reloaded.
    #[test]
    fn an_unnamed_field_survives_a_reload() {
        let mut m = Magnifier::default();
        m.configure(Some(0.25), Some(6.0));
        assert_eq!((m.step(), m.max()), (0.25, 6.0));
        // Neither named: nothing moves, and nothing reports a change.
        assert!(!m.configure(None, None));
        assert_eq!((m.step(), m.max()), (0.25, 6.0));
        // One named: only that one moves.
        assert!(!m.configure(Some(0.75), None));
        assert_eq!((m.step(), m.max()), (0.75, 6.0));
        assert!(!m.configure(None, Some(4.0)));
        assert_eq!((m.step(), m.max()), (0.75, 4.0));
        // A non-finite value is nonsense rather than unnamed: the default
        // still applies, as it did before.
        m.configure(Some(f64::NAN), Some(f64::INFINITY));
        assert_eq!((m.step(), m.max()), (DEFAULT_STEP, DEFAULT_MAX));
        // ...but on a fresh magnifier an unnamed field is the default simply
        // because the magnifier starts there.
        let fresh = Magnifier::default();
        assert_eq!((fresh.step(), fresh.max()), (DEFAULT_STEP, DEFAULT_MAX));
    }

    /// The last zoom-out press snaps the remainder away: from within half a
    /// step of 1.0 it goes straight to off rather than landing a hair above
    /// it, and from further out it steps normally — including the visible
    /// skip when a large step's half-straddle lands past the snap line.
    #[test]
    fn zoom_out_snaps_the_last_half_step_to_off() {
        let mut m = Magnifier::default();
        m.configure(Some(0.5), Some(8.0));
        m.apply(Step::In);
        m.apply(Step::In);
        assert_eq!(m.zoom(), 2.0);
        assert!(m.apply(Step::Out));
        assert_eq!(m.zoom(), 1.5);
        assert!(m.apply(Step::Out));
        assert_eq!(m.zoom(), 1.0);
        assert!(!m.is_on());

        // A 1.0 step from 2.5: 2.5 - 1.0 = 1.5 is inside the snap band
        // (<= 1.0 + step/2), so the press goes straight off, skipping 1.5.
        let mut m = Magnifier::default();
        m.configure(Some(0.5), Some(8.0));
        m.apply(Step::In);
        m.apply(Step::In);
        m.apply(Step::In);
        assert_eq!(m.zoom(), 2.5);
        m.configure(Some(1.0), Some(8.0));
        assert_eq!(m.zoom(), 2.5);
        assert!(m.apply(Step::Out));
        assert_eq!(m.zoom(), 1.0);
    }

    /// Zero and negative steps, and a maximum at or below 1.0, clamp to the
    /// smallest working values: the step floor is `MIN_STEP` and the ceiling
    /// floor is 1.0 (a magnifier that stays off), never zero or negative.
    #[test]
    fn degenerate_step_and_maximum_clamp_to_the_floors() {
        for step in [0.0, -0.0, -2.0, 1e-9, MIN_STEP / 2.0] {
            let mut m = Magnifier::default();
            m.configure(Some(step), None);
            assert_eq!(m.step(), MIN_STEP, "step {step}");
        }
        for max in [0.0, -5.0, 0.25] {
            let mut m = Magnifier::default();
            m.configure(None, Some(max));
            assert_eq!(m.max(), 1.0, "max {max}");
            assert!(!m.apply(Step::In));
            assert_eq!(m.zoom(), 1.0);
        }
        // Exactly at the floors they hold.
        let mut m = Magnifier::default();
        m.configure(Some(MIN_STEP), Some(1.0));
        assert_eq!((m.step(), m.max()), (MIN_STEP, 1.0));
    }

    /// A magnifier actually on at `zoom`, for the selection tests below.
    fn zoomed_to(zoom: f64) -> Magnifier {
        let mut m = Magnifier::default();
        // The maximum is what bounds the zoom, and pressing in is what walks
        // it up: there is no setter, by design.
        m.configure(Some(0.5), Some(zoom));
        while m.zoom() < zoom {
            assert!(m.apply(Step::In), "zoom stuck below {zoom}");
        }
        m
    }

    /// The one transform on the input path, and the output it picks.
    ///
    /// A place on the magnified output is over blown-up content, so it is
    /// mapped back to that content; a place on any other output is on a screen
    /// showing what it looks like, so it is left exactly where it is. The
    /// whole of `glass_to_content`'s dependence on the state is in this
    /// choice, and nothing exercised it before.
    #[test]
    fn a_touch_is_mapped_back_only_when_it_lands_on_the_magnified_output() {
        let left = rect(0, 0, 1920, 1080);
        let right = rect(1920, 0, 1920, 1080);
        let m = zoomed_to(2.0);
        // The pointer is on the left-hand monitor, so that one is magnified.
        let pointer = Point::<f64, Logical>::from((960.0, 540.0));
        let view = View::new(left, m.zoom(), pointer);

        // On the magnified output, at the corner, in the middle and on the
        // last pixel: every one is mapped through the view.
        for at in [
            Point::<f64, Logical>::from((0.0, 0.0)),
            (1200.0, 300.0).into(),
            (1919.0, 1079.0).into(),
        ] {
            let got = glass_to_content(&m, [left, right], Some(pointer), at);
            assert_eq!(got, view.to_content(at), "touch at {at:?}");
            assert_ne!(got, at, "a magnified place came back unchanged: {at:?}");
        }

        // A touch aimed at the drawn cursor comes back as the pointer: the
        // picture moved, the place under the finger did not.
        let drawn = view.to_screen((1200.0, 300.0).into());
        assert_eq!(
            glass_to_content(&m, [left, right], Some(pointer), drawn),
            (1200.0, 300.0).into()
        );

        // Off the magnified output. The neighbour is not magnified, so it
        // shows what it looks like and the place is its own answer.
        for at in [
            Point::<f64, Logical>::from((2400.0, 540.0)), // on the neighbour
            (1920.0, 540.0).into(),                       // the shared edge
            (5000.0, 540.0).into(),                       // past the layout
            (960.0, -10.0).into(),                        // above it
            (960.0, 1090.0).into(),                       // below it
        ] {
            assert_eq!(
                glass_to_content(&m, [left, right], Some(pointer), at),
                at,
                "a place off the magnified output was transformed: {at:?}"
            );
        }
    }

    /// `view_for` is the gate both halves share: the output the pointer is on
    /// answers with a view and every other output answers with nothing. The
    /// shared edge belongs to the right-hand monitor, exactly as the hit test
    /// and `magnified_view` have always said, so a touch there is not mapped
    /// through the left-hand view even though the pointer is on it.
    #[test]
    fn only_the_output_under_the_pointer_is_magnified() {
        let left = rect(0, 0, 1920, 1080);
        let right = rect(1920, 0, 1920, 1080);
        let m = zoomed_to(2.0);
        let pointer = Point::<f64, Logical>::from((2500.0, 540.0));

        let view = view_for(&m, right, Some(pointer)).expect("the pointer is on the right");
        assert_eq!(view, View::new(right, m.zoom(), pointer));
        assert!(view_for(&m, left, Some(pointer)).is_none());

        let edge = Point::<f64, Logical>::from((1920.0, 540.0));
        assert_eq!(
            glass_to_content(&m, [left, right], Some(pointer), edge),
            view.to_content(edge)
        );

        // The same place with the pointer on the left-hand monitor: it is on
        // the neighbour, which is not magnified, so it stays put. The
        // magnifier never reaches across a boundary.
        let pointer = Point::<f64, Logical>::from((960.0, 540.0));
        assert_eq!(
            glass_to_content(&m, [left, right], Some(pointer), edge),
            edge
        );
    }

    /// The magnified output is unplugged under the pointer: the surviving
    /// geometry no longer contains the pointer, so nothing is magnified and a
    /// touch is left alone — including a touch where the dead monitor was,
    /// which is on no output at all. A stale `View` would map a finger through
    /// a picture nobody is looking at any more.
    #[test]
    fn a_touch_after_the_magnified_output_is_removed_is_not_mapped() {
        let survivor = rect(0, 0, 1920, 1080);
        let m = zoomed_to(4.0);
        // The pointer was on the right-hand monitor, which has just gone.
        let pointer = Point::<f64, Logical>::from((2500.0, 540.0));
        for at in [
            Point::<f64, Logical>::from((2500.0, 540.0)), // where it used to be
            (960.0, 540.0).into(),                        // on the survivor
            (0.0, 0.0).into(),
        ] {
            assert_eq!(
                glass_to_content(&m, [survivor], Some(pointer), at),
                at,
                "a touch was mapped with no output magnified: {at:?}"
            );
        }
        assert!(view_for(&m, survivor, Some(pointer)).is_none());
    }

    /// No output under the place: past the edge of the layout, or a desk with
    /// no outputs at all (the headless start, or the moment after the last
    /// monitor is unplugged). There is no picture to undo, so the place is
    /// itself.
    #[test]
    fn a_touch_where_there_is_no_output_is_left_alone() {
        let m = zoomed_to(2.0);
        let pointer = Some(Point::<f64, Logical>::from((960.0, 540.0)));
        let at = Point::<f64, Logical>::from((1200.0, 300.0));

        assert_eq!(glass_to_content(&m, [], pointer, at), at);
        assert_eq!(glass_to_content(&m, [], None, at), at);
        // The far edge of a rectangle is exclusive, so a place on it is on no
        // output — the same rule the hit test uses.
        assert_eq!(
            glass_to_content(
                &m,
                [rect(0, 0, 1920, 1080)],
                pointer,
                (1920.0, 1080.0).into()
            ),
            (1920.0, 1080.0).into()
        );
    }

    /// With the magnifier off there is nothing to undo, whatever the geometry
    /// says; and a magnifier that is on with no pointer follows nothing, so it
    /// magnifies nothing either. Both must answer with the place unchanged
    /// rather than inventing a region.
    #[test]
    fn nothing_is_magnified_so_nothing_is_mapped() {
        let out = output();
        let pointer = Some(Point::<f64, Logical>::from((960.0, 540.0)));
        let at = Point::<f64, Logical>::from((1200.0, 300.0));

        let off = Magnifier::default();
        assert!(!off.is_on());
        assert_eq!(glass_to_content(&off, [out], pointer, at), at);
        assert!(view_for(&off, out, pointer).is_none());

        let m = zoomed_to(2.0);
        assert!(m.is_on());
        assert_eq!(glass_to_content(&m, [out], None, at), at);
        assert!(view_for(&m, out, None).is_none());
    }
}
