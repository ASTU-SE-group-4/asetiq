//! Local image analysis: descriptions, AI tags, and visual metadata (FR-07, FR-18, FR-25, NFR-01).
//!
//! Runs locally via a pluggable `ImageAnalyzer` runtime, filters AI tags by a
//! configurable confidence threshold, records AI changes for undo (`FR-25`), and
//! never overwrites user-edited descriptions or user-created tags on re-analysis.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct AiTag {
    pub name: String,
    pub confidence: f32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VisualMetadata {
    pub objects: Vec<String>,
    pub activities: Vec<String>,
    pub scene: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawAnalysisOutput {
    pub description: String,
    pub tags: Vec<AiTag>,
    pub visual_metadata: VisualMetadata,
    pub model_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TagSource {
    Ai,
    User,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StoredTag {
    pub name: String,
    pub source: TagSource,
    pub confidence: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaAnalysisRecord {
    pub description: Option<String>,
    pub description_user_edited: bool,
    pub tags: Vec<StoredTag>,
    pub visual_metadata: VisualMetadata,
    pub model_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AiHistoryEntry {
    pub media_id: u64,
    pub previous_record: Option<MediaAnalysisRecord>,
    pub model_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnalysisError {
    MissingImage(String),
    InferenceFailed(String),
}

impl fmt::Display for AnalysisError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingImage(p) => write!(f, "Image not found: {p}"),
            Self::InferenceFailed(msg) => write!(f, "Image analysis failed: {msg}"),
        }
    }
}

impl std::error::Error for AnalysisError {}

/// Pluggable local image analyzer (e.g., Florence-2 base quantized via ONNX Runtime).
pub trait ImageAnalyzer {
    fn analyze(&self, image_path: &Path) -> Result<RawAnalysisOutput, AnalysisError>;
}

/// Repository-facing store for AI analysis results, user edits, and undo history.
#[derive(Debug)]
pub struct MediaAnalysisStore {
    min_tag_confidence: f32,
    records: HashMap<u64, MediaAnalysisRecord>,
    history: Vec<AiHistoryEntry>,
}

impl MediaAnalysisStore {
    pub fn new(min_tag_confidence: f32) -> Self {
        Self {
            min_tag_confidence: min_tag_confidence.clamp(0.0, 1.0),
            records: HashMap::new(),
            history: Vec::new(),
        }
    }

    /// Analyzes `image_path` locally and stores description, filtered AI tags, and visual metadata.
    ///
    /// - Replaces earlier AI-generated output on re-analysis.
    /// - Preserves any user-edited description and all user-created tags.
    /// - Records the previous state in `history` so the AI change can be undone (`FR-25`).
    pub fn analyze_and_store<A: ImageAnalyzer>(
        &mut self,
        analyzer: &A,
        media_id: u64,
        image_path: &Path,
    ) -> Result<&MediaAnalysisRecord, AnalysisError> {
        if !image_path.exists() {
            return Err(AnalysisError::MissingImage(
                image_path.display().to_string(),
            ));
        }

        let raw = analyzer.analyze(image_path)?;
        let prev = self.records.get(&media_id).cloned();

        let mut next = prev.clone().unwrap_or_default();
        if !next.description_user_edited {
            next.description = Some(raw.description);
        }

        // Keep user tags; replace previous AI tags with newly filtered AI tags.
        let mut user_tag_names: HashSet<String> = HashSet::new();
        next.tags.retain(|t| {
            if t.source == TagSource::User {
                user_tag_names.insert(t.name.to_lowercase());
                true
            } else {
                false
            }
        });

        for tag in raw.tags {
            if tag.confidence >= self.min_tag_confidence
                && !user_tag_names.contains(&tag.name.to_lowercase())
            {
                next.tags.push(StoredTag {
                    name: tag.name,
                    source: TagSource::Ai,
                    confidence: Some(tag.confidence),
                });
            }
        }

        next.visual_metadata = raw.visual_metadata;
        next.model_version = Some(raw.model_version.clone());

        self.history.push(AiHistoryEntry {
            media_id,
            previous_record: prev,
            model_version: raw.model_version,
        });
        self.records.insert(media_id, next);
        Ok(self.records.get(&media_id).unwrap())
    }

    /// Marks description as user-edited so future AI re-analysis will not overwrite it.
    pub fn set_user_description(&mut self, media_id: u64, description: impl Into<String>) {
        let entry = self.records.entry(media_id).or_default();
        entry.description = Some(description.into());
        entry.description_user_edited = true;
    }

    /// Adds a user-created tag (`TagSource::User`) preserved across re-analysis.
    pub fn add_user_tag(&mut self, media_id: u64, tag_name: impl Into<String>) {
        let name = tag_name.into();
        let entry = self.records.entry(media_id).or_default();
        if !entry
            .tags
            .iter()
            .any(|t| t.name.eq_ignore_ascii_case(&name))
        {
            entry.tags.push(StoredTag {
                name,
                source: TagSource::User,
                confidence: None,
            });
        }
    }

    /// Undoes the most recent AI analysis change, restoring the prior record (`FR-25`).
    pub fn undo_last_ai_change(&mut self) -> Option<u64> {
        let entry = self.history.pop()?;
        match entry.previous_record {
            Some(prev) => {
                self.records.insert(entry.media_id, prev);
            }
            None => {
                self.records.remove(&entry.media_id);
            }
        }
        Some(entry.media_id)
    }

    pub fn get(&self, media_id: u64) -> Option<&MediaAnalysisRecord> {
        self.records.get(&media_id)
    }

    pub fn history_len(&self) -> usize {
        self.history.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct MockAnalyzer {
        description: &'static str,
        version: &'static str,
    }

    impl ImageAnalyzer for MockAnalyzer {
        fn analyze(&self, _image_path: &Path) -> Result<RawAnalysisOutput, AnalysisError> {
            Ok(RawAnalysisOutput {
                description: self.description.into(),
                tags: vec![
                    AiTag {
                        name: "sunset".into(),
                        confidence: 0.92,
                    },
                    AiTag {
                        name: "noise".into(),
                        confidence: 0.25,
                    },
                ],
                visual_metadata: VisualMetadata {
                    objects: vec!["sky".into(), "ocean".into()],
                    activities: vec!["watching".into()],
                    scene: Some("beach".into()),
                },
                model_version: self.version.into(),
            })
        }
    }

    fn temp_image(name: &str) -> PathBuf {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let path = std::env::temp_dir().join(format!("asetiq_analysis_{name}_{ts}.jpg"));
        fs::write(&path, b"fake-jpeg").unwrap();
        path
    }

    #[test]
    fn stores_filtered_ai_output_preserves_user_edits_and_supports_undo() {
        let img = temp_image("beach");
        let mut store = MediaAnalysisStore::new(0.6);

        let v1 = store
            .analyze_and_store(
                &MockAnalyzer {
                    description: "AI v1 sunset",
                    version: "florence2-v1",
                },
                1,
                &img,
            )
            .unwrap();
        assert_eq!(v1.description.as_deref(), Some("AI v1 sunset"));
        assert_eq!(v1.tags.len(), 1);
        assert_eq!(v1.tags[0].name, "sunset");
        assert_eq!(v1.visual_metadata.scene.as_deref(), Some("beach"));

        // User edits description and adds a custom tag.
        store.set_user_description(1, "My favorite evening");
        store.add_user_tag(1, "vacation");

        // Re-analysis replaces AI tags/model_version but preserves user edits.
        let v2 = store
            .analyze_and_store(
                &MockAnalyzer {
                    description: "AI v2 sunset",
                    version: "florence2-v2",
                },
                1,
                &img,
            )
            .unwrap();
        assert_eq!(v2.description.as_deref(), Some("My favorite evening"));
        assert!(v2.tags.iter().any(|t| t.name == "vacation" && t.source == TagSource::User));
        assert!(v2.tags.iter().any(|t| t.name == "sunset" && t.source == TagSource::Ai));
        assert_eq!(v2.model_version.as_deref(), Some("florence2-v2"));

        // Undo reverts to pre-v2 state.
        assert_eq!(store.undo_last_ai_change(), Some(1));
        assert_eq!(
            store.get(1).unwrap().model_version.as_deref(),
            Some("florence2-v1")
        );

        fs::remove_file(&img).unwrap();
    }
}
