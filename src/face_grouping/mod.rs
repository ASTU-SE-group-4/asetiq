//! Incremental face grouping into identities (FR-09, NFR-11, SRS 3.10).
//!
//! Uses incremental centroid cosine-similarity matching so newly detected faces
//! join the closest existing identity above `similarity_threshold` (or create a new
//! identity) without regrouping the entire library or altering user-labeled groups.

use std::collections::HashMap;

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

/// Incremental identity clustering engine.
#[derive(Debug)]
pub struct IdentityGrouper {
    similarity_threshold: f32,
    next_identity_id: u64,
    groups: HashMap<u64, IdentityGroup>,
    face_to_identity: HashMap<u64, u64>,
}

impl IdentityGrouper {
    /// Creates a new `IdentityGrouper` with a cosine similarity threshold in `[-1.0, 1.0]`.
    pub fn new(similarity_threshold: f32) -> Self {
        Self {
            similarity_threshold,
            next_identity_id: 1,
            groups: HashMap::new(),
            face_to_identity: HashMap::new(),
        }
    }

    /// Assigns a new face incrementally to the closest matching identity or creates a new one.
    ///
    /// - Never regroups existing faces.
    /// - Preserves labels and membership of user-labeled/locked groups (`FR-09`).
    pub fn add_face(&mut self, face: FaceEmbedding) -> u64 {
        if let Some(&existing) = self.face_to_identity.get(&face.face_id) {
            return existing;
        }

        let mut best_match: Option<(u64, f32)> = None;
        for (&id, group) in &self.groups {
            let sim = cosine_similarity(&group.centroid, &face.vector);
            if sim >= self.similarity_threshold {
                if best_match.map_or(true, |(_, best_sim)| sim > best_sim) {
                    best_match = Some((id, sim));
                }
            }
        }

        if let Some((identity_id, _)) = best_match {
            let group = self.groups.get_mut(&identity_id).unwrap();
            let n = group.face_ids.len() as f32;
            // Only update centroid automatically if not locked by user corrections,
            // or update centroid smoothly while keeping label intact.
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
        if let Some(group) = self.groups.get_mut(&identity_id) {
            group.label = Some(label.into());
            group.user_locked = true;
            true
        } else {
            false
        }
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
}
