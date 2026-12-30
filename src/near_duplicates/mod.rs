//! Near-duplicate detection with perceptual hashing (FR-10, NFR-11, SRS 8.3).
//!
//! # Method, Distance, Threshold, and Video Policy
//! - **Perceptual hash:** 64-bit **dHash** (difference hash). The image is converted to grayscale
//!   and resampled with area/bilinear averaging to `9 × 8`; each bit records whether pixel
//!   `(x, y)` is brighter than `(x + 1, y)`. Stored as `u64` / 16-char lowercase hex (compatible
//!   with `media.phash` in SRS 8.3).
//! - **Distance measure:** **Hamming distance** (`(a ^ b).count_ones()`, range `0..=64`).
//! - **Default threshold:** `DEFAULT_HAMMING_THRESHOLD = 10` (calibrated on resized,
//!   recompressed, and unrelated image fixtures in unit tests).
//! - **Fast lookup index:** **BK-tree** (Burkhard–Keller tree) keyed by Hamming distance. Uses
//!   the triangle inequality to prune branches while guaranteeing **zero false negatives** for any
//!   configured threshold.
//! - **Video policy:** `VideoHashPolicy::Excluded` by default until Windows Media Foundation
//!   representative-frame decoding (`windows` crate, SRS 3.11) is integrated. Callers may opt in
//!   to `VideoHashPolicy::RepresentativeFrame` by supplying a frame image hash.
//! - **Exact vs. near-duplicate distinction:** When an item's `ContentHash` (`#48`) is present,
//!   identical-content pairs are classified as `DuplicateKind::Exact` and excluded from
//!   near-duplicate results.

use std::collections::BTreeMap;
use std::fmt;

use crate::exact_duplicates::{ContentHash, DuplicateKind};
use crate::gallery::MediaType;

/// Default maximum Hamming distance for two 64-bit dHashes to be treated as near-duplicates.
pub const DEFAULT_HAMMING_THRESHOLD: u32 = 10;

/// Policy describing how videos are handled during perceptual hashing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum VideoHashPolicy {
    /// Videos are excluded from near-duplicate perceptual hashing until frame decoding lands.
    #[default]
    Excluded,
    /// Videos may be hashed via a caller-supplied representative frame.
    RepresentativeFrame,
}

/// Errors returned by perceptual hashing and near-duplicate indexing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NearDuplicateError {
    InvalidDimensions { width: u32, height: u32 },
    BufferLengthMismatch { expected: usize, actual: usize },
    InvalidHashHex(String),
}

impl fmt::Display for NearDuplicateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidDimensions { width, height } => {
                write!(f, "Invalid image dimensions: {width}x{height}")
            }
            Self::BufferLengthMismatch { expected, actual } => {
                write!(f, "Expected {expected} pixel bytes, got {actual}")
            }
            Self::InvalidHashHex(msg) => write!(f, "Invalid perceptual hash hex: {msg}"),
        }
    }
}

impl std::error::Error for NearDuplicateError {}

/// 64-bit perceptual difference hash (dHash) stored in `media.phash`.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PerceptualHash(pub u64);

impl PerceptualHash {
    pub fn hamming_distance(self, other: Self) -> u32 {
        (self.0 ^ other.0).count_ones()
    }

    /// Formats the hash as a 16-character lowercase hexadecimal string.
    pub fn to_hex(self) -> String {
        format!("{:016x}", self.0)
    }

    /// Parses a 16-character hexadecimal string into a `PerceptualHash`.
    pub fn from_hex(s: &str) -> Result<Self, NearDuplicateError> {
        let s = s.trim();
        if s.len() != 16 {
            return Err(NearDuplicateError::InvalidHashHex(format!(
                "expected 16 hex characters, got {}",
                s.len()
            )));
        }
        let val = u64::from_str_radix(s, 16)
            .map_err(|e| NearDuplicateError::InvalidHashHex(e.to_string()))?;
        Ok(Self(val))
    }
}

impl fmt::Debug for PerceptualHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PerceptualHash({})", self.to_hex())
    }
}

impl fmt::Display for PerceptualHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

/// Decoded 8-bit grayscale image buffer used for computing perceptual hashes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrayImage {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

impl GrayImage {
    pub fn from_luma(width: u32, height: u32, pixels: Vec<u8>) -> Result<Self, NearDuplicateError> {
        if width == 0 || height == 0 {
            return Err(NearDuplicateError::InvalidDimensions { width, height });
        }
        let expected = (width as usize)
            .checked_mul(height as usize)
            .ok_or(NearDuplicateError::InvalidDimensions { width, height })?;
        if pixels.len() != expected {
            return Err(NearDuplicateError::BufferLengthMismatch {
                expected,
                actual: pixels.len(),
            });
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    /// Converts packed 24-bit RGB bytes into grayscale using integer Rec. 601 luminance.
    pub fn from_rgb(width: u32, height: u32, rgb: &[u8]) -> Result<Self, NearDuplicateError> {
        if width == 0 || height == 0 {
            return Err(NearDuplicateError::InvalidDimensions { width, height });
        }
        let pixel_count = (width as usize)
            .checked_mul(height as usize)
            .ok_or(NearDuplicateError::InvalidDimensions { width, height })?;
        let expected = pixel_count
            .checked_mul(3)
            .ok_or(NearDuplicateError::InvalidDimensions { width, height })?;
        if rgb.len() != expected {
            return Err(NearDuplicateError::BufferLengthMismatch {
                expected,
                actual: rgb.len(),
            });
        }
        let mut pixels = Vec::with_capacity(pixel_count);
        for chunk in rgb.chunks_exact(3) {
            let luma = (299u32 * chunk[0] as u32
                + 587u32 * chunk[1] as u32
                + 114u32 * chunk[2] as u32
                + 500)
                / 1000;
            pixels.push(luma as u8);
        }
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    /// Resamples the image to `(dst_w, dst_h)` using bilinear interpolation.
    pub fn resize_bilinear(&self, dst_w: u32, dst_h: u32) -> Result<Self, NearDuplicateError> {
        if dst_w == 0 || dst_h == 0 {
            return Err(NearDuplicateError::InvalidDimensions {
                width: dst_w,
                height: dst_h,
            });
        }
        let mut out = Vec::with_capacity((dst_w as usize) * (dst_h as usize));
        let max_x = (self.width - 1) as f64;
        let max_y = (self.height - 1) as f64;

        for dy in 0..dst_h {
            let sy = if dst_h == 1 {
                0.0
            } else {
                (dy as f64) * max_y / ((dst_h - 1) as f64)
            };
            let y0 = sy.floor() as u32;
            let y1 = (y0 + 1).min(self.height - 1);
            let fy = sy - y0 as f64;

            for dx in 0..dst_w {
                let sx = if dst_w == 1 {
                    0.0
                } else {
                    (dx as f64) * max_x / ((dst_w - 1) as f64)
                };
                let x0 = sx.floor() as u32;
                let x1 = (x0 + 1).min(self.width - 1);
                let fx = sx - x0 as f64;

                let p00 = self.pixel(x0, y0) as f64;
                let p10 = self.pixel(x1, y0) as f64;
                let p01 = self.pixel(x0, y1) as f64;
                let p11 = self.pixel(x1, y1) as f64;

                let top = p00 * (1.0 - fx) + p10 * fx;
                let bottom = p01 * (1.0 - fx) + p11 * fx;
                let val = top * (1.0 - fy) + bottom * fy;
                out.push(val.round().clamp(0.0, 255.0) as u8);
            }
        }
        Ok(Self {
            width: dst_w,
            height: dst_h,
            pixels: out,
        })
    }

    fn pixel(&self, x: u32, y: u32) -> u8 {
        self.pixels[(y as usize) * (self.width as usize) + (x as usize)]
    }
}

/// Computes a 64-bit difference hash (dHash) by resampling `image` to `9 × 8`.
pub fn compute_dhash(image: &GrayImage) -> Result<PerceptualHash, NearDuplicateError> {
    let small = image.resize_bilinear(9, 8)?;
    let mut bits = 0u64;
    let mut bit_index = 0u32;
    for y in 0..8 {
        for x in 0..8 {
            let left = small.pixel(x, y);
            let right = small.pixel(x + 1, y);
            if left > right {
                bits |= 1u64 << bit_index;
            }
            bit_index += 1;
        }
    }
    Ok(PerceptualHash(bits))
}

/// Stored metadata for one perceptually hashed media item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashedMediaItem {
    pub item_id: u64,
    pub media_type: MediaType,
    pub phash: PerceptualHash,
    pub content_hash: Option<ContentHash>,
}

/// Pair of near-duplicate items discovered within the configured Hamming threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearDuplicatePair {
    pub kind: DuplicateKind,
    pub item_a: u64,
    pub item_b: u64,
    pub distance: u32,
}

/// Classifies a pair of items so exact duplicates and near-duplicates are never conflated.
pub fn classify_pair(
    exact_a: Option<ContentHash>,
    exact_b: Option<ContentHash>,
    phash_a: PerceptualHash,
    phash_b: PerceptualHash,
    threshold: u32,
) -> Option<DuplicateKind> {
    if let (Some(a), Some(b)) = (exact_a, exact_b) {
        if a == b {
            return Some(DuplicateKind::Exact);
        }
    }
    if phash_a.hamming_distance(phash_b) <= threshold {
        Some(DuplicateKind::NearDuplicate)
    } else {
        None
    }
}

/// BK-tree node storing all items sharing the exact same perceptual hash.
#[derive(Debug, Clone)]
struct BkNode {
    hash: PerceptualHash,
    item_ids: Vec<u64>,
    children: BTreeMap<u32, BkNode>,
}

impl BkNode {
    fn new(hash: PerceptualHash, item_id: u64) -> Self {
        Self {
            hash,
            item_ids: vec![item_id],
            children: BTreeMap::new(),
        }
    }

    fn insert(&mut self, hash: PerceptualHash, item_id: u64) {
        let dist = self.hash.hamming_distance(hash);
        if dist == 0 {
            if !self.item_ids.contains(&item_id) {
                self.item_ids.push(item_id);
            }
            return;
        }
        if let Some(child) = self.children.get_mut(&dist) {
            child.insert(hash, item_id);
        } else {
            self.children.insert(dist, BkNode::new(hash, item_id));
        }
    }

    fn query(&self, target: PerceptualHash, threshold: u32, out: &mut Vec<(u64, u32)>) {
        let dist = self.hash.hamming_distance(target);
        if dist <= threshold {
            for &id in &self.item_ids {
                out.push((id, dist));
            }
        }
        let lo = dist.saturating_sub(threshold);
        let hi = dist.saturating_add(threshold);
        for (&edge_dist, child) in self.children.range(lo..=hi) {
            let _ = edge_dist;
            child.query(target, threshold, out);
        }
    }
}

/// BK-tree backed near-duplicate index for fast threshold lookups on large libraries (NFR-11).
#[derive(Debug, Clone)]
pub struct NearDuplicateIndex {
    threshold: u32,
    video_policy: VideoHashPolicy,
    items: BTreeMap<u64, HashedMediaItem>,
    root: Option<BkNode>,
}

impl NearDuplicateIndex {
    pub fn new(threshold: u32, video_policy: VideoHashPolicy) -> Self {
        Self {
            threshold,
            video_policy,
            items: BTreeMap::new(),
            root: None,
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_HAMMING_THRESHOLD, VideoHashPolicy::Excluded)
    }

    pub fn threshold(&self) -> u32 {
        self.threshold
    }

    pub fn video_policy(&self) -> VideoHashPolicy {
        self.video_policy
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn get_phash(&self, item_id: u64) -> Option<PerceptualHash> {
        self.items.get(&item_id).map(|i| i.phash)
    }

    /// Inserts a precomputed perceptual hash into the index.
    ///
    /// Returns `false` if the item is skipped due to `VideoHashPolicy::Excluded`.
    pub fn insert_hash(
        &mut self,
        item_id: u64,
        media_type: MediaType,
        phash: PerceptualHash,
        content_hash: Option<ContentHash>,
    ) -> bool {
        if media_type == MediaType::Video && self.video_policy == VideoHashPolicy::Excluded {
            return false;
        }
        let replacing = self.items.contains_key(&item_id);
        self.items.insert(
            item_id,
            HashedMediaItem {
                item_id,
                media_type,
                phash,
                content_hash,
            },
        );
        if replacing {
            self.rebuild_tree();
        } else if let Some(root) = &mut self.root {
            root.insert(phash, item_id);
        } else {
            self.root = Some(BkNode::new(phash, item_id));
        }
        true
    }

    /// Computes dHash for an image (or representative frame) and inserts it into the index.
    pub fn index_image(
        &mut self,
        item_id: u64,
        media_type: MediaType,
        image: &GrayImage,
        content_hash: Option<ContentHash>,
    ) -> Result<Option<PerceptualHash>, NearDuplicateError> {
        if media_type == MediaType::Video && self.video_policy == VideoHashPolicy::Excluded {
            return Ok(None);
        }
        let phash = compute_dhash(image)?;
        self.insert_hash(item_id, media_type, phash, content_hash);
        Ok(Some(phash))
    }

    /// Removes an item from the index and rebuilds the tree if present.
    pub fn remove_item(&mut self, item_id: u64) -> Option<HashedMediaItem> {
        let removed = self.items.remove(&item_id);
        if removed.is_some() {
            self.rebuild_tree();
        }
        removed
    }

    /// Queries all near-duplicate candidates for `item_id` within `self.threshold`.
    ///
    /// Excludes self and any item whose `ContentHash` matches `item_id` (exact duplicate).
    pub fn find_near_duplicates_for(&self, item_id: u64) -> Vec<NearDuplicatePair> {
        let Some(target) = self.items.get(&item_id) else {
            return Vec::new();
        };
        let Some(root) = &self.root else {
            return Vec::new();
        };
        let mut hits = Vec::new();
        root.query(target.phash, self.threshold, &mut hits);

        let mut pairs = Vec::new();
        for (other_id, distance) in hits {
            if other_id == item_id {
                continue;
            }
            if let Some(other) = self.items.get(&other_id) {
                if classify_pair(
                    target.content_hash,
                    other.content_hash,
                    target.phash,
                    other.phash,
                    self.threshold,
                ) == Some(DuplicateKind::NearDuplicate)
                {
                    let (a, b) = if item_id < other_id {
                        (item_id, other_id)
                    } else {
                        (other_id, item_id)
                    };
                    pairs.push(NearDuplicatePair {
                        kind: DuplicateKind::NearDuplicate,
                        item_a: a,
                        item_b: b,
                        distance,
                    });
                }
            }
        }
        pairs.sort_by_key(|p| (p.distance, p.item_a, p.item_b));
        pairs
    }

    /// Finds all unique near-duplicate pairs across the library (excluding exact duplicates).
    pub fn find_all_near_duplicate_pairs(&self) -> Vec<NearDuplicatePair> {
        let Some(root) = &self.root else {
            return Vec::new();
        };
        let mut pairs = Vec::new();
        let mut hits = Vec::new();
        for item in self.items.values() {
            hits.clear();
            root.query(item.phash, self.threshold, &mut hits);
            for &(other_id, distance) in &hits {
                if other_id <= item.item_id {
                    continue;
                }
                if let Some(other) = self.items.get(&other_id) {
                    if classify_pair(
                        item.content_hash,
                        other.content_hash,
                        item.phash,
                        other.phash,
                        self.threshold,
                    ) == Some(DuplicateKind::NearDuplicate)
                    {
                        pairs.push(NearDuplicatePair {
                            kind: DuplicateKind::NearDuplicate,
                            item_a: item.item_id,
                            item_b: other_id,
                            distance,
                        });
                    }
                }
            }
        }
        pairs.sort_by_key(|p| (p.distance, p.item_a, p.item_b));
        pairs
    }

    fn rebuild_tree(&mut self) {
        let mut root: Option<BkNode> = None;
        for item in self.items.values() {
            if let Some(r) = &mut root {
                r.insert(item.phash, item.item_id);
            } else {
                root = Some(BkNode::new(item.phash, item.item_id));
            }
        }
        self.root = root;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exact_duplicates::hash_bytes;

    /// Generates a deterministic textured synthetic photo scene.
    fn synthetic_scene(width: u32, height: u32, seed: f64) -> GrayImage {
        let mut pixels = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            for x in 0..width {
                let u = x as f64 / width as f64;
                let v = y as f64 / height as f64;
                let wave = ((u * (5.0 + seed)).sin() * (v * (4.0 + seed)).cos() + 1.0) * 90.0;
                let grad = (u * 55.0 + v * 20.0) * (1.0 + 0.1 * seed);
                pixels.push((wave + grad).round().clamp(0.0, 255.0) as u8);
            }
        }
        GrayImage::from_luma(width, height, pixels).unwrap()
    }

    /// Simulates lossy JPEG-like recompression (block quantization + minor perturbation).
    fn simulate_recompression(img: &GrayImage, quant_step: u8) -> GrayImage {
        let step = quant_step.max(1) as u32;
        let pixels = img
            .pixels()
            .iter()
            .enumerate()
            .map(|(i, &p)| {
                let quantized = ((p as u32 + step / 2) / step) * step;
                let jitter = if i % 7 == 0 { 3i32 } else { -2i32 };
                (quantized as i32 + jitter).clamp(0, 255) as u8
            })
            .collect();
        GrayImage::from_luma(img.width(), img.height(), pixels).unwrap()
    }

    /// Generates a sharply contrasting unrelated scene (diagonal stripes & opposite gradient).
    fn unrelated_scene(width: u32, height: u32) -> GrayImage {
        let mut pixels = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            for x in 0..width {
                let u = x as f64 / width as f64;
                let v = y as f64 / height as f64;
                let val = if ((u * 8.0 - v * 6.0).sin()) > 0.0 {
                    220.0 - u * 120.0
                } else {
                    25.0 + v * 90.0
                };
                pixels.push(val.round().clamp(0.0, 255.0) as u8);
            }
        }
        GrayImage::from_luma(width, height, pixels).unwrap()
    }

    #[test]
    fn perceptual_hash_hex_roundtrip_and_invalid_input() {
        let img = synthetic_scene(64, 48, 0.0);
        let h = compute_dhash(&img).unwrap();
        assert_eq!(h.to_hex().len(), 16);
        assert_eq!(PerceptualHash::from_hex(&h.to_hex()).unwrap(), h);
        assert!(PerceptualHash::from_hex("1234").is_err());
        assert!(GrayImage::from_luma(0, 10, vec![]).is_err());
        assert!(GrayImage::from_rgb(2, 2, &[0u8; 3]).is_err());
    }

    #[test]
    fn detects_resized_and_recompressed_copies_but_rejects_unrelated() {
        let original = synthetic_scene(160, 120, 0.0);
        let resized = original.resize_bilinear(80, 60).unwrap();
        let recompressed = simulate_recompression(&original, 16);
        let unrelated = unrelated_scene(160, 120);

        let mut index = NearDuplicateIndex::with_defaults();
        let h_orig = index
            .index_image(1, MediaType::Image, &original, Some(hash_bytes(b"orig")))
            .unwrap()
            .unwrap();
        let h_res = index
            .index_image(2, MediaType::Image, &resized, Some(hash_bytes(b"resized")))
            .unwrap()
            .unwrap();
        let h_rec = index
            .index_image(
                3,
                MediaType::Image,
                &recompressed,
                Some(hash_bytes(b"recompressed")),
            )
            .unwrap()
            .unwrap();
        let h_unrel = index
            .index_image(
                4,
                MediaType::Image,
                &unrelated,
                Some(hash_bytes(b"unrelated")),
            )
            .unwrap()
            .unwrap();

        assert!(h_orig.hamming_distance(h_res) <= DEFAULT_HAMMING_THRESHOLD);
        assert!(h_orig.hamming_distance(h_rec) <= DEFAULT_HAMMING_THRESHOLD);
        assert!(h_orig.hamming_distance(h_unrel) > DEFAULT_HAMMING_THRESHOLD);

        let pairs = index.find_all_near_duplicate_pairs();
        assert!(pairs.iter().all(|p| p.kind == DuplicateKind::NearDuplicate));
        assert!(pairs.iter().any(|p| p.item_a == 1 && p.item_b == 2));
        assert!(pairs.iter().any(|p| p.item_a == 1 && p.item_b == 3));
        assert!(!pairs.iter().any(|p| p.item_a == 4 || p.item_b == 4));
    }

    #[test]
    fn distinguishes_exact_duplicates_from_near_duplicates() {
        let img = synthetic_scene(64, 48, 1.0);
        let exact_hash = hash_bytes(b"same-exact-file");
        let mut index = NearDuplicateIndex::with_defaults();

        index
            .index_image(1, MediaType::Image, &img, Some(exact_hash))
            .unwrap();
        index
            .index_image(2, MediaType::Image, &img, Some(exact_hash))
            .unwrap();

        // Exact duplicates share ContentHash so they must NOT appear as near-duplicates.
        assert!(index.find_all_near_duplicate_pairs().is_empty());
        assert_eq!(
            classify_pair(
                Some(exact_hash),
                Some(exact_hash),
                compute_dhash(&img).unwrap(),
                compute_dhash(&img).unwrap(),
                DEFAULT_HAMMING_THRESHOLD
            ),
            Some(DuplicateKind::Exact)
        );
    }

    #[test]
    fn video_policy_excludes_videos_by_default() {
        let frame = synthetic_scene(64, 48, 0.5);
        let mut excluded = NearDuplicateIndex::with_defaults();
        assert_eq!(
            excluded
                .index_image(10, MediaType::Video, &frame, None)
                .unwrap(),
            None
        );
        assert!(excluded.is_empty());

        let mut included = NearDuplicateIndex::new(
            DEFAULT_HAMMING_THRESHOLD,
            VideoHashPolicy::RepresentativeFrame,
        );
        assert!(included
            .index_image(10, MediaType::Video, &frame, None)
            .unwrap()
            .is_some());
        assert_eq!(included.len(), 1);
    }

    #[test]
    fn bk_tree_matches_brute_force_with_zero_false_negatives() {
        let threshold = 10;
        let mut index = NearDuplicateIndex::new(threshold, VideoHashPolicy::Excluded);
        let mut state: u64 = 0xdead_beef_cafe_babe;
        let mut items = Vec::new();

        for id in 1u64..=150 {
            // xorshift64 deterministic hash sequence with occasional close neighbors.
            if id % 10 == 0 && !items.is_empty() {
                let (_, prev): (u64, PerceptualHash) = items[items.len() - 1];
                let tweaked = PerceptualHash(prev.0 ^ 0b101101);
                items.push((id, tweaked));
            } else {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                items.push((id, PerceptualHash(state)));
            }
        }

        for &(id, h) in &items {
            index.insert_hash(id, MediaType::Image, h, None);
        }

        let mut expected = Vec::new();
        for i in 0..items.len() {
            for j in (i + 1)..items.len() {
                let d = items[i].1.hamming_distance(items[j].1);
                if d <= threshold {
                    expected.push((items[i].0, items[j].0, d));
                }
            }
        }
        expected.sort_by_key(|&(a, b, d)| (d, a, b));

        let actual: Vec<(u64, u64, u32)> = index
            .find_all_near_duplicate_pairs()
            .into_iter()
            .map(|p| (p.item_a, p.item_b, p.distance))
            .collect();
        assert_eq!(actual, expected);
    }
}
