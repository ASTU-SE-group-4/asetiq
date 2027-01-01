//! Processing Queue UI state & controller (FR-06, FR-30, FR-31, FR-33, UC-08, NFR-03, NFR-04, NFR-08).
//!
//! Consumes live `ProgressEvent` updates from `crate::progress` (#42) without reading queue
//! internals, and emits typed `QueueCommand` values for the background worker pool (`#33`–`#38`).

use std::collections::BTreeMap;
use std::fmt;

use crate::progress::{JobStatus, ProgressEvent, QueueCounts};

/// Minimum configurable memory cap (MB) for background processing.
pub const MIN_MEMORY_LIMIT_MB: usize = 256;

/// Maximum configurable concurrent worker count exposed in the UI.
pub const MAX_CONCURRENT_JOBS: usize = 16;

/// User-configurable priority for queued or paused background jobs (FR-30).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JobPriority {
    Low = 0,
    #[default]
    Normal = 1,
    High = 2,
    Urgent = 3,
}

/// Filter applied to the Processing Queue view list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QueueFilter {
    #[default]
    All,
    Queued,
    Running,
    Paused,
    Completed,
    Failed,
}

/// Configurable CPU, GPU, and memory limits for background processing (FR-30, FR-31, NFR-04).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLimits {
    /// Maximum CPU budget as a percentage (`1..=100`).
    pub max_cpu_percent: u8,
    /// Maximum RAM budget in megabytes (`>= MIN_MEMORY_LIMIT_MB`).
    pub max_memory_mb: usize,
    /// Whether GPU acceleration should be used when available (FR-31).
    pub use_gpu: bool,
    /// Optional VRAM budget cap in megabytes when GPU acceleration is enabled.
    pub max_gpu_memory_mb: Option<usize>,
    /// Automatically fall back to CPU when GPU memory is insufficient (FR-31, NFR-04).
    pub cpu_fallback_on_low_vram: bool,
    /// Maximum number of concurrent jobs (`1..=MAX_CONCURRENT_JOBS`).
    pub max_concurrent_jobs: usize,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_cpu_percent: 75,
            max_memory_mb: 1536,
            use_gpu: true,
            max_gpu_memory_mb: None,
            cpu_fallback_on_low_vram: true,
            max_concurrent_jobs: 1,
        }
    }
}

impl ResourceLimits {
    /// Validates that all configured resource limits fall within safe bounds.
    pub fn validate(&self) -> Result<(), QueueUiError> {
        if self.max_cpu_percent == 0 || self.max_cpu_percent > 100 {
            return Err(QueueUiError::InvalidResourceLimit(format!(
                "CPU limit must be between 1 and 100%, got {}%",
                self.max_cpu_percent
            )));
        }
        if self.max_memory_mb < MIN_MEMORY_LIMIT_MB {
            return Err(QueueUiError::InvalidResourceLimit(format!(
                "Memory limit must be at least {MIN_MEMORY_LIMIT_MB} MB, got {} MB",
                self.max_memory_mb
            )));
        }
        if let Some(vram) = self.max_gpu_memory_mb {
            if vram == 0 {
                return Err(QueueUiError::InvalidResourceLimit(
                    "GPU memory limit must be greater than 0 MB when specified".into(),
                ));
            }
        }
        if self.max_concurrent_jobs == 0 || self.max_concurrent_jobs > MAX_CONCURRENT_JOBS {
            return Err(QueueUiError::InvalidResourceLimit(format!(
                "Concurrent job limit must be between 1 and {MAX_CONCURRENT_JOBS}, got {}",
                self.max_concurrent_jobs
            )));
        }
        Ok(())
    }
}

/// Commands emitted by the Processing Queue UI to the background queue controller (NFR-08).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueCommand {
    PauseAll,
    ResumeAll,
    PauseJob { item_id: u64 },
    ResumeJob { item_id: u64 },
    SetPriority { item_id: u64, priority: JobPriority },
    RetryFailed { item_id: u64 },
    UpdateResourceLimits(ResourceLimits),
    SetLightweightMode { enabled: bool },
}

/// View-model row representing one job in the Processing Queue UI.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueJobRow {
    pub item_id: u64,
    pub label: Option<String>,
    pub status: JobStatus,
    /// Progress percentage in `0.0..=100.0`.
    pub percent: f32,
    pub stage: String,
    pub priority: JobPriority,
}

impl QueueJobRow {
    fn matches_filter(&self, filter: QueueFilter) -> bool {
        match filter {
            QueueFilter::All => true,
            QueueFilter::Queued => matches!(self.status, JobStatus::Queued),
            QueueFilter::Running => matches!(self.status, JobStatus::Running),
            QueueFilter::Paused => matches!(self.status, JobStatus::Paused),
            QueueFilter::Completed => matches!(self.status, JobStatus::Completed),
            QueueFilter::Failed => matches!(self.status, JobStatus::Failed { .. }),
        }
    }

    fn sort_group(&self) -> u8 {
        match self.status {
            JobStatus::Running => 0,
            JobStatus::Queued => 1,
            JobStatus::Paused => 2,
            JobStatus::Failed { .. } => 3,
            JobStatus::Completed => 4,
        }
    }
}

/// Errors returned by Processing Queue UI actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueUiError {
    JobNotFound(u64),
    InvalidTransition {
        item_id: u64,
        action: &'static str,
        status: String,
    },
    InvalidResourceLimit(String),
}

impl fmt::Display for QueueUiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::JobNotFound(id) => write!(f, "Job for item {id} not found in queue"),
            Self::InvalidTransition {
                item_id,
                action,
                status,
            } => write!(
                f,
                "Cannot {action} item {item_id} while status is {status}"
            ),
            Self::InvalidResourceLimit(msg) => write!(f, "Invalid resource limit: {msg}"),
        }
    }
}

impl std::error::Error for QueueUiError {}

/// UI state and command controller for the Processing Queue view (FR-06, FR-30, FR-31, FR-33).
#[derive(Debug, Clone)]
pub struct ProcessingQueueView {
    jobs: BTreeMap<u64, QueueJobRow>,
    filter: QueueFilter,
    globally_paused: bool,
    lightweight_mode: bool,
    limits: ResourceLimits,
    pending_commands: Vec<QueueCommand>,
    status_message: Option<String>,
}

impl Default for ProcessingQueueView {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessingQueueView {
    pub fn new() -> Self {
        Self {
            jobs: BTreeMap::new(),
            filter: QueueFilter::All,
            globally_paused: false,
            lightweight_mode: false,
            limits: ResourceLimits::default(),
            pending_commands: Vec::new(),
            status_message: None,
        }
    }

    /// Applies an incoming `ProgressEvent` from `crate::progress::ProgressTracker`.
    pub fn apply_event(&mut self, event: &ProgressEvent) {
        let clamped = event.percent.clamp(0.0, 100.0);
        match self.jobs.get_mut(&event.item_id) {
            Some(row) => {
                row.status = event.status.clone();
                row.percent = clamped;
                row.stage = event.stage.clone();
            }
            None => {
                self.jobs.insert(
                    event.item_id,
                    QueueJobRow {
                        item_id: event.item_id,
                        label: None,
                        status: event.status.clone(),
                        percent: clamped,
                        stage: event.stage.clone(),
                        priority: JobPriority::Normal,
                    },
                );
            }
        }
    }

    /// Assigns a human-readable display label (e.g., filename) to a queue row.
    pub fn set_item_label(&mut self, item_id: u64, label: impl Into<String>) {
        if let Some(row) = self.jobs.get_mut(&item_id) {
            row.label = Some(label.into());
        }
    }

    pub fn set_filter(&mut self, filter: QueueFilter) {
        self.filter = filter;
    }

    pub fn filter(&self) -> QueueFilter {
        self.filter
    }

    pub fn is_globally_paused(&self) -> bool {
        self.globally_paused
    }

    pub fn lightweight_mode(&self) -> bool {
        self.lightweight_mode
    }

    pub fn resource_limits(&self) -> &ResourceLimits {
        &self.limits
    }

    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }

    pub fn get_job(&self, item_id: u64) -> Option<&QueueJobRow> {
        self.jobs.get(&item_id)
    }

    /// Returns aggregate counts matching `crate::progress::QueueCounts`.
    pub fn counts(&self) -> QueueCounts {
        let mut counts = QueueCounts::default();
        for row in self.jobs.values() {
            match row.status {
                JobStatus::Queued => counts.queued += 1,
                JobStatus::Running => counts.running += 1,
                JobStatus::Paused => counts.paused += 1,
                JobStatus::Completed => counts.completed += 1,
                JobStatus::Failed { .. } => counts.failed += 1,
            }
        }
        counts
    }

    /// Returns rows matching the current filter, sorted by lifecycle group, priority (desc), and ID.
    pub fn visible_jobs(&self) -> Vec<&QueueJobRow> {
        let mut rows: Vec<&QueueJobRow> = self
            .jobs
            .values()
            .filter(|r| r.matches_filter(self.filter))
            .collect();
        rows.sort_by(|a, b| {
            a.sort_group()
                .cmp(&b.sort_group())
                .then_with(|| b.priority.cmp(&a.priority))
                .then_with(|| a.item_id.cmp(&b.item_id))
        });
        rows
    }

    /// Returns all currently failed jobs for error inspection/retry.
    pub fn failed_jobs(&self) -> Vec<&QueueJobRow> {
        self.jobs
            .values()
            .filter(|r| matches!(r.status, JobStatus::Failed { .. }))
            .collect()
    }

    /// Pauses all background processing (FR-30, UC-08).
    pub fn pause_all(&mut self) -> QueueCommand {
        self.globally_paused = true;
        self.status_message = Some("Processing paused".into());
        let cmd = QueueCommand::PauseAll;
        self.pending_commands.push(cmd.clone());
        cmd
    }

    /// Resumes background processing (FR-30, UC-08).
    pub fn resume_all(&mut self) -> QueueCommand {
        self.globally_paused = false;
        self.status_message = Some("Processing resumed".into());
        let cmd = QueueCommand::ResumeAll;
        self.pending_commands.push(cmd.clone());
        cmd
    }

    /// Toggles Lightweight Mode (`FR-33`), which pauses AI model loading when enabled.
    pub fn set_lightweight_mode(&mut self, enabled: bool) -> QueueCommand {
        self.lightweight_mode = enabled;
        self.status_message = Some(if enabled {
            "Lightweight Mode enabled: AI analysis paused".into()
        } else {
            "Lightweight Mode disabled: unanalyzed files will be queued".into()
        });
        let cmd = QueueCommand::SetLightweightMode { enabled };
        self.pending_commands.push(cmd.clone());
        cmd
    }

    /// Requests pausing a specific queued or running job (FR-30).
    pub fn pause_job(&mut self, item_id: u64) -> Result<QueueCommand, QueueUiError> {
        let row = self
            .jobs
            .get_mut(&item_id)
            .ok_or(QueueUiError::JobNotFound(item_id))?;
        match &row.status {
            JobStatus::Queued | JobStatus::Running => {
                row.status = JobStatus::Paused;
                row.stage = "paused".into();
                let cmd = QueueCommand::PauseJob { item_id };
                self.pending_commands.push(cmd.clone());
                self.status_message = Some(format!("Paused item {item_id}"));
                Ok(cmd)
            }
            other => Err(QueueUiError::InvalidTransition {
                item_id,
                action: "pause",
                status: format!("{other:?}"),
            }),
        }
    }

    /// Requests resuming a paused job (FR-30).
    pub fn resume_job(&mut self, item_id: u64) -> Result<QueueCommand, QueueUiError> {
        let row = self
            .jobs
            .get_mut(&item_id)
            .ok_or(QueueUiError::JobNotFound(item_id))?;
        match &row.status {
            JobStatus::Paused => {
                row.status = JobStatus::Queued;
                row.stage = "queued".into();
                let cmd = QueueCommand::ResumeJob { item_id };
                self.pending_commands.push(cmd.clone());
                self.status_message = Some(format!("Resumed item {item_id}"));
                Ok(cmd)
            }
            other => Err(QueueUiError::InvalidTransition {
                item_id,
                action: "resume",
                status: format!("{other:?}"),
            }),
        }
    }

    /// Updates the priority of a queued or paused job (FR-30).
    pub fn prioritize_job(
        &mut self,
        item_id: u64,
        priority: JobPriority,
    ) -> Result<QueueCommand, QueueUiError> {
        let row = self
            .jobs
            .get_mut(&item_id)
            .ok_or(QueueUiError::JobNotFound(item_id))?;
        match &row.status {
            JobStatus::Queued | JobStatus::Paused => {
                row.priority = priority;
                let cmd = QueueCommand::SetPriority { item_id, priority };
                self.pending_commands.push(cmd.clone());
                self.status_message = Some(format!("Set item {item_id} priority to {priority:?}"));
                Ok(cmd)
            }
            other => Err(QueueUiError::InvalidTransition {
                item_id,
                action: "prioritize",
                status: format!("{other:?}"),
            }),
        }
    }

    /// Requests retrying a failed job.
    pub fn retry_failed(&mut self, item_id: u64) -> Result<QueueCommand, QueueUiError> {
        let row = self
            .jobs
            .get_mut(&item_id)
            .ok_or(QueueUiError::JobNotFound(item_id))?;
        match &row.status {
            JobStatus::Failed { .. } => {
                row.status = JobStatus::Queued;
                row.percent = 0.0;
                row.stage = "queued".into();
                let cmd = QueueCommand::RetryFailed { item_id };
                self.pending_commands.push(cmd.clone());
                self.status_message = Some(format!("Queued item {item_id} for retry"));
                Ok(cmd)
            }
            other => Err(QueueUiError::InvalidTransition {
                item_id,
                action: "retry",
                status: format!("{other:?}"),
            }),
        }
    }

    /// Validates and applies updated CPU/GPU/memory resource limits (FR-30, FR-31).
    pub fn set_resource_limits(
        &mut self,
        limits: ResourceLimits,
    ) -> Result<QueueCommand, QueueUiError> {
        limits.validate()?;
        self.limits = limits.clone();
        let cmd = QueueCommand::UpdateResourceLimits(limits);
        self.pending_commands.push(cmd.clone());
        self.status_message = Some("Resource limits updated".into());
        Ok(cmd)
    }

    /// Drains queued UI commands to dispatch to the background worker pool.
    pub fn drain_commands(&mut self) -> Vec<QueueCommand> {
        std::mem::take(&mut self.pending_commands)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::progress::ProgressTracker;
    use std::sync::{Arc, Mutex};

    #[test]
    fn receives_live_progress_events_tracks_counts_and_filters() {
        let view = Arc::new(Mutex::new(ProcessingQueueView::new()));
        let view_listener = Arc::clone(&view);
        let mut tracker = ProgressTracker::new();
        tracker.subscribe(move |event| {
            view_listener.lock().unwrap().apply_event(event);
        });

        tracker.mark_queued(1);
        tracker.mark_running(2, 42.5, "ocr");
        tracker.mark_paused(3, 15.0);
        tracker.mark_completed(4);
        tracker.mark_failed(5, "corrupt header");

        let mut view = view.lock().unwrap();
        view.set_item_label(2, "receipt.png");
        assert_eq!(view.get_job(2).unwrap().label.as_deref(), Some("receipt.png"));
        assert_eq!(view.get_job(2).unwrap().percent, 42.5);

        let counts = view.counts();
        assert_eq!(counts.queued, 1);
        assert_eq!(counts.running, 1);
        assert_eq!(counts.paused, 1);
        assert_eq!(counts.completed, 1);
        assert_eq!(counts.failed, 1);
        assert_eq!(counts.total(), 5);

        view.set_filter(QueueFilter::Failed);
        assert_eq!(view.visible_jobs().len(), 1);
        assert_eq!(view.visible_jobs()[0].item_id, 5);

        view.set_filter(QueueFilter::Running);
        assert_eq!(view.visible_jobs().len(), 1);
        assert_eq!(view.visible_jobs()[0].item_id, 2);
    }

    #[test]
    fn orders_visible_jobs_by_lifecycle_then_priority() {
        let mut view = ProcessingQueueView::new();
        view.apply_event(&ProgressEvent {
            item_id: 1,
            status: JobStatus::Completed,
            percent: 100.0,
            stage: "completed".into(),
        });
        view.apply_event(&ProgressEvent {
            item_id: 2,
            status: JobStatus::Queued,
            percent: 0.0,
            stage: "queued".into(),
        });
        view.apply_event(&ProgressEvent {
            item_id: 3,
            status: JobStatus::Queued,
            percent: 0.0,
            stage: "queued".into(),
        });
        view.apply_event(&ProgressEvent {
            item_id: 4,
            status: JobStatus::Running,
            percent: 10.0,
            stage: "caption".into(),
        });

        view.prioritize_job(3, JobPriority::Urgent).unwrap();
        let ids: Vec<u64> = view.visible_jobs().iter().map(|r| r.item_id).collect();
        assert_eq!(ids, vec![4, 3, 2, 1]);
    }

    #[test]
    fn pause_resume_and_prioritize_validate_transitions_and_emit_commands() {
        let mut view = ProcessingQueueView::new();
        view.apply_event(&ProgressEvent {
            item_id: 10,
            status: JobStatus::Running,
            percent: 50.0,
            stage: "embeddings".into(),
        });
        view.apply_event(&ProgressEvent {
            item_id: 11,
            status: JobStatus::Completed,
            percent: 100.0,
            stage: "completed".into(),
        });

        assert_eq!(view.pause_all(), QueueCommand::PauseAll);
        assert!(view.is_globally_paused());
        assert_eq!(view.resume_all(), QueueCommand::ResumeAll);
        assert!(!view.is_globally_paused());

        assert_eq!(
            view.pause_job(10).unwrap(),
            QueueCommand::PauseJob { item_id: 10 }
        );
        assert_eq!(view.get_job(10).unwrap().status, JobStatus::Paused);
        assert_eq!(
            view.prioritize_job(10, JobPriority::High).unwrap(),
            QueueCommand::SetPriority {
                item_id: 10,
                priority: JobPriority::High,
            }
        );
        assert_eq!(
            view.resume_job(10).unwrap(),
            QueueCommand::ResumeJob { item_id: 10 }
        );
        assert_eq!(view.get_job(10).unwrap().status, JobStatus::Queued);

        // Invalid transitions and missing jobs return typed errors.
        assert!(matches!(
            view.pause_job(11),
            Err(QueueUiError::InvalidTransition { .. })
        ));
        assert!(matches!(
            view.resume_job(10),
            Err(QueueUiError::InvalidTransition { .. })
        ));
        assert!(matches!(
            view.prioritize_job(11, JobPriority::Urgent),
            Err(QueueUiError::InvalidTransition { .. })
        ));
        assert!(matches!(
            view.pause_job(999),
            Err(QueueUiError::JobNotFound(999))
        ));

        let cmds = view.drain_commands();
        assert_eq!(cmds.len(), 5);
        assert!(view.drain_commands().is_empty());
    }

    #[test]
    fn validates_resource_limits_and_emits_update_command() {
        let mut view = ProcessingQueueView::new();
        assert!(view.resource_limits().cpu_fallback_on_low_vram);

        let valid = ResourceLimits {
            max_cpu_percent: 50,
            max_memory_mb: 1024,
            use_gpu: true,
            max_gpu_memory_mb: Some(2048),
            cpu_fallback_on_low_vram: true,
            max_concurrent_jobs: 2,
        };
        assert_eq!(
            view.set_resource_limits(valid.clone()).unwrap(),
            QueueCommand::UpdateResourceLimits(valid.clone())
        );
        assert_eq!(view.resource_limits(), &valid);

        let bad_cpu = ResourceLimits {
            max_cpu_percent: 0,
            ..valid.clone()
        };
        assert!(matches!(
            view.set_resource_limits(bad_cpu),
            Err(QueueUiError::InvalidResourceLimit(_))
        ));

        let bad_mem = ResourceLimits {
            max_memory_mb: 128,
            ..valid.clone()
        };
        assert!(matches!(
            view.set_resource_limits(bad_mem),
            Err(QueueUiError::InvalidResourceLimit(_))
        ));

        let bad_vram = ResourceLimits {
            max_gpu_memory_mb: Some(0),
            ..valid.clone()
        };
        assert!(matches!(
            view.set_resource_limits(bad_vram),
            Err(QueueUiError::InvalidResourceLimit(_))
        ));

        let bad_workers = ResourceLimits {
            max_concurrent_jobs: MAX_CONCURRENT_JOBS + 1,
            ..valid
        };
        assert!(matches!(
            view.set_resource_limits(bad_workers),
            Err(QueueUiError::InvalidResourceLimit(_))
        ));
    }

    #[test]
    fn retry_failed_and_lightweight_mode_toggle_emit_commands() {
        let mut view = ProcessingQueueView::new();
        view.apply_event(&ProgressEvent {
            item_id: 20,
            status: JobStatus::Failed {
                reason: "timeout".into(),
            },
            percent: 0.0,
            stage: "failed".into(),
        });
        assert_eq!(view.failed_jobs().len(), 1);
        assert_eq!(
            view.retry_failed(20).unwrap(),
            QueueCommand::RetryFailed { item_id: 20 }
        );
        assert!(view.failed_jobs().is_empty());
        assert_eq!(view.get_job(20).unwrap().status, JobStatus::Queued);

        assert_eq!(
            view.set_lightweight_mode(true),
            QueueCommand::SetLightweightMode { enabled: true }
        );
        assert!(view.lightweight_mode());
        assert!(view.status_message().unwrap().contains("Lightweight Mode"));
    }
}
