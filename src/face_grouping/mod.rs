//! Incremental face grouping, identity labels, merges, and corrections (FR-09, UC-07, NFR-11, SRS 3.10).
//!
//! Uses incremental centroid cosine-similarity matching so newly detected faces
//! join the closest existing identity above `similarity_threshold` (or create a new
//! identity) without regrouping the entire library or altering user-labeled/corrected groups.

use std::collections::HashMap;
use std::fmt;

/// A detected face with its normalized or unnormalized embedding vector.
#[derive(Debug, Clone, PartialEq)]
pub struct FaceEmbedding {
    pub face_id: u64,
    pub media_id: u64,
    pub vector: Vec<f32>,
}

/// A grouped person identity.
#[derive(Debug, Clone, PartialEq)]
pub struct IdentityGroup {
    pub identity_id: u64,
    pub label: Option<String>,
    pub user_locked: bool,
    pub centroid: Vec<f32>,
    pub face_ids: Vec<u64>,
}

/// Summary view of an identity with its faces and count for the People UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdentitySummary {
    pub identity_id: u64,
    pub label: Option<String>,
    pub face_ids: Vec<u64>,
    pub face_count: usize,
}

/// Recorded user correction or label change for history/undo integration (FR-09, FR-25).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityHistoryEntry {
    LabelChanged {
        identity_id: u64,
        old_label: Option<String>,
        new_label: String,
    },
    FaceMoved {
        face_id: u64,
        from_identity_id: u64,
        to_identity_id: u64,
    },
    IdentitiesMerged {
        source_identity_id: u64,
        target_identity_id: u64,
        moved_faces: Vec<u64>,
    },
    FaceSplit {
        face_id: u64,
        from_identity_id: u64,
        new_identity_id: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityError {
    IdentityNotFound(u64),
    FaceNotFound(u64),
    SameIdentity(u64),
    EmptyLabel,
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IdentityNotFound(id) => write!(f, "Identity {id} not found"),
            Self::FaceNotFound(id) => write!(f, "Face {id} not found"),
            Self::SameIdentity(id) => write!(f, "Cannot merge identity {id} with itself"),
            Self::EmptyLabel => write!(f, "Identity label cannot be empty"),
        }
    }
}

impl std::error::Error for IdentityError {}

/// Incremental identity clustering and user-correction engine.
#[derive(Debug)]
pub struct IdentityGrouper {
    similarity_threshold: f32,
    next_identity_id: u64,
    groups: HashMap<u64, IdentityGroup>,
    face_to_identity: HashMap<u64, u64>,
    face_vectors: HashMap<u64, Vec<f32>>,
    /// Faces explicitly placed by user move/merge/split so later clustering preserves them.
    pinned_faces: HashMap<u64, u64>,
    history: Vec<IdentityHistoryEntry>,
}

impl IdentityGrouper {
    /// Creates a new `IdentityGrouper` with a cosine similarity threshold in `[-1.0, 1.0]`.
    pub fn new(similarity_threshold: f32) -> Self {
        Self {
            similarity_threshold,
            next_identity_id: 1,
            groups: HashMap::new(),
            face_to_identity: HashMap::new(),
            face_vectors: HashMap::new(),
            pinned_faces: HashMap::new(),
            history: Vec::new(),
        }
    }

    /// Assigns a new face incrementally to the closest matching identity or creates a new one.
    ///
    /// - Never regroups existing or user-pinned faces.
    /// - Preserves labels and membership of user-labeled/locked groups (`FR-09`).
    pub fn add_face(&mut self, face: FaceEmbedding) -> u64 {
        if let Some(&pinned_id) = self.pinned_faces.get(&face.face_id) {
            return pinned_id;
        }
        if let Some(&existing) = self.face_to_identity.get(&face.face_id) {
            return existing;
        }

        self.face_vectors.insert(face.face_id, face.vector.clone());

        let mut best_match: Option<(u64, f32)> = None;
        for (&id, group) in &self.groups {
            let sim = cosine_similarity(&group.centroid, &face.vector);
            if sim >= self.similarity_threshold && best_match.map_or(true, |(_, best_sim)| sim > best_sim) {
                best_match = Some((id, sim));
            }
        }

        if let Some((identity_id, _)) = best_match {
            let group = self.groups.get_mut(&identity_id).unwrap();
            let n = group.face_ids.len() as f32;
            if !group.user_locked && group.centroid.len() == face.vector.len() {
                for (c, v) in group.centroid.iter_mut().zip(face.vector.iter()) {
                    *c = (*c * n + *v) / (n + 1.0);
                }
            }
            group.face_ids.push(face.face_id);
            self.face_to_identity.insert(face.face_id, identity_id);
            identity_id
        } else {
            let identity_id = self.next_identity_id;
            self.next_identity_id += 1;
            self.groups.insert(
                identity_id,
                IdentityGroup {
                    identity_id,
                    label: None,
                    user_locked: false,
                    centroid: face.vector,
                    face_ids: vec![face.face_id],
                },
            );
            self.face_to_identity.insert(face.face_id, identity_id);
            identity_id
        }
    }

    /// Sets a user label on an identity and locks it so automatic updates preserve it.
    pub fn set_label(&mut self, identity_id: u64, label: impl Into<String>) -> bool {
        self.rename_identity(identity_id, label).is_ok()
    }

    /// Sets or changes an identity's label, locks the group, and records history.
    pub fn rename_identity(&mut self, identity_id: u64, label: impl Into<String>) -> Result<(), IdentityError> {
        let new_label = label.into().trim().to_string();
        if new_label.is_empty() {
            return Err(IdentityError::EmptyLabel);
        }
        let group = self
            .groups
            .get_mut(&identity_id)
            .ok_or(IdentityError::IdentityNotFound(identity_id))?;
        let old_label = group.label.clone();
        group.label = Some(new_label.clone());
        group.user_locked = true;
        self.history.push(IdentityHistoryEntry::LabelChanged {
            identity_id,
            old_label,
            new_label,
        });
        Ok(())
    }

    /// Moves a face to another existing identity and pins it against future automatic regrouping.
    pub fn move_face(&mut self, face_id: u64, target_identity_id: u64) -> Result<(), IdentityError> {
        let from_identity_id = *self
            .face_to_identity
            .get(&face_id)
            .ok_or(IdentityError::FaceNotFound(face_id))?;
        if !self.groups.contains_key(&target_identity_id) {
            return Err(IdentityError::IdentityNotFound(target_identity_id));
        }
        if from_identity_id == target_identity_id {
            return Ok(());
        }

        if let Some(src) = self.groups.get_mut(&from_identity_id) {
            src.face_ids.retain(|&id| id != face_id);
            src.user_locked = true;
        }
        if let Some(dst) = self.groups.get_mut(&target_identity_id) {
            dst.face_ids.push(face_id);
            dst.user_locked = true;
        }

        if self.groups.get(&from_identity_id).is_some_and(|g| g.face_ids.is_empty()) {
            self.groups.remove(&from_identity_id);
        }

        self.face_to_identity.insert(face_id, target_identity_id);
        self.pinned_faces.insert(face_id, target_identity_id);
        self.history.push(IdentityHistoryEntry::FaceMoved {
            face_id,
            from_identity_id,
            to_identity_id: target_identity_id,
        });
        Ok(())
    }

    /// Merges `source_identity_id` into `target_identity_id`, pinning all moved faces.
    pub fn merge_identities(
        &mut self,
        source_identity_id: u64,
        target_identity_id: u64,
    ) -> Result<(), IdentityError> {
        if source_identity_id == target_identity_id {
            return Err(IdentityError::SameIdentity(source_identity_id));
        }
        if !self.groups.contains_key(&target_identity_id) {
            return Err(IdentityError::IdentityNotFound(target_identity_id));
        }
        let source = self
            .groups
            .remove(&source_identity_id)
            .ok_or(IdentityError::IdentityNotFound(source_identity_id))?;

        let moved_faces = source.face_ids.clone();
        for &face_id in &moved_faces {
            self.face_to_identity.insert(face_id, target_identity_id);
            self.pinned_faces.insert(face_id, target_identity_id);
        }

        let target = self.groups.get_mut(&target_identity_id).unwrap();
        target.face_ids.extend(moved_faces.iter().copied());
        if target.label.is_none() {
            target.label = source.label;
        }
        target.user_locked = true;

        self.history.push(IdentityHistoryEntry::IdentitiesMerged {
            source_identity_id,
            target_identity_id,
            moved_faces,
        });
        Ok(())
    }

    /// Splits a face out into a brand-new identity and pins it there.
    pub fn split_face(&mut self, face_id: u64) -> Result<u64, IdentityError> {
        let from_identity_id = *self
            .face_to_identity
            .get(&face_id)
            .ok_or(IdentityError::FaceNotFound(face_id))?;

        let vector = self
            .face_vectors
            .get(&face_id)
            .cloned()
            .unwrap_or_default();

        if let Some(src) = self.groups.get_mut(&from_identity_id) {
            src.face_ids.retain(|&id| id != face_id);
            src.user_locked = true;
        }
        if self.groups.get(&from_identity_id).is_some_and(|g| g.face_ids.is_empty()) {
            self.groups.remove(&from_identity_id);
        }

        let new_identity_id = self.next_identity_id;
        self.next_identity_id += 1;
        self.groups.insert(
            new_identity_id,
            IdentityGroup {
                identity_id: new_identity_id,
                label: None,
                user_locked: true,
                centroid: vector,
                face_ids: vec![face_id],
            },
        );

        self.face_to_identity.insert(face_id, new_identity_id);
        self.pinned_faces.insert(face_id, new_identity_id);
        self.history.push(IdentityHistoryEntry::FaceSplit {
            face_id,
            from_identity_id,
            new_identity_id,
        });
        Ok(new_identity_id)
    }

    /// Queries all identities with their labels, face IDs, and face counts, sorted by ID.
    pub fn list_identities(&self) -> Vec<IdentitySummary> {
        let mut out: Vec<IdentitySummary> = self
            .groups
            .values()
            .map(|g| IdentitySummary {
                identity_id: g.identity_id,
                label: g.label.clone(),
                face_ids: g.face_ids.clone(),
                face_count: g.face_ids.len(),
            })
            .collect();
        out.sort_by_key(|s| s.identity_id);
        out
    }

    pub fn history(&self) -> &[IdentityHistoryEntry] {
        &self.history
    }

    pub fn is_face_pinned(&self, face_id: u64) -> bool {
        self.pinned_faces.contains_key(&face_id)
    }

    pub fn get_identity(&self, identity_id: u64) -> Option<&IdentityGroup> {
        self.groups.get(&identity_id)
    }

    pub fn identity_of_face(&self, face_id: u64) -> Option<u64> {
        self.face_to_identity.get(&face_id).copied()
    }

    pub fn identity_count(&self) -> usize {
        self.groups.len()
    }
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let mut dot = 0.0f32;
    let mut norm_a = 0.0f32;
    let mut norm_b = 0.0f32;
    for (&x, &y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    let denom = norm_a.sqrt() * norm_b.sqrt();
    if denom == 0.0 {
        0.0
    } else {
        dot / denom
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_similar_faces_incrementally_and_preserves_user_labels() {
        let mut grouper = IdentityGrouper::new(0.85);

        let id1 = grouper.add_face(FaceEmbedding {
            face_id: 1,
            media_id: 10,
            vector: vec![1.0, 0.0, 0.0],
        });
        assert!(grouper.set_label(id1, "Alice"));

        // Different person creates a second identity.
        let id2 = grouper.add_face(FaceEmbedding {
            face_id: 2,
            media_id: 11,
            vector: vec![0.0, 1.0, 0.0],
        });
        assert_ne!(id1, id2);

        // New face similar to Alice joins id1 without changing label or regrouping id2.
        let id3 = grouper.add_face(FaceEmbedding {
            face_id: 3,
            media_id: 12,
            vector: vec![0.98, 0.1, 0.0],
        });
        assert_eq!(id3, id1);
        assert_eq!(grouper.identity_count(), 2);

        let alice = grouper.get_identity(id1).unwrap();
        assert_eq!(alice.label.as_deref(), Some("Alice"));
        assert_eq!(alice.face_ids, vec![1, 3]);
        assert_eq!(grouper.identity_of_face(2), Some(id2));
    }

    #[test]
    fn corrections_merge_split_and_persist_through_subsequent_clustering() {
        let mut grouper = IdentityGrouper::new(0.85);

        let id_a = grouper.add_face(FaceEmbedding {
            face_id: 1,
            media_id: 10,
            vector: vec![1.0, 0.0, 0.0],
        });
        let id_b = grouper.add_face(FaceEmbedding {
            face_id: 2,
            media_id: 11,
            vector: vec![0.0, 1.0, 0.0],
        });
        let id_c = grouper.add_face(FaceEmbedding {
            face_id: 3,
            media_id: 12,
            vector: vec![0.0, 0.0, 1.0],
        });

        grouper.rename_identity(id_a, "Alice").unwrap();
        grouper.move_face(2, id_a).unwrap();
        assert!(grouper.is_face_pinned(2));
        assert_eq!(grouper.identity_of_face(2), Some(id_a));
        // Empty id_b should have been cleaned up.
        assert!(grouper.get_identity(id_b).is_none());

        // Merge id_c into id_a, then split face 3 into its own identity.
        grouper.merge_identities(id_c, id_a).unwrap();
        assert_eq!(grouper.get_identity(id_a).unwrap().face_ids, vec![1, 2, 3]);

        let split_id = grouper.split_face(3).unwrap();
        assert_ne!(split_id, id_a);
        assert_eq!(grouper.identity_of_face(3), Some(split_id));

        // Adding a new face and re-evaluating pinned face 2 preserves corrections.
        let id_new = grouper.add_face(FaceEmbedding {
            face_id: 4,
            media_id: 13,
            vector: vec![0.99, 0.05, 0.0],
        });
        assert_eq!(id_new, id_a);
        assert_eq!(
            grouper.add_face(FaceEmbedding {
                face_id: 2,
                media_id: 11,
                vector: vec![0.0, 1.0, 0.0],
            }),
            id_a
        );

        let summaries = grouper.list_identities();
        assert_eq!(summaries.len(), 2);
        assert_eq!(summaries[0].label.as_deref(), Some("Alice"));
        assert_eq!(summaries[0].face_count, 3);
        assert_eq!(summaries[1].face_count, 1);
        assert_eq!(grouper.history().len(), 4);
    }
}
