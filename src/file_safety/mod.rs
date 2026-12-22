//! File safety, recycle bin, and local backup/restore engine (FR-08, FR-26, FR-27, BR-03, BR-04, NFR-06).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Record of a safe rename operation for history and undo (FR-08, BR-03).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameRecord {
    pub original_path: PathBuf,
    pub new_path: PathBuf,
    pub original_name: String,
    pub new_name: String,
}

/// Record of an item moved to the recycle bin (FR-26, BR-04).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecycleEntry {
    pub original_path: PathBuf,
    pub bin_path: PathBuf,
}

/// Errors returned by file safety operations.
#[derive(Debug)]
pub enum FileSafetyError {
    Io(io::Error),
    InvalidInput(String),
    NotFound(PathBuf),
}

impl From<io::Error> for FileSafetyError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl std::fmt::Display for FileSafetyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::InvalidInput(msg) => write!(f, "Invalid input: {msg}"),
            Self::NotFound(p) => write!(f, "Path not found: {}", p.display()),
        }
    }
}

impl std::error::Error for FileSafetyError {}

/// Safely renames `source` to `desired_stem` in the same directory.
///
/// - Preserves the original file extension (BR-03, NFR-06).
/// - Resolves filename collisions by appending `_1`, `_2`, ... without overwriting.
/// - Returns a `RenameRecord` containing the original name for undo/history (FR-08).
pub fn safe_rename(source: &Path, desired_stem: &str) -> Result<RenameRecord, FileSafetyError> {
    if !source.exists() {
        return Err(FileSafetyError::NotFound(source.to_path_buf()));
    }
    let clean_stem = desired_stem.trim();
    if clean_stem.is_empty() {
        return Err(FileSafetyError::InvalidInput("New filename cannot be empty".into()));
    }

    let parent = source
        .parent()
        .ok_or_else(|| FileSafetyError::InvalidInput("Source has no parent directory".into()))?;
    let original_name = source
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| FileSafetyError::InvalidInput("Invalid source filename".into()))?
        .to_string();

    let ext = source.extension().and_then(|e| e.to_str());
    let target_path = resolve_collision(parent, clean_stem, ext);
    let new_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| FileSafetyError::InvalidInput("Invalid target filename".into()))?
        .to_string();

    fs::rename(source, &target_path)?;

    Ok(RenameRecord {
        original_path: source.to_path_buf(),
        new_path: target_path,
        original_name,
        new_name,
    })
}

/// Undoes a previous `safe_rename`, restoring the original filename without overwriting.
pub fn undo_rename(record: &RenameRecord) -> Result<PathBuf, FileSafetyError> {
    if !record.new_path.exists() {
        return Err(FileSafetyError::NotFound(record.new_path.clone()));
    }
    if record.original_path.exists() {
        let parent = record
            .original_path
            .parent()
            .ok_or_else(|| FileSafetyError::InvalidInput("Missing parent directory".into()))?;
        let stem = record
            .original_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("restored");
        let ext = record.original_path.extension().and_then(|e| e.to_str());
        let fallback = resolve_collision(parent, stem, ext);
        fs::rename(&record.new_path, &fallback)?;
        return Ok(fallback);
    }
    fs::rename(&record.new_path, &record.original_path)?;
    Ok(record.original_path.clone())
}

fn resolve_collision(dir: &Path, stem: &str, ext: Option<&str>) -> PathBuf {
    let make_name = |s: &str| match ext {
        Some(e) if !e.is_empty() => format!("{s}.{e}"),
        _ => s.to_string(),
    };

    let candidate = dir.join(make_name(stem));
    if !candidate.exists() {
        return candidate;
    }

    let mut counter = 1u32;
    loop {
        let numbered = dir.join(make_name(&format!("{stem}_{counter}")));
        if !numbered.exists() {
            return numbered;
        }
        counter += 1;
    }
}

/// Manages soft-delete, restore, and explicit permanent delete (FR-26, BR-04).
pub struct RecycleBin {
    bin_dir: PathBuf,
}

impl RecycleBin {
    pub fn new(bin_dir: impl Into<PathBuf>) -> Result<Self, FileSafetyError> {
        let bin_dir = bin_dir.into();
        fs::create_dir_all(&bin_dir)?;
        Ok(Self { bin_dir })
    }

    /// Moves a file into the recycle bin instead of deleting it permanently.
    pub fn move_to_bin(&self, item: &Path) -> Result<RecycleEntry, FileSafetyError> {
        if !item.exists() {
            return Err(FileSafetyError::NotFound(item.to_path_buf()));
        }
        let stem = item
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("deleted");
        let ext = item.extension().and_then(|e| e.to_str());
        let bin_path = resolve_collision(&self.bin_dir, stem, ext);

        // Try fast rename first; fall back to copy+remove across volumes.
        if fs::rename(item, &bin_path).is_err() {
            fs::copy(item, &bin_path)?;
            fs::remove_file(item)?;
        }

        Ok(RecycleEntry {
            original_path: item.to_path_buf(),
            bin_path,
        })
    }

    /// Restores a recycled item back to its original location (resolving collisions if needed).
    pub fn restore(&self, entry: &RecycleEntry) -> Result<PathBuf, FileSafetyError> {
        if !entry.bin_path.exists() {
            return Err(FileSafetyError::NotFound(entry.bin_path.clone()));
        }
        if let Some(parent) = entry.original_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let target = if entry.original_path.exists() {
            let parent = entry.original_path.parent().unwrap_or_else(|| Path::new("."));
            let stem = entry
                .original_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("restored");
            let ext = entry.original_path.extension().and_then(|e| e.to_str());
            resolve_collision(parent, stem, ext)
        } else {
            entry.original_path.clone()
        };

        if fs::rename(&entry.bin_path, &target).is_err() {
            fs::copy(&entry.bin_path, &target)?;
            fs::remove_file(&entry.bin_path)?;
        }
        Ok(target)
    }

    /// Permanently deletes an item from the recycle bin (BR-04).
    pub fn permanent_delete(&self, entry: &RecycleEntry) -> Result<(), FileSafetyError> {
        if !entry.bin_path.exists() {
            return Err(FileSafetyError::NotFound(entry.bin_path.clone()));
        }
        fs::remove_file(&entry.bin_path)?;
        Ok(())
    }
}

/// Local manual/scheduled backup and restore engine (FR-27).
pub struct BackupEngine;

impl BackupEngine {
    /// Creates a local backup of `library_dir` inside `backup_root/backup_<timestamp>`.
    pub fn create_backup(library_dir: &Path, backup_root: &Path) -> Result<PathBuf, FileSafetyError> {
        if !library_dir.exists() {
            return Err(FileSafetyError::NotFound(library_dir.to_path_buf()));
        }
        fs::create_dir_all(backup_root)?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let backup_dir = backup_root.join(format!("backup_{ts}"));
        copy_dir_recursive(library_dir, &backup_dir)?;
        Ok(backup_dir)
    }

    /// Restores `library_dir` from `backup_dir`.
    pub fn restore_backup(backup_dir: &Path, library_dir: &Path) -> Result<(), FileSafetyError> {
        if !backup_dir.exists() {
            return Err(FileSafetyError::NotFound(backup_dir.to_path_buf()));
        }
        if library_dir.exists() {
            fs::remove_dir_all(library_dir)?;
        }
        copy_dir_recursive(backup_dir, library_dir)?;
        Ok(())
    }
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), FileSafetyError> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let target = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursive(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("asetiq_test_{name}_{ts}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn safe_rename_preserves_extension_resolves_collision_and_undoes() {
        let dir = temp_dir("rename");
        let file_a = dir.join("IMG_001.jpg");
        let file_b = dir.join("sunset.jpg");
        fs::write(&file_a, b"photo-a").unwrap();
        fs::write(&file_b, b"photo-b").unwrap();

        let rec = safe_rename(&file_a, "sunset").unwrap();
        assert_eq!(rec.original_name, "IMG_001.jpg");
        assert_eq!(rec.new_name, "sunset_1.jpg");
        assert!(rec.new_path.exists());
        assert_eq!(fs::read(&file_b).unwrap(), b"photo-b");

        let restored = undo_rename(&rec).unwrap();
        assert_eq!(restored, file_a);
        assert!(file_a.exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recycle_bin_move_restore_and_permanent_delete() {
        let dir = temp_dir("recycle");
        let bin = RecycleBin::new(dir.join(".bin")).unwrap();
        let file = dir.join("clip.mp4");
        fs::write(&file, b"video").unwrap();

        let entry = bin.move_to_bin(&file).unwrap();
        assert!(!file.exists());
        assert!(entry.bin_path.exists());

        let restored = bin.restore(&entry).unwrap();
        assert_eq!(restored, file);
        assert!(file.exists());

        let entry2 = bin.move_to_bin(&file).unwrap();
        bin.permanent_delete(&entry2).unwrap();
        assert!(!entry2.bin_path.exists());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn backup_and_restore_roundtrip() {
        let dir = temp_dir("backup");
        let lib = dir.join("library");
        let backups = dir.join("backups");
        fs::create_dir_all(lib.join("images")).unwrap();
        fs::write(lib.join("images").join("a.png"), b"img-data").unwrap();

        let backup_path = BackupEngine::create_backup(&lib, &backups).unwrap();
        fs::write(lib.join("images").join("a.png"), b"corrupted").unwrap();

        BackupEngine::restore_backup(&backup_path, &lib).unwrap();
        assert_eq!(fs::read(lib.join("images").join("a.png")).unwrap(), b"img-data");

        fs::remove_dir_all(&dir).unwrap();
    }
}
