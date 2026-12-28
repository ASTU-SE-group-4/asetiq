//! External Drag-and-Drop Export from Gallery (FR-24).

use std::fmt;
use std::path::{Path, PathBuf};

use crate::gallery::GalleryState;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragExportError {
    EmptySelection,
    MissingFile(PathBuf),
}

impl fmt::Display for DragExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptySelection => write!(f, "No media items selected for drag export"),
            Self::MissingFile(p) => write!(f, "Selected file does not exist: {}", p.display()),
        }
    }
}

impl std::error::Error for DragExportError {}

/// Validated file payload for OS drag-out operations (`CF_HDROP` / `text/uri-list`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DragPayload {
    paths: Vec<PathBuf>,
}

impl DragPayload {
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    /// Formats the payload as a `text/uri-list` string for cross-app drag-and-drop.
    pub fn to_uri_list(&self) -> String {
        self.paths
            .iter()
            .map(|p| path_to_file_uri(p))
            .collect::<Vec<_>>()
            .join("\r\n")
    }
}

/// Builds a validated `DragPayload` from the currently selected items in `GalleryState`.
pub fn prepare_drag_payload(gallery: &GalleryState) -> Result<DragPayload, DragExportError> {
    let selected = gallery.selected_items();
    if selected.is_empty() {
        return Err(DragExportError::EmptySelection);
    }

    let mut paths = Vec::with_capacity(selected.len());
    for item in selected {
        if !item.path.exists() {
            return Err(DragExportError::MissingFile(item.path.clone()));
        }
        paths.push(item.path.clone());
    }

    Ok(DragPayload { paths })
}

fn path_to_file_uri(path: &Path) -> String {
    let normalized = path.to_string_lossy().replace('\\', "/");
    if normalized.starts_with('/') {
        format!("file://{normalized}")
    } else {
        format!("file:///{normalized}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gallery::{MediaItem, MediaType};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("asetiq_drag_{name}_{ts}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_item(id: u64, path: PathBuf) -> MediaItem {
        MediaItem {
            id,
            name: path.file_name().unwrap().to_string_lossy().into_owned(),
            path,
            media_type: MediaType::Image,
            size_bytes: 100,
            created_at_epoch: 100,
            tags: vec![],
            is_duplicate: false,
        }
    }

    #[test]
    fn prepares_single_and_multi_item_drag_payload() {
        let dir = temp_dir("multi");
        let p1 = dir.join("a.jpg");
        let p2 = dir.join("b.png");
        fs::write(&p1, b"1").unwrap();
        fs::write(&p2, b"2").unwrap();

        let mut gallery = GalleryState::new(vec![make_item(1, p1.clone()), make_item(2, p2.clone())], 10);
        assert_eq!(prepare_drag_payload(&gallery), Err(DragExportError::EmptySelection));

        gallery.select_single(1);
        let single = prepare_drag_payload(&gallery).unwrap();
        assert_eq!(single.len(), 1);
        assert!(single.to_uri_list().starts_with("file:///"));

        gallery.toggle_select(2);
        let multi = prepare_drag_payload(&gallery).unwrap();
        assert_eq!(multi.len(), 2);
        assert!(multi.to_uri_list().contains("\r\n"));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_missing_file() {
        let missing = PathBuf::from("nonexistent_drag_file_12345.jpg");
        let mut gallery = GalleryState::new(vec![make_item(1, missing.clone())], 10);
        gallery.select_single(1);

        assert_eq!(
            prepare_drag_payload(&gallery),
            Err(DragExportError::MissingFile(missing))
        );
    }
}
