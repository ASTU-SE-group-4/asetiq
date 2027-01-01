//! Monitored Folders Configuration & Sync Status UI state & controller (FR-05, NFR-03, NFR-08, NFR-10, BR-01).
//!
//! # Scope & Module Boundary
//! Actual filesystem watching, OS event debouncing, and external change reconciliation are
//! provided by the **File Management** module through the non-blocking command/event contract:
//!
//! ```text
//! UI / MonitoredFoldersController
//!     -> MonitorCommand (via drain_commands)
//!     -> File Management watcher service (separate issue)
//!     -> MonitorEvent (via apply_event)
//!     -> UI / MonitoredFoldersController
//! ```
//!
//! This module contains no OS filesystem watcher, no polling/scanning loops, no background
//! threads, no SQLite persistence, and no GUI rendering code. Source files and monitored
//! directories are strictly read-only from monitoring and removal operations (`BR-01`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf, Prefix};

/// Monitoring lifecycle state of a single configured folder (FR-05).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum MonitorState {
    #[default]
    Active,
    Syncing,
    Error {
        message: String,
    },
}

impl fmt::Display for MonitorState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Active => write!(f, "Active"),
            Self::Syncing => write!(f, "Syncing"),
            Self::Error { message } => write!(f, "Error: {message}"),
        }
    }
}

/// External filesystem change reported by the File Management watcher (FR-05).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExternalFileChange {
    Added { path: PathBuf },
    Modified { path: PathBuf },
    Renamed { from: PathBuf, to: PathBuf },
    Moved { from: PathBuf, to: PathBuf },
    Deleted { path: PathBuf },
}

/// Aggregated counts of external filesystem changes for a monitored folder sync event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FolderSyncReport {
    pub added: usize,
    pub modified: usize,
    pub renamed: usize,
    pub moved: usize,
    pub deleted: usize,
}

impl FolderSyncReport {
    /// Builds a `FolderSyncReport` by counting each variant in `changes`.
    pub fn from_changes(changes: &[ExternalFileChange]) -> Self {
        let mut report = Self::default();
        for change in changes {
            report.record_change(change);
        }
        report
    }

    pub fn record_change(&mut self, change: &ExternalFileChange) {
        match change {
            ExternalFileChange::Added { .. } => self.added += 1,
            ExternalFileChange::Modified { .. } => self.modified += 1,
            ExternalFileChange::Renamed { .. } => self.renamed += 1,
            ExternalFileChange::Moved { .. } => self.moved += 1,
            ExternalFileChange::Deleted { .. } => self.deleted += 1,
        }
    }

    pub fn total(&self) -> usize {
        self.added + self.modified + self.renamed + self.moved + self.deleted
    }

    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }

    /// Formats a concise human-readable summary of non-zero change counts.
    pub fn summary_text(&self) -> String {
        let mut parts = Vec::with_capacity(5);
        if self.added > 0 {
            parts.push(format!("{} added", self.added));
        }
        if self.modified > 0 {
            parts.push(format!("{} modified", self.modified));
        }
        if self.renamed > 0 {
            parts.push(format!("{} renamed", self.renamed));
        }
        if self.moved > 0 {
            parts.push(format!("{} moved", self.moved));
        }
        if self.deleted > 0 {
            parts.push(format!("{} deleted", self.deleted));
        }
        if parts.is_empty() {
            "No changes".to_string()
        } else {
            parts.join(", ")
        }
    }
}

/// Configuration and live sync status for a single monitored folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitoredFolder {
    pub id: String,
    pub library_id: String,
    pub path: PathBuf,
    pub state: MonitorState,
    pub last_synced_at_epoch_ms: Option<u128>,
    pub last_error: Option<String>,
    pub last_change_summary: Option<FolderSyncReport>,
}

/// Library-scoped notification surfaced when external changes or sync errors occur (FR-05, NFR-03).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncNotification {
    pub id: u64,
    pub timestamp_epoch_ms: u128,
    pub library_id: String,
    pub folder_id: String,
    pub folder_path: PathBuf,
    pub changes: Vec<ExternalFileChange>,
    pub report: FolderSyncReport,
    pub message: String,
}

/// Commands emitted by the UI controller for the File Management watcher service (NFR-08).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorCommand {
    AddFolder {
        library_id: String,
        folder_id: String,
        path: PathBuf,
    },
    RemoveFolder {
        library_id: String,
        folder_id: String,
        path: PathBuf,
    },
    SyncFolder {
        library_id: String,
        folder_id: String,
        path: PathBuf,
    },
    SyncAll {
        library_id: String,
    },
}

impl MonitorCommand {
    pub fn library_id(&self) -> &str {
        match self {
            Self::AddFolder { library_id, .. }
            | Self::RemoveFolder { library_id, .. }
            | Self::SyncFolder { library_id, .. }
            | Self::SyncAll { library_id } => library_id,
        }
    }
}

/// Events pushed by the File Management watcher service into the UI controller (FR-05, NFR-03).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitorEvent {
    StateChanged {
        library_id: String,
        folder_id: String,
        state: MonitorState,
        timestamp_epoch_ms: Option<u128>,
    },
    SyncStarted {
        library_id: String,
        folder_id: String,
        timestamp_epoch_ms: u128,
    },
    SyncCompleted {
        library_id: String,
        folder_id: String,
        timestamp_epoch_ms: u128,
        report: Option<FolderSyncReport>,
    },
    ChangesDetected {
        library_id: String,
        folder_id: String,
        timestamp_epoch_ms: u128,
        changes: Vec<ExternalFileChange>,
    },
    Error {
        library_id: String,
        folder_id: String,
        message: String,
        timestamp_epoch_ms: u128,
    },
}

impl MonitorEvent {
    pub fn library_id(&self) -> &str {
        match self {
            Self::StateChanged { library_id, .. }
            | Self::SyncStarted { library_id, .. }
            | Self::SyncCompleted { library_id, .. }
            | Self::ChangesDetected { library_id, .. }
            | Self::Error { library_id, .. } => library_id,
        }
    }
}

/// Typed errors returned by monitored-folder validation, command, and event handling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MonitoredFoldersError {
    InvalidLibraryId(String),
    EmptyPath,
    PathNotFound(PathBuf),
    NotADirectory(PathBuf),
    DuplicateFolder(PathBuf),
    NestedFolder {
        candidate: PathBuf,
        existing: PathBuf,
    },
    FolderNotFound(String),
    LibraryMismatch {
        expected: String,
        found: String,
    },
    InvalidEvent(String),
    InvalidCommand(String),
}

impl fmt::Display for MonitoredFoldersError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLibraryId(msg) => write!(f, "Invalid library ID: {msg}"),
            Self::EmptyPath => write!(f, "Monitored folder path cannot be empty"),
            Self::PathNotFound(p) => write!(f, "Folder does not exist: {}", p.display()),
            Self::NotADirectory(p) => {
                write!(f, "Monitored path must be a directory: {}", p.display())
            }
            Self::DuplicateFolder(p) => {
                write!(f, "Folder is already monitored: {}", p.display())
            }
            Self::NestedFolder {
                candidate,
                existing,
            } => write!(
                f,
                "Folder \"{}\" overlaps with already monitored folder \"{}\"",
                candidate.display(),
                existing.display()
            ),
            Self::FolderNotFound(id) => write!(f, "Monitored folder not found: {id}"),
            Self::LibraryMismatch { expected, found } => {
                write!(f, "Library mismatch: expected '{expected}', got '{found}'")
            }
            Self::InvalidEvent(msg) => write!(f, "Invalid monitor event: {msg}"),
            Self::InvalidCommand(msg) => write!(f, "Invalid monitor command: {msg}"),
        }
    }
}

impl std::error::Error for MonitoredFoldersError {}

/// Read-only snapshot view model for a Settings UI rendering monitored folders and sync status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitoredFoldersViewModel {
    pub library_id: String,
    pub folders: Vec<MonitoredFolder>,
    pub notifications: Vec<SyncNotification>,
    pub active_count: usize,
    pub syncing_count: usize,
    pub error_count: usize,
    pub pending_command_count: usize,
    pub status_message: Option<String>,
}

/// Non-blocking, library-scoped UI state and controller for monitored folders (FR-05, NFR-03, NFR-08).
#[derive(Debug, Clone)]
pub struct MonitoredFoldersController {
    library_id: String,
    folders: BTreeMap<String, MonitoredFolder>,
    notifications: Vec<SyncNotification>,
    pending_commands: Vec<MonitorCommand>,
    next_notification_id: u64,
    status_message: Option<String>,
}

impl MonitoredFoldersController {
    /// Creates a new controller scoped strictly to `library_id`.
    pub fn new(library_id: impl Into<String>) -> Result<Self, MonitoredFoldersError> {
        let library_id = validate_library_id(library_id)?;
        Ok(Self {
            library_id,
            folders: BTreeMap::new(),
            notifications: Vec::new(),
            pending_commands: Vec::new(),
            next_notification_id: 1,
            status_message: None,
        })
    }

    pub fn library_id(&self) -> &str {
        &self.library_id
    }

    /// Switches this controller to `library_id`, clearing all previous library state,
    /// notifications, status messages, and pending commands to prevent cross-library leakage.
    pub fn switch_library(
        &mut self,
        library_id: impl Into<String>,
    ) -> Result<(), MonitoredFoldersError> {
        let next_id = validate_library_id(library_id)?;
        self.library_id = next_id;
        self.folders.clear();
        self.notifications.clear();
        self.pending_commands.clear();
        self.status_message = None;
        Ok(())
    }

    /// Validates and adds a directory to the active library's monitored folders without modifying
    /// the filesystem (`BR-01`), queueing `MonitorCommand::AddFolder`.
    pub fn add_folder(
        &mut self,
        path: impl Into<PathBuf>,
    ) -> Result<String, MonitoredFoldersError> {
        let raw_path = path.into();
        if raw_path.as_os_str().is_empty() || raw_path.to_string_lossy().trim().is_empty() {
            return Err(MonitoredFoldersError::EmptyPath);
        }
        if !raw_path.exists() {
            return Err(MonitoredFoldersError::PathNotFound(raw_path));
        }
        if !raw_path.is_dir() {
            return Err(MonitoredFoldersError::NotADirectory(raw_path));
        }

        let normalized = normalize_existing_or_lexical(&raw_path);
        let candidate_comps = path_comparison_components(&normalized);

        for existing in self.folders.values() {
            let existing_comps = path_comparison_components(&existing.path);
            if candidate_comps == existing_comps {
                return Err(MonitoredFoldersError::DuplicateFolder(
                    existing.path.clone(),
                ));
            }
            if comps_inside_or_same(&candidate_comps, &existing_comps)
                || comps_inside_or_same(&existing_comps, &candidate_comps)
            {
                return Err(MonitoredFoldersError::NestedFolder {
                    candidate: normalized,
                    existing: existing.path.clone(),
                });
            }
        }

        let folder_id = stable_folder_id_from_components(&candidate_comps);
        let folder = MonitoredFolder {
            id: folder_id.clone(),
            library_id: self.library_id.clone(),
            path: normalized.clone(),
            state: MonitorState::Active,
            last_synced_at_epoch_ms: None,
            last_error: None,
            last_change_summary: None,
        };

        self.folders.insert(folder_id.clone(), folder);
        self.pending_commands.push(MonitorCommand::AddFolder {
            library_id: self.library_id.clone(),
            folder_id: folder_id.clone(),
            path: normalized.clone(),
        });
        self.status_message = Some(format!(
            "Added monitored folder \"{}\"",
            normalized.display()
        ));
        Ok(folder_id)
    }

    /// Removes a monitored folder from configuration and queues `MonitorCommand::RemoveFolder`.
    ///
    /// Never deletes or modifies the user's folder or files on disk (`BR-01`).
    pub fn remove_folder(
        &mut self,
        folder_id: &str,
    ) -> Result<MonitoredFolder, MonitoredFoldersError> {
        let removed = self
            .folders
            .remove(folder_id)
            .ok_or_else(|| MonitoredFoldersError::FolderNotFound(folder_id.to_string()))?;

        self.pending_commands.push(MonitorCommand::RemoveFolder {
            library_id: self.library_id.clone(),
            folder_id: removed.id.clone(),
            path: removed.path.clone(),
        });
        self.status_message = Some(format!(
            "Removed monitored folder \"{}\" (files kept)",
            removed.path.display()
        ));
        Ok(removed)
    }

    /// Queues a manual sync request for a single monitored folder.
    pub fn request_sync_folder(
        &mut self,
        folder_id: &str,
    ) -> Result<MonitorCommand, MonitoredFoldersError> {
        let folder = self
            .folders
            .get(folder_id)
            .ok_or_else(|| MonitoredFoldersError::FolderNotFound(folder_id.to_string()))?;

        let cmd = MonitorCommand::SyncFolder {
            library_id: self.library_id.clone(),
            folder_id: folder.id.clone(),
            path: folder.path.clone(),
        };
        self.pending_commands.push(cmd.clone());
        self.status_message = Some(format!("Requested sync for \"{}\"", folder.path.display()));
        Ok(cmd)
    }

    /// Queues a manual sync request covering all monitored folders for the active library.
    pub fn request_sync_all(&mut self) -> MonitorCommand {
        let cmd = MonitorCommand::SyncAll {
            library_id: self.library_id.clone(),
        };
        self.pending_commands.push(cmd.clone());
        self.status_message = Some("Requested sync for all monitored folders".to_string());
        cmd
    }

    /// Validates that a `MonitorCommand` targets the active library and carries valid fields.
    pub fn validate_command(&self, command: &MonitorCommand) -> Result<(), MonitoredFoldersError> {
        self.ensure_library(command.library_id())?;
        match command {
            MonitorCommand::AddFolder {
                folder_id, path, ..
            } => {
                if folder_id.trim().is_empty() {
                    return Err(MonitoredFoldersError::InvalidCommand(
                        "AddFolder folder_id cannot be empty".into(),
                    ));
                }
                if path.as_os_str().is_empty() {
                    return Err(MonitoredFoldersError::EmptyPath);
                }
            }
            MonitorCommand::RemoveFolder { folder_id, .. }
            | MonitorCommand::SyncFolder { folder_id, .. } => {
                if folder_id.trim().is_empty() {
                    return Err(MonitoredFoldersError::InvalidCommand(
                        "folder_id cannot be empty".into(),
                    ));
                }
                if !self.folders.contains_key(folder_id) {
                    return Err(MonitoredFoldersError::FolderNotFound(folder_id.clone()));
                }
            }
            MonitorCommand::SyncAll { .. } => {}
        }
        Ok(())
    }

    /// Validates and queues an external `MonitorCommand`, rejecting commands for another library.
    pub fn enqueue_command(
        &mut self,
        command: MonitorCommand,
    ) -> Result<(), MonitoredFoldersError> {
        self.validate_command(&command)?;
        self.pending_commands.push(command);
        Ok(())
    }

    /// Returns all queued commands for the File Management watcher and empties the queue.
    pub fn drain_commands(&mut self) -> Vec<MonitorCommand> {
        std::mem::take(&mut self.pending_commands)
    }

    pub fn pending_command_count(&self) -> usize {
        self.pending_commands.len()
    }

    /// Applies an incoming non-blocking `MonitorEvent` from the File Management watcher (NFR-03).
    ///
    /// Events belonging to another library are rejected with `MonitoredFoldersError::LibraryMismatch`.
    pub fn apply_event(&mut self, event: MonitorEvent) -> Result<(), MonitoredFoldersError> {
        self.ensure_library(event.library_id())?;

        match event {
            MonitorEvent::StateChanged {
                folder_id,
                state,
                timestamp_epoch_ms,
                ..
            } => {
                let folder = self
                    .folders
                    .get_mut(&folder_id)
                    .ok_or(MonitoredFoldersError::FolderNotFound(folder_id))?;

                match &state {
                    MonitorState::Active => {
                        folder.state = MonitorState::Active;
                        folder.last_error = None;
                        if let Some(ts) = timestamp_epoch_ms {
                            folder.last_synced_at_epoch_ms = Some(ts);
                        }
                    }
                    MonitorState::Syncing => {
                        folder.state = MonitorState::Syncing;
                    }
                    MonitorState::Error { message } => {
                        if message.trim().is_empty() {
                            return Err(MonitoredFoldersError::InvalidEvent(
                                "Error state message cannot be empty".into(),
                            ));
                        }
                        folder.last_error = Some(message.clone());
                        folder.state = state;
                        // Preserve previous successful last_synced_at_epoch_ms.
                    }
                }
            }
            MonitorEvent::SyncStarted { folder_id, .. } => {
                let folder = self
                    .folders
                    .get_mut(&folder_id)
                    .ok_or(MonitoredFoldersError::FolderNotFound(folder_id))?;
                folder.state = MonitorState::Syncing;
                self.status_message = Some(format!("Syncing \"{}\"", folder.path.display()));
            }
            MonitorEvent::SyncCompleted {
                folder_id,
                timestamp_epoch_ms,
                report,
                ..
            } => {
                let (folder_path, notif_report) = {
                    let folder = self
                        .folders
                        .get_mut(&folder_id)
                        .ok_or_else(|| MonitoredFoldersError::FolderNotFound(folder_id.clone()))?;
                    folder.state = MonitorState::Active;
                    folder.last_synced_at_epoch_ms = Some(timestamp_epoch_ms);
                    folder.last_error = None;
                    if let Some(ref r) = report {
                        folder.last_change_summary = Some(r.clone());
                    }
                    (folder.path.clone(), report.filter(|r| !r.is_empty()))
                };

                self.status_message = Some(format!("Synced \"{}\"", folder_path.display()));
                if let Some(r) = notif_report {
                    let message = format!("{}: {}", folder_path.display(), r.summary_text());
                    self.push_notification(
                        timestamp_epoch_ms,
                        folder_id,
                        folder_path,
                        Vec::new(),
                        r,
                        message,
                    );
                }
            }
            MonitorEvent::ChangesDetected {
                folder_id,
                timestamp_epoch_ms,
                changes,
                ..
            } => {
                if changes.is_empty() {
                    return Err(MonitoredFoldersError::InvalidEvent(
                        "ChangesDetected event must contain at least one change".into(),
                    ));
                }
                let report = FolderSyncReport::from_changes(&changes);
                let folder_path = {
                    let folder = self
                        .folders
                        .get_mut(&folder_id)
                        .ok_or_else(|| MonitoredFoldersError::FolderNotFound(folder_id.clone()))?;
                    folder.last_change_summary = Some(report.clone());
                    folder.path.clone()
                };

                let message = format!("{}: {}", folder_path.display(), report.summary_text());
                self.status_message = Some(message.clone());
                self.push_notification(
                    timestamp_epoch_ms,
                    folder_id,
                    folder_path,
                    changes,
                    report,
                    message,
                );
            }
            MonitorEvent::Error {
                folder_id,
                message,
                timestamp_epoch_ms,
                ..
            } => {
                if message.trim().is_empty() {
                    return Err(MonitoredFoldersError::InvalidEvent(
                        "Error event message cannot be empty".into(),
                    ));
                }
                let folder_path = {
                    let folder = self
                        .folders
                        .get_mut(&folder_id)
                        .ok_or_else(|| MonitoredFoldersError::FolderNotFound(folder_id.clone()))?;
                    folder.state = MonitorState::Error {
                        message: message.clone(),
                    };
                    folder.last_error = Some(message.clone());
                    // Preserve previous successful last_synced_at_epoch_ms.
                    folder.path.clone()
                };

                let notif_message =
                    format!("Error monitoring {}: {}", folder_path.display(), message);
                self.status_message = Some(notif_message.clone());
                self.push_notification(
                    timestamp_epoch_ms,
                    folder_id,
                    folder_path,
                    Vec::new(),
                    FolderSyncReport::default(),
                    notif_message,
                );
            }
        }

        Ok(())
    }

    /// Returns monitored folders sorted deterministically by normalized path for display.
    pub fn folders(&self) -> Vec<&MonitoredFolder> {
        let mut items: Vec<&MonitoredFolder> = self.folders.values().collect();
        items.sort_by(|a, b| {
            path_comparison_components(&a.path).cmp(&path_comparison_components(&b.path))
        });
        items
    }

    pub fn folder(&self, folder_id: &str) -> Option<&MonitoredFolder> {
        self.folders.get(folder_id)
    }

    pub fn folder_paths(&self) -> Vec<PathBuf> {
        self.folders().into_iter().map(|f| f.path.clone()).collect()
    }

    pub fn notifications(&self) -> &[SyncNotification] {
        &self.notifications
    }

    /// Dismisses a single notification by ID. Returns `true` if a notification was removed.
    pub fn dismiss_notification(&mut self, notification_id: u64) -> bool {
        let Some(idx) = self
            .notifications
            .iter()
            .position(|n| n.id == notification_id)
        else {
            return false;
        };
        self.notifications.remove(idx);
        true
    }

    /// Clears all notifications for the active library.
    pub fn clear_notifications(&mut self) {
        self.notifications.clear();
    }

    pub fn status_message(&self) -> Option<&str> {
        self.status_message.as_deref()
    }

    /// Builds a read-only view-model snapshot suitable for rendering a Settings UI.
    pub fn view_model(&self) -> MonitoredFoldersViewModel {
        let folders: Vec<MonitoredFolder> = self.folders().into_iter().cloned().collect();
        let mut active_count = 0usize;
        let mut syncing_count = 0usize;
        let mut error_count = 0usize;
        for folder in &folders {
            match folder.state {
                MonitorState::Active => active_count += 1,
                MonitorState::Syncing => syncing_count += 1,
                MonitorState::Error { .. } => error_count += 1,
            }
        }
        MonitoredFoldersViewModel {
            library_id: self.library_id.clone(),
            folders,
            notifications: self.notifications.clone(),
            active_count,
            syncing_count,
            error_count,
            pending_command_count: self.pending_commands.len(),
            status_message: self.status_message.clone(),
        }
    }

    fn ensure_library(&self, library_id: &str) -> Result<(), MonitoredFoldersError> {
        if library_id != self.library_id {
            return Err(MonitoredFoldersError::LibraryMismatch {
                expected: self.library_id.clone(),
                found: library_id.to_string(),
            });
        }
        Ok(())
    }

    fn push_notification(
        &mut self,
        timestamp_epoch_ms: u128,
        folder_id: String,
        folder_path: PathBuf,
        changes: Vec<ExternalFileChange>,
        report: FolderSyncReport,
        message: String,
    ) {
        let id = self.next_notification_id;
        self.next_notification_id = self.next_notification_id.saturating_add(1);
        self.notifications.push(SyncNotification {
            id,
            timestamp_epoch_ms,
            library_id: self.library_id.clone(),
            folder_id,
            folder_path,
            changes,
            report,
            message,
        });
    }
}

fn validate_library_id(raw: impl Into<String>) -> Result<String, MonitoredFoldersError> {
    let trimmed = raw.into().trim().to_string();
    if trimmed.is_empty() {
        return Err(MonitoredFoldersError::InvalidLibraryId(
            "library_id cannot be empty".into(),
        ));
    }
    Ok(trimmed)
}

fn comps_inside_or_same(candidate: &[String], root: &[String]) -> bool {
    !root.is_empty() && candidate.len() >= root.len() && candidate.starts_with(root)
}

fn path_comparison_components(path: &Path) -> Vec<String> {
    let normalized = normalize_existing_or_lexical(path);
    normalized
        .components()
        .filter_map(|component| match component {
            Component::CurDir => None,
            Component::Prefix(prefix) => {
                let raw = match prefix.kind() {
                    Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                        format!("{}:", letter as char)
                    }
                    _ => prefix.as_os_str().to_string_lossy().into_owned(),
                };
                Some(if cfg!(windows) {
                    raw.to_lowercase()
                } else {
                    raw
                })
            }
            other => {
                let part = other.as_os_str().to_string_lossy().into_owned();
                Some(if cfg!(windows) {
                    part.to_lowercase()
                } else {
                    part
                })
            }
        })
        .collect()
}

fn normalize_existing_or_lexical(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if current.exists() {
            let mut base = fs::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
            for segment in missing.into_iter().rev() {
                base.push(segment);
            }
            return normalize_lexical(&base);
        }
        match (current.file_name(), current.parent()) {
            (Some(name), Some(parent)) if !parent.as_os_str().is_empty() => {
                missing.push(name.to_os_string());
                current = parent;
            }
            _ => return normalize_lexical(path),
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn stable_folder_id_from_components(components: &[String]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for (idx, part) in components.iter().enumerate() {
        if idx > 0 {
            hash ^= 0xffu64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
        for &byte in part.as_bytes() {
            hash ^= byte as u64;
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
    format!("folder_{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("asetiq_monitored_{name}_{ts}_{seq}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn validates_library_id_on_new_and_switch() {
        assert!(matches!(
            MonitoredFoldersController::new("   "),
            Err(MonitoredFoldersError::InvalidLibraryId(_))
        ));
        let mut ctrl = MonitoredFoldersController::new("lib_a").unwrap();
        assert_eq!(ctrl.library_id(), "lib_a");
        assert!(matches!(
            ctrl.switch_library(""),
            Err(MonitoredFoldersError::InvalidLibraryId(_))
        ));
        assert_eq!(ctrl.library_id(), "lib_a");
    }

    #[test]
    fn add_valid_folder_emits_command_and_is_stable() {
        let dir = temp_dir("add_valid");
        let photos = dir.join("Photos");
        fs::create_dir_all(&photos).unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_1").unwrap();
        let id = ctrl.add_folder(&photos).unwrap();
        assert!(id.starts_with("folder_"));
        assert_eq!(ctrl.folders().len(), 1);
        assert_eq!(ctrl.folder(&id).unwrap().state, MonitorState::Active);
        assert_eq!(ctrl.folder(&id).unwrap().library_id, "lib_1");
        assert!(ctrl.folder(&id).unwrap().last_synced_at_epoch_ms.is_none());
        assert!(ctrl.folder(&id).unwrap().last_error.is_none());
        assert!(ctrl.folder(&id).unwrap().last_change_summary.is_none());

        let cmds = ctrl.drain_commands();
        assert_eq!(cmds.len(), 1);
        assert!(matches!(
            &cmds[0],
            MonitorCommand::AddFolder {
                library_id,
                folder_id,
                ..
            } if library_id == "lib_1" && folder_id == &id
        ));
        assert_eq!(ctrl.pending_command_count(), 0);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_empty_missing_and_file_paths() {
        let dir = temp_dir("invalid_paths");
        let file = dir.join("photo.jpg");
        fs::write(&file, b"img").unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_1").unwrap();
        assert_eq!(ctrl.add_folder(""), Err(MonitoredFoldersError::EmptyPath));
        assert_eq!(
            ctrl.add_folder("   "),
            Err(MonitoredFoldersError::EmptyPath)
        );
        assert!(matches!(
            ctrl.add_folder(dir.join("missing")),
            Err(MonitoredFoldersError::PathNotFound(_))
        ));
        assert!(matches!(
            ctrl.add_folder(&file),
            Err(MonitoredFoldersError::NotADirectory(_))
        ));
        assert!(ctrl.folders().is_empty());
        assert!(ctrl.drain_commands().is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_duplicate_nested_child_and_parent_folders_and_allows_siblings() {
        let dir = temp_dir("overlap");
        let photos = dir.join("Photos");
        let family = photos.join("Family");
        let sibling = dir.join("Photos2");
        let parent_root = dir.join("Root");
        let existing_child = parent_root.join("Trips");
        fs::create_dir_all(&family).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::create_dir_all(&existing_child).unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_1").unwrap();
        ctrl.add_folder(&photos).unwrap();

        // Duplicate via normalized relative segment (Photos/Family/..).
        let normalized_dup = family.join("..");
        assert!(matches!(
            ctrl.add_folder(&normalized_dup),
            Err(MonitoredFoldersError::DuplicateFolder(_))
        ));

        // Child inside monitored parent rejected.
        assert!(matches!(
            ctrl.add_folder(&family),
            Err(MonitoredFoldersError::NestedFolder { .. })
        ));

        // Sibling with shared string prefix allowed.
        ctrl.add_folder(&sibling).unwrap();
        assert_eq!(ctrl.folders().len(), 2);

        // Parent containing already-monitored child rejected.
        ctrl.add_folder(&existing_child).unwrap();
        assert!(matches!(
            ctrl.add_folder(&parent_root),
            Err(MonitoredFoldersError::NestedFolder { .. })
        ));
        assert_eq!(ctrl.folders().len(), 3);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_path_comparison_prevents_case_and_separator_duplicates() {
        let dir = temp_dir("win_paths");
        let photos = dir.join("MyPhotos");
        fs::create_dir_all(&photos).unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_win").unwrap();
        ctrl.add_folder(&photos).unwrap();

        let alt = PathBuf::from(photos.to_string_lossy().replace('\\', "/").to_uppercase());
        assert!(matches!(
            ctrl.add_folder(&alt),
            Err(MonitoredFoldersError::DuplicateFolder(_))
        ));

        let alt_lower = PathBuf::from(photos.to_string_lossy().to_lowercase());
        assert!(matches!(
            ctrl.add_folder(&alt_lower),
            Err(MonitoredFoldersError::DuplicateFolder(_))
        ));

        let id1 = stable_folder_id_from_components(&path_comparison_components(&photos));
        let id2 = stable_folder_id_from_components(&path_comparison_components(&alt));
        assert_eq!(id1, id2);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn remove_folder_emits_command_errors_on_unknown_and_never_modifies_source_files() {
        let dir = temp_dir("remove");
        let photos = dir.join("Photos");
        fs::create_dir_all(&photos).unwrap();
        let file = photos.join("important.jpg");
        fs::write(&file, b"original-source-bytes").unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_1").unwrap();
        let id = ctrl.add_folder(&photos).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"original-source-bytes");
        ctrl.drain_commands();

        assert!(matches!(
            ctrl.remove_folder("folder_unknown"),
            Err(MonitoredFoldersError::FolderNotFound(_))
        ));

        let removed = ctrl.remove_folder(&id).unwrap();
        assert_eq!(removed.id, id);
        assert!(ctrl.folders().is_empty());

        let cmds = ctrl.drain_commands();
        assert_eq!(cmds.len(), 1);
        assert!(matches!(
            &cmds[0],
            MonitorCommand::RemoveFolder {
                library_id,
                folder_id,
                ..
            } if library_id == "lib_1" && folder_id == &id
        ));

        // Source files and directory remain completely untouched (BR-01).
        assert!(photos.is_dir());
        assert_eq!(fs::read(&file).unwrap(), b"original-source-bytes");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sync_and_sync_all_commands_and_drain_queue() {
        let dir = temp_dir("sync_cmds");
        let photos = dir.join("Photos");
        fs::create_dir_all(&photos).unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_1").unwrap();
        let id = ctrl.add_folder(&photos).unwrap();
        ctrl.drain_commands();

        let sync_one = ctrl.request_sync_folder(&id).unwrap();
        assert!(matches!(
            sync_one,
            MonitorCommand::SyncFolder {
                ref library_id,
                ref folder_id,
                ..
            } if library_id == "lib_1" && folder_id == &id
        ));

        let sync_all = ctrl.request_sync_all();
        assert_eq!(
            sync_all,
            MonitorCommand::SyncAll {
                library_id: "lib_1".into()
            }
        );

        assert_eq!(ctrl.pending_command_count(), 2);
        let drained = ctrl.drain_commands();
        assert_eq!(drained.len(), 2);
        assert_eq!(ctrl.pending_command_count(), 0);
        assert!(ctrl.drain_commands().is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn lifecycle_events_update_state_timestamp_error_and_recovery() {
        let dir = temp_dir("lifecycle");
        let photos = dir.join("Photos");
        fs::create_dir_all(&photos).unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_1").unwrap();
        let id = ctrl.add_folder(&photos).unwrap();

        // Active -> Syncing
        ctrl.apply_event(MonitorEvent::SyncStarted {
            library_id: "lib_1".into(),
            folder_id: id.clone(),
            timestamp_epoch_ms: 1_000,
        })
        .unwrap();
        assert_eq!(ctrl.folder(&id).unwrap().state, MonitorState::Syncing);

        // Syncing -> Active (records timestamp, clears error)
        ctrl.apply_event(MonitorEvent::SyncCompleted {
            library_id: "lib_1".into(),
            folder_id: id.clone(),
            timestamp_epoch_ms: 2_000,
            report: None,
        })
        .unwrap();
        assert_eq!(ctrl.folder(&id).unwrap().state, MonitorState::Active);
        assert_eq!(
            ctrl.folder(&id).unwrap().last_synced_at_epoch_ms,
            Some(2_000)
        );
        assert!(ctrl.folder(&id).unwrap().last_error.is_none());

        // Syncing -> Error (records error, preserves prior timestamp)
        ctrl.apply_event(MonitorEvent::SyncStarted {
            library_id: "lib_1".into(),
            folder_id: id.clone(),
            timestamp_epoch_ms: 2_500,
        })
        .unwrap();
        ctrl.apply_event(MonitorEvent::Error {
            library_id: "lib_1".into(),
            folder_id: id.clone(),
            message: "permission denied".into(),
            timestamp_epoch_ms: 3_000,
        })
        .unwrap();
        assert_eq!(
            ctrl.folder(&id).unwrap().state,
            MonitorState::Error {
                message: "permission denied".into()
            }
        );
        assert_eq!(
            ctrl.folder(&id).unwrap().last_error.as_deref(),
            Some("permission denied")
        );
        assert_eq!(
            ctrl.folder(&id).unwrap().last_synced_at_epoch_ms,
            Some(2_000)
        );

        // Error -> Active via StateChanged clears error.
        ctrl.apply_event(MonitorEvent::StateChanged {
            library_id: "lib_1".into(),
            folder_id: id.clone(),
            state: MonitorState::Active,
            timestamp_epoch_ms: Some(4_000),
        })
        .unwrap();
        assert_eq!(ctrl.folder(&id).unwrap().state, MonitorState::Active);
        assert!(ctrl.folder(&id).unwrap().last_error.is_none());
        assert_eq!(
            ctrl.folder(&id).unwrap().last_synced_at_epoch_ms,
            Some(4_000)
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn changes_detected_counts_all_change_types_and_manages_notifications() {
        let dir = temp_dir("changes");
        let photos = dir.join("Photos");
        fs::create_dir_all(&photos).unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_1").unwrap();
        let id = ctrl.add_folder(&photos).unwrap();

        let changes = vec![
            ExternalFileChange::Added {
                path: photos.join("new.jpg"),
            },
            ExternalFileChange::Modified {
                path: photos.join("edit.jpg"),
            },
            ExternalFileChange::Renamed {
                from: photos.join("old_name.jpg"),
                to: photos.join("new_name.jpg"),
            },
            ExternalFileChange::Moved {
                from: photos.join("a/pic.jpg"),
                to: photos.join("b/pic.jpg"),
            },
            ExternalFileChange::Deleted {
                path: photos.join("gone.jpg"),
            },
        ];

        ctrl.apply_event(MonitorEvent::ChangesDetected {
            library_id: "lib_1".into(),
            folder_id: id.clone(),
            timestamp_epoch_ms: 5_000,
            changes,
        })
        .unwrap();

        let report = ctrl
            .folder(&id)
            .unwrap()
            .last_change_summary
            .as_ref()
            .unwrap();
        assert_eq!(report.added, 1);
        assert_eq!(report.modified, 1);
        assert_eq!(report.renamed, 1);
        assert_eq!(report.moved, 1);
        assert_eq!(report.deleted, 1);
        assert_eq!(report.total(), 5);

        assert_eq!(ctrl.notifications().len(), 1);
        let first_notif_id = ctrl.notifications()[0].id;
        assert_eq!(ctrl.notifications()[0].library_id, "lib_1");
        assert_eq!(ctrl.notifications()[0].folder_id, id);
        assert_eq!(ctrl.notifications()[0].changes.len(), 5);
        assert!(ctrl.notifications()[0].message.contains("1 added"));
        assert!(ctrl.notifications()[0].message.contains("1 deleted"));

        // Second event adds another notification to verify dismiss vs. clear.
        ctrl.apply_event(MonitorEvent::ChangesDetected {
            library_id: "lib_1".into(),
            folder_id: id.clone(),
            timestamp_epoch_ms: 6_000,
            changes: vec![ExternalFileChange::Added {
                path: photos.join("another.png"),
            }],
        })
        .unwrap();
        assert_eq!(ctrl.notifications().len(), 2);

        assert!(ctrl.dismiss_notification(first_notif_id));
        assert!(!ctrl.dismiss_notification(first_notif_id));
        assert_eq!(ctrl.notifications().len(), 1);

        ctrl.clear_notifications();
        assert!(ctrl.notifications().is_empty());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_wrong_library_events_and_commands() {
        let dir = temp_dir("mismatch");
        let photos = dir.join("Photos");
        fs::create_dir_all(&photos).unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_a").unwrap();
        let id = ctrl.add_folder(&photos).unwrap();

        let bad_event = MonitorEvent::SyncStarted {
            library_id: "lib_b".into(),
            folder_id: id.clone(),
            timestamp_epoch_ms: 100,
        };
        assert!(matches!(
            ctrl.apply_event(bad_event),
            Err(MonitoredFoldersError::LibraryMismatch { expected, found })
                if expected == "lib_a" && found == "lib_b"
        ));

        let bad_cmd = MonitorCommand::SyncAll {
            library_id: "lib_b".into(),
        };
        assert!(matches!(
            ctrl.enqueue_command(bad_cmd),
            Err(MonitoredFoldersError::LibraryMismatch { expected, found })
                if expected == "lib_a" && found == "lib_b"
        ));

        // State remains untouched.
        assert_eq!(ctrl.folder(&id).unwrap().state, MonitorState::Active);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn switching_library_clears_all_previous_state_with_no_leakage() {
        let dir = temp_dir("switch_lib");
        let photos_a = dir.join("LibA_Photos");
        fs::create_dir_all(&photos_a).unwrap();

        let mut ctrl = MonitoredFoldersController::new("lib_a").unwrap();
        let id_a = ctrl.add_folder(&photos_a).unwrap();
        ctrl.apply_event(MonitorEvent::ChangesDetected {
            library_id: "lib_a".into(),
            folder_id: id_a.clone(),
            timestamp_epoch_ms: 9_000,
            changes: vec![ExternalFileChange::Added {
                path: photos_a.join("a.jpg"),
            }],
        })
        .unwrap();
        assert_eq!(ctrl.folders().len(), 1);
        assert_eq!(ctrl.notifications().len(), 1);
        assert_eq!(ctrl.pending_command_count(), 1);

        ctrl.switch_library("lib_b").unwrap();
        assert_eq!(ctrl.library_id(), "lib_b");
        assert!(ctrl.folders().is_empty());
        assert!(ctrl.folder(&id_a).is_none());
        assert!(ctrl.notifications().is_empty());
        assert_eq!(ctrl.pending_command_count(), 0);
        assert!(ctrl.status_message().is_none());

        let vm = ctrl.view_model();
        assert_eq!(vm.library_id, "lib_b");
        assert!(vm.folders.is_empty());
        assert!(vm.notifications.is_empty());
        assert_eq!(vm.active_count, 0);
        assert_eq!(vm.syncing_count, 0);
        assert_eq!(vm.error_count, 0);

        fs::remove_dir_all(&dir).unwrap();
    }
}
