// SPDX-License-Identifier: MIT
//
// Bounded pre-load queue for compositor events waiting on a shell document.
//
// Every out-of-process shell connects to the compositor before its page has
// loaded so nothing emitted during startup is missed. If the page never loads
// or reloads slowly, the queue cannot grow without bound, so past the limit
// the oldest event is dropped and counted.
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

/// A bounded FIFO queue of serialised compositor events that drops the oldest
/// entry when full and counts how many were shed.
#[derive(Debug)]
pub struct EventQueue {
    items: VecDeque<String>,
    limit: usize,
    dropped: usize,
}

impl Default for EventQueue {
    fn default() -> Self {
        Self::with_default_limit()
    }
}

impl EventQueue {
    /// Create a queue holding at most `limit` events.
    pub fn new(limit: usize) -> Self {
        Self {
            items: VecDeque::new(),
            limit,
            dropped: 0,
        }
    }

    /// Create a queue with [`DEFAULT_QUEUE_LIMIT`].
    pub fn with_default_limit() -> Self {
        Self::new(DEFAULT_QUEUE_LIMIT)
    }

    /// Push one event, dropping the oldest if the queue is at its limit.
    ///
    /// Returns `true` when an event had to be dropped to enforce the bound.
    pub fn push(&mut self, item: String) -> bool {
        if self.limit == 0 {
            self.dropped = self.dropped.saturating_add(1);
            return true;
        }
        let dropped = if self.items.len() >= self.limit {
            self.items.pop_front();
            self.dropped = self.dropped.saturating_add(1);
            true
        } else {
            false
        };
        self.items.push_back(item);
        dropped
    }

    /// Return the number of events dropped since the last call and reset the
    /// counter to zero.
    pub fn take_dropped(&mut self) -> usize {
        std::mem::take(&mut self.dropped)
    }

    /// Take the next event in arrival order.
    ///
    /// The delivery primitive: the event leaves the queue, the document is
    /// handed it, and only a delivery that succeeded drops it. A delivery that
    /// failed puts it back with [`Self::requeue`], so the events behind it stay
    /// behind it and nothing is shed by an attempt that did not happen.
    pub fn pop(&mut self) -> Option<String> {
        self.items.pop_front()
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
        if self.items.len() >= self.limit {
            self.items.pop_back();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.items.push_front(item);
    }

    /// Drain all queued events in arrival order.
    ///
    /// Only for callers whose delivery cannot fail part-way: a `Drain` that is
    /// dropped, or broken out of, still removes everything it had not yielded.
    /// Anything that can fail mid-loop takes [`Self::pop`] and requeues what
    /// was not delivered.
    pub fn drain(&mut self) -> Drain<'_, String> {
        self.items.drain(..)
    }

    /// Drop every currently queued event without resetting the overflow count.
    pub fn clear(&mut self) {
        self.items.clear();
    }

    pub fn len(&self) -> usize {
        self.items.len()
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
