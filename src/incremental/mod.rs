//! Incremental processing change-detection and manual/batch reprocessing (NFR-11, FR-23, FR-06).

use std::collections::{HashMap, VecDeque};

/// Change marker stored per media item to detect whether analysis can be skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeMarker {
    pub content_hash: u64,
    pub modified_epoch_ms: u128,
    pub analysis_version: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueReason {
    New,
    Changed,
    VersionUpgrade,
    ManualReprocess,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedJob {
    pub item_id: u64,
    pub reason: QueueReason,
}

/// Tracks per-item change markers, deduplicated pending queue jobs, and latest analysis results.
#[derive(Debug, Default)]
pub struct IncrementalTracker {
    markers: HashMap<u64, ChangeMarker>,
    results: HashMap<u64, String>,
    queue: VecDeque<QueuedJob>,
}

impl IncrementalTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Evaluates an item against its stored `ChangeMarker`.
    /// Returns `Some(QueueReason)` and enqueues it if new/changed/upgraded, or `None` if unchanged.
    pub fn evaluate(&mut self, item_id: u64, marker: ChangeMarker) -> Option<QueueReason> {
        let reason = match self.markers.get(&item_id) {
            None => QueueReason::New,
            Some(prev) if prev.content_hash != marker.content_hash || prev.modified_epoch_ms != marker.modified_epoch_ms => {
                QueueReason::Changed
            }
            Some(prev) if prev.analysis_version != marker.analysis_version => {
                QueueReason::VersionUpgrade
            }
            Some(_) => return None,
        };

        self.enqueue_unique(item_id, reason);
        Some(reason)
    }

    /// Explicitly queues selected items for reprocessing (FR-23) without duplicating queue entries.
    pub fn queue_reprocess(&mut self, item_ids: &[u64]) -> usize {
        let mut added = 0;
        for &id in item_ids {
            if self.enqueue_unique(id, QueueReason::ManualReprocess) {
                added += 1;
            }
        }
        added
    }

    /// Records completed analysis, replacing any previous marker and result without duplicates.
    pub fn record_completed(&mut self, item_id: u64, marker: ChangeMarker, result_summary: impl Into<String>) {
        self.markers.insert(item_id, marker);
        self.results.insert(item_id, result_summary.into());
    }

    pub fn pop_next(&mut self) -> Option<QueuedJob> {
        self.queue.pop_front()
    }

    pub fn pending_count(&self) -> usize {
        self.queue.len()
    }

    pub fn get_marker(&self, item_id: u64) -> Option<ChangeMarker> {
        self.markers.get(&item_id).copied()
    }

    pub fn get_result(&self, item_id: u64) -> Option<&str> {
        self.results.get(&item_id).map(|s| s.as_str())
    }

    pub fn result_count(&self) -> usize {
        self.results.len()
    }

    fn enqueue_unique(&mut self, item_id: u64, reason: QueueReason) -> bool {
        if let Some(existing) = self.queue.iter_mut().find(|j| j.item_id == item_id) {
            existing.reason = reason;
            false
        } else {
            self.queue.push_back(QueuedJob { item_id, reason });
            true
        }
    }
}

/// Deterministic 64-bit FNV-1a content hash for lightweight change detection.
pub fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_unchanged_and_queues_new_or_changed() {
        let mut tracker = IncrementalTracker::new();
        let m1 = ChangeMarker {
            content_hash: hash_bytes(b"photo-bytes"),
            modified_epoch_ms: 1_700_000_000_000,
            analysis_version: 1,
        };

        assert_eq!(tracker.evaluate(1, m1), Some(QueueReason::New));
        let job = tracker.pop_next().unwrap();
        assert_eq!(job.item_id, 1);
        tracker.record_completed(1, m1, "v1 result");

        // Unchanged marker is skipped.
        assert_eq!(tracker.evaluate(1, m1), None);
        assert_eq!(tracker.pending_count(), 0);

        // Modified content hash triggers re-queue.
        let m1_changed = ChangeMarker {
            content_hash: hash_bytes(b"edited-photo-bytes"),
            ..m1
        };
        assert_eq!(tracker.evaluate(1, m1_changed), Some(QueueReason::Changed));
        tracker.pop_next();
        tracker.record_completed(1, m1_changed, "v1 updated");

        // Version upgrade triggers re-queue.
        let m1_v2 = ChangeMarker {
            analysis_version: 2,
            ..m1_changed
        };
        assert_eq!(tracker.evaluate(1, m1_v2), Some(QueueReason::VersionUpgrade));
        assert_eq!(tracker.pending_count(), 1);
    }

    #[test]
    fn manual_reprocess_replaces_results_without_duplicates() {
        let mut tracker = IncrementalTracker::new();
        let m = ChangeMarker {
            content_hash: hash_bytes(b"img"),
            modified_epoch_ms: 100,
            analysis_version: 1,
        };
        tracker.record_completed(10, m, "old result");

        assert_eq!(tracker.queue_reprocess(&[10, 10]), 1);
        assert_eq!(tracker.pending_count(), 1);

        let job = tracker.pop_next().unwrap();
        assert_eq!(job.reason, QueueReason::ManualReprocess);
        tracker.record_completed(10, m, "new result");

        assert_eq!(tracker.result_count(), 1);
        assert_eq!(tracker.get_result(10), Some("new result"));
    }
}
