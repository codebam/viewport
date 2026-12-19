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

/// How many bytes of event JSON the log may hold.
///
/// The same budget `viewport_shell_bridge::EventQueue` spends, and for the
/// same reason: a count of 4096 is a memory bound only when the messages are
/// small. The protocol permits a compositor line up to 64 MiB (`MAX_LINE`),
/// and `session.restore` and `extensions.list` carry whole documents, so a
/// page that stopped polling could otherwise retain gigabytes here.
const QUEUE_BYTES: usize = 4 * 1024 * 1024;

/// How many items one poll response may carry.
///
/// The page polls straight back after a full batch, so a backlog drains over
/// several answers rather than one response that holds the queue's lock (or
/// allocates its whole serialized form) for as long as the backlog is.
const BATCH_LIMIT: usize = 512;

/// How many bytes of encoded items one poll response may carry.
///
/// One item is always delivered even if it is larger than this — the
/// oversized-single-item rule [`QUEUE_BYTES`] already follows — because
/// refusing it would starve the page of the one message it most needs.
const BATCH_BYTES: usize = 1024 * 1024;

/// One thing the page has to be told.
#[derive(Clone)]
pub(crate) enum Item {
    /// An event, as JSON, exactly as it came off the compositor's socket.
    Event(String),
    /// Reload the page. See the `is_reload` call site.
    Reload,
}

impl Item {
    /// How many bytes of event JSON this item holds against the byte budget.
    ///
    /// Only the event payload is counted: a reload carries no document, and
    /// the count bound keeps a run of them from adding up anyway.
    fn size(&self) -> usize {
        match self {
            Item::Event(json) => json.len(),
            Item::Reload => 0,
        }
    }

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

struct QueueState {
    items: Vec<Item>,
    /// The absolute mark of `items[0]`: how many have been trimmed away.
    base: usize,
    /// Bytes of event JSON currently held, which the byte budget bounds.
    bytes: usize,
    /// The most items the log may hold.
    limit: usize,
    /// The most event JSON bytes the log may hold; zero means no byte bound
    /// (only for tests that are about the count).
    bytes_limit: usize,
    /// The most items one poll response may carry.
    batch_limit: usize,
    /// The most encoded bytes one poll response may carry.
    batch_bytes: usize,
    closed: bool,
    /// Where the most recent [`Item::Reload`] sits, absolutely, if there has
    /// been one. The floor for a page that has just started.
    reloaded_at: Option<usize>,
    /// The highest `after` any page has asked with — everything below it has
    /// been delivered and acknowledged by the asking for what came next.
    delivered: usize,
}

impl QueueState {
    fn new(limit: usize, bytes_limit: usize, batch_limit: usize, batch_bytes: usize) -> Self {
        Self {
            items: Vec::new(),
            base: 0,
            bytes: 0,
            limit,
            bytes_limit,
            batch_limit,
            batch_bytes,
            closed: false,
            reloaded_at: None,
            delivered: 0,
        }
    }

    /// One past the last item, absolutely.
    fn end(&self) -> usize {
        self.base + self.items.len()
    }

    /// Whether adding `size` more bytes would put the log past its budget.
    fn over_bytes(&self, size: usize) -> bool {
        self.bytes_limit != 0 && self.bytes.saturating_add(size) > self.bytes_limit
    }

    /// Drop the oldest item, advancing the mark with it.
    ///
    /// `base` advances with every drop, so a page that asks later gets what is
    /// left rather than a gap it cannot see. A delivery that was only
    /// acknowledged below the new floor is raised to it — those items are
    /// gone. A reload mark that fell off the front is cleared: there is no
    /// longer anything before it to keep a new page from reading.
    fn shed_oldest(&mut self) -> bool {
        if self.items.is_empty() {
            return false;
        }
        let dropped = self.items.remove(0);
        self.bytes = self.bytes.saturating_sub(dropped.size());
        self.base += 1;
        if self.delivered < self.base {
            self.delivered = self.base;
        }
        if self.reloaded_at.is_some_and(|at| at < self.base) {
            self.reloaded_at = None;
        }
        true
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
        let freed: usize = self.items.drain(..gone).map(|item| item.size()).sum();
        self.bytes = self.bytes.saturating_sub(freed);
        self.base += gone;
    }
}

impl Queue {
    pub(crate) fn new() -> Self {
        Self::with_limits(QUEUE_LIMIT, QUEUE_BYTES, BATCH_LIMIT, BATCH_BYTES)
    }

    /// A queue with explicit bounds, for tests that need to cross them without
    /// allocating a session's worth of events.
    fn with_limits(
        limit: usize,
        bytes_limit: usize,
        batch_limit: usize,
        batch_bytes: usize,
    ) -> Self {
        Self {
            state: Mutex::new(QueueState::new(
                limit,
                bytes_limit,
                batch_limit,
                batch_bytes,
            )),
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
        // session. The oldest go while either bound is exceeded, and `base`
        // advances with them, so a page that does ask gets what is left rather
        // than a gap it cannot see.
        //
        // A single item larger than the whole byte budget is still queued: it
        // is admitted while the log is otherwise empty, and only evicted by an
        // event that arrives after it. Refusing it would trade a bounded
        // amount of memory for losing the one message the page most needs, and
        // the inbound reader has already capped a single line at `MAX_LINE`.
        let size = item.size();
        while !state.items.is_empty()
            && (state.items.len() >= state.limit || state.over_bytes(size))
        {
            if !state.shed_oldest() {
                break;
            }
        }
        state.bytes = state.bytes.saturating_add(size);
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
        let from_abs = start.clamp(state.base, state.end());
        let from = from_abs - state.base;

        // Take a bounded run of items out from under the lock, then release
        // it before assembling the response. The log holds already-serialized
        // events, and concatenating the whole backlog while holding the mutex
        // blocked the socket reader's `push` — and any other poll — for as
        // long as the response took to build. The raw-size bound is a
        // conservative first pass; the exact encoded bound is applied below,
        // outside the lock.
        let batch_limit = state.batch_limit;
        let batch_bytes = state.batch_bytes;
        let mut batch = Vec::new();
        let mut raw_bytes = 0usize;
        for item in &state.items[from..] {
            let size = item.size();
            if !batch.is_empty()
                && (batch.len() >= batch_limit || raw_bytes.saturating_add(size) > batch_bytes)
            {
                break;
            }
            raw_bytes = raw_bytes.saturating_add(size);
            batch.push(item.clone());
        }
        drop(state);

        // The answer is assembled, not re-serialized: wrapping each one in a
        // Value and serializing the batch would re-escape and re-allocate the
        // whole stream a second time per delivery, and again on every retry.
        // `next` is the mark just past the last item actually included, so a
        // bounded batch resumes from the next one on the page's immediate
        // re-poll. One item is always included even if it is over the byte
        // bound, the same oversized-single-item rule the log follows.
        let mut items = String::new();
        let mut encoded = String::new();
        let mut count = 0usize;
        for item in &batch {
            encoded.clear();
            item.append_json(&mut encoded);
            let separator = usize::from(count > 0);
            if count > 0
                && (count >= batch_limit
                    || items
                        .len()
                        .saturating_add(separator)
                        .saturating_add(encoded.len())
                        > batch_bytes)
            {
                break;
            }
            if count > 0 {
                items.push(',');
            }
            items.push_str(&encoded);
            count += 1;
        }
        (from_abs + count, items)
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

    /// The reason the byte budget exists: 4096 messages is only a memory bound
    /// if the messages are small. Three payloads past the budget shed the
    /// oldest even though the count limit is nowhere near reached, and the
    /// mark advances with them so the page sees what is left rather than a gap.
    #[test]
    fn the_log_is_bounded_by_bytes_and_not_only_by_its_message_count() {
        let queue = Queue::with_limits(8, 100, 8, 1000);
        for payload in ["a".repeat(40), "b".repeat(40), "c".repeat(40)] {
            queue.push(Item::Event(payload));
        }
        {
            let state = queue
                .state
                .lock()
                .expect("the queue lock is never poisoned");
            assert_eq!(state.items.len(), 2, "the count limit never bound");
            assert_eq!(state.bytes, 80, "the byte total follows the shed items");
            assert_eq!(state.base, 1, "the oldest went and the mark moved with it");
        }

        let (next, items) = queue.since(0, false);
        let items = items_of(&items);
        assert_eq!(next, 3, "the mark is still absolute");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["data"], "b".repeat(40));
        assert_eq!(items[1]["data"], "c".repeat(40));

        // Acknowledging the two items gives their bytes back: the next event
        // makes the poll answer immediately, and the trim drops the read pair.
        queue.push(Item::Event("d".repeat(10)));
        let (next, items) = queue.since(3, false);
        let items = items_of(&items);
        assert_eq!(next, 4);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["data"], "d".repeat(10));
        let state = queue
            .state
            .lock()
            .expect("the queue lock is never poisoned");
        assert_eq!(state.bytes, 10, "trimmed events were still counted");
        assert_eq!(state.items.len(), 1);
    }

    /// One payload larger than the whole budget is still the page's event: it
    /// is admitted while the log is otherwise empty, and only the next arrival
    /// pushes it out.
    #[test]
    fn a_single_event_larger_than_the_byte_budget_is_still_queued() {
        let queue = Queue::with_limits(8, 100, 8, 1000);
        queue.push(Item::Event("y".repeat(400)));
        {
            let state = queue
                .state
                .lock()
                .expect("the queue lock is never poisoned");
            assert_eq!(state.items.len(), 1);
            assert_eq!(state.bytes, 400);
            assert_eq!(state.base, 0, "nothing was shed to make room");
        }

        queue.push(Item::Event("z".repeat(10)));
        let state = queue
            .state
            .lock()
            .expect("the queue lock is never poisoned");
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.bytes, 10);
        assert_eq!(state.base, 1, "the next arrival shed the oversized one");
    }

    /// A backlog is handed over in bounded batches, and `next` is the mark
    /// after the last item actually included — not the end of the log — so the
    /// page's immediate re-poll resumes exactly where this batch stopped.
    #[test]
    fn a_batch_is_bounded_and_next_resumes_where_it_stopped() {
        let queue = Queue::with_limits(64, 0, 2, 100_000);
        for i in 0..5 {
            queue.push(Item::Event(format!(r#"{{"type":"e{i}"}}"#)));
        }

        let (next, items) = queue.since(0, false);
        let items = items_of(&items);
        assert_eq!(next, 2, "the next mark is past the last included item");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["data"], r#"{"type":"e0"}"#);
        assert_eq!(items[1]["data"], r#"{"type":"e1"}"#);

        let (next, items) = queue.since(next, false);
        let items = items_of(&items);
        assert_eq!(next, 4);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["data"], r#"{"type":"e2"}"#);
        assert_eq!(items[1]["data"], r#"{"type":"e3"}"#);

        let (next, items) = queue.since(next, false);
        let items = items_of(&items);
        assert_eq!(next, 5);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["data"], r#"{"type":"e4"}"#);
    }

    /// The batch byte budget is applied to what is actually encoded into the
    /// response, and one item larger than the budget is still delivered alone
    /// rather than starving the page.
    #[test]
    fn a_batch_byte_budget_still_delivers_one_oversized_item_alone() {
        let queue = Queue::with_limits(64, 0, 64, 50);
        queue.push(Item::Event("a".repeat(200)));
        queue.push(Item::Event("b".repeat(10)));

        let (next, items) = queue.since(0, false);
        let items = items_of(&items);
        assert_eq!(next, 1, "the oversized item was delivered by itself");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["data"], "a".repeat(200));

        let (next, items) = queue.since(next, false);
        let items = items_of(&items);
        assert_eq!(next, 2);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["data"], "b".repeat(10));
    }
}
