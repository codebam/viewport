// SPDX-License-Identifier: GPL-3.0-or-later
//
// What happens when the shell stops answering. Ports src/watchdog.c.
//
// The entire layout lives in a web page. That is the point of this compositor,
// and it is also its one structural risk: a JavaScript error, a page that
// fails to load, a shell served from a machine that has gone away — any of
// them and no window is ever placed. Windows stay hidden, nothing recovers,
// and the session looks like a black screen with a working keyboard.
//
// So placement is watched. A window that maps and is not given a rectangle
// within a couple of seconds is laid out here instead, by a deliberately
// stupid tiler: every visible window gets an equal column. It is not a layout
// anyone would want, and it is not meant to be — it exists so that a broken
// shell leaves a usable desktop rather than an unusable one, long enough to
// open a terminal and fix it.
//
// The moment the shell does answer, the watchdog is disarmed and never fires
// again for that window, so a shell that is merely slow to start costs
// nothing.
//
// Which is why the arming matters as much as the layout. The deadline is a
// guess about a page that has not answered yet, and every way that guess can
// be wrong is an ordering question: a reload replaces the page the deadline
// was armed for, a window that maps while the session is quitting arms a
// deadline nothing will ever answer, and a second window mapping is not a
// second clock. A deadline that runs out of date does not fail quietly — it
// reconfigures every window it thinks the shell abandoned, which on a healthy
// session is a desktop rearranged for no reason, and during a quit it is a
// configure sent to a client whose shell is being stopped.
//
// So the deadline carries the arming it was queued under, and only the live
// arming may fire. [`Watchdog`] is that bookkeeping, kept apart from the event
// loop so the orderings can be pinned by tests rather than discovered on a
// desktop.

use std::time::Duration;

/// Long enough that a shell fetching over the network is not cut off, short
/// enough that a broken one is not left on screen doing nothing.
pub const TIMEOUT: Duration = Duration::from_millis(2500);

/// One window in the fallback layout: which view, and the rectangle it gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub id: u32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Equal columns across `area`, in the order the windows were announced.
///
/// Deliberately ignores workspaces, the tiling tree and everything else the
/// shell owns: none of that is trustworthy here, because the thing that
/// maintains it is what stopped answering.
pub fn columns(ids: &[u32], area: (i32, i32, i32, i32)) -> Vec<Placement> {
    let (x, y, width, height) = area;
    if width <= 0 || height <= 0 || ids.is_empty() {
        return Vec::new();
    }

    let each = width / ids.len() as i32;
    if each <= 0 {
        // More windows than pixels. Placing them at zero width would hide
        // every one of them, which is the situation this exists to avoid.
        return Vec::new();
    }

    ids.iter()
        .enumerate()
        .map(|(index, id)| Placement {
            id: *id,
            x: x + index as i32 * each,
            y,
            width: each,
            height,
        })
        .collect()
}

/// Whether the shell still owes this window a rectangle.
///
/// The rescue is for windows the shell has abandoned, and the one thing that
/// tells an abandoned window from a slow one is whether a `view.layout` ever
/// arrived for it. So a placed window is never part of a rescue, even when the
/// rescue was triggered by a window beside it: one window mapping into a page
/// that is busy is not evidence that the layout it already gave the others is
/// wrong, and the whole-desktop rebuild that ignored this rearranged a healthy
/// session's windows whenever a single window was slow.
pub fn owed(mapped: bool, visible: bool, placed: bool) -> bool {
    mapped && visible && !placed
}

/// The session's placement deadline: which windows it is waiting on, and
/// whether it is still allowed to act.
///
/// One for the session rather than one per window, because the question is
/// about the page and not the window: a page that is booting fails to place
/// all of them, and ten clocks for ten windows is ten chances to fire the same
/// rescue. [`Self::arm`] is therefore a replace, not a push.
///
/// The [`Self::epoch`] is what a queued deadline carries back. A timer cannot
/// be un-queued once handed to the event loop, so the arming is identified
/// instead: anything queued under an older arming finds itself stale and does
/// nothing. That covers both the deadline a reload left behind and the one a
/// quit left behind, without either path having to reach into the loop.
#[derive(Debug, Default)]
pub struct Watchdog {
    /// The live arming. Bumped by every arm and by shutdown, so a deadline
    /// queued under an earlier one can tell it is no longer the one that
    /// speaks for this session.
    epoch: u64,
    /// The windows the live arming is waiting on. Empty while nothing is owed.
    waiting: Vec<u32>,
    /// Set once the session has begun to go away. Nothing arms afterwards and
    /// no deadline fires.
    shutting_down: bool,
}

impl Watchdog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start the clock for `waiting`, replacing whatever was being watched.
    ///
    /// Returns the epoch the deadline must carry back to [`Self::fire`], or
    /// `None` when there is nothing left to watch. Both `None` cases supersede
    /// the arming that was running, which is the point: a reload that finds
    /// every window placed has still made the previous page's deadline stale.
    pub fn arm(&mut self, waiting: Vec<u32>) -> Option<u64> {
        self.epoch = self.epoch.wrapping_add(1);
        self.waiting = waiting;
        if self.shutting_down || self.waiting.is_empty() {
            return None;
        }
        Some(self.epoch)
    }

    /// Stop for good: the session is going away.
    ///
    /// Called before the shell processes are stopped, because what a live
    /// deadline does on expiry is reconfigure clients and tell a shell about
    /// it. A shell on its way out must not be handed a layout request, and a
    /// quit that takes a slow second — a stopping shell, a mode set back, a
    /// display re-enabled — is exactly when the clock would otherwise run out.
    pub fn shutdown(&mut self) {
        self.shutting_down = true;
        self.epoch = self.epoch.wrapping_add(1);
        self.waiting.clear();
    }

    /// Whether `epoch` is the live arming, without spending it.
    ///
    /// [`Self::fire`] is the spending check — it consumes the arming on
    /// success, which is exactly what the locked path must not do. The lock
    /// branch in `watchdog_fire` needs the same verdict without the spend:
    /// only the live deadline may re-arm itself, or a stale timer firing
    /// behind the lock would supersede the live arming and push the
    /// post-unlock rescue out by a full timeout per stale fire.
    pub fn is_live(&self, epoch: u64) -> bool {
        !self.shutting_down && epoch == self.epoch && !self.waiting.is_empty()
    }

    /// The deadline armed as `epoch` came due.
    ///
    /// Returns the windows still owed a rectangle, or `None` when this deadline
    /// is not the live one — superseded, already fired, or the session is going
    /// away. One-shot: a returned set consumes the arming, so the same deadline
    /// cannot lay the desktop out twice.
    pub fn fire(&mut self, epoch: u64) -> Option<Vec<u32>> {
        if !self.is_live(epoch) {
            return None;
        }
        self.epoch = self.epoch.wrapping_add(1);
        Some(std::mem::take(&mut self.waiting))
    }
}

#[cfg(test)]
impl Watchdog {
    /// The deadline the live arming carries, if the shell still owes
    /// something.
    ///
    /// Test-only: the event loop gets this from [`Watchdog::arm`] and never
    /// reads it back. A test needs it to hand a deadline to the fire path
    /// without waiting out [`TIMEOUT`], which is the only way to pin what a
    /// lock screen does to an arming.
    pub fn pending(&self) -> Option<u64> {
        self.is_live(self.epoch).then_some(self.epoch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The deadline an arm should have produced, or a clear failure.
    fn armed(watchdog: &mut Watchdog, waiting: Vec<u32>) -> u64 {
        watchdog
            .arm(waiting)
            .expect("windows the shell has not placed are worth watching")
    }

    #[test]
    fn windows_get_equal_columns() {
        let placed = columns(&[1, 2, 3], (0, 0, 900, 600));
        assert_eq!(
            placed,
            vec![
                Placement {
                    id: 1,
                    x: 0,
                    y: 0,
                    width: 300,
                    height: 600
                },
                Placement {
                    id: 2,
                    x: 300,
                    y: 0,
                    width: 300,
                    height: 600
                },
                Placement {
                    id: 3,
                    x: 600,
                    y: 0,
                    width: 300,
                    height: 600
                },
            ]
        );
    }

    #[test]
    fn the_layout_starts_at_the_area_origin() {
        // The area is the output layout, which need not start at zero — a
        // second monitor placed left of the first has a negative x.
        let placed = columns(&[1, 2], (-2560, 0, 5120, 1440));
        assert_eq!(placed[0].x, -2560);
        assert_eq!(placed[1].x, 0);
    }

    #[test]
    fn nothing_to_place_is_not_a_layout() {
        assert!(columns(&[], (0, 0, 1920, 1080)).is_empty());
        // An output with no size yet, which is what the very first frame sees.
        assert!(columns(&[1], (0, 0, 0, 0)).is_empty());
    }

    #[test]
    fn more_windows_than_pixels_places_none() {
        // Rather than giving every window a zero-width rectangle, which hides
        // all of them — the exact outcome this is here to prevent.
        assert!(columns(&(0..2000u32).collect::<Vec<_>>(), (0, 0, 100, 100)).is_empty());
    }

    #[test]
    fn a_placed_window_is_never_part_of_a_rescue() {
        // The window that triggered the deadline is owed a rectangle; the ones
        // the shell has already laid out are not, however slow the page was
        // about the newest one.
        assert!(owed(true, true, false));
        assert!(!owed(true, true, true));
        // A window nobody can see, or one that never mapped, has no rectangle
        // to be owed and must not be given one by a rescue.
        assert!(!owed(true, false, false));
        assert!(!owed(false, true, false));
    }

    #[test]
    fn a_deadline_armed_before_a_clean_exit_never_fires() {
        let mut watchdog = Watchdog::new();
        let deadline = armed(&mut watchdog, vec![7]);

        // The quit: the loop has stopped and the shell processes are about to
        // be stopped. Anything the deadline would do now — reconfigure the
        // client, notify the shell — lands on a session that is leaving.
        watchdog.shutdown();

        assert_eq!(
            watchdog.fire(deadline),
            None,
            "a deadline armed before the quit must not lay windows out during it"
        );
    }

    #[test]
    fn a_slow_shutdown_does_not_trip_the_watchdog() {
        let mut watchdog = Watchdog::new();
        let deadline = armed(&mut watchdog, vec![7]);
        watchdog.shutdown();

        // A quit can outlast the timeout — a shell that ignores its socket
        // closing, a display mode put back, a GPU released slowly. A window
        // that maps while that is happening must not start a clock either:
        // nothing is ever going to answer it.
        assert_eq!(
            watchdog.arm(vec![8]),
            None,
            "the quit is not a window that can be rescued"
        );
        assert_eq!(
            watchdog.fire(deadline),
            None,
            "and the deadline that was already due stays silent"
        );
    }

    #[test]
    fn a_reload_rearms_for_the_new_page() {
        let mut watchdog = Watchdog::new();
        let before = armed(&mut watchdog, vec![7]);

        // The page is replaced and the window is still owed a rectangle. The
        // new page gets its own full timeout: the old deadline was a verdict
        // on a page that no longer exists, and it would otherwise run out
        // while the new one is still booting.
        let after = armed(&mut watchdog, vec![7]);
        assert_ne!(before, after, "a reload starts a fresh arming");

        assert_eq!(
            watchdog.fire(before),
            None,
            "the replaced page's deadline must not judge the new one"
        );
        assert_eq!(watchdog.fire(after), Some(vec![7]));
    }

    #[test]
    fn a_reload_that_finds_every_window_placed_disarms() {
        let mut watchdog = Watchdog::new();
        let before = armed(&mut watchdog, vec![7]);

        // The new page placed everything before the reload returned, so there
        // is nothing to watch — and the deadline left over from the old page
        // is still superseded rather than left to fire.
        assert_eq!(watchdog.arm(Vec::new()), None);
        assert_eq!(watchdog.fire(before), None);
    }

    #[test]
    fn a_second_arm_replaces_rather_than_duplicates() {
        let mut watchdog = Watchdog::new();
        let first = armed(&mut watchdog, vec![1]);

        // A second window maps while the first is still waiting. The session
        // has one clock, and it speaks for both windows — not a second clock
        // for the second window and the first one left to fire on its own.
        let second = armed(&mut watchdog, vec![1, 2]);
        assert_ne!(first, second);

        assert_eq!(
            watchdog.fire(first),
            None,
            "the replaced arming is not a second chance at the same rescue"
        );
        assert_eq!(
            watchdog.fire(second),
            Some(vec![1, 2]),
            "the live arming carries every window still owed a rectangle"
        );
        assert_eq!(
            watchdog.fire(second),
            None,
            "one-shot: the same deadline cannot lay the desktop out twice"
        );
    }

    #[test]
    fn an_arm_with_nothing_to_watch_never_fires() {
        let mut watchdog = Watchdog::new();
        let deadline = armed(&mut watchdog, vec![1]);
        assert!(deadline > 0);

        // Only the already-placed windows are left, so the next arming has
        // nothing to watch and produces no deadline at all.
        assert_eq!(watchdog.arm(Vec::new()), None);
        assert_eq!(watchdog.fire(deadline), None);
        assert_eq!(watchdog.fire(0), None);
    }
}
