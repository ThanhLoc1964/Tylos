//! Bounded sequenced event journal enabling lossless mid-turn reconnect and
//! `since_seq` replay for UI and CLI daemon subscribers.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use tylos_ipc::DaemonEvent;

const DEFAULT_JOURNAL_CAPACITY: usize = 2048;

/// Monotonically sequenced ring buffer of recent [`DaemonEvent`]s.
pub struct EventJournal {
    next_seq: AtomicU64,
    capacity: usize,
    entries: Mutex<VecDeque<(u64, DaemonEvent)>>,
}

impl Default for EventJournal {
    fn default() -> Self {
        Self::new(DEFAULT_JOURNAL_CAPACITY)
    }
}

impl EventJournal {
    pub fn new(capacity: usize) -> Self {
        Self {
            next_seq: AtomicU64::new(1),
            capacity: capacity.max(64),
            entries: Mutex::new(VecDeque::with_capacity(capacity.min(4096))),
        }
    }

    /// Appends `event` to the ring journal, stamping its assigned sequence number, and returns `(seq, stamped_event)`.
    pub fn record_stamped(&self, event: DaemonEvent) -> (u64, DaemonEvent) {
        let seq = self.next_seq.fetch_add(1, Ordering::SeqCst);
        let stamped = event.with_seq(seq);
        let mut guard = self.entries.lock().expect("event journal lock poisoned");
        if guard.len() >= self.capacity {
            guard.pop_front();
        }
        guard.push_back((seq, stamped.clone()));
        (seq, stamped)
    }

    /// Appends `event` to the ring journal and returns its assigned sequence number.
    pub fn record(&self, event: DaemonEvent) -> u64 {
        self.record_stamped(event).0
    }

    /// Returns the most recently assigned sequence number (`0` if empty).
    pub fn latest_seq(&self) -> u64 {
        self.next_seq.load(Ordering::SeqCst).saturating_sub(1)
    }

    /// Returns all retained events with `seq > since_seq`, optionally filtered by `task_id`.
    pub fn replay_since(&self, since_seq: u64, task_filter: Option<&str>) -> Vec<(u64, DaemonEvent)> {
        let guard = self.entries.lock().expect("event journal lock poisoned");
        guard
            .iter()
            .filter(|(seq, ev)| *seq > since_seq && event_matches_task(ev, task_filter))
            .cloned()
            .collect()
    }
}

pub fn event_matches_task(ev: &DaemonEvent, task_filter: Option<&str>) -> bool {
    let Some(tid) = task_filter else {
        return true;
    };
    match ev {
        DaemonEvent::Agent { event, .. } => event.task_id() == tid,
        DaemonEvent::TaskUpdated { task, .. } => task.id == tid,
        DaemonEvent::DaemonStopping => true,
        DaemonEvent::Heartbeat { .. } => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_assigns_monotonic_seq_and_replays_since() {
        let j = EventJournal::new(64);
        assert_eq!(j.latest_seq(), 0);
        let s1 = j.record(DaemonEvent::Heartbeat { seq: 1 });
        let s2 = j.record(DaemonEvent::DaemonStopping);
        assert_eq!(s1, 1);
        assert_eq!(s2, 2);
        assert_eq!(j.latest_seq(), 2);

        let replayed = j.replay_since(1, None);
        assert_eq!(replayed.len(), 1);
        assert_eq!(replayed[0].0, 2);
    }
}
