//! Per-library Thumbnail Cache Service (NFR-11, FR-20, BR-01, SRS 8.2).
//!
//! # Cache Layout & Backup Exclusion
//! Thumbnails are stored inside `<library_dir>/thumbnails/<size>/<item_id>.thumb`, matching
//! `backup_ui::EXCLUDED_BACKUP_DIRS` (`"thumbnails"`) so backups never include regenerable
//! thumbnail caches (SRS 8.2).
//!
//! # Agreed Sizes (Confirm with Frontend)
//! - `Small`: 160 px longest edge (gallery grid).
//! - `Medium`: 320 px longest edge (large grid / duplicate preview).
//! - `Large`: 640 px longest edge (inspector preview).
//!
//! # Integrity & Safety
//! - Never modifies or moves source files (`BR-01`).
//! - Stores an integrity header (`ASTH` magic, version, source fingerprint, and FNV-1a checksum)
//!   so missing, truncated, corrupted, or stale thumbnails are regenerated transparently.
//! - Uses a `ThumbnailGenerator` trait so real image decoders and Windows Media Foundation video
//!   frame extraction (`windows` crate, SRS 3.11) plug in without changing cache logic.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::exact_duplicates::{hash_file_chunked, ContentHash, DuplicateError};
use crate::gallery::MediaType;

/// Top-level folder inside each library directory (matches `backup_ui::EXCLUDED_BACKUP_DIRS`).
pub const THUMBNAIL_CACHE_DIR_NAME: &str = "thumbnails";

const CACHE_MAGIC: &[u8; 4] = b"ASTH";
const CACHE_VERSION: u8 = 1;
const HEADER_LEN: usize = 4 + 1 + 1 + 4 + 32 + 8 + 16 + 8 + 4; // 78 bytes

/// Standard thumbnail size tiers (longest edge in pixels).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThumbnailSize {
    Small,
    Medium,
    Large,
}

impl ThumbnailSize {
    pub const ALL: [ThumbnailSize; 3] = [Self::Small, Self::Medium, Self::Large];

    pub fn max_edge_px(self) -> u32 {
        match self {
            Self::Small => 160,
            Self::Medium => 320,
            Self::Large => 640,
        }
    }

    pub fn dir_name(self) -> &'static str {
        match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        }
    }
}

/// Outcome of requesting a thumbnail from the cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheStatus {
    Hit,
    Generated,
    RegeneratedChanged,
    RebuiltCorrupt,
}

/// Metadata and encoded preview payload returned for a cached thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedThumbnail {
    pub item_id: u64,
    pub size: ThumbnailSize,
    pub media_type: MediaType,
    pub cache_path: PathBuf,
    pub status: CacheStatus,
    pub payload: Vec<u8>,
}

/// Errors returned by thumbnail cache operations.
#[derive(Debug)]
pub enum ThumbnailError {
    Io(io::Error),
    SourceNotFound(PathBuf),
    Generator(String),
}

impl From<io::Error> for ThumbnailError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<DuplicateError> for ThumbnailError {
    fn from(err: DuplicateError) -> Self {
        match err {
            DuplicateError::NotFound(p) => Self::SourceNotFound(p),
            DuplicateError::Io(e) => Self::Io(e),
            other => Self::Generator(other.to_string()),
        }
    }
}

impl fmt::Display for ThumbnailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::SourceNotFound(p) => write!(f, "Source media not found: {}", p.display()),
            Self::Generator(msg) => write!(f, "Thumbnail generation failed: {msg}"),
        }
    }
}

impl std::error::Error for ThumbnailError {}

/// Pluggable thumbnail renderer for images and representative video frames.
pub trait ThumbnailGenerator {
    fn generate(
        &self,
        source_path: &Path,
        media_type: MediaType,
        max_edge_px: u32,
    ) -> Result<Vec<u8>, ThumbnailError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SourceFingerprint {
    content_hash: ContentHash,
    size_bytes: u64,
    modified_epoch_ms: u128,
}

impl SourceFingerprint {
    fn from_path(path: &Path) -> Result<Self, ThumbnailError> {
        if !path.exists() {
            return Err(ThumbnailError::SourceNotFound(path.to_path_buf()));
        }
        let meta = fs::metadata(path)?;
        let modified_epoch_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let (content_hash, size_bytes) = hash_file_chunked(path)?;
        Ok(Self {
            content_hash,
            size_bytes,
            modified_epoch_ms,
        })
    }
}

/// Manages per-library cached thumbnails for fast gallery loading (NFR-11, FR-20).
#[derive(Debug, Clone)]
pub struct ThumbnailCache {
    cache_dir: PathBuf,
}

impl ThumbnailCache {
    /// Opens or creates `<library_dir>/thumbnails/{small,medium,large}`.
    pub fn open(library_dir: impl Into<PathBuf>) -> Result<Self, ThumbnailError> {
        let cache_dir = library_dir.into().join(THUMBNAIL_CACHE_DIR_NAME);
        for size in ThumbnailSize::ALL {
            fs::create_dir_all(cache_dir.join(size.dir_name()))?;
        }
        Ok(Self { cache_dir })
    }

    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }

    pub fn thumbnail_path(&self, item_id: u64, size: ThumbnailSize) -> PathBuf {
        self.cache_dir
            .join(size.dir_name())
            .join(format!("{item_id}.thumb"))
    }

    /// Returns a valid cached thumbnail if fresh; otherwise generates, stores, and returns it.
    ///
    /// - Missing thumbnails are generated cleanly (`CacheStatus::Generated`).
    /// - Damaged/corrupt/truncated files are rebuilt (`CacheStatus::RebuiltCorrupt`).
    /// - Modified source files trigger regeneration (`CacheStatus::RegeneratedChanged`).
    /// - Source files are never modified (`BR-01`).
    pub fn ensure_thumbnail(
        &self,
        item_id: u64,
        source_path: &Path,
        media_type: MediaType,
        size: ThumbnailSize,
        generator: &dyn ThumbnailGenerator,
    ) -> Result<CachedThumbnail, ThumbnailError> {
        let fingerprint = SourceFingerprint::from_path(source_path)?;
        let cache_path = self.thumbnail_path(item_id, size);

        let regen_status = if cache_path.exists() {
            match read_cache_file(&cache_path) {
                Ok(entry)
                    if entry.media_type == media_type
                        && entry.max_edge_px == size.max_edge_px()
                        && entry.fingerprint == fingerprint =>
                {
                    return Ok(CachedThumbnail {
                        item_id,
                        size,
                        media_type,
                        cache_path,
                        status: CacheStatus::Hit,
                        payload: entry.payload,
                    });
                }
                Ok(_) => CacheStatus::RegeneratedChanged,
                Err(_) => CacheStatus::RebuiltCorrupt,
            }
        } else {
            CacheStatus::Generated
        };

        let payload = generator.generate(source_path, media_type, size.max_edge_px())?;
        write_cache_file_atomic(
            &cache_path,
            media_type,
            size.max_edge_px(),
            fingerprint,
            &payload,
        )?;

        Ok(CachedThumbnail {
            item_id,
            size,
            media_type,
            cache_path,
            status: regen_status,
            payload,
        })
    }

    /// Generates or refreshes all standard thumbnail sizes for a newly imported media item.
    pub fn ensure_all_sizes(
        &self,
        item_id: u64,
        source_path: &Path,
        media_type: MediaType,
        generator: &dyn ThumbnailGenerator,
    ) -> Result<Vec<CachedThumbnail>, ThumbnailError> {
        let mut results = Vec::with_capacity(ThumbnailSize::ALL.len());
        for size in ThumbnailSize::ALL {
            results.push(self.ensure_thumbnail(item_id, source_path, media_type, size, generator)?);
        }
        Ok(results)
    }

    /// Reads the raw cached preview payload without touching the source file.
    ///
    /// Returns `Ok(None)` if the thumbnail is missing or corrupted.
    pub fn read_cached_payload(
        &self,
        item_id: u64,
        size: ThumbnailSize,
    ) -> Result<Option<Vec<u8>>, ThumbnailError> {
        let cache_path = self.thumbnail_path(item_id, size);
        if !cache_path.exists() {
            return Ok(None);
        }
        match read_cache_file(&cache_path) {
            Ok(entry) => Ok(Some(entry.payload)),
            Err(_) => Ok(None),
        }
    }

    /// Removes all cached thumbnails for `item_id` (used on permanent deletion).
    ///
    /// Returns the number of files deleted.
    pub fn remove_item_thumbnails(&self, item_id: u64) -> Result<usize, ThumbnailError> {
        let mut removed = 0usize;
        for size in ThumbnailSize::ALL {
            let path = self.thumbnail_path(item_id, size);
            if path.exists() {
                fs::remove_file(path)?;
                removed += 1;
            }
        }
        Ok(removed)
    }
}

struct CacheFileEntry {
    media_type: MediaType,
    max_edge_px: u32,
    fingerprint: SourceFingerprint,
    payload: Vec<u8>,
}

fn write_cache_file_atomic(
    cache_path: &Path,
    media_type: MediaType,
    max_edge_px: u32,
    fingerprint: SourceFingerprint,
    payload: &[u8],
) -> Result<(), ThumbnailError> {
    if let Some(parent) = cache_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let media_byte = match media_type {
        MediaType::Image => 1u8,
        MediaType::Video => 2u8,
    };
    let checksum = fnv1a_64(payload);
    let payload_len = payload.len() as u32;

    let mut data = Vec::with_capacity(HEADER_LEN + payload.len());
    data.extend_from_slice(CACHE_MAGIC);
    data.push(CACHE_VERSION);
    data.push(media_byte);
    data.extend_from_slice(&max_edge_px.to_le_bytes());
    data.extend_from_slice(fingerprint.content_hash.as_bytes());
    data.extend_from_slice(&fingerprint.size_bytes.to_le_bytes());
    data.extend_from_slice(&fingerprint.modified_epoch_ms.to_le_bytes());
    data.extend_from_slice(&checksum.to_le_bytes());
    data.extend_from_slice(&payload_len.to_le_bytes());
    data.extend_from_slice(payload);

    let tmp_path = cache_path.with_extension("thumb.tmp");
    fs::write(&tmp_path, data)?;
    if cache_path.exists() {
        fs::remove_file(cache_path)?;
    }
    fs::rename(&tmp_path, cache_path)?;
    Ok(())
}

fn read_cache_file(cache_path: &Path) -> Result<CacheFileEntry, ()> {
    let bytes = fs::read(cache_path).map_err(|_| ())?;
    if bytes.len() < HEADER_LEN {
        return Err(());
    }
    if &bytes[0..4] != CACHE_MAGIC || bytes[4] != CACHE_VERSION {
        return Err(());
    }
    let media_type = match bytes[5] {
        1 => MediaType::Image,
        2 => MediaType::Video,
        _ => return Err(()),
    };
    let max_edge_px = u32::from_le_bytes(bytes[6..10].try_into().map_err(|_| ())?);
    let hash_bytes: [u8; 32] = bytes[10..42].try_into().map_err(|_| ())?;
    let size_bytes = u64::from_le_bytes(bytes[42..50].try_into().map_err(|_| ())?);
    let modified_epoch_ms = u128::from_le_bytes(bytes[50..66].try_into().map_err(|_| ())?);
    let expected_checksum = u64::from_le_bytes(bytes[66..74].try_into().map_err(|_| ())?);
    let payload_len = u32::from_le_bytes(bytes[74..78].try_into().map_err(|_| ())?) as usize;

    if bytes.len() != HEADER_LEN + payload_len {
        return Err(());
    }
    let payload = bytes[HEADER_LEN..].to_vec();
    if fnv1a_64(&payload) != expected_checksum {
        return Err(());
    }

    Ok(CacheFileEntry {
        media_type,
        max_edge_px,
        fingerprint: SourceFingerprint {
            content_hash: ContentHash::from_bytes(hash_bytes),
            size_bytes,
            modified_epoch_ms,
        },
        payload,
    })
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::SystemTime;

    fn temp_dir(name: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("asetiq_thumb_cache_{name}_{ts}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct MockGenerator {
        calls: Cell<usize>,
    }

    impl MockGenerator {
        fn new() -> Self {
            Self {
                calls: Cell::new(0),
            }
        }
    }

    impl ThumbnailGenerator for MockGenerator {
        fn generate(
            &self,
            source_path: &Path,
            media_type: MediaType,
            max_edge_px: u32,
        ) -> Result<Vec<u8>, ThumbnailError> {
            self.calls.set(self.calls.get() + 1);
            let source = fs::read(source_path)?;
            let tag = match media_type {
                MediaType::Image => "IMG",
                MediaType::Video => "VID",
            };
            Ok(format!("{tag}:{max_edge_px}:{}", source.len()).into_bytes())
        }
    }

    #[test]
    fn generates_caches_and_reads_thumbnails_without_modifying_source() {
        let dir = temp_dir("hit");
        let lib = dir.join("library");
        let src = lib.join("images").join("sunset.jpg");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"raw-full-resolution-photo").unwrap();

        let cache = ThumbnailCache::open(&lib).unwrap();
        assert_eq!(cache.cache_dir(), lib.join(THUMBNAIL_CACHE_DIR_NAME));
        assert!(crate::backup_ui::EXCLUDED_BACKUP_DIRS.contains(&THUMBNAIL_CACHE_DIR_NAME));

        let gen = MockGenerator::new();
        let first = cache
            .ensure_thumbnail(1, &src, MediaType::Image, ThumbnailSize::Small, &gen)
            .unwrap();
        assert_eq!(first.status, CacheStatus::Generated);
        assert_eq!(gen.calls.get(), 1);
        assert!(first.cache_path.exists());

        // Second lookup must be a cache hit without invoking the generator again.
        let second = cache
            .ensure_thumbnail(1, &src, MediaType::Image, ThumbnailSize::Small, &gen)
            .unwrap();
        assert_eq!(second.status, CacheStatus::Hit);
        assert_eq!(second.payload, first.payload);
        assert_eq!(gen.calls.get(), 1);

        // Gallery can read cached bytes directly without opening the full source file.
        assert_eq!(
            cache.read_cached_payload(1, ThumbnailSize::Small).unwrap(),
            Some(first.payload)
        );
        // Source file remains completely untouched (BR-01).
        assert_eq!(fs::read(&src).unwrap(), b"raw-full-resolution-photo");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn regenerates_when_source_changes_and_rebuilds_missing_or_corrupt() {
        let dir = temp_dir("regen");
        let lib = dir.join("library");
        let src = lib.join("videos").join("clip.mp4");
        fs::create_dir_all(src.parent().unwrap()).unwrap();
        fs::write(&src, b"video-v1").unwrap();

        let cache = ThumbnailCache::open(&lib).unwrap();
        let gen = MockGenerator::new();

        let initial = cache
            .ensure_thumbnail(7, &src, MediaType::Video, ThumbnailSize::Medium, &gen)
            .unwrap();
        assert_eq!(initial.status, CacheStatus::Generated);

        // Missing thumbnail regenerates without error.
        fs::remove_file(&initial.cache_path).unwrap();
        let rebuilt_missing = cache
            .ensure_thumbnail(7, &src, MediaType::Video, ThumbnailSize::Medium, &gen)
            .unwrap();
        assert_eq!(rebuilt_missing.status, CacheStatus::Generated);

        // Damaged/corrupted thumbnail is detected and rebuilt transparently.
        fs::write(&rebuilt_missing.cache_path, b"corrupted-garbage").unwrap();
        assert_eq!(
            cache.read_cached_payload(7, ThumbnailSize::Medium).unwrap(),
            None
        );
        let rebuilt_corrupt = cache
            .ensure_thumbnail(7, &src, MediaType::Video, ThumbnailSize::Medium, &gen)
            .unwrap();
        assert_eq!(rebuilt_corrupt.status, CacheStatus::RebuiltCorrupt);

        // Modified source content triggers regeneration.
        fs::write(&src, b"video-v2-longer").unwrap();
        let updated = cache
            .ensure_thumbnail(7, &src, MediaType::Video, ThumbnailSize::Medium, &gen)
            .unwrap();
        assert_eq!(updated.status, CacheStatus::RegeneratedChanged);
        assert_ne!(updated.payload, initial.payload);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removes_all_sizes_on_permanent_delete_and_errors_on_missing_source() {
        let dir = temp_dir("delete");
        let lib = dir.join("library");
        let src_a = lib.join("images").join("a.png");
        let src_b = lib.join("images").join("b.png");
        fs::create_dir_all(src_a.parent().unwrap()).unwrap();
        fs::write(&src_a, b"photo-a").unwrap();
        fs::write(&src_b, b"photo-b").unwrap();

        let cache = ThumbnailCache::open(&lib).unwrap();
        let gen = MockGenerator::new();

        cache
            .ensure_all_sizes(1, &src_a, MediaType::Image, &gen)
            .unwrap();
        cache
            .ensure_all_sizes(2, &src_b, MediaType::Image, &gen)
            .unwrap();

        assert_eq!(cache.remove_item_thumbnails(1).unwrap(), 3);
        for size in ThumbnailSize::ALL {
            assert!(!cache.thumbnail_path(1, size).exists());
            assert!(cache.thumbnail_path(2, size).exists());
        }
        // Deleting again is safe and removes 0 files.
        assert_eq!(cache.remove_item_thumbnails(1).unwrap(), 0);

        let missing = lib.join("images").join("does_not_exist.jpg");
        assert!(matches!(
            cache.ensure_thumbnail(99, &missing, MediaType::Image, ThumbnailSize::Small, &gen),
            Err(ThumbnailError::SourceNotFound(_))
        ));

        fs::remove_dir_all(&dir).unwrap();
    }
}
