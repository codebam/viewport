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

/// Whether a remembered confinement is still anchored where it was resolved.
///
/// A confinement's rectangles are surface-local, so they travel with the
/// window; the layout origin they were resolved against does not. The
/// compositor remembers the last resolved region to bridge the few
/// milliseconds in which Xwayland destroys and rebuilds its grab mirror, and
/// during that window it holds the pointer inside the remembered region.
///
/// The trap this exists for: a lock holds the pointer still, the window is
/// moved out from under it (a relayout, a monitor unplug, the shell's own
/// stacking), and the constraint is then ended. The remembered region still
/// contains the pointer — it is the region's own old position, after all — so
/// asking only "is the pointer inside?" keeps the cursor pinned to a box the
/// window has already left, with no chord that gives it back. Comparing the
/// window's place in the space drops the memory the moment it stops
/// describing where the window is; the client's own live constraint, if it
/// still exists, resolves afresh on the next motion at its new origin.
///
/// `None` on either side is not-anchored: a region resolved for a surface
/// that is not in the space has no window to follow, and one whose window has
/// gone has nothing left to confine to.
pub fn still_anchored(
    remembered: Option<Point<i32, Logical>>,
    current: Option<Point<i32, Logical>>,
) -> bool {
    match (remembered, current) {
        (Some(then), Some(now)) => then == now,
        _ => false,
    }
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

/// Pull a point named in layout coordinates back onto the desk.
///
/// A client names a point *in its own surface*, and a surface is not obliged
/// to be entirely on a screen: a window dragged half past the right edge
/// keeps its overhang, and a multi-monitor layout can have a seam two monitors
/// do not meet across. The arithmetic then lands the cursor where nothing is
/// drawn, and it disappears until the mouse is moved again.
///
/// Clamping to the layout slides the point along the edge of the output the
/// pointer is on instead, so the cursor is always left somewhere the user can
/// see and click. It deliberately reuses [`crate::cursor::clamp`], the same
/// rule ordinary motion obeys: if the two disagreed about where the desk ends,
/// an edge would produce one position under the mouse and another under a
/// client-named point.
///
/// Every path that writes a client-supplied point into the seat goes through
/// here — [`clamp_warp`] for `wp-pointer-warp-v1`, and the cursor-position hint
/// handlers for `zwp-pointer-constraints-v1`. A hint that is bounds-checked
/// against its surface is not thereby on the desk, and a cursor parked in an
/// overhang also mis-anchors the next motion's clamp, which reads where the
/// pointer started from.
///
/// Takes an iterator rather than a slice: the hint path runs once per mouse
/// delta while an X11 game holds the pointer, and collecting the geometries
/// would be a heap allocation per event.
///
/// No outputs — a headless or nested run before the first output is mapped —
/// leaves the target alone, because there is no desk to clamp to.
pub fn clamp_desk<I>(
    outputs: I,
    from: Point<f64, Logical>,
    to: Point<f64, Logical>,
) -> Point<f64, Logical>
where
    I: Iterator<Item = Rectangle<i32, Logical>>,
{
    crate::cursor::clamp(outputs, from, to)
}

/// [`clamp_desk`] for a client warp (`wp-pointer-warp-v1`), over a slice.
pub fn clamp_warp(
    outputs: &[Rectangle<i32, Logical>],
    from: Point<f64, Logical>,
    to: Point<f64, Logical>,
) -> Point<f64, Logical> {
    clamp_desk(outputs.iter().copied(), from, to)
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

    #[test]
    fn every_window_edge_clamps() {
        // Confinement is what keeps a game's cursor on its monitor, and the
        // failure is at whichever edge was never exercised — a window whose
        // left and right hold but whose bottom lets the cursor out is a
        // capture that stops working halfway down the screen.
        let window = [rect(100, 300, 100, 100)]; // [100..200) x [300..400)
        let cases: [((f64, f64), (f64, f64)); 8] = [
            ((50.0, 350.0), (100.0, 350.0)),  // left
            ((250.0, 350.0), (199.0, 350.0)), // right
            ((150.0, 250.0), (150.0, 300.0)), // above
            ((150.0, 450.0), (150.0, 399.0)), // below
            ((50.0, 250.0), (100.0, 300.0)),  // near corner, both axes
            ((250.0, 450.0), (199.0, 399.0)), // far corner, both axes
            ((200.0, 350.0), (199.0, 350.0)), // exactly on the far edge
            ((150.0, 400.0), (150.0, 399.0)),
        ];
        for ((x, y), (snapped_x, snapped_y)) in cases {
            let snapped = confine(&window, (x, y).into())
                .unwrap_or_else(|| panic!("({x}, {y}) escaped the window"));
            assert_eq!(
                snapped,
                Point::from((snapped_x, snapped_y)),
                "({x}, {y}) snapped to the wrong edge"
            );
            // The landing spot has to be inside, or the next event clamps
            // again from outside and the cursor shivers along the edge.
            assert!(
                region_contains(&window, (0.0, 0.0).into(), 1.0, snapped),
                "({x}, {y}) landed outside the window"
            );
        }

        // Everything inside, near edges included, is the client's to move.
        for (x, y) in [(100.0, 300.0), (199.9, 399.9), (100.5, 300.5)] {
            assert_eq!(confine(&window, (x, y).into()), None, "({x}, {y})");
        }
    }

    #[test]
    fn a_zero_sized_window_confines_nothing_instead_of_pinning_the_cursor() {
        // A window with no area draws nowhere, so there is no edge to snap to.
        // Snapping to the nearest point of an empty rectangle would strand the
        // cursor on the rectangle's corner — a window the user cannot even see
        // holding the pointer.
        let empty = [rect(400, 300, 0, 0)];
        assert_eq!(confine(&empty, (500.0, 500.0).into()), None);
        assert_eq!(
            confine(&empty, (400.0, 300.0).into()),
            None,
            "not even the empty rectangle's own corner is inside it"
        );
        assert!(!region_contains(
            &empty,
            (0.0, 0.0).into(),
            1.0,
            (400.0, 300.0).into()
        ));

        // Degenerate rectangles a client may legally send: zero width, and a
        // zero-area one beside a real one. Neither may panic the clamp or
        // steal the point from the rectangle that does have area.
        let mixed = [
            rect(400, 300, 0, 60),
            rect(100, 100, 0, 0),
            rect(100, 100, 50, 50),
        ];
        assert_eq!(
            confine(&mixed, (500.0, 500.0).into()),
            Some(Point::from((149.0, 149.0)))
        );
        assert_eq!(
            confine(&mixed, (0.0, 0.0).into()),
            Some(Point::from((100.0, 100.0))),
            "a point with nothing under it snaps to the real rectangle, not the empty ones"
        );
        assert_eq!(
            confine(&mixed, (120.0, 120.0).into()),
            None,
            "inside the real one"
        );
        assert_eq!(
            confine(&[rect(0, 0, 0, 10)], (500.0, 500.0).into()),
            None,
            "a region with no area at all is nothing to confine to"
        );
    }

    #[test]
    fn a_warp_onto_the_desk_is_left_where_the_client_named_it() {
        // Two 1920-wide monitors side by side. A warp on either one is a warp
        // the client is entitled to; crossing the seam is not teleporting.
        let outputs = [rect(0, 0, 1920, 1080), rect(1920, 0, 1920, 1080)];
        let on_first = Point::from((400.0, 300.0));
        assert_eq!(
            clamp_warp(&outputs, (100.0, 100.0).into(), on_first),
            on_first
        );
        let on_second = Point::from((2500.0, 300.0));
        assert_eq!(
            clamp_warp(&outputs, (1900.0, 300.0).into(), on_second),
            on_second
        );
    }

    #[test]
    fn a_window_at_the_far_edge_of_the_coordinate_space_does_not_wrap() {
        // `loc + size` in i32 wraps, and a wrapped far edge lands *behind* the
        // rectangle: the point beyond it reads as inside, so the cursor
        // escapes exactly where the arithmetic broke. Widened on purpose.
        let far = [rect(i32::MAX - 1, i32::MAX - 1, i32::MAX, i32::MAX)];
        let snapped = confine(&far, (0.0, 0.0).into()).expect("clamped");
        assert_eq!(
            snapped,
            Point::from(((i32::MAX - 1) as f64, (i32::MAX - 1) as f64))
        );
        assert!(region_contains(&far, (0.0, 0.0).into(), 1.0, snapped));
        assert!(
            !region_contains(
                &far,
                (0.0, 0.0).into(),
                1.0,
                snapped + Point::from((-1.0, 0.0))
            ),
            "one pixel left of the rectangle is outside it"
        );
    }

    #[test]
    fn a_warp_into_the_seam_between_monitors_stays_on_the_one_the_pointer_is_on() {
        // Monitors that do not touch. x 1920..1930 is on no output, and a
        // surface hung over the edge can name a point there. Honour it as-is
        // and the cursor is teleported off the desk and vanishes.
        let outputs = [rect(0, 0, 1920, 1080), rect(1930, 0, 1920, 1080)];
        assert_eq!(
            clamp_warp(&outputs, (100.0, 500.0).into(), (1925.0, 500.0).into()),
            Point::from((1919.0, 500.0)),
            "from the left monitor it slides back to its right edge"
        );
        assert_eq!(
            clamp_warp(&outputs, (2000.0, 500.0).into(), (1925.0, 500.0).into()),
            Point::from((1930.0, 500.0)),
            "from the right monitor it lands on that monitor's left edge"
        );
    }

    #[test]
    fn a_remembered_confinement_stops_applying_once_its_window_moves() {
        // The stuck cursor, in geometry: a lock (or a confinement) holds the
        // pointer still, the window is moved out from under it, and the
        // constraint then ends. The remembered region still contains the
        // pointer — it is the region's own old position — so asking only "is
        // the pointer inside?" keeps the cursor trapped in a box the window
        // has already left, and nothing on the desk gives it back.
        let region = [rect(0, 0, 400, 300)];
        let was: Point<f64, Logical> = (100.0, 500.0).into();
        let now: Point<f64, Logical> = (100.0, 100.0).into();
        let at: Point<f64, Logical> = (250.0, 600.0).into(); // where the lock left it

        assert!(
            region_contains(&region, was, 1.0, at),
            "still inside the window's old box — this is the trap"
        );
        // What holding the memory now asks: anchored, and inside. It said yes
        // before the window moved and no after, which is the whole fix.
        assert!(
            !(still_anchored(Some((100, 500).into()), Some((100, 100).into()))
                && region_contains(&region, was, 1.0, at))
        );
        assert!(
            !still_anchored(Some((100, 500).into()), Some((100, 100).into())),
            "the window moved, so the memory no longer describes it"
        );
        assert!(
            !still_anchored(Some((100, 500).into()), None),
            "a window that left the space has nothing to confine to"
        );
        assert!(
            still_anchored(Some((100, 500).into()), Some((100, 500).into())),
            "a rebuild in place is what the memory is for"
        );
        assert!(
            !still_anchored(None, Some((100, 500).into())),
            "a region resolved with no window to follow never anchors"
        );

        // Against the window's *new* origin the same point is outside, so a
        // live constraint resolves to nothing and the pointer is free.
        assert!(!region_contains(&region, now, 1.0, at));
    }

    #[test]
    fn a_constraint_destroyed_while_the_pointer_is_outside_releases_it() {
        // A client that ends its constraint mid-capture leaves the pointer
        // wherever it was. Nothing may drag it back to the region's edge: the
        // memory of the region is allowed to hold only while the pointer is
        // still inside it, and with the constraint gone there is no region at
        // all to confine to.
        let region = [rect(0, 0, 100, 100)];
        let outside: Point<f64, Logical> = (400.0, 400.0).into();
        assert!(!region_contains(&region, (0.0, 0.0).into(), 1.0, outside));
        assert_eq!(confine(&[], outside), None);
        // And the border case: a point one pixel past the far edge is outside,
        // which is where escape starts, not inside.
        assert!(!region_contains(
            &region,
            (0.0, 0.0).into(),
            1.0,
            (100.0, 50.0).into()
        ));
        assert_eq!(
            confine(&region, (400.0, 400.0).into()),
            Some(Point::from((99.0, 99.0))),
            "a live region still clamps — only the memory lets go"
        );
    }

    #[test]
    fn a_warp_beside_a_stacked_output_stays_on_the_output_the_pointer_is_on() {
        // A second monitor offset below and to the right: the empty quadrant
        // beside it is inside neither output.
        let outputs = [rect(0, 0, 1920, 1080), rect(1920, 1080, 1920, 1080)];
        assert_eq!(
            clamp_warp(&outputs, (100.0, 100.0).into(), (3000.0, 500.0).into()),
            Point::from((1919.0, 500.0))
        );
    }

    #[test]
    fn a_warp_before_any_output_is_mapped_is_not_moved() {
        // Headless or nested before the first output: there is no desk to
        // clamp against, so the target has to pass through untouched rather
        // than be refused.
        let at = Point::from((5000.0, 5000.0));
        assert_eq!(clamp_warp(&[], (0.0, 0.0).into(), at), at);
    }
}
