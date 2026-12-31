//! Local face detection and face embedding extraction (FR-09, NFR-01, BR-07).
//!
//! Defines the local-only inference boundary for detecting face bounding boxes
//! and computing normalized face embeddings with model versioning, plus deletable
//! per-library face storage (`BR-07`).

use std::collections::HashMap;
use std::fmt;
use std::path::Path;

/// Normalized bounding box `[x, y, width, height]` in `0.0..=1.0` image coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FaceBox {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// A detected face with its bounding box, embedding vector, and model version.
#[derive(Debug, Clone, PartialEq)]
pub struct DetectedFace {
    pub face_id: u64,
    pub media_id: u64,
    pub bbox: FaceBox,
    pub embedding: Vec<f32>,
    pub model_version: String,
    pub confidence: f32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FaceDetectionError {
    MissingImage(String),
    InferenceFailed(String),
}

impl fmt::Display for FaceDetectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingImage(p) => write!(f, "Image not found: {p}"),
            Self::InferenceFailed(msg) => write!(f, "Face inference failed: {msg}"),
        }
    }
}

impl std::error::Error for FaceDetectionError {}

/// Pluggable local face detector + embedder (e.g., YuNet + SFace via ONNX Runtime).
pub trait FaceDetector {
    fn model_version(&self) -> &str;
    fn detect_and_embed(&self, media_id: u64, image_path: &Path) -> Result<Vec<DetectedFace>, FaceDetectionError>;
}

/// Local store for detected face records, supporting deletion without touching media files (`BR-07`).
#[derive(Debug, Default)]
pub struct FaceStore {
    next_face_id: u64,
    faces_by_media: HashMap<u64, Vec<DetectedFace>>,
}

impl FaceStore {
    pub fn new() -> Self {
        Self {
            next_face_id: 1,
            faces_by_media: HashMap::new(),
        }
    }

    /// Runs `detector` locally on `image_path` and stores any detected faces (0, 1, or many).
    pub fn process_image<D: FaceDetector>(
        &mut self,
        detector: &D,
        media_id: u64,
        image_path: &Path,
    ) -> Result<usize, FaceDetectionError> {
        if !image_path.exists() {
            return Err(FaceDetectionError::MissingImage(
                image_path.display().to_string(),
            ));
        }

        let mut detected = detector.detect_and_embed(media_id, image_path)?;
        for face in &mut detected {
            if face.face_id == 0 {
                face.face_id = self.next_face_id;
                self.next_face_id += 1;
            }
            if face.model_version.is_empty() {
                face.model_version = detector.model_version().to_string();
            }
        }

        let count = detected.len();
        self.faces_by_media.insert(media_id, detected);
        Ok(count)
    }

    pub fn faces_for_media(&self, media_id: u64) -> &[DetectedFace] {
        self.faces_by_media
            .get(&media_id)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Deletes all stored face/embedding data for a media item without deleting the file (`BR-07`).
    pub fn delete_for_media(&mut self, media_id: u64) -> usize {
        self.faces_by_media
            .remove(&media_id)
            .map(|v| v.len())
            .unwrap_or(0)
    }

    pub fn total_faces(&self) -> usize {
        self.faces_by_media.values().map(|v| v.len()).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct MockFaceDetector {
        count: usize,
    }

    impl FaceDetector for MockFaceDetector {
        fn model_version(&self) -> &str {
            "yunet-sface-v1"
        }

        fn detect_and_embed(
            &self,
            media_id: u64,
            _image_path: &Path,
        ) -> Result<Vec<DetectedFace>, FaceDetectionError> {
            let mut out = Vec::with_capacity(self.count);
            for i in 0..self.count {
                out.push(DetectedFace {
                    face_id: 0,
                    media_id,
                    bbox: FaceBox {
                        x: 0.1 * (i as f32 + 1.0),
                        y: 0.2,
                        width: 0.15,
                        height: 0.2,
                    },
                    embedding: vec![1.0, i as f32, 0.0],
                    model_version: String::new(),
                    confidence: 0.95,
                });
            }
            Ok(out)
        }
    }

    fn temp_image(name: &str) -> PathBuf {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("asetiq_face_{name}_{ts}.jpg"));
        fs::write(&path, b"fake-jpeg").unwrap();
        path
    }

    #[test]
    fn handles_zero_many_faces_and_deletes_identity_data() {
        let img_empty = temp_image("empty");
        let img_group = temp_image("group");

        let mut store = FaceStore::new();
        let zero = store.process_image(&MockFaceDetector { count: 0 }, 1, &img_empty).unwrap();
        assert_eq!(zero, 0);
        assert!(store.faces_for_media(1).is_empty());

        let many = store.process_image(&MockFaceDetector { count: 3 }, 2, &img_group).unwrap();
        assert_eq!(many, 3);
        assert_eq!(store.total_faces(), 3);
        assert_eq!(store.faces_for_media(2)[0].model_version, "yunet-sface-v1");

        // Deleting face data does not touch the media file (BR-07).
        assert_eq!(store.delete_for_media(2), 3);
        assert_eq!(store.total_faces(), 0);
        assert!(img_group.exists());

        fs::remove_file(&img_empty).unwrap();
        fs::remove_file(&img_group).unwrap();
    }
}
