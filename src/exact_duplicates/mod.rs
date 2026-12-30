//! Exact duplicate detection with chunked content hashing (FR-10, FR-12, FR-33, BR-01, BR-02, SRS 3.11).
//!
//! # Hash Method Decision
//! Uses pure-Rust **SHA-256** (FIPS 180-4, 256-bit digest formatted as 64 lowercase hex characters)
//! read in fixed 64 KiB chunks (`HASH_CHUNK_SIZE`) so arbitrarily large videos are hashed with
//! constant memory. This keeps the core crate at zero external dependencies while matching the
//! SRS 3.11 choice (*BLAKE3 or SHA-256 via `sha2`*); the backing hasher can be swapped without
//! changing `ContentHash` or `ExactDuplicateIndex`'s public contract.
//!
//! # Business Rules
//! - Works with zero AI models loaded (compatible with Lightweight Mode, `FR-33`).
//! - Never modifies, moves, or deletes any media file (`BR-01`, `BR-02`, `FR-12`).
//! - Scoped strictly to a single library ID (`library_id`).

use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Chunk size used when streaming files (including large videos) for hashing.
pub const HASH_CHUNK_SIZE: usize = 64 * 1024;

/// Distinction between exact duplicates and other duplicate classes (FR-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DuplicateKind {
    Exact,
    NearDuplicate,
}

/// 256-bit SHA-256 content digest.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentHash([u8; 32]);

impl ContentHash {
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Formats the digest as a 64-character lowercase hexadecimal string.
    pub fn to_hex(self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for b in self.0 {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
        out
    }

    /// Parses a 64-character hexadecimal string into a `ContentHash`.
    pub fn from_hex(s: &str) -> Result<Self, DuplicateError> {
        let s = s.trim();
        if s.len() != 64 {
            return Err(DuplicateError::InvalidInput(format!(
                "Expected 64 hex characters for SHA-256 digest, got {}",
                s.len()
            )));
        }
        let mut bytes = [0u8; 32];
        let raw = s.as_bytes();
        for i in 0..32 {
            let hi = decode_hex_nibble(raw[2 * i])?;
            let lo = decode_hex_nibble(raw[2 * i + 1])?;
            bytes[i] = (hi << 4) | lo;
        }
        Ok(Self(bytes))
    }
}

impl fmt::Debug for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ContentHash({})", self.to_hex())
    }
}

impl fmt::Display for ContentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

fn decode_hex_nibble(b: u8) -> Result<u8, DuplicateError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(DuplicateError::InvalidInput(format!(
            "Invalid hex character: {}",
            b as char
        ))),
    }
}

/// Errors returned by exact duplicate hashing and indexing.
#[derive(Debug)]
pub enum DuplicateError {
    Io(io::Error),
    NotFound(PathBuf),
    LibraryMismatch {
        expected: String,
        found: String,
    },
    InvalidInput(String),
}

impl From<io::Error> for DuplicateError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl fmt::Display for DuplicateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::NotFound(p) => write!(f, "File not found: {}", p.display()),
            Self::LibraryMismatch { expected, found } => write!(
                f,
                "Library mismatch: expected '{expected}', got '{found}'"
            ),
            Self::InvalidInput(msg) => write!(f, "Invalid input: {msg}"),
        }
    }
}

impl std::error::Error for DuplicateError {}

/// Stored hash metadata for one indexed library item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedFile {
    pub item_id: u64,
    pub path: PathBuf,
    pub hash: ContentHash,
    pub size_bytes: u64,
}

/// A group of two or more items within one library sharing identical content.
///
/// Exact duplicate detection never deletes files automatically (FR-12, BR-02).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactDuplicateGroup {
    pub kind: DuplicateKind,
    pub hash: ContentHash,
    pub size_bytes: u64,
    pub items: Vec<IndexedFile>,
}

/// Per-library index of exact content hashes.
#[derive(Debug, Clone)]
pub struct ExactDuplicateIndex {
    library_id: String,
    items: BTreeMap<u64, IndexedFile>,
}

impl ExactDuplicateIndex {
    /// Creates an empty index scoped strictly to `library_id`.
    pub fn new(library_id: impl Into<String>) -> Self {
        Self {
            library_id: library_id.into(),
            items: BTreeMap::new(),
        }
    }

    pub fn library_id(&self) -> &str {
        &self.library_id
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Streams `path` in chunks, computes its SHA-256 hash, and stores it under `item_id`.
    ///
    /// Returns `Err(DuplicateError::LibraryMismatch)` if `library_id` does not match this index.
    pub fn index_file(
        &mut self,
        library_id: &str,
        item_id: u64,
        path: &Path,
    ) -> Result<ContentHash, DuplicateError> {
        self.ensure_library(library_id)?;
        let (hash, size_bytes) = hash_file_chunked(path)?;
        self.items.insert(
            item_id,
            IndexedFile {
                item_id,
                path: path.to_path_buf(),
                hash,
                size_bytes,
            },
        );
        Ok(hash)
    }

    /// Inserts a precomputed hash record (e.g., loaded from the database repository).
    pub fn insert_record(
        &mut self,
        library_id: &str,
        item_id: u64,
        path: PathBuf,
        hash: ContentHash,
        size_bytes: u64,
    ) -> Result<(), DuplicateError> {
        self.ensure_library(library_id)?;
        self.items.insert(
            item_id,
            IndexedFile {
                item_id,
                path,
                hash,
                size_bytes,
            },
        );
        Ok(())
    }

    pub fn remove_item(&mut self, item_id: u64) -> Option<IndexedFile> {
        self.items.remove(&item_id)
    }

    pub fn get(&self, item_id: u64) -> Option<&IndexedFile> {
        self.items.get(&item_id)
    }

    pub fn get_hash(&self, item_id: u64) -> Option<ContentHash> {
        self.items.get(&item_id).map(|entry| entry.hash)
    }

    /// Returns all exact duplicate groups (2+ items with identical content hash) in this library.
    pub fn find_duplicate_groups(&self) -> Vec<ExactDuplicateGroup> {
        let mut by_hash: BTreeMap<ContentHash, Vec<IndexedFile>> = BTreeMap::new();
        for entry in self.items.values() {
            by_hash.entry(entry.hash).or_default().push(entry.clone());
        }

        by_hash
            .into_iter()
            .filter_map(|(hash, mut items)| {
                if items.len() < 2 {
                    return None;
                }
                items.sort_by_key(|i| i.item_id);
                let size_bytes = items[0].size_bytes;
                Some(ExactDuplicateGroup {
                    kind: DuplicateKind::Exact,
                    hash,
                    size_bytes,
                    items,
                })
            })
            .collect()
    }

    /// Returns `true` if `item_id` has at least one exact duplicate in this library.
    pub fn has_duplicates(&self, item_id: u64) -> bool {
        let Some(target) = self.items.get(&item_id) else {
            return false;
        };
        self.items
            .values()
            .any(|other| other.item_id != item_id && other.hash == target.hash)
    }

    fn ensure_library(&self, library_id: &str) -> Result<(), DuplicateError> {
        if library_id != self.library_id {
            return Err(DuplicateError::LibraryMismatch {
                expected: self.library_id.clone(),
                found: library_id.to_string(),
            });
        }
        Ok(())
    }
}

/// Computes the SHA-256 content hash of `path` by reading in `HASH_CHUNK_SIZE` chunks.
///
/// Never modifies `path` (BR-01).
pub fn hash_file_chunked(path: &Path) -> Result<(ContentHash, u64), DuplicateError> {
    if !path.exists() {
        return Err(DuplicateError::NotFound(path.to_path_buf()));
    }
    let mut file = File::open(path)?;
    hash_reader_chunked(&mut file)
}

/// Computes the SHA-256 content hash of any reader in `HASH_CHUNK_SIZE` chunks.
pub fn hash_reader_chunked<R: Read>(reader: &mut R) -> Result<(ContentHash, u64), DuplicateError> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK_SIZE];
    let mut total_bytes = 0u64;
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total_bytes += read as u64;
    }
    Ok((ContentHash(hasher.finalize()), total_bytes))
}

/// Convenience helper for hashing an in-memory byte slice.
pub fn hash_bytes(bytes: &[u8]) -> ContentHash {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    ContentHash(hasher.finalize())
}

// Pure-Rust FIPS 180-4 SHA-256 implementation (zero external dependencies).
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    buffer_len: usize,
    total_len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
            ],
            buffer: [0u8; 64],
            buffer_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);

        if self.buffer_len > 0 {
            let take = (64 - self.buffer_len).min(data.len());
            self.buffer[self.buffer_len..self.buffer_len + take].copy_from_slice(&data[..take]);
            self.buffer_len += take;
            data = &data[take..];
            if self.buffer_len == 64 {
                let block = self.buffer;
                self.compress(&block);
                self.buffer_len = 0;
            }
        }

        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }

        if !data.is_empty() {
            self.buffer[..data.len()].copy_from_slice(data);
            self.buffer_len = data.len();
        }
    }

    fn finalize(mut self) -> [u8; 32] {
        let bit_len = self.total_len.wrapping_mul(8);
        self.buffer[self.buffer_len] = 0x80;
        self.buffer_len += 1;

        if self.buffer_len > 56 {
            self.buffer[self.buffer_len..64].fill(0);
            let block = self.buffer;
            self.compress(&block);
            self.buffer_len = 0;
        }

        self.buffer[self.buffer_len..56].fill(0);
        self.buffer[56..64].copy_from_slice(&bit_len.to_be_bytes());
        let block = self.buffer;
        self.compress(&block);

        let mut digest = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        digest
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }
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
        let dir = std::env::temp_dir().join(format!("asetiq_exact_dup_{name}_{ts}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sha256_matches_fips_test_vectors_and_hex_roundtrip() {
        let empty = hash_bytes(b"");
        assert_eq!(
            empty.to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(ContentHash::from_hex(&empty.to_hex()).unwrap(), empty);

        let abc = hash_bytes(b"abc");
        assert_eq!(
            abc.to_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        assert!(ContentHash::from_hex("short").is_err());
    }

    #[test]
    fn chunked_file_hash_matches_in_memory_hash_across_chunks() {
        let dir = temp_dir("chunked");
        let file = dir.join("large_video.bin");
        let data: Vec<u8> = (0..(HASH_CHUNK_SIZE * 2 + 137))
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&file, &data).unwrap();

        let (file_hash, size) = hash_file_chunked(&file).unwrap();
        assert_eq!(size, data.len() as u64);
        assert_eq!(file_hash, hash_bytes(&data));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn finds_exact_duplicate_pair_without_modifying_files() {
        let dir = temp_dir("pair");
        let dup_a = dir.join("IMG_001.jpg");
        let dup_b = dir.join("IMG_001_copy.jpg");
        let unique = dir.join("other.jpg");
        fs::write(&dup_a, b"identical-photo-bytes").unwrap();
        fs::write(&dup_b, b"identical-photo-bytes").unwrap();
        fs::write(&unique, b"different-photo-bytes").unwrap();

        let mut index = ExactDuplicateIndex::new("lib-1");
        let ha = index.index_file("lib-1", 1, &dup_a).unwrap();
        let hb = index.index_file("lib-1", 2, &dup_b).unwrap();
        let hu = index.index_file("lib-1", 3, &unique).unwrap();
        assert_eq!(ha, hb);
        assert_ne!(ha, hu);

        let groups = index.find_duplicate_groups();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].kind, DuplicateKind::Exact);
        assert_eq!(groups[0].hash, ha);
        let ids: Vec<u64> = groups[0].items.iter().map(|i| i.item_id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert!(index.has_duplicates(1));
        assert!(index.has_duplicates(2));
        assert!(!index.has_duplicates(3));

        // Original files must remain untouched and undeleted (BR-01, BR-02).
        assert_eq!(fs::read(&dup_a).unwrap(), b"identical-photo-bytes");
        assert_eq!(fs::read(&dup_b).unwrap(), b"identical-photo-bytes");
        assert_eq!(fs::read(&unique).unwrap(), b"different-photo-bytes");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn enforces_single_library_scope_and_missing_file_error() {
        let dir = temp_dir("scope");
        let file = dir.join("photo.png");
        fs::write(&file, b"abc").unwrap();

        let mut index = ExactDuplicateIndex::new("lib-main");
        let err = index.index_file("lib-other", 1, &file).unwrap_err();
        assert!(matches!(err, DuplicateError::LibraryMismatch { .. }));
        assert!(index.is_empty());

        let missing = dir.join("nope.png");
        assert!(matches!(
            index.index_file("lib-main", 2, &missing),
            Err(DuplicateError::NotFound(_))
        ));

        fs::remove_dir_all(&dir).unwrap();
    }
}
