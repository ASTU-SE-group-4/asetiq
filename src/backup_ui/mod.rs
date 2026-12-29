//! Local Backup and Restore UI state & controller (FR-27, UC-06, BR-01, NFR-03, NFR-07, SRS 8.2, 8.3).

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::file_safety::{BackupEngine, FileSafetyError};

/// Default number of local backups retained per SRS 8.2.
pub const DEFAULT_RETENTION_COUNT: usize = 5;

/// Top-level library directories excluded from backups per SRS 8.2.
///
/// Backups contain the database, settings, and library media, but not AI models or thumbnails.
pub const EXCLUDED_BACKUP_DIRS: &[&str] = &["models", "thumbnails"];

const MS_PER_DAY: u128 = 86_400_000;

/// Whether a backup was triggered manually or by the backup schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupKind {
    Manual,
    Scheduled,
}

/// Outcome status stored per backup record (aligned with SRS 8.3 `backups` table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupRecordStatus {
    Completed,
    Failed,
}

/// Supported frequencies for scheduled local backups (SRS 8.2: Off by default).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BackupFrequency {
    #[default]
    Off,
    Daily,
    Weekly,
    Monthly,
}

impl BackupFrequency {
    /// Returns the schedule interval in milliseconds, or `None` when scheduling is `Off`.
    pub fn interval_ms(self) -> Option<u128> {
        match self {
            Self::Off => None,
            Self::Daily => Some(MS_PER_DAY),
            Self::Weekly => Some(7 * MS_PER_DAY),
            Self::Monthly => Some(30 * MS_PER_DAY),
        }
    }
}

/// Configuration for scheduled local backups (FR-27, SRS 8.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleConfig {
    pub frequency: BackupFrequency,
    pub destination: Option<PathBuf>,
    pub retention_count: usize,
    pub last_backup_at_epoch_ms: Option<u128>,
}

impl Default for ScheduleConfig {
    fn default() -> Self {
        Self {
            frequency: BackupFrequency::Off,
            destination: None,
            retention_count: DEFAULT_RETENTION_COUNT,
            last_backup_at_epoch_ms: None,
        }
    }
}

impl ScheduleConfig {
    pub fn is_enabled(&self) -> bool {
        self.frequency != BackupFrequency::Off
    }
}

/// Record of a backup attempt for UI history and SRS 8.3 `backups` alignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupRecord {
    pub path: PathBuf,
    pub kind: BackupKind,
    pub created_at_epoch_ms: u128,
    pub status: BackupRecordStatus,
}

/// Current workflow status for progress and error reporting in the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackupStatus {
    Idle,
    BackingUp,
    AwaitingConfirmation,
    Restoring,
    Completed(String),
    Failed(String),
}

/// UI workflow state and controller for local manual/scheduled backups and library restore.
///
/// Notes:
/// - Rejects backup destinations equal to or nested inside `library_dir` (SRS 8.2).
/// - Surfaces a non-blocking warning when the destination is on the same drive as `library_dir` (SRS 8.2).
/// - Excludes top-level `models` and `thumbnails` directories when writing backups (SRS 8.2).
/// - Delegates restore execution to `BackupEngine::restore_backup` (`src/file_safety/mod.rs`, #69).
#[derive(Debug, Clone)]
pub struct BackupRestoreWorkflow {
    library_dir: PathBuf,
    destination: Option<PathBuf>,
    same_drive_warning: bool,
    schedule: ScheduleConfig,
    schedule_same_drive_warning: bool,
    available_backups: Vec<PathBuf>,
    selected_backup: Option<PathBuf>,
    restore_confirmation_pending: bool,
    history: Vec<BackupRecord>,
    last_restored_backup: Option<PathBuf>,
    status: BackupStatus,
    last_error: Option<String>,
}

impl BackupRestoreWorkflow {
    /// Creates a new Backup & Restore workflow bound to `library_dir`.
    pub fn open(library_dir: impl Into<PathBuf>) -> Self {
        Self {
            library_dir: library_dir.into(),
            destination: None,
            same_drive_warning: false,
            schedule: ScheduleConfig::default(),
            schedule_same_drive_warning: false,
            available_backups: Vec::new(),
            selected_backup: None,
            restore_confirmation_pending: false,
            history: Vec::new(),
            last_restored_backup: None,
            status: BackupStatus::Idle,
            last_error: None,
        }
    }

    pub fn library_dir(&self) -> &Path {
        &self.library_dir
    }

    /// Sets and validates the local destination directory for manual backups.
    ///
    /// Rejects paths equal to or inside `library_dir` and flags a warning if on the same drive.
    pub fn set_destination(
        &mut self,
        backup_root: impl Into<PathBuf>,
    ) -> Result<(), FileSafetyError> {
        let backup_root = backup_root.into();
        if is_inside_or_same(&backup_root, &self.library_dir) {
            let err = FileSafetyError::InvalidInput(
                "Backup destination must be outside the library folder".into(),
            );
            self.record_error(&err);
            return Err(err);
        }

        self.same_drive_warning = is_same_drive(&self.library_dir, &backup_root);
        self.destination = Some(backup_root);
        self.last_error = None;
        self.status = BackupStatus::Idle;
        Ok(())
    }

    pub fn destination(&self) -> Option<&Path> {
        self.destination.as_deref()
    }

    /// Returns `true` when the manual backup destination is on the same drive as `library_dir`.
    pub fn same_drive_warning(&self) -> bool {
        self.same_drive_warning
    }

    pub fn schedule(&self) -> &ScheduleConfig {
        &self.schedule
    }

    /// Returns `true` when the scheduled backup destination is on the same drive as `library_dir`.
    pub fn schedule_same_drive_warning(&self) -> bool {
        self.schedule_same_drive_warning
    }

    pub fn available_backups(&self) -> &[PathBuf] {
        &self.available_backups
    }

    pub fn selected_backup(&self) -> Option<&Path> {
        self.selected_backup.as_deref()
    }

    pub fn is_restore_confirmation_pending(&self) -> bool {
        self.restore_confirmation_pending
    }

    pub fn history(&self) -> &[BackupRecord] {
        &self.history
    }

    pub fn last_restored_backup(&self) -> Option<&Path> {
        self.last_restored_backup.as_deref()
    }

    pub fn status(&self) -> &BackupStatus {
        &self.status
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Creates a manual local backup in the selected destination directory.
    ///
    /// On error, records the failure status and leaves the library unchanged.
    pub fn create_manual_backup(&mut self) -> Result<BackupRecord, FileSafetyError> {
        let dest = match self.destination.clone() {
            Some(path) => path,
            None => {
                let err = FileSafetyError::InvalidInput(
                    "Backup destination directory must be selected".into(),
                );
                self.record_error(&err);
                return Err(err);
            }
        };

        self.run_backup(dest, BackupKind::Manual)
    }

    /// Validates and saves scheduled backup configuration (SRS 8.2).
    pub fn configure_schedule(&mut self, config: ScheduleConfig) -> Result<(), FileSafetyError> {
        if config.is_enabled() && config.destination.is_none() {
            let err = FileSafetyError::InvalidInput(
                "Scheduled backup destination is required when scheduling is enabled".into(),
            );
            self.record_error(&err);
            return Err(err);
        }
        if let Some(dest) = &config.destination {
            if is_inside_or_same(dest, &self.library_dir) {
                let err = FileSafetyError::InvalidInput(
                    "Scheduled backup destination must be outside the library folder".into(),
                );
                self.record_error(&err);
                return Err(err);
            }
        }
        if config.retention_count == 0 {
            let err = FileSafetyError::InvalidInput("Retention count must be at least 1".into());
            self.record_error(&err);
            return Err(err);
        }

        self.schedule_same_drive_warning = config
            .destination
            .as_deref()
            .map(|dest| is_same_drive(&self.library_dir, dest))
            .unwrap_or(false);
        self.schedule = config;
        self.last_error = None;
        self.status = BackupStatus::Idle;
        Ok(())
    }

    /// Returns `true` if scheduling is enabled and a backup is due (including missed backups on startup).
    pub fn is_missed_backup_due(&self, now_epoch_ms: u128) -> bool {
        let Some(interval) = self.schedule.frequency.interval_ms() else {
            return false;
        };
        match self.schedule.last_backup_at_epoch_ms {
            None => true,
            Some(last) => now_epoch_ms.saturating_sub(last) >= interval,
        }
    }

    /// Runs a scheduled backup immediately if one is overdue as of `now_epoch_ms` (SRS 8.2).
    pub fn run_missed_backup_if_due(
        &mut self,
        now_epoch_ms: u128,
    ) -> Result<Option<BackupRecord>, FileSafetyError> {
        if !self.is_missed_backup_due(now_epoch_ms) {
            return Ok(None);
        }
        let record = self.run_scheduled_backup()?;
        Ok(Some(record))
    }

    /// Executes a scheduled backup using the saved schedule configuration.
    ///
    /// Fails without modifying the library if scheduling is `Off` or destination is missing/unwritable.
    pub fn run_scheduled_backup(&mut self) -> Result<BackupRecord, FileSafetyError> {
        if !self.schedule.is_enabled() {
            let err = FileSafetyError::InvalidInput("Scheduled backups are turned off".into());
            self.record_error(&err);
            return Err(err);
        }
        let dest = match self.schedule.destination.clone() {
            Some(path) => path,
            None => {
                let err = FileSafetyError::InvalidInput(
                    "Scheduled backup destination is not configured".into(),
                );
                self.record_error(&err);
                return Err(err);
            }
        };

        self.run_backup(dest, BackupKind::Scheduled)
    }

    /// Scans `backup_root` for local backup directories created by Asetiq.
    pub fn refresh_available_backups(
        &mut self,
        backup_root: &Path,
    ) -> Result<&[PathBuf], FileSafetyError> {
        if !backup_root.exists() {
            let err = FileSafetyError::NotFound(backup_root.to_path_buf());
            self.record_error(&err);
            return Err(err);
        }

        let entries = match fs::read_dir(backup_root) {
            Ok(iter) => iter,
            Err(io_err) => {
                let err = FileSafetyError::Io(io_err);
                self.record_error(&err);
                return Err(err);
            }
        };

        let mut found = Vec::new();
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(io_err) => {
                    let err = FileSafetyError::Io(io_err);
                    self.record_error(&err);
                    return Err(err);
                }
            };
            let path = entry.path();
            let is_backup_dir = path.is_dir()
                && path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(|name| name.starts_with("backup_"))
                    .unwrap_or(false);
            if is_backup_dir {
                found.push(path);
            }
        }

        // Newest timestamped backups appear first.
        found.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
        self.available_backups = found;
        self.last_error = None;
        Ok(&self.available_backups)
    }

    /// Selects an existing local backup directory for potential restoration.
    pub fn select_backup(&mut self, backup_path: impl Into<PathBuf>) -> Result<(), FileSafetyError> {
        let backup_path = backup_path.into();
        if !backup_path.exists() {
            let err = FileSafetyError::NotFound(backup_path);
            self.record_error(&err);
            return Err(err);
        }
        if !backup_path.is_dir() {
            let err = FileSafetyError::InvalidInput("Selected backup must be a directory".into());
            self.record_error(&err);
            return Err(err);
        }

        self.selected_backup = Some(backup_path);
        self.restore_confirmation_pending = false;
        self.last_error = None;
        self.status = BackupStatus::Idle;
        Ok(())
    }

    /// Opens the restore confirmation step for the currently selected backup.
    pub fn request_restore_confirmation(&mut self) -> Result<&Path, FileSafetyError> {
        if self.selected_backup.is_none() {
            let err = FileSafetyError::InvalidInput("No backup selected for restore".into());
            self.record_error(&err);
            return Err(err);
        }

        self.restore_confirmation_pending = true;
        self.last_error = None;
        self.status = BackupStatus::AwaitingConfirmation;
        Ok(self.selected_backup.as_deref().unwrap())
    }

    /// Cancels a pending restore confirmation without modifying the library.
    pub fn cancel_restore(&mut self) {
        self.restore_confirmation_pending = false;
        self.status = BackupStatus::Idle;
    }

    /// Executes restore after explicit user confirmation.
    pub fn confirm_restore(&mut self) -> Result<(), FileSafetyError> {
        if !self.restore_confirmation_pending {
            let err =
                FileSafetyError::InvalidInput("Restore must be confirmed before executing".into());
            self.record_error(&err);
            return Err(err);
        }
        let backup_path = match self.selected_backup.clone() {
            Some(path) => path,
            None => {
                let err = FileSafetyError::InvalidInput("No backup selected for restore".into());
                self.restore_confirmation_pending = false;
                self.record_error(&err);
                return Err(err);
            }
        };

        self.status = BackupStatus::Restoring;
        match BackupEngine::restore_backup(&backup_path, &self.library_dir) {
            Ok(()) => {
                self.restore_confirmation_pending = false;
                self.last_restored_backup = Some(backup_path.clone());
                self.last_error = None;
                self.status = BackupStatus::Completed(format!(
                    "Library restored from {}",
                    backup_path.display()
                ));
                Ok(())
            }
            Err(err) => {
                self.restore_confirmation_pending = false;
                self.record_error(&err);
                Err(err)
            }
        }
    }

    fn run_backup(
        &mut self,
        dest: PathBuf,
        kind: BackupKind,
    ) -> Result<BackupRecord, FileSafetyError> {
        if is_inside_or_same(&dest, &self.library_dir) {
            let err = FileSafetyError::InvalidInput(
                "Backup destination must be outside the library folder".into(),
            );
            self.record_error(&err);
            return Err(err);
        }

        self.status = BackupStatus::BackingUp;
        let created_at_epoch_ms = now_epoch_ms();
        match create_filtered_backup(&self.library_dir, &dest, created_at_epoch_ms) {
            Ok(backup_path) => {
                let record = BackupRecord {
                    path: backup_path.clone(),
                    kind,
                    created_at_epoch_ms,
                    status: BackupRecordStatus::Completed,
                };
                self.history.push(record.clone());
                if kind == BackupKind::Scheduled {
                    self.schedule.last_backup_at_epoch_ms = Some(created_at_epoch_ms);
                }
                if !self.available_backups.contains(&backup_path) {
                    self.available_backups.insert(0, backup_path.clone());
                }
                self.last_error = None;
                self.status = BackupStatus::Completed(format!(
                    "{:?} backup created at {}",
                    kind,
                    backup_path.display()
                ));
                Ok(record)
            }
            Err(err) => {
                self.history.push(BackupRecord {
                    path: dest,
                    kind,
                    created_at_epoch_ms,
                    status: BackupRecordStatus::Failed,
                });
                self.record_error(&err);
                Err(err)
            }
        }
    }

    fn record_error(&mut self, err: &FileSafetyError) {
        let msg = err.to_string();
        self.last_error = Some(msg.clone());
        self.status = BackupStatus::Failed(msg);
    }
}

/// Copies `library_dir` into `backup_root/backup_<ts>` while excluding top-level
/// `models` and `thumbnails` directories per SRS 8.2.
fn create_filtered_backup(
    library_dir: &Path,
    backup_root: &Path,
    timestamp_ms: u128,
) -> Result<PathBuf, FileSafetyError> {
    if !library_dir.exists() {
        return Err(FileSafetyError::NotFound(library_dir.to_path_buf()));
    }
    fs::create_dir_all(backup_root)?;

    let mut backup_dir = backup_root.join(format!("backup_{timestamp_ms}"));
    let mut counter = 1u32;
    while backup_dir.exists() {
        backup_dir = backup_root.join(format!("backup_{timestamp_ms}_{counter}"));
        counter += 1;
    }

    copy_dir_filtered(library_dir, &backup_dir, EXCLUDED_BACKUP_DIRS)?;
    Ok(backup_dir)
}

fn copy_dir_filtered(
    src: &Path,
    dst: &Path,
    excluded_top_level: &[&str],
) -> Result<(), FileSafetyError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        if let Some(name_str) = name.to_str() {
            if excluded_top_level.iter().any(|ex| ex.eq_ignore_ascii_case(name_str)) {
                continue;
            }
        }
        let ty = entry.file_type()?;
        let target = dst.join(name);
        if ty.is_dir() {
            copy_dir_filtered(&entry.path(), &target, &[])?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

/// Returns `true` when `candidate` is the same path as or nested inside `library_dir`.
pub fn is_inside_or_same(candidate: &Path, library_dir: &Path) -> bool {
    let resolved_candidate = resolve_for_comparison(candidate);
    let resolved_library = resolve_for_comparison(library_dir);
    resolved_candidate.starts_with(&resolved_library)
}

/// Returns `true` when `a` and `b` appear to reside on the same drive / filesystem root.
pub fn is_same_drive(a: &Path, b: &Path) -> bool {
    let ra = resolve_for_comparison(a);
    let rb = resolve_for_comparison(b);
    match (disk_letter(&ra), disk_letter(&rb)) {
        (Some(x), Some(y)) => x == y,
        (None, None) => ra.components().next() == rb.components().next(),
        _ => false,
    }
}

fn disk_letter(path: &Path) -> Option<u8> {
    use std::path::Prefix;
    match path.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => Some(letter.to_ascii_uppercase()),
            _ => None,
        },
        _ => None,
    }
}

fn resolve_for_comparison(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut missing = Vec::new();
    let mut cur = path;
    loop {
        if cur.exists() {
            let mut base = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
            for part in missing.into_iter().rev() {
                base.push(part);
            }
            return normalize_lexical(&base);
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) if !parent.as_os_str().is_empty() => {
                missing.push(name.to_os_string());
                cur = parent;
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

fn now_epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("asetiq_backup_ui_{name}_{ts}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn seed_library(lib: &Path) {
        fs::create_dir_all(lib.join("images")).unwrap();
        fs::create_dir_all(lib.join("models")).unwrap();
        fs::create_dir_all(lib.join("thumbnails")).unwrap();
        fs::write(lib.join("images").join("photo.png"), b"original-photo").unwrap();
        fs::write(lib.join("metadata.db"), b"v1-index").unwrap();
        fs::write(lib.join("settings.json"), b"{}").unwrap();
        fs::write(lib.join("models").join("clip.onnx"), b"model-weights").unwrap();
        fs::write(lib.join("thumbnails").join("photo_sm.jpg"), b"thumb").unwrap();
    }

    #[test]
    fn defaults_match_srs_backup_rules() {
        let wf = BackupRestoreWorkflow::open("some_library");
        assert_eq!(wf.schedule().frequency, BackupFrequency::Off);
        assert!(!wf.schedule().is_enabled());
        assert_eq!(wf.schedule().retention_count, DEFAULT_RETENTION_COUNT);
        assert_eq!(DEFAULT_RETENTION_COUNT, 5);
    }

    #[test]
    fn manual_backup_excludes_models_and_thumbnails_and_warns_same_drive() {
        let dir = temp_dir("manual");
        let lib = dir.join("library");
        let backups = dir.join("backups");
        seed_library(&lib);

        let mut wf = BackupRestoreWorkflow::open(&lib);
        assert!(matches!(wf.create_manual_backup(), Err(FileSafetyError::InvalidInput(_))));
        assert!(matches!(wf.status(), BackupStatus::Failed(_)));
        assert!(wf.last_error().is_some());

        // Destination inside library must be rejected (SRS 8.2).
        assert!(matches!(
            wf.set_destination(lib.join("nested_backups")),
            Err(FileSafetyError::InvalidInput(_))
        ));
        assert!(matches!(
            wf.set_destination(&lib),
            Err(FileSafetyError::InvalidInput(_))
        ));

        wf.set_destination(&backups).unwrap();
        assert!(wf.same_drive_warning());

        let rec = wf.create_manual_backup().unwrap();
        assert_eq!(rec.kind, BackupKind::Manual);
        assert_eq!(rec.status, BackupRecordStatus::Completed);
        assert!(rec.path.exists());
        assert_eq!(
            fs::read(rec.path.join("images").join("photo.png")).unwrap(),
            b"original-photo"
        );
        assert!(rec.path.join("metadata.db").exists());
        assert!(rec.path.join("settings.json").exists());
        // AI models and thumbnails must not be included in backups (SRS 8.2).
        assert!(!rec.path.join("models").exists());
        assert!(!rec.path.join("thumbnails").exists());
        assert_eq!(wf.history().len(), 1);
        assert_eq!(wf.available_backups(), std::slice::from_ref(&rec.path));
        assert!(matches!(wf.status(), BackupStatus::Completed(_)));
        assert!(wf.last_error().is_none());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unwritable_destination_reports_error_and_leaves_library_unchanged() {
        let dir = temp_dir("unwritable");
        let lib = dir.join("library");
        seed_library(&lib);

        // Create a regular file so create_dir_all cannot use it as a backup directory.
        let blocked_dest = dir.join("not_a_directory");
        fs::write(&blocked_dest, b"blocker").unwrap();

        let mut wf = BackupRestoreWorkflow::open(&lib);
        wf.set_destination(&blocked_dest).unwrap();
        let err = wf.create_manual_backup().unwrap_err();
        assert!(matches!(err, FileSafetyError::Io(_)));
        assert!(matches!(wf.status(), BackupStatus::Failed(_)));
        assert!(wf.last_error().is_some());
        assert_eq!(wf.history().len(), 1);
        assert_eq!(wf.history()[0].status, BackupRecordStatus::Failed);
        assert!(wf.available_backups().is_empty());

        // Original library files remain untouched.
        assert_eq!(
            fs::read(lib.join("images").join("photo.png")).unwrap(),
            b"original-photo"
        );
        assert_eq!(fs::read(lib.join("metadata.db")).unwrap(), b"v1-index");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scheduled_backup_validates_config_and_runs_missed_backup() {
        let dir = temp_dir("scheduled");
        let lib = dir.join("library");
        let scheduled_root = dir.join("scheduled_backups");
        seed_library(&lib);

        let mut wf = BackupRestoreWorkflow::open(&lib);
        assert!(!wf.is_missed_backup_due(1_000_000));
        assert!(matches!(
            wf.run_scheduled_backup(),
            Err(FileSafetyError::InvalidInput(_))
        ));

        // Enabled schedule without destination is rejected.
        let missing_dest = ScheduleConfig {
            frequency: BackupFrequency::Daily,
            destination: None,
            retention_count: DEFAULT_RETENTION_COUNT,
            last_backup_at_epoch_ms: None,
        };
        assert!(matches!(
            wf.configure_schedule(missing_dest),
            Err(FileSafetyError::InvalidInput(_))
        ));

        // Destination inside library is rejected.
        let nested_dest = ScheduleConfig {
            frequency: BackupFrequency::Daily,
            destination: Some(lib.join("inside")),
            retention_count: DEFAULT_RETENTION_COUNT,
            last_backup_at_epoch_ms: None,
        };
        assert!(matches!(
            wf.configure_schedule(nested_dest),
            Err(FileSafetyError::InvalidInput(_))
        ));

        // Zero retention count is rejected.
        let bad_retention = ScheduleConfig {
            frequency: BackupFrequency::Daily,
            destination: Some(scheduled_root.clone()),
            retention_count: 0,
            last_backup_at_epoch_ms: None,
        };
        assert!(matches!(
            wf.configure_schedule(bad_retention),
            Err(FileSafetyError::InvalidInput(_))
        ));

        // Valid schedule detects missed backup and runs it on startup.
        let valid = ScheduleConfig {
            frequency: BackupFrequency::Daily,
            destination: Some(scheduled_root.clone()),
            retention_count: DEFAULT_RETENTION_COUNT,
            last_backup_at_epoch_ms: Some(1_000),
        };
        wf.configure_schedule(valid.clone()).unwrap();
        assert_eq!(wf.schedule(), &valid);
        assert!(wf.schedule_same_drive_warning());

        let not_due_yet = 1_000 + (MS_PER_DAY - 1);
        assert!(!wf.is_missed_backup_due(not_due_yet));
        assert!(wf.run_missed_backup_if_due(not_due_yet).unwrap().is_none());

        let overdue = 1_000 + MS_PER_DAY;
        assert!(wf.is_missed_backup_due(overdue));
        let rec = wf.run_missed_backup_if_due(overdue).unwrap().unwrap();
        assert_eq!(rec.kind, BackupKind::Scheduled);
        assert_eq!(rec.status, BackupRecordStatus::Completed);
        assert!(rec.path.starts_with(&scheduled_root));
        assert_eq!(
            fs::read(rec.path.join("metadata.db")).unwrap(),
            b"v1-index"
        );
        assert!(!rec.path.join("models").exists());
        assert!(!rec.path.join("thumbnails").exists());
        assert!(wf.schedule().last_backup_at_epoch_ms.is_some());
        assert!(matches!(wf.status(), BackupStatus::Completed(_)));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restore_requires_selection_confirmation_and_reproduces_library() {
        let dir = temp_dir("restore");
        let lib = dir.join("library");
        let backups = dir.join("backups");
        seed_library(&lib);

        let mut wf = BackupRestoreWorkflow::open(&lib);
        wf.set_destination(&backups).unwrap();
        let backup = wf.create_manual_backup().unwrap();

        // Simulate library change after backup.
        fs::write(lib.join("images").join("photo.png"), b"modified-photo").unwrap();
        fs::write(lib.join("extra.tmp"), b"should-disappear").unwrap();

        // Refresh list and verify backup is discoverable.
        let list = wf.refresh_available_backups(&backups).unwrap();
        assert_eq!(list, std::slice::from_ref(&backup.path));

        // Confirm without selecting or requesting confirmation must fail.
        assert!(matches!(
            wf.request_restore_confirmation(),
            Err(FileSafetyError::InvalidInput(_))
        ));
        assert!(matches!(
            wf.confirm_restore(),
            Err(FileSafetyError::InvalidInput(_))
        ));

        // Select backup and cancel confirmation; library stays modified.
        wf.select_backup(&backup.path).unwrap();
        assert_eq!(wf.selected_backup(), Some(backup.path.as_path()));
        wf.request_restore_confirmation().unwrap();
        assert!(wf.is_restore_confirmation_pending());
        assert_eq!(wf.status(), &BackupStatus::AwaitingConfirmation);

        wf.cancel_restore();
        assert!(!wf.is_restore_confirmation_pending());
        assert_eq!(wf.status(), &BackupStatus::Idle);
        assert_eq!(
            fs::read(lib.join("images").join("photo.png")).unwrap(),
            b"modified-photo"
        );

        // Request and confirm restore; library matches backed-up snapshot.
        wf.request_restore_confirmation().unwrap();
        wf.confirm_restore().unwrap();
        assert!(!wf.is_restore_confirmation_pending());
        assert_eq!(wf.last_restored_backup(), Some(backup.path.as_path()));
        assert!(matches!(wf.status(), BackupStatus::Completed(_)));
        assert_eq!(
            fs::read(lib.join("images").join("photo.png")).unwrap(),
            b"original-photo"
        );
        assert!(!lib.join("extra.tmp").exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn restore_reports_error_when_selected_backup_disappears() {
        let dir = temp_dir("missing_restore");
        let lib = dir.join("library");
        let backups = dir.join("backups");
        seed_library(&lib);

        let mut wf = BackupRestoreWorkflow::open(&lib);
        wf.set_destination(&backups).unwrap();
        let backup = wf.create_manual_backup().unwrap();

        wf.select_backup(&backup.path).unwrap();
        wf.request_restore_confirmation().unwrap();
        fs::remove_dir_all(&backup.path).unwrap();

        let err = wf.confirm_restore().unwrap_err();
        assert!(matches!(err, FileSafetyError::NotFound(_)));
        assert!(!wf.is_restore_confirmation_pending());
        assert!(matches!(wf.status(), BackupStatus::Failed(_)));
        assert!(wf.last_error().is_some());

        // Library remains unchanged.
        assert_eq!(
            fs::read(lib.join("images").join("photo.png")).unwrap(),
            b"original-photo"
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
