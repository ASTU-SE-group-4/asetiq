//! Repeatable synthetic benchmark harness for gallery, incremental hashing, and face grouping (NFR-11, SRS 7.2, Appendix A).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::face_grouping::{FaceEmbedding, IdentityGrouper};
use crate::gallery::{GalleryFilter, GalleryState, MediaItem, MediaType, SortField, SortOrder};
use crate::incremental::{hash_bytes, ChangeMarker, IncrementalTracker};

/// Proposed numeric targets from SRS 7.2 / Appendix A.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PerformanceTargets {
    pub max_gallery_query_ms: u128,
    pub max_incremental_batch_ms: u128,
    pub target_library_items: usize,
}

impl Default for PerformanceTargets {
    fn default() -> Self {
        Self {
            max_gallery_query_ms: 500,
            max_incremental_batch_ms: 500,
            target_library_items: 50_000,
        }
    }
}

/// Measured durations from a single benchmark run.
#[derive(Debug, Clone, PartialEq)]
pub struct BenchmarkReport {
    pub item_count: usize,
    pub gallery_query_duration: Duration,
    pub incremental_eval_duration: Duration,
    pub face_grouping_duration: Duration,
}

impl BenchmarkReport {
    pub fn meets_targets(&self, targets: &PerformanceTargets) -> bool {
        self.gallery_query_duration.as_millis() <= targets.max_gallery_query_ms
            && self.incremental_eval_duration.as_millis() <= targets.max_incremental_batch_ms
    }
}

/// Generates `count` synthetic `MediaItem` entries for repeatable benchmarking.
pub fn generate_synthetic_library(count: usize) -> Vec<MediaItem> {
    (0..count)
        .map(|i| {
            let is_video = i % 10 == 0;
            MediaItem {
                id: i as u64 + 1,
                name: format!("IMG_{i:06}.{}", if is_video { "mp4" } else { "jpg" }),
                path: PathBuf::from(format!("library/media_{i:06}.jpg")),
                media_type: if is_video {
                    MediaType::Video
                } else {
                    MediaType::Image
                },
                size_bytes: 1_000_000 + (i as u64 * 17),
                created_at_epoch: 1_700_000_000 + i as u64,
                tags: vec![if i % 3 == 0 { "outdoor" } else { "indoor" }.into()],
                is_duplicate: i % 25 == 0,
            }
        })
        .collect()
}

/// Runs repeatable benchmarks for gallery query/sort, incremental change-marker evaluation, and face grouping.
pub fn run_benchmarks(item_count: usize) -> BenchmarkReport {
    let items = generate_synthetic_library(item_count);

    let t_gallery = Instant::now();
    let mut gallery = GalleryState::new(items, 100);
    gallery.set_sort(SortField::Name, SortOrder::Asc);
    gallery.set_filter(GalleryFilter {
        media_type: Some(MediaType::Image),
        query: "outdoor".into(),
        duplicates_only: false,
    });
    let _visible = gallery.visible_items();
    let gallery_query_duration = t_gallery.elapsed();

    let t_inc = Instant::now();
    let mut tracker = IncrementalTracker::new();
    for i in 0..item_count {
        let marker = ChangeMarker {
            content_hash: hash_bytes(format!("payload_{i}").as_bytes()),
            modified_epoch_ms: 1_700_000_000_000 + i as u128,
            analysis_version: 1,
        };
        tracker.evaluate(i as u64 + 1, marker);
    }
    let incremental_eval_duration = t_inc.elapsed();

    let t_faces = Instant::now();
    let mut grouper = IdentityGrouper::new(0.85);
    let face_samples = item_count.min(200);
    for i in 0..face_samples {
        let bucket = (i % 5) as f32;
        grouper.add_face(FaceEmbedding {
            face_id: i as u64 + 1,
            media_id: i as u64 + 1,
            vector: vec![1.0, bucket * 0.5, 0.0],
        });
    }
    let face_grouping_duration = t_faces.elapsed();

    BenchmarkReport {
        item_count,
        gallery_query_duration,
        incremental_eval_duration,
        face_grouping_duration,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn benchmark_harness_runs_repeatably_within_targets() {
        let report = run_benchmarks(1_000);
        assert_eq!(report.item_count, 1_000);
        assert!(report.meets_targets(&PerformanceTargets::default()));
    }
}
