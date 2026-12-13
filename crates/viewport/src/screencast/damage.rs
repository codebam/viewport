// SPDX-License-Identifier: GPL-3.0-or-later
//
// What changed in a frame, said in the frame's own metadata.
//
// A consumer of a screen share does not have to import every pixel of every
// frame: the SPA buffer carries an array of rectangles beside the picture, and
// a recorder or a remote desktop that reads it repaints only those. Nothing
// about the wire changes for a consumer that ignores the array, which is why
// saying it costs one small block of memory per buffer and nothing else.
//
// This is the part that decides what the array says. Rectangles are clamped to
// the frame, consecutive ones are merged into as few as they can be, and the
// whole frame is named whenever there is nothing better to say — because a
// hint a consumer cannot act on is worse than none: a share that understates
// its damage shows a picture with pieces of the last frame still in it.

use pipewire::spa;
use smithay::utils::{Physical, Rectangle, Size};

/// The most regions a hint carries.
///
/// The array is a fixed slot in the buffer, sized when the format is agreed, so
/// the count is a property of the interface rather than of any one frame. It is
/// also the point where regions have stopped being separate things: past it the
/// frame is described as a whole instead, which is cheaper to read and no less
/// true.
pub const MAX_REGIONS: usize = 16;

/// What one frame's damage hint says.
///
/// `damaged` is what the frame's producer knows changed, in the frame's own
/// physical coordinates; an empty slice means it knows nothing, which is the
/// ordinary case here — see [`crate::screencast::stream`] for why the
/// compositor composites each cast frame whole.
///
/// The answer is never empty when the frame has pixels: no regions and too many
/// regions both become the whole frame.
pub fn regions(
    size: Size<i32, Physical>,
    damaged: &[Rectangle<i32, Physical>],
) -> Vec<Rectangle<i32, Physical>> {
    let frame = Rectangle::from_size(size);
    if frame.is_empty() {
        // A frame with no pixels has nothing to damage, and naming a region of
        // it would be a consumer reading memory that is not there.
        return Vec::new();
    }

    let mut merged: Vec<_> = damaged
        .iter()
        .filter_map(|region| clamped(*region, frame))
        .collect();
    // In a fixed order, because the merge below is a bounding box: the same set
    // of rectangles merged in a different order can come out as a different
    // shape, and a hint that changed shape between two identical frames would
    // be a consumer repainting for nothing.
    merged.sort_by_key(|region| (region.loc.y, region.loc.x, region.size.h, region.size.w));
    merge_touching(&mut merged);

    // Nothing named, or more separate pieces than the array can hold: the whole
    // frame. An empty hint is not "nothing changed" — a frame is only sent when
    // there is something to see — so it means "nobody can say", and the only
    // safe answer to that is all of it.
    if merged.is_empty() || merged.len() > MAX_REGIONS {
        return vec![frame];
    }
    merged
}

/// Write the hint into the array the consumer reads it from.
///
/// The whole array is written every time, not only the entries that are used:
/// the region after the last one has to be empty, because that is what ends the
/// list — and a slot left over from a frame that damaged more would otherwise
/// be read as damage that is not there.
pub fn fill(
    entries: &mut [spa::sys::spa_meta_region],
    size: Size<i32, Physical>,
    damaged: &[Rectangle<i32, Physical>],
) {
    let hinted = regions(size, damaged);
    for (at, entry) in entries.iter_mut().enumerate() {
        *entry = match hinted.get(at) {
            Some(region) => {
                let (width, height) = (region.size.w.max(0) as u32, region.size.h.max(0) as u32);
                spa::sys::spa_meta_region {
                    region: spa::sys::spa_region {
                        position: spa::sys::spa_point {
                            x: region.loc.x,
                            y: region.loc.y,
                        },
                        size: spa::sys::spa_rectangle { width, height },
                    },
                }
            }
            // An empty region, which is how the array says it has ended.
            None => empty(),
        };
    }
}

/// An entry that marks the end of the list.
fn empty() -> spa::sys::spa_meta_region {
    spa::sys::spa_meta_region {
        region: spa::sys::spa_region {
            position: spa::sys::spa_point { x: 0, y: 0 },
            size: spa::sys::spa_rectangle {
                width: 0,
                height: 0,
            },
        },
    }
}

/// The part of `region` that is on the frame, if any of it is.
///
/// A window dragged half off its output is damaged on the half that is still
/// there, and a region wholly off it damages nothing.
fn clamped(
    region: Rectangle<i32, Physical>,
    frame: Rectangle<i32, Physical>,
) -> Option<Rectangle<i32, Physical>> {
    let region = region.intersection(frame)?;
    (!region.is_empty()).then_some(region)
}

/// Merge every pair of rectangles that touch or overlap, in place.
///
/// Touching counts, not only overlapping: two halves of one dirty strip drawn
/// as one rectangle is one region the consumer repaints, and as two it is the
/// same work described twice. Merging replaces the pair with their bounding
/// box, which can also swallow a rectangle neither of them touched — a corner
/// between them — and overstating damage is the harmless direction.
fn merge_touching(regions: &mut Vec<Rectangle<i32, Physical>>) {
    let mut at = 0;
    while at < regions.len() {
        let mut other = at + 1;
        while other < regions.len() {
            if regions[at].overlaps_or_touches(regions[other]) {
                regions[at] = regions[at].merge(regions[other]);
                regions.remove(other);
            } else {
                other += 1;
            }
        }
        at += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size() -> Size<i32, Physical> {
        (1920, 1080).into()
    }

    fn at(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Physical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    fn full() -> Rectangle<i32, Physical> {
        Rectangle::from_size(size())
    }

    /// Nothing named is the ordinary case rather than an error: the compositor
    /// composites each cast frame whole and can only say so. A consumer told
    /// nothing would have to assume every pixel anyway, and one told "nothing
    /// changed" would keep the last frame — a share that freezes on the first
    /// picture.
    #[test]
    fn nothing_named_sends_the_whole_frame() {
        assert_eq!(regions(size(), &[]), vec![full()]);
    }

    /// Two halves of one dirty strip are one rectangle, not two: the same
    /// pixels described twice is what makes a hint larger than the array it
    /// has to fit in.
    #[test]
    fn touching_regions_are_merged() {
        let merged = regions(size(), &[at(0, 0, 10, 10), at(10, 0, 10, 10)]);
        assert_eq!(merged, vec![at(0, 0, 20, 10)]);
    }

    /// Overlapping ones too, and the answer is the box around them.
    #[test]
    fn overlapping_regions_are_merged() {
        let merged = regions(size(), &[at(0, 0, 20, 20), at(10, 10, 20, 20)]);
        assert_eq!(merged, vec![at(0, 0, 30, 30)]);
    }

    /// A run of them collapses all the way, which is what keeps a drag across
    /// the screen from filling the array with the pieces of one strip.
    #[test]
    fn a_chain_of_touching_regions_becomes_one() {
        let merged = regions(
            size(),
            &[at(0, 0, 10, 10), at(10, 0, 10, 10), at(20, 0, 10, 10)],
        );
        assert_eq!(merged, vec![at(0, 0, 30, 10)]);
    }

    /// And regions that are nowhere near each other stay apart. A hint that
    /// merged them would name everything between them as damaged.
    #[test]
    fn separate_regions_stay_separate() {
        let damaged = [at(0, 0, 10, 10), at(500, 500, 10, 10)];
        assert_eq!(regions(size(), &damaged), damaged);
    }

    /// Two rectangles that meet only at a corner are merged, because their
    /// bounding box costs one entry instead of two and overstating damage is
    /// the direction that cannot show a stale picture.
    #[test]
    fn regions_meeting_at_a_corner_are_merged() {
        let merged = regions(size(), &[at(0, 0, 10, 10), at(10, 10, 10, 10)]);
        assert_eq!(merged, vec![at(0, 0, 20, 20)]);
    }

    /// More separate pieces than the array holds says the whole frame: the
    /// alternative is dropping the ones that did not fit, which is a consumer
    /// that never hears about part of the damage.
    #[test]
    fn more_regions_than_the_array_holds_says_everything() {
        let many: Vec<_> = (0..=MAX_REGIONS as i32)
            .map(|at| self::at(at * 100, 0, 10, 10))
            .collect();
        assert!(many.len() > MAX_REGIONS);
        assert_eq!(regions(size(), &many), vec![full()]);

        // Exactly as many as fit is still a hint, not a fallback.
        let fits: Vec<_> = (0..MAX_REGIONS as i32)
            .map(|at| self::at(at * 100, 0, 10, 10))
            .collect();
        assert_eq!(regions(size(), &fits), fits);
    }

    /// A region is held to the frame. A window dragged off the edge damages the
    /// part still on it, and one dragged off entirely damages nothing — which
    /// leaves nothing to say, and so falls back to the whole frame.
    #[test]
    fn a_region_is_clamped_to_the_frame() {
        assert_eq!(regions(size(), &[at(-5, -5, 10, 10)]), vec![at(0, 0, 5, 5)]);
        assert_eq!(
            regions(size(), &[at(1910, 1070, 100, 100)]),
            vec![at(1910, 1070, 10, 10)]
        );
        assert_eq!(regions(size(), &[at(5000, 5000, 10, 10)]), vec![full()]);
    }

    /// A frame that is its own damage is one region, not a fallback: this is
    /// the case the fallback produces, and it has to fit the array.
    #[test]
    fn the_whole_frame_is_one_region() {
        assert_eq!(regions(size(), &[full()]), vec![full()]);
    }

    /// The array ends where the hint does. A consumer reads entries until it
    /// finds an empty one, so a slot left from an earlier, larger hint would be
    /// read as damage — and it would be damage of the frame before last.
    #[test]
    fn the_array_is_terminated_and_the_rest_of_it_cleared() {
        let mut entries = [empty(); MAX_REGIONS];
        fill(
            &mut entries,
            size(),
            &[at(0, 0, 10, 10), at(500, 500, 10, 10)],
        );

        assert_eq!(
            entries[0].region,
            spa::sys::spa_region {
                position: spa::sys::spa_point { x: 0, y: 0 },
                size: spa::sys::spa_rectangle {
                    width: 10,
                    height: 10
                },
            }
        );
        assert_eq!(
            entries[1].region.position,
            spa::sys::spa_point { x: 500, y: 500 }
        );
        for leftover in &entries[2..] {
            assert_eq!(
                leftover.region.size.width, 0,
                "a stale region is still read"
            );
            assert_eq!(leftover.region.size.height, 0);
        }

        // Cleared between frames, which is the case the stale-entry rule is
        // for: this one names a single region after one that named two.
        fill(&mut entries, size(), &[at(0, 0, 10, 10)]);
        assert_eq!(entries[1].region.size.width, 0);
        assert_eq!(entries[1].region.size.height, 0);
    }

    /// And the fallback reaches the array as one entry for the whole frame.
    #[test]
    fn the_fallback_reaches_the_array_as_the_whole_frame() {
        let mut entries = [empty(); MAX_REGIONS];
        fill(&mut entries, size(), &[]);

        assert_eq!(
            entries[0].region,
            spa::sys::spa_region {
                position: spa::sys::spa_point { x: 0, y: 0 },
                size: spa::sys::spa_rectangle {
                    width: 1920,
                    height: 1080
                },
            }
        );
        assert_eq!(entries[1].region.size.width, 0);
    }

    /// A frame with no pixels has nothing to damage, and saying "the whole of
    /// nothing" would be a region of zero size that a consumer skips anyway.
    #[test]
    fn an_empty_frame_says_nothing() {
        assert!(regions((0, 0).into(), &[]).is_empty());
        assert!(regions((0, 0).into(), &[at(0, 0, 10, 10)]).is_empty());
    }
}
