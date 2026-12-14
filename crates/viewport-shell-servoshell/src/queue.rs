// SPDX-License-Identifier: MIT
//
// The queue between the compositor's socket and the page's poll.

use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// How long a poll for events waits before answering "nothing yet".
///
/// Long enough that an idle desktop is not a request per second, short enough
/// that a connection is not held open past anything's idea of a dead socket.
const POLL_TIMEOUT: Duration = Duration::from_secs(25);

/// How many undelivered events the bridge may hold.
///
/// A page that never polls — the userscript did not run, the engine wedged —
/// would otherwise accumulate every event the compositor sends for the rest of
/// the session. The other backends cap this at a few hundred; this is generous
/// for a page that is merely behind.
const QUEUE_LIMIT: usize = 4096;

/// One thing the page has to be told.
pub(crate) enum Item {
    /// An event, as JSON, exactly as it came off the compositor's socket.
    Event(String),
    /// Reload the page. See the `is_reload` call site.
    Reload,
}

impl Item {
    /// Append the item as the injected script reads it.
    fn append_json(&self, out: &mut String) {
        match self {
            Item::Event(json) => {
                out.push_str(r#"{"kind":"event","data":"#);
                out.push_str(&viewport_ipc::js::string_literal(json));
                out.push('}');
            }
            Item::Reload => out.push_str(r#"{"kind":"reload"}"#),
        }
    }
}

/// Everything the page has been told, and whether there is any more coming.
///
/// Kept as a log rather than a drained channel because the page asks for
/// "everything after N": a reload starts a new poll at 0 and a request that
/// died in flight is retried without losing what it had claimed.
///
/// It is a log with a floor rather than one that only grows. This is a stream,
/// not a session's worth of layout events: a window being dragged notifies a
/// `ShellCommand` per frame, so an afternoon of dragging windows is hundreds of
/// thousands of JSON strings held for a page that read them in the first
/// second. What holds them is `after`, and what releases them is the same
/// number coming back — a poll asking for everything after N is a page saying
/// it has N, so nothing below N is anyone's any more. `base` is how many have
/// gone, and every mark in and out of here stays absolute across the trim.
///
/// A page created by the last reload starts from that reload's mark, not from
/// the top of the log. The mark is kept even after its item has been trimmed
/// away — it is a number, not an event — and a fresh page whose mark sits
/// below what has already been trimmed starts from what is left: `since`
/// clamps the start up to `base`, so it gets the surviving events rather than
/// a gap.
///
/// **A reload is in that log, and a reloaded page must not act on it.** This
/// backend is the only one that reloads by telling the page to reload itself —
/// every other has an engine handle and calls `reload` on it, so the
/// instruction never enters the event stream at all. Here it does, the log
/// keeps it like everything else, and the page the reload created starts its
/// poll at 0: it read the instruction that made it, reloaded, and did so again
/// for as long as anyone watched. What that looks like is a desktop that never
/// comes back while every window on it is untouched, because the windows are
/// real clients and only the shell is in the loop.
///
/// So a page says whether it is new, and a new one starts after the last
/// reload rather than at the beginning. Asked rather than inferred from
/// `after == 0`: a page that has loaded but not yet been sent anything is also
/// at 0, and it must still be reachable by the next reload.
pub(crate) struct Queue {
    state: Mutex<QueueState>,
    changed: Condvar,
}

#[derive(Default)]
struct QueueState {
    items: Vec<Item>,
    /// The absolute mark of `items[0]`: how many have been trimmed away.
    base: usize,
    closed: bool,
    /// Where the most recent [`Item::Reload`] sits, absolutely, if there has
    /// been one. The floor for a page that has just started.
    reloaded_at: Option<usize>,
    /// The highest `after` any page has asked with — everything below it has
    /// been delivered and acknowledged by the asking for what came next.
    delivered: usize,
}

impl QueueState {
    /// One past the last item, absolutely.
    fn end(&self) -> usize {
        self.base + self.items.len()
    }

    /// Forget what has been delivered and nobody can be handed again.
    ///
    /// `delivered` is the highest mark any page has asked from — that page
    /// saying it has everything below it — so nothing below it can be handed
    /// out again, whatever is in the log. The floor used to be
    /// `delivered.min(reloaded_at + 1)` once a reload was in the log, which
    /// pinned `base` at or before the first reload's mark for ever: the log
    /// kept every event the reloaded page read after it (up to the whole
    /// `QUEUE_LIMIT`), and a fresh page after a later reload was handed
    /// events from long before it.
    ///
    /// `reloaded_at` itself is kept: it is a mark, not an item, and a fresh
    /// page whose floor it names below `base` is clamped up to `base` in
    /// [`Queue::since`] — the page gets what is left rather than a gap.
    fn trim(&mut self) {
        let floor = self.delivered;
        if floor <= self.base {
            return;
        }
        let gone = (floor - self.base).min(self.items.len());
        self.items.drain(..gone);
        self.base += gone;
    }
}

impl Queue {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(QueueState::default()),
            changed: Condvar::new(),
        }
    }

    pub(crate) fn push(&self, item: Item) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(item, Item::Reload) {
            state.reloaded_at = Some(state.end());
        }
        // A page that stopped polling must not grow this for the life of the
        // session. The oldest go, and `base` advances with them, so a page
        // that does ask gets what is left rather than a gap it cannot see.
        if state.items.len() >= QUEUE_LIMIT {
            let drop = state.items.len() - QUEUE_LIMIT + 1;
            state.items.drain(..drop);
            state.base += drop;
            if state.delivered < state.base {
                state.delivered = state.base;
            }
            if state.reloaded_at.is_some_and(|at| at < state.base) {
                state.reloaded_at = None;
            }
        }
        state.items.push(item);
        drop(state);
        self.changed.notify_all();
    }

    pub(crate) fn close(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        drop(state);
        self.changed.notify_all();
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed
    }

    /// Everything after `after`, waiting up to [`POLL_TIMEOUT`] for it.
    ///
    /// Returns the new high-water mark and the items, which is empty when the
    /// wait timed out — the page asks again with the same mark.
    ///
    /// `fresh` is a page saying it has only just started, and moves the floor
    /// past the last reload: see the note on [`Queue`] for what happens when it
    /// does not. The floor is applied *before* the wait rather than after it,
    /// or a new page with a reload behind it finds `items.len()` already past
    /// `after`, returns nothing without waiting, and asks again immediately —
    /// a long poll that has become a spin.
    pub(crate) fn since(&self, after: usize, fresh: bool) -> (usize, String) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // A mark past the end of the log cannot be satisfied by waiting —
        // the log does not grow backwards — and acknowledging it would let
        // `trim` drop items the asker never read. Answered at once with the
        // current end, so the poller resyncs from there rather than holding
        // a connection for the whole poll timeout against a mark that no
        // push can meet.
        if after > state.end() {
            return (state.end(), String::new());
        }

        // Asking for what comes after N is the acknowledgement of N. A fresh
        // page asks from 0 and acknowledges nothing, which is why this is a
        // maximum rather than an assignment.
        state.delivered = state.delivered.max(after);
        state.trim();
        let floor = if fresh {
            state.reloaded_at.map_or(0, |at| at + 1)
        } else {
            0
        };
        let start = after.max(floor);
        let (state, _) = self
            .changed
            .wait_timeout_while(state, POLL_TIMEOUT, |state| {
                state.end() <= start && !state.closed
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Clamped to `base` as well as to the end: another page's poll can
        // have trimmed past `start` while this one waited, and what is left is
        // the oldest anyone can still be given.
        let from = start.clamp(state.base, state.end()) - state.base;
        // The log holds already-serialized events; the answer is assembled,
        // not re-serialized: wrapping each one in a Value and serializing the
        // batch would re-escape and re-allocate the whole stream a second
        // time per delivery, and again on every retry.
        let mut items = String::new();
        for item in &state.items[from..] {
            if !items.is_empty() {
                items.push(',');
            }
            item.append_json(&mut items);
        }
        (state.end(), items)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    /// The items array contents parsed back the way the page reads them.
    fn items_of(items: &str) -> Vec<serde_json::Value> {
        serde_json::from_str(&format!("[{items}]")).expect("the items array is JSON")
    }

    #[test]
    fn a_queue_hands_back_only_what_is_new() {
        let queue = Queue::new();
        queue.push(Item::Event(r#"{"type":"view.added"}"#.to_owned()));
        queue.push(Item::Reload);

        // The page that is running: it has read one event, so it is at 1, and
        // the reload is what it has not seen.
        let (next, items) = queue.since(1, false);
        let items = items_of(&items);
        assert_eq!(next, 2);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["kind"], "reload");

        // Asking again with the same mark is answered the same way: a poll
        // that died in flight is retried, and only a *later* mark says the
        // page has the earlier one.
        let (next, items) = queue.since(1, false);
        let items = items_of(&items);
        assert_eq!(next, 2);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["kind"], "reload");

        // What that first mark acknowledged is gone, so asking from 0 is
        // answered with what is left rather than with the log from the top.
        // There is one page on this bridge and it only ever goes forwards.
        let (next, items) = queue.since(0, false);
        let items = items_of(&items);
        assert_eq!(next, 2);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["kind"], "reload");
    }

    /// The reload loop.
    ///
    /// The page reloads itself here, because there is no engine handle to call
    /// `reload` on — so the instruction travels in the same log as everything
    /// else, and the page it creates polls from 0. Handed that log back whole,
    /// it reads the instruction that made it and reloads again, for ever: a
    /// desktop that never returns while every window on it is untouched,
    /// because the windows are clients and only the shell is looping.
    #[test]
    fn a_new_page_does_not_act_on_the_reload_that_made_it() {
        let queue = Queue::new();
        queue.push(Item::Event(r#"{"type":"view.added"}"#.to_owned()));
        queue.push(Item::Reload);

        let (next, items) = queue.since(0, true);
        assert_eq!(next, 2, "the mark is still the end of the log");
        assert!(
            items.is_empty(),
            "a new page was handed the reload that created it: {items:?}"
        );

        // What arrives afterwards is delivered normally — the floor is the
        // reload, not the whole log, so a page that starts during one still
        // gets everything the compositor says next.
        queue.push(Item::Event(r#"{"type":"config"}"#.to_owned()));
        let (next, items) = queue.since(0, true);
        let items = items_of(&items);
        assert_eq!(next, 3);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["data"], r#"{"type":"config"}"#);

        // And a page that has settled sees the next reload, which is what
        // makes a second Mod4+Shift+c work.
        queue.push(Item::Reload);
        let (_, items) = queue.since(3, false);
        let items = items_of(&items);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["kind"], "reload");
    }

    /// The log is a stream, not a session: a drag notifies a command a frame,
    /// so what has been read has to go. What it must not lose is the mark — a
    /// page asks with an absolute number, and the number cannot mean something
    /// else once the front of the log is gone.
    #[test]
    fn what_the_page_has_read_is_dropped_without_moving_the_mark() {
        let queue = Queue::new();
        for _ in 0..1000 {
            queue.push(Item::Event(r#"{"type":"view.moved"}"#.to_owned()));
        }

        // The page polls from 900, which says it has the first 900.
        let (next, items) = queue.since(900, false);
        let items = items_of(&items);
        assert_eq!(next, 1000);
        assert_eq!(items.len(), 100);
        assert_eq!(
            queue
                .state
                .lock()
                .expect("the queue lock is never poisoned")
                .items
                .len(),
            100,
            "the delivered items are still held"
        );

        // And the next poll, from 1000, is what releases them.
        queue.push(Item::Event(r#"{"type":"config"}"#.to_owned()));
        let (next, items) = queue.since(1000, false);
        let items = items_of(&items);
        assert_eq!(next, 1001, "the mark is still absolute");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["data"], r#"{"type":"config"}"#);
        assert_eq!(
            queue
                .state
                .lock()
                .expect("the queue lock is never poisoned")
                .items
                .len(),
            1,
            "a session's worth of drag events was kept"
        );
    }

    /// Trimming past a reload does not resurrect it. The mark is what a new
    /// page starts from, and the mark outlives the item that set it.
    #[test]
    fn a_trimmed_reload_is_still_the_floor_for_a_new_page() {
        let queue = Queue::new();
        queue.push(Item::Event(r#"{"type":"view.added"}"#.to_owned()));
        queue.push(Item::Reload);

        // Everything read and acknowledged, so both are dropped.
        let (next, _) = queue.since(0, false);
        assert_eq!(next, 2);
        let (next, items) = queue.since(2, false);
        assert_eq!(next, 2);
        assert!(items.is_empty());

        queue.push(Item::Event(r#"{"type":"config"}"#.to_owned()));
        let (next, items) = queue.since(0, true);
        let items = items_of(&items);
        assert_eq!(next, 3, "the mark is still absolute");
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(
            items[0]["data"], r#"{"type":"config"}"#,
            "a new page was handed the reload that created it"
        );
    }

    /// `trim` must keep releasing read items after a reload.
    ///
    /// The floor used to be `delivered.min(reloaded_at + 1)` once a reload was
    /// in the log, so `base` could never advance past the first reload's mark
    /// again: every event the reloaded page went on to read stayed in the log
    /// — up to the whole `QUEUE_LIMIT` — for the rest of the session. The
    /// queue is only bounded by that limit, so an afternoon of dragging with a
    /// reload early in it sat in memory, and events the page had acknowledged
    /// long ago were still there to be handed out again.
    #[test]
    fn trim_keeps_advancing_past_the_last_reload_mark() {
        let queue = Queue::new();
        queue.push(Item::Event(r#"{"type":"before"}"#.to_owned()));
        queue.push(Item::Reload);

        // The reloaded page starts after the reload (mark 2) and reads three
        // events.
        queue.push(Item::Event(r#"{"type":"one"}"#.to_owned()));
        queue.push(Item::Event(r#"{"type":"two"}"#.to_owned()));
        queue.push(Item::Event(r#"{"type":"three"}"#.to_owned()));
        let (next, items) = queue.since(2, true);
        assert_eq!(next, 5);
        assert_eq!(items_of(&items).len(), 3);

        // It acknowledges all five by asking for what comes after them; a
        // sixth event makes that poll answer rather than wait out its timeout.
        queue.push(Item::Event(r#"{"type":"four"}"#.to_owned()));
        let (next, items) = queue.since(5, false);
        assert_eq!(next, 6);
        assert_eq!(items_of(&items).len(), 1);
        {
            let state = queue
                .state
                .lock()
                .expect("the queue lock is never poisoned");
            assert_eq!(
                state.base, 5,
                "trim stopped at the reload mark instead of the acknowledged mark"
            );
            assert_eq!(
                state.items.len(),
                1,
                "acknowledged events were retained past the reload mark"
            );
        }

        // And a fresh page after a second reload gets only what came after it,
        // not the acknowledged history behind the first reload.
        queue.push(Item::Reload);
        queue.push(Item::Event(r#"{"type":"after"}"#.to_owned()));
        let (next, items) = queue.since(0, true);
        let items = items_of(&items);
        assert_eq!(next, 8);
        assert_eq!(items.len(), 1, "{items:?}");
        assert_eq!(items[0]["data"], r#"{"type":"after"}"#);
    }

    /// A new page with a reload behind it must still *wait* rather than being
    /// answered instantly with nothing: the floor is applied before the poll's
    /// wait, or the long poll becomes a spin against this process.
    #[test]
    fn a_new_page_still_waits_for_something_to_happen() {
        let queue = Arc::new(Queue::new());
        queue.push(Item::Reload);

        let start = std::time::Instant::now();
        let waiter = queue.clone();
        let handle = std::thread::spawn(move || waiter.since(0, true));
        std::thread::sleep(Duration::from_millis(50));
        queue.push(Item::Event(r#"{"type":"config"}"#.to_owned()));

        let (_, items) = handle.join().expect("the poll returns");
        let items = items_of(&items);
        assert_eq!(items.len(), 1);
        assert!(
            start.elapsed() >= Duration::from_millis(40),
            "the poll returned without waiting, which is a spin"
        );
    }

    /// A mark past the end of the log can never be satisfied by waiting: the
    /// log does not grow backwards. It is answered at once with the current
    /// end, so the asker can resync, and it must not acknowledge items it
    /// cannot have read.
    #[test]
    fn an_after_past_the_end_is_answered_at_once_rather_than_waited_out() {
        let queue = Arc::new(Queue::new());
        queue.push(Item::Event(r#"{"type":"first"}"#.to_owned()));
        queue.push(Item::Event(r#"{"type":"second"}"#.to_owned()));

        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = queue.clone();
        std::thread::spawn(move || {
            let _ = tx.send(waiter.since(999, false));
        });
        let (next, items) = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("an unsatisfiable mark is answered at once, not after the poll timeout");
        assert_eq!(next, 2);
        assert!(items.is_empty(), "{items:?}");

        // The impossible mark acknowledged nothing: both items are still
        // handed to a poll that asks from the beginning.
        let (_, items) = queue.since(0, false);
        let items = items_of(&items);
        assert_eq!(items.len(), 2);
    }

    /// A poll outstanding when the compositor goes away has to come back, or
    /// the page holds a request open against a server about to be torn down
    /// and the shell process cannot exit.
    #[test]
    fn closing_the_socket_wakes_a_poll() {
        let queue = Arc::new(Queue::new());
        let waiter = queue.clone();
        let handle = std::thread::spawn(move || waiter.since(0, false));
        std::thread::sleep(Duration::from_millis(50));
        queue.close();
        let (_, items) = handle.join().expect("the poll returns");
        assert!(items.is_empty());
        assert!(queue.is_closed());
    }
}
