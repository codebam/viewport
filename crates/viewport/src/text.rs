// SPDX-License-Identifier: GPL-3.0-or-later
//
// Bounding untrusted text without cutting a character in half, and putting the
// text input's popup where the text is.

use smithay::utils::{Logical, Point, Rectangle, Size};

/// A UTF-8-safe prefix of `text` no longer than `max` bytes.
///
/// Every D-Bus client is untrusted input: a string it hands over can be as
/// large as the bus allows, and storing or re-sending it unmodified is how one
/// application grows the compositor. Cutting on a byte offset that can fall
/// inside a character is worse than the oversized string: what comes out is
/// not text the shell can parse.
pub(crate) fn truncate(text: &str, max: usize, what: &str) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    tracing::debug!("{what} truncated from {} to {end} bytes", text.len());
    text[..end].to_owned()
}

/// Where a text input's popup goes, in the output's own coordinates.
///
/// An input method's candidate list is not an `xdg_popup`: it has no
/// positioner to slide or flip it and no anchor rectangle the client picked.
/// The protocol hands the compositor a caret — `zwp_input_popup_surface_v2`'s
/// `text_input_rectangle` — plus a surface for the list, and where that
/// surface ends up is the compositor's decision. Smithay's generic popup
/// arithmetic is not a decision: it reports the caret as the popup's offset
/// and the popup's own geometry as the caret again, so the two cancel and
/// every candidate list is drawn at the corner of the window it belongs to. A
/// window in the bottom-right of the screen then has its candidates drawn off
/// the screen — the text being composed is the one place the popup is not.
///
/// This is the placement that replaces it, pure arithmetic over three
/// rectangles so the edges can be tested without a compositor:
///
/// - `output` is the screen, in the same space `caret` is stated in;
/// - `caret` is the text cursor's rectangle, which a client may put anywhere,
///   including outside the surface it is typing into;
/// - `popup` is the popup surface's own size, which may be zero for a frame in
///   which the input method has not painted yet.
///
/// The answer is the popup's top-left: below the caret when it fits there,
/// above it when it does not, slid back inside the output in both axes, and
/// never outside it. A popup larger than the output is pinned to the output's
/// own top-left corner rather than parked at a negative offset — a list taller
/// than the screen is a list whose first candidates should still be readable.
pub(crate) fn text_input_popup_origin(
    output: Rectangle<i32, Logical>,
    caret: Rectangle<i32, Logical>,
    popup: Size<i32, Logical>,
) -> Point<i32, Logical> {
    // Everything is i64 inside: the caret is a client's number and the output
    // is the shell's, and `i32::MIN` minus a width is not a coordinate.
    let left = i64::from(output.loc.x);
    let top = i64::from(output.loc.y);
    let width = i64::from(output.size.w).max(0);
    let height = i64::from(output.size.h).max(0);
    // An output with no area has no inside to clamp into. Answering its own
    // origin keeps the caller's rectangle the rectangle it asked about
    // instead of inventing a screen.
    if width == 0 || height == 0 {
        return output.loc;
    }

    // A caret outside the surface it belongs to is a client stating where its
    // text is with a coordinate only that client can interpret. Holding the
    // anchor inside the screen keeps the answer usable; past the edge it
    // would otherwise slide back in from the opposite side, which puts the
    // list at the far end of the monitor from the text.
    let caret_x = i64::from(caret.loc.x).clamp(left, left + width - 1);
    let caret_y = i64::from(caret.loc.y).clamp(top, top + height - 1);
    let caret_height = i64::from(caret.size.h).max(0);
    let popup_width = i64::from(popup.w).max(0);
    let popup_height = i64::from(popup.h).max(0);

    // Horizontal: the caret's left edge, then left until the popup fits —
    // the order a positioner's `slide_x` uses. A popup wider than the screen
    // starts at the left edge, because the last of it being cut off is the
    // half with the end of the list in it anyway.
    let x = if popup_width >= width {
        left
    } else {
        caret_x.min(left + width - popup_width)
    };

    // Vertical: under the text when there is room, above it when there is
    // not. That flip is what a positioner's `flip_y` does, and it is the
    // difference between a list that covers the line being typed and one that
    // runs off the bottom of the screen. A popup taller than the screen has
    // nowhere to flip to; it is held at the top.
    let y = if popup_height >= height {
        top
    } else {
        let below = caret_y + caret_height;
        let above = caret_y - popup_height;
        let last = top + height - popup_height;
        (if below <= last { below } else { above }).clamp(top, last)
    };

    let clamp = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    Point::from((clamp(x), clamp(y)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn caret(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    /// The popup is inside the screen, whatever the caret and popup sizes do.
    fn assert_inside(
        output: Rectangle<i32, Logical>,
        popup: Size<i32, Logical>,
        at: Point<i32, Logical>,
    ) {
        let right = output.loc.x.saturating_add(output.size.w);
        let bottom = output.loc.y.saturating_add(output.size.h);
        assert!(
            at.x >= output.loc.x
                && at.y >= output.loc.y
                && at.x.saturating_add(popup.w.max(0)) <= right
                && at.y.saturating_add(popup.h.max(0)) <= bottom,
            "popup at {at:?} size {popup:?} is not inside {output:?}"
        );
    }

    #[test]
    fn truncation_never_splits_a_character() {
        // `é` is two bytes; a two-byte cut through it would hand the shell a
        // `String` that is not one.
        assert_eq!(truncate("aé", 2, "test"), "a");
        assert_eq!(truncate("aé", 3, "test"), "aé");
        assert_eq!(truncate("short", 64, "test"), "short");
    }

    /// The ordinary case: the list opens under the line being typed, at the
    /// caret's left edge, rather than at the window's corner.
    #[test]
    fn text_input_popup_hangs_below_the_caret() {
        let screen = output(0, 0, 1920, 1080);
        let cursor = caret(400, 300, 6, 24);
        let popup: Size<i32, Logical> = (300, 200).into();

        let at = text_input_popup_origin(screen, cursor, popup);

        assert_eq!(at, (400, 324).into(), "below the caret, at its left edge");
        assert_inside(screen, popup, at);
    }

    /// Each screen edge in turn. The right and bottom edges are the ones the
    /// arithmetic gets wrong when it only clamps the caret and not the popup:
    /// the caret is inside, the list is not.
    #[test]
    fn text_input_popup_stays_inside_at_each_edge() {
        let screen = output(0, 0, 1920, 1080);
        let popup: Size<i32, Logical> = (300, 200).into();

        // Top-left: no room above, no room left — opens down and right.
        assert_inside(
            screen,
            popup,
            text_input_popup_origin(screen, caret(0, 0, 4, 20), popup),
        );
        // Bottom-right: the case that used to be drawn off-screen.
        assert_inside(
            screen,
            popup,
            text_input_popup_origin(screen, caret(1914, 1074, 4, 20), popup),
        );
        // Right edge, middle: slid left until it fits.
        let at = text_input_popup_origin(screen, caret(1910, 500, 4, 20), popup);
        assert_inside(screen, popup, at);
        assert_eq!(at.x, 1920 - 300, "held to the right edge, not cut off");
        // Bottom edge, middle: flipped above the caret.
        let at = text_input_popup_origin(screen, caret(500, 1070, 4, 8), popup);
        assert_inside(screen, popup, at);
        assert!(at.y + 200 <= 1070, "above the caret, not over it");
    }

    /// A caret with no room under it is not moved; the list goes above it.
    /// This is the difference between a candidate list and a list covering the
    /// text being composed.
    #[test]
    fn text_input_popup_flips_above_a_caret_at_the_bottom() {
        let screen = output(0, 0, 1920, 1080);
        let popup: Size<i32, Logical> = (200, 160).into();
        let cursor = caret(800, 1040, 6, 24);

        let at = text_input_popup_origin(screen, cursor, popup);

        assert_eq!(at, (800, 1040 - 160).into());
        assert_inside(screen, popup, at);
    }

    /// A rotated output is a screen that is taller than it is wide. The
    /// placement reads the output's logical rectangle and nothing about its
    /// orientation, so the edges that matter are the tall ones — the bottom,
    /// where the flip is, and the right, which is 1080 wide here and not 1920.
    #[test]
    fn text_input_popup_fits_a_rotated_output() {
        let screen = output(1920, 0, 1080, 1920);
        let popup: Size<i32, Logical> = (300, 200).into();

        // Near the bottom of the portrait screen: flips up and stays inside,
        // and the screen it is held to is the one starting at x = 1920.
        let at = text_input_popup_origin(screen, caret(2790, 1900, 4, 20), popup);
        assert_inside(screen, popup, at);
        assert_eq!(
            at.x,
            1920 + 1080 - 300,
            "held to the portrait screen's edge"
        );

        // Near the right edge, high up: slid back in without touching the
        // monitor to its left.
        let at = text_input_popup_origin(screen, caret(2790, 100, 4, 20), popup);
        assert_inside(screen, popup, at);
        assert_eq!(at.y, 120, "still below the caret");
    }

    /// A zero-size popup is the frame between the input method being told
    /// where the caret is and its buffer arriving. It must not panic and must
    /// not produce a coordinate outside the screen. (A negative size cannot be
    /// expressed at all — `Size` asserts — so there is nothing to test there.)
    #[test]
    fn text_input_popup_handles_a_zero_size_popup() {
        let screen = output(0, 0, 1920, 1080);

        for size in [(0, 0), (0, 40), (40, 0)] {
            let popup: Size<i32, Logical> = size.into();
            let at = text_input_popup_origin(screen, caret(1918, 1078, 2, 2), popup);
            assert_inside(screen, popup, at);
        }
    }

    /// The caret is client input: `text_input_rectangle` is a pair of numbers
    /// from an application, not a point the compositor chose, and one that
    /// lands outside its own surface is normal for a scrolled text field.
    #[test]
    fn text_input_popup_clamps_a_caret_outside_the_surface() {
        let screen = output(0, 0, 1920, 1080);
        let popup: Size<i32, Logical> = (300, 200).into();

        let above_left = text_input_popup_origin(screen, caret(-5000, -5000, 6, 24), popup);
        assert_inside(screen, popup, above_left);

        let below_right = text_input_popup_origin(screen, caret(9000, 9000, 6, 24), popup);
        assert_inside(screen, popup, below_right);
        assert_eq!(
            below_right.x,
            1920 - 300,
            "clamped to the screen's edge, not mirrored off it"
        );
    }

    /// A list larger than the screen has nowhere to go: it is pinned to the
    /// top-left corner so the first candidates are the ones on screen.
    #[test]
    fn text_input_popup_pins_an_oversized_popup_to_the_corner() {
        let screen = output(0, 0, 1920, 1080);
        let popup: Size<i32, Logical> = (3000, 2000).into();

        let at = text_input_popup_origin(screen, caret(900, 500, 6, 24), popup);

        assert_eq!(at, (0, 0).into());
    }

    /// And the coordinates themselves: an output at one end of `i32` and a
    /// caret at the other must not wrap the subtraction into the middle of the
    /// screen, where the list would be drawn over an unrelated window.
    #[test]
    fn text_input_popup_saturates_extreme_coordinates() {
        let screen = output(i32::MAX - 500, i32::MAX - 500, 500, 500);
        let popup: Size<i32, Logical> = (100, 100).into();

        let far = text_input_popup_origin(screen, caret(i32::MIN, i32::MIN, 6, 24), popup);
        assert_inside(screen, popup, far);

        let near = text_input_popup_origin(
            output(i32::MIN, i32::MIN, 500, 500),
            caret(i32::MAX, i32::MAX, 6, 24),
            popup,
        );
        assert_inside(output(i32::MIN, i32::MIN, 500, 500), popup, near);

        // An empty output answers its own origin rather than dividing the
        // screen it does not have.
        let empty = output(100, 200, 0, 0);
        assert_eq!(
            text_input_popup_origin(empty, caret(0, 0, 1, 1), popup),
            (100, 200).into()
        );
    }
}
