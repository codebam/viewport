// SPDX-License-Identifier: MIT
//
// Bounded pre-load queue for compositor events waiting on a shell document.
//
// Every out-of-process shell connects to the compositor before its page has
// loaded so nothing emitted during startup is missed. If the page never loads
// or reloads slowly, the queue cannot grow without bound, so past the limit
// the oldest event is dropped and counted. The bound is on bytes, not only on
// messages: a `view.layout` is a few hundred bytes but `session.restore` and
// `extensions.list` carry whole documents, so what a fixed number of messages
// holds is not a number of bytes this process is willing to spend. The message
// count stays as a second bound, because it is what keeps per-event overhead
// from adding up when the events are small.
//
// Delivery takes one event at a time (`pop`) and only forgets it once the
// document has taken it, so a delivery that fails part-way — an evaluate the
// browser refused because the session went away, a reload landing while the
// queue drains — can put the event back with `requeue` instead of shedding it.
// `drain` still exists for callers that cannot fail mid-loop, but it is not the
// delivery primitive: breaking out of its iterator removes everything it had
// not yielded yet, which is how a reload used to strand the queued tail.

use std::collections::vec_deque::Drain;
use std::collections::VecDeque;

/// Default ceiling on compositor events waiting for a shell document to load.
pub const DEFAULT_QUEUE_LIMIT: usize = 512;

/// Default ceiling, in bytes of event JSON, on what the pre-load queue holds.
///
/// The same budget the outbound queue spends (`lib.rs` `MAX_QUEUED`), and for
/// the same reason: a layout is a few hundred bytes, but the protocol permits
/// a line of up to `MAX_LINE` (64 MiB) and `session.restore` /
/// `extensions.list` are as large as the shell's own state. 512 small
/// `view.layout`s do not cost what 512 `session.restore`s do, so the number of
/// messages is not the thing to bound.
pub const DEFAULT_QUEUE_BYTES: usize = 4 * 1024 * 1024;

/// A bounded FIFO queue of serialised compositor events that drops the oldest
/// entry when full and counts how many were shed.
///
/// Full means either limit: `limit` events, or `bytes_limit` bytes of JSON
/// (zero meaning "no byte limit"). A single event larger than the whole byte
/// budget is still queued — it is admitted into an otherwise empty queue and
/// only evicted by an event that arrives after it — because dropping it would
/// lose the one message the page most needs. The inbound reader caps a single
/// line at `MAX_LINE`, so that case costs one line, not the budget.
#[derive(Debug)]
pub struct EventQueue {
    items: VecDeque<String>,
    limit: usize,
    bytes: usize,
    bytes_limit: usize,
    dropped: usize,
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::with_default_limit()
    }
}

impl EventQueue {
    /// Create a queue holding at most `limit` events, and at most
    /// [`DEFAULT_QUEUE_BYTES`] bytes of them.
    ///
    /// `const` so a backend can keep one in a `Mutex` static, the way the CEF
    /// shell's pre-load queue is: its events arrive on a CEF task rather than
    /// in a process of its own, and there is no struct to own the queue.
    pub const fn new(limit: usize) -> Self {
        Self::with_limits(limit, DEFAULT_QUEUE_BYTES)
    }

    /// Create a queue with an explicit message count and byte budget.
    ///
    /// `bytes_limit` of zero means no byte bound, which is only useful for
    /// tests that are about the count: it puts back the unbounded-memory
    /// behaviour this queue deliberately does not ship with.
    pub const fn with_limits(limit: usize, bytes_limit: usize) -> Self {
        Self {
            items: VecDeque::new(),
            limit,
            bytes: 0,
            bytes_limit,
            dropped: 0,
        }
    }

    /// Create a queue with [`DEFAULT_QUEUE_LIMIT`] and
    /// [`DEFAULT_QUEUE_BYTES`].
    pub const fn with_default_limit() -> Self {
        Self::new(DEFAULT_QUEUE_LIMIT)
    }

    /// Whether adding `size` more bytes would put the queue past its byte
    /// budget. Never true for an unbounded budget (`bytes_limit == 0`).
    fn over_bytes(&self, size: usize) -> bool {
        self.bytes_limit != 0 && self.bytes.saturating_add(size) > self.bytes_limit
    }

    /// Drop the oldest event, counting it as shed.
    fn shed_oldest(&mut self) -> bool {
        match self.items.pop_front() {
            Some(item) => {
                self.bytes = self.bytes.saturating_sub(item.len());
                self.dropped = self.dropped.saturating_add(1);
                true
            }
            None => false,
        }
    }

    /// Drop the newest event, counting it as shed.
    fn shed_newest(&mut self) -> bool {
        match self.items.pop_back() {
            Some(item) => {
                self.bytes = self.bytes.saturating_sub(item.len());
                self.dropped = self.dropped.saturating_add(1);
                true
            }
            None => false,
        }
    }

    /// Push one event, dropping the oldest until the queue is under both its
    /// message count and its byte budget.
    ///
    /// Returns `true` when an event had to be dropped to enforce the bound.
    ///
    /// An event larger than the whole byte budget is still queued into an
    /// empty queue. Refusing it would trade a bounded amount of memory for
    /// losing the one message a page that is about to load most needs, and the
    /// reader has already refused anything past a single `MAX_LINE`.
    pub fn push(&mut self, item: String) -> bool {
        if self.limit == 0 {
            self.dropped = self.dropped.saturating_add(1);
            return true;
        }
        let size = item.len();
        let mut dropped = false;
        while !self.items.is_empty() && (self.items.len() >= self.limit || self.over_bytes(size)) {
            dropped |= self.shed_oldest();
        }
        self.bytes = self.bytes.saturating_add(size);
        self.items.push_back(item);
        dropped
    }

    /// Return the number of events dropped since the last call and reset the
    /// counter to zero.
    pub fn take_dropped(&mut self) -> usize {
        std::mem::take(&mut self.dropped)
    }

    /// How many events have been shed since the last call to
    /// [`Self::take_dropped`], without resetting the counter.
    ///
    /// A drain reports the count when a page takes what is left; a driver
    /// exiting on an attach exhaustion is the last moment the loss can be
    /// said, and it must not consume a count another drain may still owe.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Take the next event in arrival order.
    ///
    /// The delivery primitive: the event leaves the queue, the document is
    /// handed it, and only a delivery that succeeded drops it. A delivery that
    /// failed puts it back with [`Self::requeue`], so the events behind it stay
    /// behind it and nothing is shed by an attempt that did not happen.
    pub fn pop(&mut self) -> Option<String> {
        let item = self.items.pop_front()?;
        self.bytes = self.bytes.saturating_sub(item.len());
        Some(item)
    }

    /// Put an event back at the front, after its delivery failed.
    ///
    /// It goes ahead of anything that arrived while it was out, because it
    /// arrived first and the document has still not seen it. A requeued event
    /// was inside the bound a moment ago, so if the queue has filled since,
    /// the newest arrival is the one shed — a retry must not cost the event
    /// that has been waiting longest.
    pub fn requeue(&mut self, item: String) {
        if self.limit == 0 {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let size = item.len();
        while !self.items.is_empty() && (self.items.len() >= self.limit || self.over_bytes(size)) {
            self.shed_newest();
        }
        self.bytes = self.bytes.saturating_add(size);
        self.items.push_front(item);
    }

    /// Drain all queued events in arrival order.
    ///
    /// Only for callers whose delivery cannot fail part-way: a `Drain` that is
    /// dropped, or broken out of, still removes everything it had not yielded.
    /// Anything that can fail mid-loop takes [`Self::pop`] and requeues what
    /// was not delivered.
    pub fn drain(&mut self) -> Drain<'_, String> {
        // A `Drain` empties the deque whether or not it is iterated to the
        // end, so the byte total goes with it now rather than per item.
        self.bytes = 0;
        self.items.drain(..)
    }

    /// Drop every currently queued event without resetting the overflow count.
    pub fn clear(&mut self) {
        self.items.clear();
        self.bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Bytes of event JSON currently held, which is what the byte budget
    /// bounds.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pushes_and_drains_in_fifo_order() {
        let mut queue = EventQueue::new(4);
        assert!(queue.is_empty());
        assert!(!queue.push("first".into()));
        assert!(!queue.push("second".into()));
        assert_eq!(queue.len(), 2);
        assert!(!queue.is_empty());
        assert_eq!(queue.take_dropped(), 0);

        let drained: Vec<String> = queue.drain().collect();
        assert_eq!(drained, ["first", "second"]);
        assert!(queue.is_empty());
    }

    #[test]
    fn drops_oldest_past_limit_and_tracks_dropped_count() {
        let mut queue = EventQueue::new(2);
        assert!(!queue.push("one".into()));
        assert!(!queue.push("two".into()));
        assert!(queue.push("three".into()));
        assert!(queue.push("four".into()));

        assert_eq!(queue.len(), 2);
        assert_eq!(queue.take_dropped(), 2);
        assert_eq!(queue.take_dropped(), 0);

        let drained: Vec<String> = queue.drain().collect();
        assert_eq!(drained, ["three", "four"]);
    }

    #[test]
    fn default_limit_is_512() {
        let mut queue = EventQueue::with_default_limit();
        for i in 0..DEFAULT_QUEUE_LIMIT {
            assert!(!queue.push(format!("event-{i}")));
        }
        assert_eq!(queue.len(), 512);
        assert!(queue.push("overflow".into()));
        assert_eq!(queue.len(), 512);
        assert_eq!(queue.take_dropped(), 1);
        assert_eq!(queue.drain().next().as_deref(), Some("event-1"));
    }

    #[test]
    fn clear_empties_items() {
        let mut queue = EventQueue::new(2);
        queue.push("a".into());
        queue.push("b".into());
        queue.clear();
        assert!(queue.is_empty());
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.bytes(), 0, "a cleared queue holds no bytes");
    }

    /// The reason the byte budget exists: 512 messages is only a memory bound
    /// if the messages are small. Six payloads that are a megabyte each are
    /// past the budget long before they are past the count, so the oldest goes
    /// and the queue stays at what it is allowed to spend.
    #[test]
    fn the_default_queue_is_bounded_by_bytes_and_not_only_by_message_count() {
        let mut queue = EventQueue::with_default_limit();
        let payload = "x".repeat(DEFAULT_QUEUE_BYTES / 4);
        for _ in 0..6 {
            queue.push(payload.clone());
        }

        assert!(queue.len() < DEFAULT_QUEUE_LIMIT, "the count never bound");
        assert_eq!(queue.bytes(), DEFAULT_QUEUE_BYTES);
        assert_eq!(queue.len(), 4);
        assert_eq!(queue.take_dropped(), 2);
    }

    #[test]
    fn a_byte_budget_sheds_the_oldest_event() {
        let mut queue = EventQueue::with_limits(8, 100);
        assert!(!queue.push("a".repeat(40)));
        assert!(!queue.push("b".repeat(40)));
        assert!(queue.push("c".repeat(40)), "the budget forced a drop");

        assert_eq!(queue.len(), 2);
        assert_eq!(queue.bytes(), 80);
        assert_eq!(queue.take_dropped(), 1);
        let order: Vec<String> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(order, ["b".repeat(40), "c".repeat(40)]);
        assert_eq!(queue.bytes(), 0, "popping gives the bytes back");
    }

    /// One payload past the whole budget is still the page's event: it is
    /// admitted into an empty queue rather than refused, and whatever arrives
    /// after it is what pushes it out.
    #[test]
    fn an_event_larger_than_the_byte_budget_is_still_queued() {
        let mut queue = EventQueue::with_limits(8, 100);
        assert!(!queue.push("y".repeat(400)));
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.bytes(), 400);
        assert_eq!(queue.take_dropped(), 0);

        assert!(queue.push("z".repeat(10)), "the next arrival sheds it");
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.bytes(), 10);
        assert_eq!(queue.take_dropped(), 1);
    }

    /// Retrying an event into a queue that filled on bytes sheds the newest
    /// arrival, exactly as it does on message count: the retried event is the
    /// one that has been waiting longest.
    #[test]
    fn a_requeue_sheds_the_newest_arrival_until_the_byte_budget_fits() {
        let mut queue = EventQueue::with_limits(8, 100);
        queue.push("o".repeat(40));
        queue.push("m".repeat(40));

        let taken = queue.pop().expect("the oldest event");
        queue.push("n".repeat(40));
        queue.requeue(taken);

        assert_eq!(queue.len(), 2);
        assert_eq!(queue.bytes(), 80);
        assert_eq!(queue.take_dropped(), 1);
        let order: Vec<String> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(order, ["o".repeat(40), "m".repeat(40)]);
    }

    #[test]
    fn zero_limit_drops_every_push() {
        let mut queue = EventQueue::new(0);
        assert!(queue.push("a".into()));
        assert!(queue.is_empty());
        assert_eq!(queue.take_dropped(), 1);
    }

    /// The delivery primitive: one event out at a time, oldest first.
    ///
    /// This is what a document that is loading needs, because the load may
    /// finish at any point in the middle of the queue and the events it did not
    /// take must still be there afterwards.
    #[test]
    fn events_queued_while_the_page_loads_are_taken_oldest_first() {
        let mut queue = EventQueue::new(4);
        for event in ["view.added", "view.focused", "output.layout"] {
            queue.push(event.into());
        }

        assert_eq!(queue.pop().as_deref(), Some("view.added"));
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.pop().as_deref(), Some("view.focused"));
        assert_eq!(queue.pop().as_deref(), Some("output.layout"));
        assert_eq!(queue.pop(), None, "an empty queue pops nothing");
        assert!(queue.is_empty());
        assert_eq!(queue.take_dropped(), 0);
    }

    /// A delivery that failed puts its event back ahead of everything that is
    /// still waiting, and nothing is counted as dropped.
    #[test]
    fn a_requeued_event_keeps_its_place_and_is_not_a_drop() {
        let mut queue = EventQueue::new(4);
        queue.push("first".into());
        queue.push("second".into());

        let taken = queue.pop().expect("the first event");
        assert_eq!(taken, "first");
        queue.push("third".into());
        queue.requeue(taken);

        assert_eq!(queue.len(), 3);
        assert_eq!(queue.take_dropped(), 0, "a retry is not a shed event");
        let order: Vec<String> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(order, ["first", "second", "third"]);
    }

    /// A requeue into a full queue sheds the newest arrival, not the retried
    /// event that has been waiting longest.
    #[test]
    fn a_requeue_into_a_full_queue_sheds_the_newest_arrival() {
        let mut queue = EventQueue::new(2);
        queue.push("oldest".into());
        queue.push("middle".into());

        let taken = queue.pop().expect("the oldest event");
        queue.push("newest".into());
        queue.requeue(taken);

        assert_eq!(queue.len(), 2);
        assert_eq!(queue.take_dropped(), 1);
        let order: Vec<String> = std::iter::from_fn(|| queue.pop()).collect();
        assert_eq!(order, ["oldest", "middle"]);
    }

    /// The footgun that made `drain` unusable as a delivery primitive: an
    /// iterator broken out of part-way removes what it had not yielded.
    ///
    /// Pinned rather than fixed — the behaviour is `VecDeque`'s — so the doc
    /// comment on `drain` keeps saying what it costs and the delivery path
    /// keeps using `pop` + `requeue`.
    #[test]
    fn an_abandoned_drain_loses_the_events_it_had_not_yielded() {
        let mut queue = EventQueue::new(4);
        for event in ["a", "b", "c"] {
            queue.push(event.into());
        }

        {
            let mut drained = queue.drain();
            assert_eq!(drained.next().as_deref(), Some("a"));
        }
        assert!(queue.is_empty());
    }
}
