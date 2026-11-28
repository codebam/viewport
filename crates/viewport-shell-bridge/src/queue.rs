// SPDX-License-Identifier: MIT
//
// Bounded pre-load queue for compositor events waiting on a shell document.
//
// Every out-of-process shell connects to the compositor before its page has
// loaded so nothing emitted during startup is missed. If the page never loads
// or reloads slowly, the queue cannot grow without bound, so past the limit
// the oldest event is dropped and counted.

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

    /// Drain all queued events in arrival order.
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
}
