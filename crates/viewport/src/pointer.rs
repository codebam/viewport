// SPDX-License-Identifier: GPL-3.0-or-later
//
// Pointer capture, for games. Ports src/pointer.c.
//
// A first-person game needs two things a desktop pointer does not provide:
//
//   relative motion  Mouselook is driven by how far the mouse moved, not where
//                    the cursor ended up. An absolute position saturates the
//                    moment the cursor reaches a screen edge, which is why a
//                    game without this can only turn so far before stopping.
//
//   a constraint     The cursor must stop moving — locked in place, or
//                    confined to a region — so it neither escapes onto the
//                    other monitor mid-fight nor generates absolute motion the
//                    game would misread.
//
// Both are separate Wayland protocols and they work together: while a lock is
// active the compositor stops moving its cursor entirely and the client is
// driven purely by relative deltas.
//
// This also covers X11 games under Xwayland. XGrabPointer has no direct
// equivalent, so Xwayland implements it by taking out exactly these two
// protocols on the client's behalf — a game under Proton and a native Wayland
// one arrive at the same code.

use smithay::utils::{Logical, Point, Rectangle};

/// Whether to narrate every step of pointer capture to the log.
///
/// Off by default and worth having: capture is negotiated between a game, a
/// toolkit, Xwayland and the compositor, and from the outside every failure
/// looks the same — the camera does not turn. Which of the four stopped
/// cannot be read from the symptom, only from the sequence.
///
/// `VIEWPORT_POINTER_DEBUG=1`.
pub fn debug() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        matches!(
            std::env::var("VIEWPORT_POINTER_DEBUG").as_deref(),
            Ok("1") | Ok("true")
        )
    })
}

/// Pull a point back inside a region, if it has left it.
///
/// Returns `None` when the point is already inside, or when the region is
/// empty. A *null* region means the whole surface, but that is resolved
/// before this point: an empty region here is nothing to confine to.
///
/// Rectangles are half-open, so the far edges sit one pixel short of the
/// bound: a point at exactly `x + width` is outside.
pub fn confine(
    region: &[Rectangle<i32, Logical>],
    at: Point<f64, Logical>,
) -> Option<Point<f64, Logical>> {
    if region.is_empty() {
        return None;
    }
    if region.iter().any(|rect| contains(*rect, at)) {
        return None;
    }

    // The nearest point on the nearest non-empty rectangle. With several, the
    // closest wins — snapping to the first would jump the cursor across the
    // surface when a region is drawn as two boxes.
    let mut best: Option<(f64, Point<f64, Logical>)> = None;
    for rect in region {
        if rect.size.w <= 0 || rect.size.h <= 0 {
            continue;
        }
        let snapped = nearest(*rect, at);
        let distance = (snapped.x - at.x).powi(2) + (snapped.y - at.y).powi(2);
        if best.is_none_or(|(d, _)| distance < d) {
            best = Some((distance, snapped));
        }
    }
    best.map(|(_, point)| point)
}

/// Whether a layout position sits inside a surface-local region when the
/// surface is drawn at `scale` from `origin` in layout coordinates.
///
/// Half-open like [`confine`] — a point on the far edge is outside, because
/// that is where escape starts.
pub fn region_contains(
    region: &[Rectangle<i32, Logical>],
    origin: Point<f64, Logical>,
    scale: f64,
    at: Point<f64, Logical>,
) -> bool {
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let local = Point::from(((at.x - origin.x) / scale, (at.y - origin.y) / scale));
    region.iter().any(|rect| contains(*rect, local))
}

/// Whether `at` falls in something the shell drew above the windows.
///
/// The shell names these rectangles so the compositor can draw its buffer
/// again, cropped to each, in front of the windows — a notification that
/// arrived while a window was open would otherwise be behind it. Input has to
/// agree with that, or the notification is painted on top and every click goes
/// through it to whatever is underneath: visible, and unusable.
///
/// Half-open like everything else here, so a point on the far edge is outside.
pub fn over_overlay(overlays: &[Rectangle<i32, Logical>], at: Point<f64, Logical>) -> bool {
    overlays.iter().any(|rect| contains(*rect, at))
}

fn contains(rect: Rectangle<i32, Logical>, at: Point<f64, Logical>) -> bool {
    // i64 for the far edge: these rectangles are client- or shell-supplied,
    // and an i32 `loc + size` that wraps would move the edge to the wrong
    // side of the rectangle instead of rejecting the point.
    let right = i64::from(rect.loc.x) + i64::from(rect.size.w);
    let bottom = i64::from(rect.loc.y) + i64::from(rect.size.h);
    at.x >= f64::from(rect.loc.x)
        && at.y >= f64::from(rect.loc.y)
        && at.x < right as f64
        && at.y < bottom as f64
}

fn nearest(rect: Rectangle<i32, Logical>, at: Point<f64, Logical>) -> Point<f64, Logical> {
    // One short of the far edge, because the rectangle is half-open and a
    // point on the bound itself would be outside again. The sum is widened
    // first for the same reason `contains` is.
    let max_x = (i64::from(rect.loc.x) + i64::from(rect.size.w)) as f64 - 1.0;
    let max_y = (i64::from(rect.loc.y) + i64::from(rect.size.h)) as f64 - 1.0;
    let clamp_axis = |v: f64, min: f64, max: f64| {
        if v.is_nan() {
            min
        } else {
            v.clamp(min, max.max(min))
        }
    };
    Point::from((
        clamp_axis(at.x, rect.loc.x as f64, max_x),
        clamp_axis(at.y, rect.loc.y as f64, max_y),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn a_point_inside_is_left_alone() {
        let region = [rect(0, 0, 100, 100)];
        assert_eq!(confine(&region, (50.0, 50.0).into()), None);
    }

    #[test]
    fn an_empty_region_confines_nothing() {
        // The protocol says an empty region means the whole surface, so there
        // is no edge to snap to and the pointer is not the compositor's to
        // move.
        assert_eq!(confine(&[], (5000.0, 5000.0).into()), None);
    }

    #[test]
    fn a_point_outside_is_pulled_to_the_edge() {
        let region = [rect(0, 0, 100, 100)];
        // Half-open: the far edge is 99, not 100. A point left at exactly 100
        // is outside again on the next test and the cursor jitters on the
        // boundary.
        assert_eq!(
            confine(&region, (150.0, 50.0).into()),
            Some(Point::from((99.0, 50.0)))
        );
        assert_eq!(
            confine(&region, (-10.0, -10.0).into()),
            Some(Point::from((0.0, 0.0)))
        );
    }

    #[test]
    fn the_region_lookup_agrees_with_confine_at_the_edge() {
        // The sticky-confinement fallback asks whether the pointer is still
        // inside the region it was last confined to. It must agree with
        // `confine` exactly at the far edges, or a pixel column exists that
        // one treats as inside and the other as outside — and escape starts
        // at exactly that column.
        let region = [rect(0, 0, 100, 100)];
        let origin: Point<f64, Logical> = (0.0, 0.0).into();
        assert!(region_contains(&region, origin, 1.0, (99.0, 50.0).into()));
        assert!(!region_contains(&region, origin, 1.0, (100.0, 50.0).into()));
        // With an offset origin: layout right-edge 1100 is local 100.
        let origin: Point<f64, Logical> = (1000.0, 0.0).into();
        assert!(region_contains(&region, origin, 1.0, (1099.0, 50.0).into()));
        assert!(!region_contains(
            &region,
            origin,
            1.0,
            (1100.0, 50.0).into()
        ));
        assert!(!region_contains(&[], origin, 1.0, (1050.0, 50.0).into()));
    }

    #[test]
    fn the_point_that_was_snapped_to_is_then_inside() {
        // Otherwise confinement never settles.
        let region = [rect(0, 0, 100, 100)];
        let snapped = confine(&region, (150.0, 150.0).into()).expect("outside");
        assert_eq!(
            confine(&region, snapped),
            None,
            "snapped to a point still outside"
        );
    }

    #[test]
    fn the_nearest_of_several_rectangles_wins() {
        // A region drawn as two boxes — a map widget with a gap, say.
        // Snapping to whichever came first would throw the cursor across the
        // surface.
        let region = [rect(0, 0, 10, 10), rect(500, 0, 10, 10)];
        let snapped = confine(&region, (505.0, 50.0).into()).expect("outside");
        assert_eq!(snapped, Point::from((505.0, 9.0)), "snapped to the far box");
    }

    #[test]
    fn a_one_pixel_region_does_not_invert() {
        // max would be one short of the bound, which is behind the origin.
        // Clamping with an inverted range panics, and a region this small is
        // legal.
        let region = [rect(10, 10, 1, 1)];
        assert_eq!(
            confine(&region, (50.0, 50.0).into()),
            Some(Point::from((10.0, 10.0)))
        );
    }

    #[test]
    fn a_click_on_a_notification_is_not_a_click_on_the_window_behind_it() {
        // The bug this exists for: a notification is drawn in front of a
        // window, so it is visible — and every click went through it to the
        // window, which made its close button unusable.
        let notification = [rect(4800, 60, 300, 120)];
        assert!(over_overlay(&notification, (4950.0, 100.0).into()));
        // The close button, in the top-right corner of it.
        assert!(over_overlay(&notification, (5090.0, 66.0).into()));
    }

    #[test]
    fn everywhere_else_still_reaches_the_windows() {
        // The overlay has to be the exception. If this were ever true for a
        // point outside the rectangle, the desktop would stop taking clicks.
        let notification = [rect(4800, 60, 300, 120)];
        for at in [(0.0, 0.0), (4799.0, 100.0), (4950.0, 59.0), (2000.0, 700.0)] {
            assert!(!over_overlay(&notification, at.into()), "{at:?}");
        }
        assert!(
            !over_overlay(&[], (4950.0, 100.0).into()),
            "nothing declared"
        );
    }

    #[test]
    fn the_far_edges_belong_to_the_window() {
        // Half-open, like `confine` above. Both have to agree, or a pixel
        // column exists that one considers inside and the other outside.
        let overlay = [rect(100, 100, 50, 50)];
        assert!(over_overlay(&overlay, (100.0, 100.0).into()), "near corner");
        assert!(over_overlay(&overlay, (149.9, 149.9).into()), "just inside");
        assert!(!over_overlay(&overlay, (150.0, 120.0).into()), "far x");
        assert!(!over_overlay(&overlay, (120.0, 150.0).into()), "far y");
    }

    #[test]
    fn several_overlays_are_all_live() {
        // A notification and the screen-share chooser can be up together, and
        // a second notification on another screen makes a third. Only checking
        // the first would make the others click-through again.
        //
        // Not every rectangle the shell floats is in this list: the bar under
        // 'auto' is drawn in front and declines the pointer, and never reaches
        // here. See `OverlayRect::passthrough`.
        let overlays = [
            rect(0, 0, 100, 40),
            rect(4800, 60, 300, 120),
            rect(900, 400, 400, 300),
        ];
        assert!(over_overlay(&overlays, (50.0, 20.0).into()), "first");
        assert!(
            over_overlay(&overlays, (4900.0, 100.0).into()),
            "notification"
        );
        assert!(over_overlay(&overlays, (1000.0, 500.0).into()), "chooser");
        assert!(
            !over_overlay(&overlays, (600.0, 600.0).into()),
            "between them"
        );
    }

    #[test]
    fn non_finite_point_confine_never_returns_nan() {
        let region = [rect(10, 20, 100, 100)];
        let snapped = confine(&region, Point::from((f64::NAN, f64::INFINITY))).expect("clamped");
        assert!(snapped.x.is_finite() && snapped.y.is_finite());
        assert_eq!(snapped, Point::from((10.0, 119.0)));
    }

    #[test]
    fn empty_rects_are_skipped_and_scaled_region_contains_aligns() {
        let region = [rect(0, 0, 0, 10), rect(100, 100, 50, 50)];
        // Empty rect at (0,0) must not trap a point nearer to (0,0) than (100,100).
        assert_eq!(
            confine(&region, (5.0, 5.0).into()),
            Some(Point::from((100.0, 100.0)))
        );
        assert_eq!(confine(&[rect(0, 0, 0, 0)], (5.0, 5.0).into()), None);

        // At scale 0.5 from origin (100, 100), region [0..200, 0..100) covers
        // [100..200, 100..150) on screen.
        let scaled = [rect(0, 0, 200, 100)];
        assert!(region_contains(
            &scaled,
            (100.0, 100.0).into(),
            0.5,
            (199.5, 149.5).into()
        ));
        assert!(!region_contains(
            &scaled,
            (100.0, 100.0).into(),
            0.5,
            (200.0, 125.0).into()
        ));
    }
}
