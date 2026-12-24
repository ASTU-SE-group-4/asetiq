//! Safe File Rename Workflow UI state & controller (FR-08, BR-03, NFR-06).

use std::path::{Path, PathBuf};

use crate::file_safety::{safe_rename, undo_rename, FileSafetyError, RenameRecord};

/// UI workflow state for safely renaming a media file while preserving its extension.
#[derive(Debug, Clone)]
pub struct RenameWorkflow {
    source_path: PathBuf,
    original_extension: Option<String>,
    ai_suggestion_stem: Option<String>,
    input_stem: String,
    last_record: Option<RenameRecord>,
    collision_resolved: bool,
}

impl RenameWorkflow {
    /// Opens the rename workflow for `source_path` with an optional AI-suggested stem.
    pub fn open(source_path: impl Into<PathBuf>, ai_suggestion_stem: Option<String>) -> Self {
        let source_path = source_path.into();
        let original_extension = source_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_string());
        let current_stem = source_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();

        Self {
            source_path,
            original_extension,
            ai_suggestion_stem,
            input_stem: current_stem,
            last_record: None,
            collision_resolved: false,
        }
    }

    /// One-click accept of the AI-suggested filename stem.
    pub fn accept_suggestion(&mut self) -> bool {
        if let Some(suggestion) = &self.ai_suggestion_stem {
            self.input_stem = suggestion.clone();
            true
        } else {
            false
        }
    }

    pub fn set_custom_stem(&mut self, stem: impl Into<String>) {
        self.input_stem = stem.into();
    }

    /// Returns the preview filename with the locked original extension.
    pub fn preview_filename(&self) -> String {
        let stem = self.input_stem.trim();
        match &self.original_extension {
            Some(ext) if !ext.is_empty() => format!("{stem}.{ext}"),
            _ => stem.to_string(),
        }
    }

    pub fn collision_resolved(&self) -> bool {
        self.collision_resolved
    }

    pub fn last_record(&self) -> Option<&RenameRecord> {
        self.last_record.as_ref()
    }

    /// Executes the safe rename, recording the original name and flagging any collision resolution.
    pub fn confirm(&mut self) -> Result<&RenameRecord, FileSafetyError> {
        let expected_name = self.preview_filename();
        let record = safe_rename(&self.source_path, &self.input_stem)?;
        self.collision_resolved = record.new_name != expected_name;
        self.source_path = record.new_path.clone();
        self.last_record = Some(record);
        Ok(self.last_record.as_ref().unwrap())
    }

    /// Undoes the last rename, restoring the original filename.
    pub fn undo(&mut self) -> Result<PathBuf, FileSafetyError> {
        let record = self
            .last_record
            .as_ref()
            .ok_or_else(|| FileSafetyError::InvalidInput("No rename to undo".into()))?;
        let restored = undo_rename(record)?;
        self.source_path = restored.clone();
        self.collision_resolved = false;
        Ok(restored)
    }
}

pub fn source_extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("asetiq_rename_ui_{name}_{ts}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn accept_ai_suggestion_preserves_extension_handles_collision_and_undoes() {
        let dir = temp_dir("flow");
        let file_a = dir.join("IMG_100.png");
        let existing = dir.join("mountain_view.png");
        fs::write(&file_a, b"a").unwrap();
        fs::write(&existing, b"b").unwrap();

        let mut wf = RenameWorkflow::open(&file_a, Some("mountain_view".into()));
        assert!(wf.accept_suggestion());
        assert_eq!(wf.preview_filename(), "mountain_view.png");

        let rec = wf.confirm().unwrap();
        assert_eq!(rec.original_name, "IMG_100.png");
        assert_eq!(rec.new_name, "mountain_view_1.png");
        assert!(wf.collision_resolved());

        let restored = wf.undo().unwrap();
        assert_eq!(restored, file_a);
        assert!(file_a.exists());

        fs::remove_dir_all(&dir).unwrap();
    }
}
