//! Processing Progress and Status Events interface (FR-06, FR-29, FR-30, NFR-08).
//!
//! Exposes job lifecycle statuses, progress data, reactive event subscriptions,
//! and aggregate/per-item status queries without requiring the UI to read queue internals.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Lifecycle state of a background processing job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobStatus {
    Queued,
    Running,
    Paused,
    Completed,
    Failed { reason: String },
}

/// Progress snapshot for a single item in the processing pipeline.
#[derive(Debug, Clone, PartialEq)]
pub struct JobProgress {
    pub item_id: u64,
    pub status: JobStatus,
    /// Progress percentage in `0.0..=100.0`.
    pub percent: f32,
    pub stage: String,
}

/// Aggregate counts across all tracked processing jobs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueCounts {
    pub queued: usize,
    pub running: usize,
    pub paused: usize,
    pub completed: usize,
    pub failed: usize,
}

impl QueueCounts {
    pub fn total(&self) -> usize {
        self.queued + self.running + self.paused + self.completed + self.failed
    }
}

/// Event emitted whenever a job's status or progress changes.
#[derive(Debug, Clone, PartialEq)]
pub struct ProgressEvent {
    pub item_id: u64,
    pub status: JobStatus,
    pub percent: f32,
    pub stage: String,
}

type Listener = Box<dyn Fn(&ProgressEvent) + Send + Sync>;

/// Thread-safe progress & status event bus and queryable state store.
#[derive(Default)]
pub struct ProgressTracker {
    jobs: HashMap<u64, JobProgress>,
    listeners: Vec<Listener>,
}

impl ProgressTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Wraps `ProgressTracker` in an `Arc<Mutex<_>>` for sharing between workers and UI.
    pub fn shared() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::new()))
    }

    /// Registers a listener invoked synchronously on every state or progress change.
    pub fn subscribe<F>(&mut self, listener: F)
    where
        F: Fn(&ProgressEvent) + Send + Sync + 'static,
    {
        self.listeners.push(Box::new(listener));
    }

    /// Updates or inserts a job's status and progress, emitting a `ProgressEvent`.
    pub fn update_job(
        &mut self,
        item_id: u64,
        status: JobStatus,
        percent: f32,
        stage: impl Into<String>,
    ) {
        let clamped = percent.clamp(0.0, 100.0);
        let stage = stage.into();

        let progress = JobProgress {
            item_id,
            status: status.clone(),
            percent: clamped,
            stage: stage.clone(),
        };
        self.jobs.insert(item_id, progress);

        let event = ProgressEvent {
            item_id,
            status,
            percent: clamped,
            stage,
        };
        for listener in &self.listeners {
            listener(&event);
        }
    }

    pub fn mark_queued(&mut self, item_id: u64) {
        self.update_job(item_id, JobStatus::Queued, 0.0, "queued");
    }

    pub fn mark_running(&mut self, item_id: u64, percent: f32, stage: impl Into<String>) {
        self.update_job(item_id, JobStatus::Running, percent, stage);
    }

    pub fn mark_paused(&mut self, item_id: u64, percent: f32) {
        self.update_job(item_id, JobStatus::Paused, percent, "paused");
    }

    pub fn mark_completed(&mut self, item_id: u64) {
        self.update_job(item_id, JobStatus::Completed, 100.0, "completed");
    }

    pub fn mark_failed(&mut self, item_id: u64, reason: impl Into<String>) {
        self.update_job(
            item_id,
            JobStatus::Failed {
                reason: reason.into(),
            },
            0.0,
            "failed",
        );
    }

    /// Queries the current status and progress of a single item.
    pub fn get_status(&self, item_id: u64) -> Option<&JobProgress> {
        self.jobs.get(&item_id)
    }

    /// Queries aggregate counts across all tracked items.
    pub fn counts(&self) -> QueueCounts {
        let mut counts = QueueCounts::default();
        for job in self.jobs.values() {
            match job.status {
                JobStatus::Queued => counts.queued += 1,
                JobStatus::Running => counts.running += 1,
                JobStatus::Paused => counts.paused += 1,
                JobStatus::Completed => counts.completed += 1,
                JobStatus::Failed { .. } => counts.failed += 1,
            }
        }
        counts
    }

    /// Returns all failed items with their failure reasons.
    pub fn failed_items(&self) -> Vec<(u64, &str)> {
        self.jobs
            .iter()
            .filter_map(|(&id, job)| match &job.status {
                JobStatus::Failed { reason } => Some((id, reason.as_str())),
                _ => None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn emits_events_and_tracks_counts_and_failure_reasons() {
        let mut tracker = ProgressTracker::new();
        let received = Arc::new(Mutex::new(Vec::<ProgressEvent>::new()));
        let rec_clone = Arc::clone(&received);

        tracker.subscribe(move |ev| {
            rec_clone.lock().unwrap().push(ev.clone());
        });

        tracker.mark_queued(1);
        tracker.mark_running(1, 50.0, "analyzing");
        tracker.mark_completed(1);

        tracker.mark_queued(2);
        tracker.mark_paused(2, 20.0);

        tracker.mark_failed(3, "unsupported codec");

        let events = received.lock().unwrap();
        assert_eq!(events.len(), 6);
        assert_eq!(events[1].percent, 50.0);
        assert_eq!(events[1].stage, "analyzing");

        let counts = tracker.counts();
        assert_eq!(counts.completed, 1);
        assert_eq!(counts.paused, 1);
        assert_eq!(counts.failed, 1);
        assert_eq!(counts.total(), 3);

        assert_eq!(
            tracker.get_status(3).unwrap().status,
            JobStatus::Failed {
                reason: "unsupported codec".into()
            }
        );
        assert_eq!(tracker.failed_items(), vec![(3, "unsupported codec")]);
    }
}
