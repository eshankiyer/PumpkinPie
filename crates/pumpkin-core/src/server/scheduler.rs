use crate::server::Server;
use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledFunctionEvent {
    pub id: String,
    pub trigger_tick: u64,
    /// `TimerQueue.Event.sequentialId`: orders events due on the same tick.
    sequence: u64,
    pub function_name: String,
    pub is_tag: bool,
}

impl PartialOrd for ScheduledFunctionEvent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Reversed, so that the max-heap yields the earliest event first
/// (`TimerQueue.createComparator`).
impl Ord for ScheduledFunctionEvent {
    fn cmp(&self, other: &Self) -> Ordering {
        (other.trigger_tick, other.sequence).cmp(&(self.trigger_tick, self.sequence))
    }
}

/// Vanilla `TimerQueue`, the queue behind `/schedule`.
#[derive(Default)]
pub struct ScheduledFunctionQueue {
    queue: Mutex<BinaryHeap<ScheduledFunctionEvent>>,
    next_sequence: AtomicU64,
    /// The game time of the last [`Self::tick`].
    current_tick: AtomicU64,
}

impl ScheduledFunctionQueue {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            queue: Mutex::new(BinaryHeap::new()),
            next_sequence: AtomicU64::new(0),
            current_tick: AtomicU64::new(0),
        }
    }

    /// The game time `/schedule` counts from. The queue runs before the worlds advance their
    /// clocks to the new tick, so while it runs it is ahead of their `game_time`.
    pub fn now(&self, game_time: u64) -> u64 {
        self.current_tick
            .load(AtomicOrdering::Relaxed)
            .max(game_time)
    }

    /// `TimerQueue.schedule`: an event with the same id at the same time is kept, not doubled.
    pub fn schedule(
        &self,
        id: String,
        trigger_tick: u64,
        function_name: String,
        is_tag: bool,
        replace: bool,
    ) {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if replace {
            queue.retain(|event| event.id != id);
        }
        if queue
            .iter()
            .any(|event| event.id == id && event.trigger_tick == trigger_tick)
        {
            return;
        }
        queue.push(ScheduledFunctionEvent {
            id,
            trigger_tick,
            sequence: self.next_sequence.fetch_add(1, AtomicOrdering::Relaxed),
            function_name,
            is_tag,
        });
    }

    pub fn remove(&self, id: &str) -> usize {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = queue.len();
        queue.retain(|event| event.id != id);
        before - queue.len()
    }

    #[must_use]
    pub fn get_event_ids(&self) -> Vec<String> {
        let queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ids: Vec<String> = queue.iter().map(|e| e.id.clone()).collect();
        ids.sort();
        ids.dedup();
        ids
    }

    /// Runs every event due at `current_tick`, the game time this tick advances to.
    pub fn tick(&self, server: &Arc<Server>, current_tick: u64) {
        self.current_tick
            .store(current_tick, AtomicOrdering::Relaxed);
        // One at a time, so a function can still clear or replace a later event
        // (`TimerQueue.tick`).
        while let Some(event) = self.pop_due(current_tick) {
            let _ = crate::data::datapack::DatapackManager::execute_function_from_console(
                server,
                &event.function_name,
            );
        }
    }

    fn pop_due(&self, current_tick: u64) -> Option<ScheduledFunctionEvent> {
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if queue.peek()?.trigger_tick > current_tick {
            return None;
        }
        queue.pop()
    }
}

#[cfg(test)]
mod tests {
    use super::ScheduledFunctionQueue;

    fn schedule(queue: &ScheduledFunctionQueue, id: &str, tick: u64, replace: bool) {
        queue.schedule(id.to_string(), tick, id.to_string(), false, replace);
    }

    fn drain(queue: &ScheduledFunctionQueue, tick: u64) -> Vec<String> {
        std::iter::from_fn(|| queue.pop_due(tick).map(|event| event.id)).collect()
    }

    #[test]
    fn events_run_by_time_then_in_insertion_order() {
        let queue = ScheduledFunctionQueue::new();
        schedule(&queue, "late", 3, false);
        for id in ["a", "b", "c", "d"] {
            schedule(&queue, id, 2, false);
        }
        assert_eq!(drain(&queue, 1), Vec::<String>::new());
        assert_eq!(drain(&queue, 2), ["a", "b", "c", "d"]);
        assert_eq!(drain(&queue, 3), ["late"]);
    }

    #[test]
    fn append_keeps_one_event_per_id_and_time() {
        let queue = ScheduledFunctionQueue::new();
        schedule(&queue, "a", 2, false);
        schedule(&queue, "a", 2, false);
        schedule(&queue, "a", 3, false);
        assert_eq!(queue.remove("a"), 2);

        schedule(&queue, "a", 2, false);
        schedule(&queue, "a", 5, true);
        assert_eq!(drain(&queue, 4), Vec::<String>::new());
        assert_eq!(drain(&queue, 5), ["a"]);
    }

    #[test]
    fn an_event_can_cancel_a_later_one_of_the_same_tick() {
        let queue = ScheduledFunctionQueue::new();
        schedule(&queue, "a", 2, false);
        schedule(&queue, "b", 2, false);
        assert_eq!(queue.pop_due(2).map(|event| event.id).as_deref(), Some("a"));
        assert_eq!(queue.remove("b"), 1);
        assert!(queue.pop_due(2).is_none());
    }

    #[test]
    fn schedule_counts_from_the_tick_being_run() {
        let queue = ScheduledFunctionQueue::new();
        assert_eq!(queue.now(7), 7);
        queue
            .current_tick
            .store(8, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(queue.now(7), 8);
    }
}
