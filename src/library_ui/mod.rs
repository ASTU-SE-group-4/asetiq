//! Library Creation, Switching, and Management UI state & controller (FR-01, NFR-07, NFR-08, BR-01, BR-05).
//!
//! Provides:
//! - Pure-Rust UI state models for the library selector/switcher, Create Library dialog,
//!   Open Existing Library dialog, and Manage Libraries modal.
//! - `ActiveLibraryContext` isolating the active library's gallery (`GalleryState`), dashboard
//!   metrics, zero-copy collections summary (`BR-05`), and settings so data from one library can
//!   never leak into another.
//! - `LibraryBackend` trait abstraction for library initialization, metadata inspection, registry
//!   persistence, and snapshot loading until the SQLite (`rusqlite`) Database module lands.
//! - `LocalLibraryBackend`, a zero-dependency offline filesystem implementation for local testing
//!   and initial desktop wiring (`NFR-01`, `NFR-02`).
//!
//! Safety invariants:
//! - Removing a library from the registry **never** deletes user media files or folders (`BR-01`).
//! - Removing the active library automatically switches to another valid registered library when
//!   available, or transitions cleanly to the empty-library-list state when none remain.
//! - Failed create/open/switch operations leave the previous active library context intact.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::gallery::{GalleryState, MediaItem, MediaType};
use crate::thumbnail_cache::THUMBNAIL_CACHE_DIR_NAME;

/// Default page size passed to `GalleryState` when activating a library.
pub const DEFAULT_GALLERY_PAGE_SIZE: usize = 50;

/// Maximum allowed length (in Unicode scalar values) for a library name.
pub const MAX_LIBRARY_NAME_LEN: usize = 100;

/// Manifest filename stored at the root of an initialized Asetiq library.
pub const LIBRARY_MANIFEST_FILE: &str = "asetiq_library.json";

/// Per-library settings filename stored at the root of an initialized Asetiq library.
pub const LIBRARY_SETTINGS_FILE: &str = "library_settings.json";

/// Reserved per-library SQLite database filename (SRS 8.3).
pub const LIBRARY_DB_FILE: &str = "library.db";

/// Current manifest and registry schema version.
pub const LIBRARY_SCHEMA_VERSION: u32 = 1;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

static NEXT_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Stable unique identifier for a registered library.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LibraryId(String);

impl LibraryId {
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn generate() -> Self {
        let ts = now_epoch_ns();
        let seq = NEXT_ID_SEQ.fetch_add(1, Ordering::Relaxed);
        Self(format!("lib_{ts}_{seq}"))
    }
}

impl From<&str> for LibraryId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for LibraryId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl fmt::Display for LibraryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Errors returned by library validation, backend, and UI controller operations.
#[derive(Debug)]
pub enum LibraryError {
    InvalidName(String),
    InvalidPath(String),
    DuplicateName(String),
    AlreadyRegistered(PathBuf),
    PathNotFound(PathBuf),
    NotADirectory(PathBuf),
    NotALibrary(PathBuf),
    LibraryNotFound(LibraryId),
    ContextMismatch {
        expected: LibraryId,
        actual: LibraryId,
    },
    NoActiveLibrary,
    ConfirmationRequired,
    Io(io::Error),
    Backend(String),
}

impl From<io::Error> for LibraryError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl fmt::Display for LibraryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(msg) => write!(f, "Invalid library name: {msg}"),
            Self::InvalidPath(msg) => write!(f, "Invalid library location: {msg}"),
            Self::DuplicateName(name) => {
                write!(f, "A library named \"{name}\" is already registered")
            }
            Self::AlreadyRegistered(path) => {
                write!(
                    f,
                    "A library at \"{}\" is already registered",
                    path.display()
                )
            }
            Self::PathNotFound(path) => {
                write!(f, "Library location does not exist: {}", path.display())
            }
            Self::NotADirectory(path) => {
                write!(
                    f,
                    "Library location must be a directory: {}",
                    path.display()
                )
            }
            Self::NotALibrary(path) => {
                write!(
                    f,
                    "Selected folder is not a valid Asetiq library: {}",
                    path.display()
                )
            }
            Self::LibraryNotFound(id) => write!(f, "Library not found: {id}"),
            Self::ContextMismatch { expected, actual } => write!(
                f,
                "Loaded library context ({actual}) does not match requested library ({expected})"
            ),
            Self::NoActiveLibrary => write!(f, "No active library is currently open"),
            Self::ConfirmationRequired => {
                write!(f, "Removal must be confirmed before executing")
            }
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Backend(msg) => write!(f, "Library backend error: {msg}"),
        }
    }
}

impl std::error::Error for LibraryError {}

/// Metadata describing a registered media library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryEntry {
    pub id: LibraryId,
    pub name: String,
    pub path: PathBuf,
    pub created_at_epoch_ms: u128,
    pub last_opened_at_epoch_ms: Option<u128>,
}

impl LibraryEntry {
    /// Expected path of this library's per-library SQLite database (SRS 8.3).
    pub fn database_path(&self) -> PathBuf {
        self.path.join(LIBRARY_DB_FILE)
    }

    /// Expected path of this library's regenerable thumbnail cache (NFR-11, SRS 8.2).
    pub fn thumbnails_dir(&self) -> PathBuf {
        self.path.join(THUMBNAIL_CACHE_DIR_NAME)
    }

    /// Path of the library manifest file at the root of this library folder.
    pub fn manifest_path(&self) -> PathBuf {
        self.path.join(LIBRARY_MANIFEST_FILE)
    }

    /// Path of the persisted per-library settings file at the root of this library folder.
    pub fn settings_path(&self) -> PathBuf {
        self.path.join(LIBRARY_SETTINGS_FILE)
    }
}

/// Summary of a virtual folder or smart collection belonging to a single library (BR-05).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryCollectionSummary {
    pub id: u64,
    pub name: String,
    pub item_count: usize,
    pub is_smart: bool,
}

/// Per-library dashboard summary computed exclusively from the active library's data.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LibraryDashboard {
    pub total_items: usize,
    pub image_count: usize,
    pub video_count: usize,
    pub total_size_bytes: u64,
    pub duplicate_count: usize,
    pub collection_count: usize,
}

impl LibraryDashboard {
    pub fn from_media_and_collections(items: &[MediaItem], collection_count: usize) -> Self {
        let mut image_count = 0usize;
        let mut video_count = 0usize;
        let mut total_size_bytes = 0u64;
        let mut duplicate_count = 0usize;

        for item in items {
            match item.media_type {
                MediaType::Image => image_count += 1,
                MediaType::Video => video_count += 1,
            }
            total_size_bytes = total_size_bytes.saturating_add(item.size_bytes);
            if item.is_duplicate {
                duplicate_count += 1;
            }
        }

        Self {
            total_items: items.len(),
            image_count,
            video_count,
            total_size_bytes,
            duplicate_count,
            collection_count,
        }
    }
}

/// Per-library settings isolated from every other registered library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySettings {
    /// "Disable AI Analysis (Lightweight Mode)" toggle (FR-33).
    pub lightweight_mode: bool,
    pub watched_folders: Vec<PathBuf>,
    pub auto_watch: bool,
    pub gallery_page_size: usize,
}

impl Default for LibrarySettings {
    fn default() -> Self {
        Self {
            lightweight_mode: false,
            watched_folders: Vec::new(),
            auto_watch: false,
            gallery_page_size: DEFAULT_GALLERY_PAGE_SIZE,
        }
    }
}

/// Isolated data snapshot returned by a `LibraryBackend` for a single library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySnapshot {
    pub library: LibraryEntry,
    pub media_items: Vec<MediaItem>,
    pub collections: Vec<LibraryCollectionSummary>,
    pub settings: LibrarySettings,
}

impl LibrarySnapshot {
    pub fn empty(library: LibraryEntry) -> Self {
        Self {
            library,
            media_items: Vec::new(),
            collections: Vec::new(),
            settings: LibrarySettings::default(),
        }
    }
}

/// Active application context strictly scoped to a single media library.
///
/// Switching libraries replaces the entire `ActiveLibraryContext` and increments `generation`,
/// ensuring gallery selections, filters, pagination, dashboard metrics, collections, and settings
/// from a previously active library can never leak into the newly selected library.
#[derive(Debug, Clone)]
pub struct ActiveLibraryContext {
    library: LibraryEntry,
    gallery: GalleryState,
    dashboard: LibraryDashboard,
    collections: Vec<LibraryCollectionSummary>,
    settings: LibrarySettings,
    generation: u64,
}

impl ActiveLibraryContext {
    fn from_snapshot(snapshot: LibrarySnapshot, generation: u64) -> Self {
        let dashboard = LibraryDashboard::from_media_and_collections(
            &snapshot.media_items,
            snapshot.collections.len(),
        );
        let page_size = snapshot.settings.gallery_page_size.max(1);
        let gallery = GalleryState::new(snapshot.media_items, page_size);
        Self {
            library: snapshot.library,
            gallery,
            dashboard,
            collections: snapshot.collections,
            settings: snapshot.settings,
            generation,
        }
    }

    pub fn library(&self) -> &LibraryEntry {
        &self.library
    }

    pub fn library_id(&self) -> &LibraryId {
        &self.library.id
    }

    pub fn library_name(&self) -> &str {
        &self.library.name
    }

    pub fn library_path(&self) -> &Path {
        &self.library.path
    }

    pub fn gallery(&self) -> &GalleryState {
        &self.gallery
    }

    pub fn gallery_mut(&mut self) -> &mut GalleryState {
        &mut self.gallery
    }

    pub fn dashboard(&self) -> &LibraryDashboard {
        &self.dashboard
    }

    pub fn collections(&self) -> &[LibraryCollectionSummary] {
        &self.collections
    }

    pub fn settings(&self) -> &LibrarySettings {
        &self.settings
    }

    pub fn settings_mut(&mut self) -> &mut LibrarySettings {
        &mut self.settings
    }

    /// Monotonically increasing counter incremented on every library activation/switch.
    ///
    /// Downstream UI components can compare this value to discard stale derived caches.
    pub fn generation(&self) -> u64 {
        self.generation
    }
}

/// Abstraction over the backend/database layer for library registry and isolated library storage.
///
/// Notice that there is intentionally no method to delete library files on disk: removing a
/// library from the registry must never delete the user's media (`BR-01`).
pub trait LibraryBackend {
    /// Returns all registered libraries from persistent storage.
    fn list_libraries(&self) -> Result<Vec<LibraryEntry>, LibraryError>;

    /// Loads the ID of the last active library, if one was persisted.
    fn load_active_library_id(&self) -> Result<Option<LibraryId>, LibraryError>;

    /// Persists the library registry and the currently active library ID.
    fn save_registry(
        &mut self,
        entries: &[LibraryEntry],
        active_id: Option<&LibraryId>,
    ) -> Result<(), LibraryError>;

    /// Initializes a new isolated library at `location` with display name `name`.
    fn init_library(&mut self, name: &str, location: &Path) -> Result<LibraryEntry, LibraryError>;

    /// Validates that `location` is an existing Asetiq library and returns its metadata.
    fn inspect_existing_library(&self, location: &Path) -> Result<LibraryEntry, LibraryError>;

    /// Persists a renamed library's display name in its own metadata without moving/modifying media.
    fn rename_library_metadata(&mut self, entry: &LibraryEntry) -> Result<(), LibraryError>;

    /// Loads gallery, collections, and settings scoped strictly to `entry`.
    fn load_library_snapshot(&self, entry: &LibraryEntry) -> Result<LibrarySnapshot, LibraryError>;

    /// Persists per-library settings for the library identified by `id`.
    fn save_settings(
        &mut self,
        id: &LibraryId,
        settings: &LibrarySettings,
    ) -> Result<(), LibraryError>;
}

/// Currently open library management dialog or modal view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ActiveModal {
    #[default]
    None,
    CreateLibrary,
    OpenLibrary,
    ManageLibraries,
}

/// Status indicator for loading, success, and error states in the library UI (NFR-07).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LibraryUiStatus {
    #[default]
    Idle,
    Loading(String),
    Success(String),
    Error(String),
}

/// Display item shown in the library selector/switcher and Manage Libraries view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySelectorItem {
    pub id: LibraryId,
    pub name: String,
    pub path: PathBuf,
    pub is_active: bool,
}

/// View model for the header/navigation library selector/switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibrarySelectorState {
    Empty {
        message: String,
    },
    Ready {
        active: Option<LibrarySelectorItem>,
        items: Vec<LibrarySelectorItem>,
    },
}

/// Editable state for the "Create Library" dialog/view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CreateLibraryForm {
    pub name: String,
    pub location: Option<PathBuf>,
    pub validation_error: Option<String>,
    pub is_submitting: bool,
}

/// Editable state for the "Open Existing Library" dialog/view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenLibraryForm {
    pub path: Option<PathBuf>,
    /// Optional custom display name used if the opened library's name conflicts with an existing one.
    pub name_override: String,
    pub validation_error: Option<String>,
    pub is_submitting: bool,
}

/// Snapshot view model for the "Manage Libraries" modal/view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManageLibrariesView {
    pub libraries: Vec<LibrarySelectorItem>,
    pub rename_target_id: Option<LibraryId>,
    pub rename_input: String,
    pub rename_error: Option<String>,
    pub pending_remove_id: Option<LibraryId>,
    pub is_busy: bool,
    pub status: LibraryUiStatus,
}

/// UI state and controller for creating, opening, switching, renaming, and removing libraries.
#[derive(Debug)]
pub struct LibraryManagerController<B: LibraryBackend> {
    backend: B,
    libraries: Vec<LibraryEntry>,
    active_context: Option<ActiveLibraryContext>,
    generation: u64,
    active_modal: ActiveModal,
    create_form: CreateLibraryForm,
    open_form: OpenLibraryForm,
    rename_target_id: Option<LibraryId>,
    rename_input: String,
    rename_error: Option<String>,
    pending_remove_id: Option<LibraryId>,
    is_busy: bool,
    status: LibraryUiStatus,
    last_error: Option<String>,
}

impl<B: LibraryBackend> LibraryManagerController<B> {
    /// Loads the registry from `backend` and restores the previously active library if available.
    ///
    /// - If no libraries are registered, starts cleanly in the empty-library-list state.
    /// - If the persisted active library cannot be opened, reports the error and falls back to
    ///   another valid registered library if one exists.
    pub fn new(backend: B) -> Result<Self, LibraryError> {
        let libraries = backend.list_libraries()?;
        let saved_active_id = backend.load_active_library_id()?;

        let mut controller = Self {
            backend,
            libraries,
            active_context: None,
            generation: 0,
            active_modal: ActiveModal::None,
            create_form: CreateLibraryForm::default(),
            open_form: OpenLibraryForm::default(),
            rename_target_id: None,
            rename_input: String::new(),
            rename_error: None,
            pending_remove_id: None,
            is_busy: false,
            status: LibraryUiStatus::Idle,
            last_error: None,
        };

        if controller.libraries.is_empty() {
            return Ok(controller);
        }

        let mut candidates: Vec<LibraryId> = Vec::with_capacity(controller.libraries.len());
        if let Some(id) = saved_active_id {
            if controller.libraries.iter().any(|l| l.id == id) {
                candidates.push(id);
            }
        }
        for entry in &controller.libraries {
            if !candidates.contains(&entry.id) {
                candidates.push(entry.id.clone());
            }
        }

        let mut first_err: Option<LibraryError> = None;
        for id in candidates {
            match controller.activate_entry_by_id(&id, false) {
                Ok(()) => {
                    if let Some(err) = first_err {
                        let msg = format!(
                            "Previous library could not be opened ({err}); switched to \"{}\"",
                            controller
                                .active_library()
                                .map(|l| l.name.as_str())
                                .unwrap_or("")
                        );
                        controller.last_error = Some(msg.clone());
                        controller.status = LibraryUiStatus::Error(msg);
                    }
                    return Ok(controller);
                }
                Err(err) => {
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
            }
        }

        if let Some(err) = first_err {
            controller.record_error(&err);
        }
        Ok(controller)
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn libraries(&self) -> &[LibraryEntry] {
        &self.libraries
    }

    pub fn active_context(&self) -> Option<&ActiveLibraryContext> {
        self.active_context.as_ref()
    }

    pub fn active_context_mut(&mut self) -> Option<&mut ActiveLibraryContext> {
        self.active_context.as_mut()
    }

    pub fn active_library(&self) -> Option<&LibraryEntry> {
        self.active_context.as_ref().map(|ctx| ctx.library())
    }

    pub fn context_generation(&self) -> u64 {
        self.generation
    }

    pub fn active_modal(&self) -> ActiveModal {
        self.active_modal
    }

    pub fn create_form(&self) -> &CreateLibraryForm {
        &self.create_form
    }

    pub fn open_form(&self) -> &OpenLibraryForm {
        &self.open_form
    }

    pub fn is_busy(&self) -> bool {
        self.is_busy
    }

    pub fn status(&self) -> &LibraryUiStatus {
        &self.status
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Returns the view model for the main navigation/header library selector/switcher.
    pub fn selector_state(&self) -> LibrarySelectorState {
        if self.libraries.is_empty() {
            return LibrarySelectorState::Empty {
                message: "No libraries yet. Create a new library or open an existing one."
                    .to_string(),
            };
        }

        let items = self.selector_items();
        let active = items.iter().find(|item| item.is_active).cloned();
        LibrarySelectorState::Ready { active, items }
    }

    /// Returns the snapshot view model for the "Manage Libraries" modal/view.
    pub fn manage_view(&self) -> ManageLibrariesView {
        ManageLibrariesView {
            libraries: self.selector_items(),
            rename_target_id: self.rename_target_id.clone(),
            rename_input: self.rename_input.clone(),
            rename_error: self.rename_error.clone(),
            pending_remove_id: self.pending_remove_id.clone(),
            is_busy: self.is_busy,
            status: self.status.clone(),
        }
    }

    /// Opens the "Create Library" dialog with a clean form.
    pub fn open_create_dialog(&mut self) {
        self.create_form = CreateLibraryForm::default();
        self.active_modal = ActiveModal::CreateLibrary;
        self.clear_error_if_idle();
    }

    /// Opens the "Open Existing Library" dialog with a clean form.
    pub fn open_existing_dialog(&mut self) {
        self.open_form = OpenLibraryForm::default();
        self.active_modal = ActiveModal::OpenLibrary;
        self.clear_error_if_idle();
    }

    /// Opens the "Manage Libraries" view/modal.
    pub fn open_manage_dialog(&mut self) {
        self.rename_target_id = None;
        self.rename_input.clear();
        self.rename_error = None;
        self.pending_remove_id = None;
        self.active_modal = ActiveModal::ManageLibraries;
        self.clear_error_if_idle();
    }

    /// Closes the currently open modal and clears any transient dialog state.
    pub fn close_modal(&mut self) {
        self.active_modal = ActiveModal::None;
        self.create_form.validation_error = None;
        self.create_form.is_submitting = false;
        self.open_form.validation_error = None;
        self.open_form.is_submitting = false;
        self.rename_target_id = None;
        self.rename_input.clear();
        self.rename_error = None;
        self.pending_remove_id = None;
    }

    // -------------------------------------------------------------------------
    // Task 2: Create Library
    // -------------------------------------------------------------------------

    pub fn set_create_name(&mut self, name: impl Into<String>) {
        self.create_form.name = name.into();
        self.create_form.validation_error = None;
    }

    pub fn set_create_location(&mut self, location: impl Into<PathBuf>) {
        self.create_form.location = Some(location.into());
        self.create_form.validation_error = None;
    }

    /// Validates the Create Library form without mutating storage or active state.
    pub fn validate_create_form(&self) -> Result<(String, PathBuf), LibraryError> {
        let valid_name = validate_library_name(&self.create_form.name, &self.libraries, None)?;
        let raw_location =
            self.create_form.location.as_ref().ok_or_else(|| {
                LibraryError::InvalidPath("Please choose a storage folder".into())
            })?;
        if raw_location.as_os_str().is_empty() {
            return Err(LibraryError::InvalidPath(
                "Please choose a storage folder".into(),
            ));
        }
        if let Some(existing) = self.find_by_path(raw_location) {
            return Err(LibraryError::AlreadyRegistered(existing.path.clone()));
        }
        validate_no_nested_library(&self.libraries, raw_location)?;
        Ok((valid_name, raw_location.clone()))
    }

    /// Initializes, registers, and activates a new library from the Create Library form.
    ///
    /// On validation or backend failure, leaves the previous active library untouched.
    pub fn submit_create_library(&mut self) -> Result<&LibraryEntry, LibraryError> {
        let (valid_name, location) = match self.validate_create_form() {
            Ok(values) => values,
            Err(err) => {
                self.create_form.validation_error = Some(err.to_string());
                self.record_error(&err);
                return Err(err);
            }
        };

        self.create_form.is_submitting = true;
        self.is_busy = true;
        self.status = LibraryUiStatus::Loading(format!("Creating library \"{valid_name}\"..."));

        let mut entry = match self.backend.init_library(&valid_name, &location) {
            Ok(entry) => entry,
            Err(err) => {
                self.create_form.is_submitting = false;
                self.is_busy = false;
                self.create_form.validation_error = Some(err.to_string());
                self.record_error(&err);
                return Err(err);
            }
        };

        // Ensure snapshot loads cleanly and matches the newly created library ID.
        let snapshot = match self.load_verified_snapshot(&entry) {
            Ok(snap) => snap,
            Err(err) => {
                self.create_form.is_submitting = false;
                self.is_busy = false;
                self.create_form.validation_error = Some(err.to_string());
                self.record_error(&err);
                return Err(err);
            }
        };

        let now = now_epoch_ms();
        entry.last_opened_at_epoch_ms = Some(now);
        let new_id = entry.id.clone();

        let mut next_libraries = self.libraries.clone();
        next_libraries.push(entry.clone());

        if let Err(err) = self.backend.save_registry(&next_libraries, Some(&new_id)) {
            self.create_form.is_submitting = false;
            self.is_busy = false;
            self.create_form.validation_error = Some(err.to_string());
            self.record_error(&err);
            return Err(err);
        }

        self.libraries = next_libraries;
        self.install_active_snapshot(snapshot);
        self.create_form = CreateLibraryForm::default();
        self.active_modal = ActiveModal::None;
        self.is_busy = false;
        self.last_error = None;
        self.status = LibraryUiStatus::Success(format!("Created library \"{}\"", entry.name));

        Ok(self
            .active_library()
            .expect("active library just installed"))
    }

    // -------------------------------------------------------------------------
    // Task 3: Open Existing Library
    // -------------------------------------------------------------------------

    pub fn set_open_path(&mut self, path: impl Into<PathBuf>) {
        self.open_form.path = Some(path.into());
        self.open_form.validation_error = None;
    }

    pub fn set_open_name_override(&mut self, name: impl Into<String>) {
        self.open_form.name_override = name.into();
        self.open_form.validation_error = None;
    }

    /// Validates, registers (if needed), and activates an existing library folder.
    ///
    /// If the folder or library ID is already registered, activates the existing entry instead of
    /// duplicating it in the registry.
    pub fn submit_open_library(&mut self) -> Result<&LibraryEntry, LibraryError> {
        let path = match self.open_form.path.clone() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => {
                let err = LibraryError::InvalidPath("Please select a library folder".into());
                self.open_form.validation_error = Some(err.to_string());
                self.record_error(&err);
                return Err(err);
            }
        };

        self.open_form.is_submitting = true;
        self.is_busy = true;
        self.status = LibraryUiStatus::Loading("Opening library...".into());

        let inspected = match self.backend.inspect_existing_library(&path) {
            Ok(entry) => entry,
            Err(err) => {
                self.open_form.is_submitting = false;
                self.is_busy = false;
                self.open_form.validation_error = Some(err.to_string());
                self.record_error(&err);
                return Err(err);
            }
        };

        // If already registered (by ID or normalized path), just switch to it.
        let existing_id = self
            .libraries
            .iter()
            .find(|e| e.id == inspected.id || paths_equal(&e.path, &inspected.path))
            .map(|e| e.id.clone());

        if let Some(id) = existing_id {
            match self.activate_entry_by_id(&id, true) {
                Ok(()) => {
                    self.open_form = OpenLibraryForm::default();
                    self.active_modal = ActiveModal::None;
                    self.is_busy = false;
                    self.last_error = None;
                    let name = self
                        .active_library()
                        .map(|l| l.name.as_str())
                        .unwrap_or("")
                        .to_string();
                    self.status = LibraryUiStatus::Success(format!("Opened library \"{name}\""));
                    return Ok(self
                        .active_library()
                        .expect("active library just installed"));
                }
                Err(err) => {
                    self.open_form.is_submitting = false;
                    self.is_busy = false;
                    self.open_form.validation_error = Some(err.to_string());
                    self.record_error(&err);
                    return Err(err);
                }
            }
        }

        // Reject opening an unregistered library nested inside or containing another registered one.
        if let Err(err) = validate_no_nested_library(&self.libraries, &inspected.path) {
            self.open_form.is_submitting = false;
            self.is_busy = false;
            self.open_form.validation_error = Some(err.to_string());
            self.record_error(&err);
            return Err(err);
        }

        // Not yet registered: validate display name (allowing explicit override on conflict).
        let candidate_name = if !self.open_form.name_override.trim().is_empty() {
            self.open_form.name_override.clone()
        } else {
            inspected.name.clone()
        };
        let valid_name = match validate_library_name(&candidate_name, &self.libraries, None) {
            Ok(n) => n,
            Err(err) => {
                self.open_form.is_submitting = false;
                self.is_busy = false;
                self.open_form.validation_error = Some(err.to_string());
                self.record_error(&err);
                return Err(err);
            }
        };

        let mut entry = inspected;
        entry.name = valid_name;
        entry.last_opened_at_epoch_ms = Some(now_epoch_ms());
        let entry_id = entry.id.clone();

        let snapshot = match self.load_verified_snapshot(&entry) {
            Ok(snap) => snap,
            Err(err) => {
                self.open_form.is_submitting = false;
                self.is_busy = false;
                self.open_form.validation_error = Some(err.to_string());
                self.record_error(&err);
                return Err(err);
            }
        };

        let mut next_libraries = self.libraries.clone();
        next_libraries.push(entry.clone());

        if let Err(err) = self.backend.save_registry(&next_libraries, Some(&entry_id)) {
            self.open_form.is_submitting = false;
            self.is_busy = false;
            self.open_form.validation_error = Some(err.to_string());
            self.record_error(&err);
            return Err(err);
        }

        self.libraries = next_libraries;
        self.install_active_snapshot(snapshot);
        self.open_form = OpenLibraryForm::default();
        self.active_modal = ActiveModal::None;
        self.is_busy = false;
        self.last_error = None;
        self.status = LibraryUiStatus::Success(format!("Opened library \"{}\"", entry.name));

        Ok(self
            .active_library()
            .expect("active library just installed"))
    }

    // -------------------------------------------------------------------------
    // Task 1: Switch Library
    // -------------------------------------------------------------------------

    /// Switches the active application context to the registered library with `id`.
    ///
    /// Completely replaces the previous `ActiveLibraryContext` (gallery, dashboard, collections,
    /// and settings) so stale data from the prior library can never remain visible.
    pub fn switch_library(&mut self, id: &LibraryId) -> Result<&LibraryEntry, LibraryError> {
        self.is_busy = true;
        self.status = LibraryUiStatus::Loading("Switching library...".into());

        match self.activate_entry_by_id(id, true) {
            Ok(()) => {
                self.is_busy = false;
                self.last_error = None;
                let name = self
                    .active_library()
                    .map(|l| l.name.as_str())
                    .unwrap_or("")
                    .to_string();
                self.status = LibraryUiStatus::Success(format!("Switched to library \"{name}\""));
                Ok(self
                    .active_library()
                    .expect("active library just installed"))
            }
            Err(err) => {
                self.is_busy = false;
                self.record_error(&err);
                Err(err)
            }
        }
    }

    // -------------------------------------------------------------------------
    // Task 4: Manage Libraries (Rename & Remove from registry)
    // -------------------------------------------------------------------------

    /// Begins inline/modal renaming of the library identified by `id`.
    pub fn begin_rename(&mut self, id: &LibraryId) -> Result<(), LibraryError> {
        let Some(idx) = self.libraries.iter().position(|l| &l.id == id) else {
            let err = LibraryError::LibraryNotFound(id.clone());
            self.record_error(&err);
            return Err(err);
        };
        self.rename_target_id = Some(self.libraries[idx].id.clone());
        self.rename_input = self.libraries[idx].name.clone();
        self.rename_error = None;
        self.pending_remove_id = None;
        Ok(())
    }

    pub fn set_rename_input(&mut self, new_name: impl Into<String>) {
        self.rename_input = new_name.into();
        self.rename_error = None;
    }

    pub fn cancel_rename(&mut self) {
        self.rename_target_id = None;
        self.rename_input.clear();
        self.rename_error = None;
    }

    /// Validates and persists the rename for the current `rename_target_id`.
    pub fn confirm_rename(&mut self) -> Result<&LibraryEntry, LibraryError> {
        let target_id = match self.rename_target_id.clone() {
            Some(id) => id,
            None => {
                let err = LibraryError::InvalidName("No library selected for renaming".into());
                self.rename_error = Some(err.to_string());
                self.record_error(&err);
                return Err(err);
            }
        };

        let idx = match self.libraries.iter().position(|l| l.id == target_id) {
            Some(i) => i,
            None => {
                let err = LibraryError::LibraryNotFound(target_id);
                self.rename_error = Some(err.to_string());
                self.record_error(&err);
                return Err(err);
            }
        };

        let valid_name =
            match validate_library_name(&self.rename_input, &self.libraries, Some(&target_id)) {
                Ok(n) => n,
                Err(err) => {
                    self.rename_error = Some(err.to_string());
                    self.record_error(&err);
                    return Err(err);
                }
            };

        let mut updated_entry = self.libraries[idx].clone();
        updated_entry.name = valid_name.clone();

        self.is_busy = true;
        if let Err(err) = self.backend.rename_library_metadata(&updated_entry) {
            self.is_busy = false;
            self.rename_error = Some(err.to_string());
            self.record_error(&err);
            return Err(err);
        }

        let mut next_libraries = self.libraries.clone();
        next_libraries[idx] = updated_entry;
        let active_id = self.active_library().map(|l| l.id.clone());

        if let Err(err) = self
            .backend
            .save_registry(&next_libraries, active_id.as_ref())
        {
            self.is_busy = false;
            self.rename_error = Some(err.to_string());
            self.record_error(&err);
            return Err(err);
        }

        self.libraries = next_libraries;
        if let Some(ctx) = self.active_context.as_mut() {
            if ctx.library.id == target_id {
                ctx.library.name = valid_name.clone();
            }
        }

        self.rename_target_id = None;
        self.rename_input.clear();
        self.rename_error = None;
        self.is_busy = false;
        self.last_error = None;
        self.status = LibraryUiStatus::Success(format!("Renamed library to \"{valid_name}\""));

        Ok(&self.libraries[idx])
    }

    /// Opens the safety confirmation prompt before removing a library from the registry.
    pub fn request_remove_confirmation(
        &mut self,
        id: &LibraryId,
    ) -> Result<&LibraryEntry, LibraryError> {
        let Some(idx) = self.libraries.iter().position(|l| &l.id == id) else {
            let err = LibraryError::LibraryNotFound(id.clone());
            self.record_error(&err);
            return Err(err);
        };
        self.pending_remove_id = Some(self.libraries[idx].id.clone());
        self.rename_target_id = None;
        self.rename_input.clear();
        self.rename_error = None;
        Ok(&self.libraries[idx])
    }

    pub fn cancel_remove(&mut self) {
        self.pending_remove_id = None;
    }

    /// Removes the pending library from the registry **without deleting any files on disk**.
    ///
    /// If the removed library was active and another library exists, automatically switches to
    /// another valid registered library so the application is not left without an active library.
    /// If no libraries remain, transitions cleanly to the empty-library-list state.
    pub fn confirm_remove(&mut self) -> Result<(), LibraryError> {
        let target_id = match self.pending_remove_id.clone() {
            Some(id) => id,
            None => {
                let err = LibraryError::ConfirmationRequired;
                self.record_error(&err);
                return Err(err);
            }
        };

        let Some(idx) = self.libraries.iter().position(|l| l.id == target_id) else {
            self.pending_remove_id = None;
            let err = LibraryError::LibraryNotFound(target_id);
            self.record_error(&err);
            return Err(err);
        };

        let removed_name = self.libraries[idx].name.clone();
        let was_active = self
            .active_library()
            .map(|l| l.id == target_id)
            .unwrap_or(false);

        let mut remaining = self.libraries.clone();
        remaining.remove(idx);

        self.is_busy = true;

        let (next_active_snapshot, next_active_id, fallback_error) = if was_active {
            if remaining.is_empty() {
                (None, None, None)
            } else {
                let mut found: Option<(LibrarySnapshot, LibraryId)> = None;
                let mut first_err: Option<LibraryError> = None;
                for candidate in &remaining {
                    match self.load_verified_snapshot(candidate) {
                        Ok(snap) => {
                            found = Some((snap, candidate.id.clone()));
                            break;
                        }
                        Err(err) => {
                            if first_err.is_none() {
                                first_err = Some(err);
                            }
                        }
                    }
                }
                match found {
                    Some((snap, id)) => (Some(snap), Some(id), first_err),
                    None => (None, None, first_err),
                }
            }
        } else {
            (None, self.active_library().map(|l| l.id.clone()), None)
        };

        if let Err(err) = self
            .backend
            .save_registry(&remaining, next_active_id.as_ref())
        {
            self.is_busy = false;
            self.record_error(&err);
            return Err(err);
        }

        self.libraries = remaining;
        if was_active {
            match next_active_snapshot {
                Some(snap) => self.install_active_snapshot(snap),
                None => {
                    self.active_context = None;
                    self.generation = self.generation.saturating_add(1);
                }
            }
        }

        self.pending_remove_id = None;
        self.is_busy = false;

        if let Some(err) = fallback_error {
            let msg = format!(
                "Removed \"{removed_name}\" from list (files kept), but failed to open another library: {err}"
            );
            self.last_error = Some(msg.clone());
            self.status = LibraryUiStatus::Error(msg);
        } else {
            self.last_error = None;
            let suffix = if was_active {
                match self.active_library() {
                    Some(active) => format!("; switched to \"{}\"", active.name),
                    None => "; no libraries remaining".to_string(),
                }
            } else {
                String::new()
            };
            self.status = LibraryUiStatus::Success(format!(
                "Removed \"{removed_name}\" from list (files kept){suffix}"
            ));
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // Internal helpers
    // -------------------------------------------------------------------------

    fn activate_entry_by_id(
        &mut self,
        id: &LibraryId,
        persist_registry: bool,
    ) -> Result<(), LibraryError> {
        let idx = self
            .libraries
            .iter()
            .position(|l| &l.id == id)
            .ok_or_else(|| LibraryError::LibraryNotFound(id.clone()))?;

        let mut updated_entry = self.libraries[idx].clone();
        let snapshot = self.load_verified_snapshot(&updated_entry)?;
        updated_entry.last_opened_at_epoch_ms = Some(now_epoch_ms());

        if persist_registry {
            let mut next_libraries = self.libraries.clone();
            next_libraries[idx] = updated_entry;
            self.backend
                .save_registry(&next_libraries, Some(&snapshot.library.id))?;
            self.libraries = next_libraries;
        } else {
            self.libraries[idx] = updated_entry;
        }

        self.install_active_snapshot(snapshot);
        Ok(())
    }

    /// Persists the active library's current settings via the backend.
    pub fn save_active_settings(&mut self) -> Result<(), LibraryError> {
        let (id, settings) = match self.active_context.as_ref() {
            Some(ctx) => (ctx.library_id().clone(), ctx.settings().clone()),
            None => {
                let err = LibraryError::NoActiveLibrary;
                self.record_error(&err);
                return Err(err);
            }
        };

        self.is_busy = true;
        if let Err(err) = self.backend.save_settings(&id, &settings) {
            self.is_busy = false;
            self.record_error(&err);
            return Err(err);
        }

        self.is_busy = false;
        self.last_error = None;
        self.status = LibraryUiStatus::Success("Saved library settings".into());
        Ok(())
    }

    fn load_verified_snapshot(
        &self,
        entry: &LibraryEntry,
    ) -> Result<LibrarySnapshot, LibraryError> {
        let mut snapshot = self.backend.load_library_snapshot(entry)?;
        // Enforce strict library isolation: reject any snapshot whose ID disagrees.
        if snapshot.library.id != entry.id {
            return Err(LibraryError::ContextMismatch {
                expected: entry.id.clone(),
                actual: snapshot.library.id,
            });
        }
        // Keep the registry's display name authoritative in case metadata lags.
        snapshot.library.name = entry.name.clone();
        Ok(snapshot)
    }

    fn install_active_snapshot(&mut self, snapshot: LibrarySnapshot) {
        self.generation = self.generation.saturating_add(1);
        self.active_context = Some(ActiveLibraryContext::from_snapshot(
            snapshot,
            self.generation,
        ));
    }

    fn selector_items(&self) -> Vec<LibrarySelectorItem> {
        let active_id = self.active_library().map(|l| &l.id);
        self.libraries
            .iter()
            .map(|entry| LibrarySelectorItem {
                id: entry.id.clone(),
                name: entry.name.clone(),
                path: entry.path.clone(),
                is_active: active_id == Some(&entry.id),
            })
            .collect()
    }

    fn find_by_path(&self, path: &Path) -> Option<&LibraryEntry> {
        self.libraries.iter().find(|e| paths_equal(&e.path, path))
    }

    fn record_error(&mut self, err: &LibraryError) {
        let msg = err.to_string();
        self.last_error = Some(msg.clone());
        self.status = LibraryUiStatus::Error(msg);
    }

    fn clear_error_if_idle(&mut self) {
        if matches!(self.status, LibraryUiStatus::Error(_)) {
            self.status = LibraryUiStatus::Idle;
        }
        self.last_error = None;
    }
}

/// Validates a library display name for safety, non-emptiness, length, and uniqueness.
pub fn validate_library_name(
    raw_name: &str,
    existing: &[LibraryEntry],
    exclude_id: Option<&LibraryId>,
) -> Result<String, LibraryError> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return Err(LibraryError::InvalidName(
            "Library name cannot be empty".into(),
        ));
    }
    if trimmed.chars().count() > MAX_LIBRARY_NAME_LEN {
        return Err(LibraryError::InvalidName(format!(
            "Library name must be {MAX_LIBRARY_NAME_LEN} characters or fewer"
        )));
    }
    if trimmed == "." || trimmed == ".." || trimmed.ends_with('.') {
        return Err(LibraryError::InvalidName(
            "Library name cannot be \".\", \"..\", or end with a period".into(),
        ));
    }
    for ch in trimmed.chars() {
        if ch.is_control() || matches!(ch, '/' | '\\' | '<' | '>' | ':' | '"' | '|' | '?' | '*') {
            return Err(LibraryError::InvalidName(format!(
                "Library name cannot contain invalid character '{ch}'"
            )));
        }
    }

    let base_upper = trimmed
        .split('.')
        .next()
        .unwrap_or(trimmed)
        .trim()
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&base_upper.as_str()) {
        return Err(LibraryError::InvalidName(format!(
            "\"{trimmed}\" is a reserved system name"
        )));
    }

    let candidate_lower = trimmed.to_lowercase();
    let duplicate = existing.iter().any(|entry| {
        if let Some(skip) = exclude_id {
            if &entry.id == skip {
                return false;
            }
        }
        entry.name.trim().to_lowercase() == candidate_lower
    });
    if duplicate {
        return Err(LibraryError::DuplicateName(trimmed.to_string()));
    }

    Ok(trimmed.to_string())
}

/// Offline, zero-dependency local filesystem implementation of `LibraryBackend`.
///
/// Uses a human-readable JSON manifest (`asetiq_library.json`) per library and a JSON registry
/// file (`libraries.json`) until the SQLite (`rusqlite`) Database module is implemented.
#[derive(Debug, Clone)]
pub struct LocalLibraryBackend {
    registry_path: PathBuf,
}

impl LocalLibraryBackend {
    /// Creates a `LocalLibraryBackend` persisting the registry at `registry_path`.
    pub fn new(registry_path: impl Into<PathBuf>) -> Self {
        Self {
            registry_path: registry_path.into(),
        }
    }

    pub fn registry_path(&self) -> &Path {
        &self.registry_path
    }

    fn read_registry_file(&self) -> Result<(Vec<LibraryEntry>, Option<LibraryId>), LibraryError> {
        if !self.registry_path.exists() {
            return Ok((Vec::new(), None));
        }
        let raw = fs::read_to_string(&self.registry_path)?;
        parse_registry_json(&raw)
    }
}

impl LibraryBackend for LocalLibraryBackend {
    fn list_libraries(&self) -> Result<Vec<LibraryEntry>, LibraryError> {
        let (entries, _) = self.read_registry_file()?;
        Ok(entries)
    }

    fn load_active_library_id(&self) -> Result<Option<LibraryId>, LibraryError> {
        let (_, active_id) = self.read_registry_file()?;
        Ok(active_id)
    }

    fn save_registry(
        &mut self,
        entries: &[LibraryEntry],
        active_id: Option<&LibraryId>,
    ) -> Result<(), LibraryError> {
        if let Some(parent) = self.registry_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let content = serialize_registry_json(entries, active_id);
        write_file_atomic(&self.registry_path, content.as_bytes())?;
        Ok(())
    }

    fn init_library(&mut self, name: &str, location: &Path) -> Result<LibraryEntry, LibraryError> {
        if location.as_os_str().is_empty() {
            return Err(LibraryError::InvalidPath(
                "Library location cannot be empty".into(),
            ));
        }
        if location.exists() && !location.is_dir() {
            return Err(LibraryError::NotADirectory(location.to_path_buf()));
        }

        let manifest_path = location.join(LIBRARY_MANIFEST_FILE);
        if manifest_path.exists() {
            return Err(LibraryError::InvalidPath(
                "Selected folder is already an Asetiq library; use Open Existing Library instead"
                    .into(),
            ));
        }

        // Guard against creating a library inside an ancestor directory that is already a library.
        let normalized_location = normalize_existing_or_lexical(location);
        let mut ancestor = normalized_location.parent();
        while let Some(parent) = ancestor {
            if parent.join(LIBRARY_MANIFEST_FILE).is_file() {
                return Err(LibraryError::InvalidPath(format!(
                    "Library location cannot be inside existing library at {}",
                    parent.display()
                )));
            }
            ancestor = parent.parent();
        }

        // Create isolated per-library folder structure matching SRS 8.2/8.3 and existing modules.
        fs::create_dir_all(location.join("images"))?;
        fs::create_dir_all(location.join("videos"))?;
        fs::create_dir_all(location.join(THUMBNAIL_CACHE_DIR_NAME))?;

        let entry = LibraryEntry {
            id: LibraryId::generate(),
            name: name.trim().to_string(),
            path: normalize_existing_or_lexical(location),
            created_at_epoch_ms: now_epoch_ms(),
            last_opened_at_epoch_ms: None,
        };

        let manifest = serialize_manifest_json(&entry);
        write_file_atomic(&entry.manifest_path(), manifest.as_bytes())?;
        Ok(entry)
    }

    fn inspect_existing_library(&self, location: &Path) -> Result<LibraryEntry, LibraryError> {
        if location.as_os_str().is_empty() {
            return Err(LibraryError::InvalidPath(
                "Library location cannot be empty".into(),
            ));
        }
        if !location.exists() {
            return Err(LibraryError::PathNotFound(location.to_path_buf()));
        }
        if !location.is_dir() {
            return Err(LibraryError::NotADirectory(location.to_path_buf()));
        }

        let manifest_path = location.join(LIBRARY_MANIFEST_FILE);
        if !manifest_path.is_file() {
            return Err(LibraryError::NotALibrary(location.to_path_buf()));
        }

        let raw = fs::read_to_string(&manifest_path)?;
        let mut entry = parse_manifest_json(&raw, location)?;
        entry.path = normalize_existing_or_lexical(location);
        Ok(entry)
    }

    fn rename_library_metadata(&mut self, entry: &LibraryEntry) -> Result<(), LibraryError> {
        if !entry.path.exists() {
            return Err(LibraryError::PathNotFound(entry.path.clone()));
        }
        if !entry.path.is_dir() {
            return Err(LibraryError::NotADirectory(entry.path.clone()));
        }
        let manifest = serialize_manifest_json(entry);
        write_file_atomic(&entry.manifest_path(), manifest.as_bytes())?;
        Ok(())
    }

    fn load_library_snapshot(&self, entry: &LibraryEntry) -> Result<LibrarySnapshot, LibraryError> {
        let inspected = self.inspect_existing_library(&entry.path)?;
        if inspected.id != entry.id {
            return Err(LibraryError::ContextMismatch {
                expected: entry.id.clone(),
                actual: inspected.id,
            });
        }
        let settings_path = entry.settings_path();
        let settings = if settings_path.is_file() {
            let raw = fs::read_to_string(&settings_path)?;
            parse_settings_json(&raw)?
        } else {
            LibrarySettings::default()
        };
        Ok(LibrarySnapshot {
            library: entry.clone(),
            media_items: Vec::new(),
            collections: Vec::new(),
            settings,
        })
    }

    fn save_settings(
        &mut self,
        id: &LibraryId,
        settings: &LibrarySettings,
    ) -> Result<(), LibraryError> {
        let (entries, _) = self.read_registry_file()?;
        let entry = entries
            .iter()
            .find(|e| &e.id == id)
            .ok_or_else(|| LibraryError::LibraryNotFound(id.clone()))?;
        if !entry.path.exists() {
            return Err(LibraryError::PathNotFound(entry.path.clone()));
        }
        if !entry.path.is_dir() {
            return Err(LibraryError::NotADirectory(entry.path.clone()));
        }
        let content = serialize_settings_json(settings);
        write_file_atomic(&entry.settings_path(), content.as_bytes())?;
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Minimal zero-dependency JSON helpers for manifests, settings & registry files
// -----------------------------------------------------------------------------

fn serialize_settings_json(settings: &LibrarySettings) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!(
        "  \"schema_version\": {LIBRARY_SCHEMA_VERSION},\n"
    ));
    out.push_str(&format!(
        "  \"lightweight_mode\": {},\n",
        settings.lightweight_mode
    ));
    out.push_str(&format!("  \"auto_watch\": {},\n", settings.auto_watch));
    out.push_str(&format!(
        "  \"gallery_page_size\": {},\n",
        settings.gallery_page_size.max(1)
    ));
    out.push_str("  \"watched_folders\": [");
    if !settings.watched_folders.is_empty() {
        out.push('\n');
        for (idx, folder) in settings.watched_folders.iter().enumerate() {
            out.push_str(&format!(
                "    \"{}\"",
                json_escape(&folder.to_string_lossy())
            ));
            if idx + 1 < settings.watched_folders.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("  ");
    }
    out.push_str("]\n}\n");
    out
}

fn parse_settings_json(raw: &str) -> Result<LibrarySettings, LibraryError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(LibrarySettings::default());
    }
    let bad = |msg: &str| LibraryError::Backend(format!("Corrupt library settings: {msg}"));
    let mut settings = LibrarySettings::default();

    if let Some(val) = extract_json_value_slice(trimmed, "lightweight_mode") {
        settings.lightweight_mode = match val {
            "true" => true,
            "false" => false,
            _ => return Err(bad("invalid lightweight_mode")),
        };
    }
    if let Some(val) = extract_json_value_slice(trimmed, "auto_watch") {
        settings.auto_watch = match val {
            "true" => true,
            "false" => false,
            _ => return Err(bad("invalid auto_watch")),
        };
    }
    if let Some(val) = extract_json_value_slice(trimmed, "gallery_page_size") {
        let parsed = val
            .parse::<usize>()
            .map_err(|_| bad("invalid gallery_page_size"))?;
        settings.gallery_page_size = parsed.max(1);
    }
    if let Some(val) = extract_json_value_slice(trimmed, "watched_folders") {
        let arr = val.trim();
        if !arr.starts_with('[') || !arr.ends_with(']') {
            return Err(bad("watched_folders must be a JSON array"));
        }
        let mut rest = arr[1..arr.len() - 1].trim();
        while !rest.is_empty() {
            let end = find_string_end(rest).map_err(bad)?;
            let folder = parse_json_string(&rest[..end]).map_err(bad)?;
            settings.watched_folders.push(PathBuf::from(folder));
            rest = rest[end..].trim_start();
            if rest.is_empty() {
                break;
            }
            if !rest.starts_with(',') {
                return Err(bad("expected ',' between watched_folders entries"));
            }
            rest = rest[1..].trim_start();
        }
    }

    Ok(settings)
}

fn serialize_manifest_json(entry: &LibraryEntry) -> String {
    format!(
        "{{\n  \"schema_version\": {LIBRARY_SCHEMA_VERSION},\n  \"id\": \"{}\",\n  \"name\": \"{}\",\n  \"created_at_epoch_ms\": {},\n  \"db_file\": \"{}\"\n}}\n",
        json_escape(entry.id.as_str()),
        json_escape(&entry.name),
        entry.created_at_epoch_ms,
        json_escape(LIBRARY_DB_FILE),
    )
}

fn parse_manifest_json(raw: &str, location: &Path) -> Result<LibraryEntry, LibraryError> {
    let map = parse_flat_json_object(raw)
        .map_err(|_| LibraryError::NotALibrary(location.to_path_buf()))?;
    let id = map
        .get("id")
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| LibraryError::NotALibrary(location.to_path_buf()))?;
    let name = map
        .get("name")
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| LibraryError::NotALibrary(location.to_path_buf()))?;
    let created_at_epoch_ms = map
        .get("created_at_epoch_ms")
        .and_then(|v| v.parse::<u128>().ok())
        .unwrap_or(0);

    Ok(LibraryEntry {
        id: LibraryId::new(id.clone()),
        name: name.clone(),
        path: location.to_path_buf(),
        created_at_epoch_ms,
        last_opened_at_epoch_ms: None,
    })
}

fn serialize_registry_json(entries: &[LibraryEntry], active_id: Option<&LibraryId>) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!(
        "  \"schema_version\": {LIBRARY_SCHEMA_VERSION},\n"
    ));
    match active_id {
        Some(id) => out.push_str(&format!(
            "  \"active_library_id\": \"{}\",\n",
            json_escape(id.as_str())
        )),
        None => out.push_str("  \"active_library_id\": null,\n"),
    }
    out.push_str("  \"libraries\": [");
    if !entries.is_empty() {
        out.push('\n');
        for (idx, entry) in entries.iter().enumerate() {
            let last_opened = match entry.last_opened_at_epoch_ms {
                Some(ts) => ts.to_string(),
                None => "null".to_string(),
            };
            out.push_str("    {\n");
            out.push_str(&format!(
                "      \"id\": \"{}\",\n",
                json_escape(entry.id.as_str())
            ));
            out.push_str(&format!(
                "      \"name\": \"{}\",\n",
                json_escape(&entry.name)
            ));
            out.push_str(&format!(
                "      \"path\": \"{}\",\n",
                json_escape(&entry.path.to_string_lossy())
            ));
            out.push_str(&format!(
                "      \"created_at_epoch_ms\": {},\n",
                entry.created_at_epoch_ms
            ));
            out.push_str(&format!(
                "      \"last_opened_at_epoch_ms\": {last_opened}\n"
            ));
            out.push_str("    }");
            if idx + 1 < entries.len() {
                out.push(',');
            }
            out.push('\n');
        }
        out.push_str("  ");
    }
    out.push_str("]\n}\n");
    out
}

fn parse_registry_json(raw: &str) -> Result<(Vec<LibraryEntry>, Option<LibraryId>), LibraryError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok((Vec::new(), None));
    }
    let bad = |msg: &str| LibraryError::Backend(format!("Corrupt library registry: {msg}"));

    let active_id = match extract_json_value_slice(trimmed, "active_library_id") {
        Some(val) if val == "null" => None,
        Some(val) => {
            let unquoted = parse_json_string(val).map_err(|_| bad("invalid active_library_id"))?;
            if unquoted.is_empty() {
                None
            } else {
                Some(LibraryId::new(unquoted))
            }
        }
        None => None,
    };

    let Some(libs_slice) = extract_json_value_slice(trimmed, "libraries") else {
        return Ok((Vec::new(), active_id));
    };
    let libs_trimmed = libs_slice.trim();
    if !libs_trimmed.starts_with('[') || !libs_trimmed.ends_with(']') {
        return Err(bad("libraries must be a JSON array"));
    }

    let inner = &libs_trimmed[1..libs_trimmed.len() - 1];
    let mut entries = Vec::new();
    for obj in split_top_level_json_objects(inner).map_err(|m| bad(m))? {
        let map = parse_flat_json_object(obj).map_err(|m| bad(m))?;
        let id = map
            .get("id")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| bad("library entry missing id"))?;
        let name = map
            .get("name")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| bad("library entry missing name"))?;
        let path = map
            .get("path")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| bad("library entry missing path"))?;
        let created_at_epoch_ms = map
            .get("created_at_epoch_ms")
            .and_then(|v| v.parse::<u128>().ok())
            .unwrap_or(0);
        let last_opened_at_epoch_ms = map.get("last_opened_at_epoch_ms").and_then(|v| {
            if v == "null" {
                None
            } else {
                v.parse::<u128>().ok()
            }
        });

        entries.push(LibraryEntry {
            id: LibraryId::new(id.clone()),
            name: name.clone(),
            path: PathBuf::from(path),
            created_at_epoch_ms,
            last_opened_at_epoch_ms,
        });
    }

    Ok((entries, active_id))
}

fn json_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            other => out.push(other),
        }
    }
    out
}

fn parse_json_string(raw: &str) -> Result<String, &'static str> {
    let bytes = raw.trim().as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return Err("expected quoted JSON string");
    }
    let mut chars = raw.trim()[1..raw.trim().len() - 1].chars();
    let mut out = String::new();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next().ok_or("dangling escape sequence")? {
            '"' => out.push('"'),
            '\\' => out.push('\\'),
            '/' => out.push('/'),
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            'b' => out.push('\u{0008}'),
            'f' => out.push('\u{000C}'),
            'u' => {
                let mut hex = String::with_capacity(4);
                for _ in 0..4 {
                    hex.push(chars.next().ok_or("incomplete unicode escape")?);
                }
                let code = u32::from_str_radix(&hex, 16).map_err(|_| "invalid unicode escape")?;
                let decoded = char::from_u32(code).ok_or("invalid unicode scalar")?;
                out.push(decoded);
            }
            _ => return Err("unsupported escape sequence"),
        }
    }
    Ok(out)
}

fn parse_flat_json_object(raw: &str) -> Result<BTreeMap<String, String>, &'static str> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return Err("expected JSON object");
    }
    let mut map = BTreeMap::new();
    let inner = &trimmed[1..trimmed.len() - 1];
    let mut rest = inner.trim();

    while !rest.is_empty() {
        let key_end = find_string_end(rest)?;
        let key = parse_json_string(&rest[..key_end])?;
        rest = rest[key_end..].trim_start();
        if !rest.starts_with(':') {
            return Err("expected ':' after object key");
        }
        rest = rest[1..].trim_start();
        let val_end = find_value_end(rest)?;
        let val_raw = rest[..val_end].trim();
        let val = if val_raw.starts_with('"') {
            parse_json_string(val_raw)?
        } else {
            val_raw.to_string()
        };
        map.insert(key, val);

        rest = rest[val_end..].trim_start();
        if rest.is_empty() {
            break;
        }
        if !rest.starts_with(',') {
            return Err("expected ',' between object fields");
        }
        rest = rest[1..].trim_start();
    }
    Ok(map)
}

fn extract_json_value_slice<'a>(object_raw: &'a str, target_key: &str) -> Option<&'a str> {
    let trimmed = object_raw.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return None;
    }
    let mut rest = trimmed[1..trimmed.len() - 1].trim();
    while !rest.is_empty() {
        let key_end = find_string_end(rest).ok()?;
        let key = parse_json_string(&rest[..key_end]).ok()?;
        rest = rest[key_end..].trim_start();
        if !rest.starts_with(':') {
            return None;
        }
        rest = rest[1..].trim_start();
        let val_end = find_value_end(rest).ok()?;
        let val_slice = rest[..val_end].trim();
        if key == target_key {
            return Some(val_slice);
        }
        rest = rest[val_end..].trim_start();
        if rest.is_empty() {
            break;
        }
        if !rest.starts_with(',') {
            return None;
        }
        rest = rest[1..].trim_start();
    }
    None
}

fn split_top_level_json_objects(inner: &str) -> Result<Vec<&str>, &'static str> {
    let mut out = Vec::new();
    let mut rest = inner.trim();
    while !rest.is_empty() {
        if !rest.starts_with('{') {
            return Err("expected object in libraries array");
        }
        let end = find_balanced_end(rest, '{', '}')?;
        out.push(&rest[..end]);
        rest = rest[end..].trim_start();
        if rest.is_empty() {
            break;
        }
        if !rest.starts_with(',') {
            return Err("expected ',' between library objects");
        }
        rest = rest[1..].trim_start();
    }
    Ok(out)
}

fn find_string_end(s: &str) -> Result<usize, &'static str> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return Err("expected quoted string");
    }
    let mut i = 1usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Ok(i + 1),
            _ => i += 1,
        }
    }
    Err("unterminated JSON string")
}

fn find_value_end(s: &str) -> Result<usize, &'static str> {
    let first = s.chars().next().ok_or("missing JSON value")?;
    match first {
        '"' => find_string_end(s),
        '{' => find_balanced_end(s, '{', '}'),
        '[' => find_balanced_end(s, '[', ']'),
        _ => {
            let end = s
                .find(|c: char| c == ',' || c == '}' || c == ']')
                .unwrap_or(s.len());
            Ok(end)
        }
    }
}

fn find_balanced_end(s: &str, open: char, close: char) -> Result<usize, &'static str> {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
        } else if ch == open {
            depth += 1;
        } else if ch == close {
            depth -= 1;
            if depth == 0 {
                return Ok(idx + ch.len_utf8());
            }
        }
    }
    Err("unterminated JSON container")
}

fn write_file_atomic(target: &Path, bytes: &[u8]) -> Result<(), io::Error> {
    let tmp_name = format!(
        "{}.tmp",
        target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("asetiq")
    );
    let tmp_path = target.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes)?;
    if target.exists() {
        fs::remove_file(target)?;
    }
    fs::rename(&tmp_path, target)?;
    Ok(())
}

/// Returns `true` when `candidate` is the same path as or nested inside `root`.
///
/// Compares normalized/canonicalized path components (case-insensitively on Windows, unifying
/// disk and verbatim-disk prefixes) so sibling folders with shared string prefixes (e.g.
/// `Photos` and `Photos2`) are never falsely treated as nested.
pub fn is_path_inside_or_same(candidate: &Path, root: &Path) -> bool {
    let cand_comps = path_comparison_components(candidate);
    let root_comps = path_comparison_components(root);
    !root_comps.is_empty()
        && cand_comps.len() >= root_comps.len()
        && cand_comps.starts_with(&root_comps)
}

fn validate_no_nested_library(
    existing: &[LibraryEntry],
    candidate: &Path,
) -> Result<(), LibraryError> {
    for entry in existing {
        if paths_equal(candidate, &entry.path) {
            continue;
        }
        if is_path_inside_or_same(candidate, &entry.path) {
            return Err(LibraryError::InvalidPath(format!(
                "Library location cannot be inside existing library \"{}\" ({})",
                entry.name,
                entry.path.display()
            )));
        }
        if is_path_inside_or_same(&entry.path, candidate) {
            return Err(LibraryError::InvalidPath(format!(
                "Library location cannot contain existing library \"{}\" ({})",
                entry.name,
                entry.path.display()
            )));
        }
    }
    Ok(())
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    path_comparison_components(a) == path_comparison_components(b)
}

fn path_comparison_components(path: &Path) -> Vec<String> {
    let norm = normalize_existing_or_lexical(path);
    norm.components()
        .filter_map(|c| match c {
            Component::CurDir => None,
            Component::Prefix(prefix) => {
                let raw = match prefix.kind() {
                    std::path::Prefix::Disk(d) | std::path::Prefix::VerbatimDisk(d) => {
                        format!("{}:", d as char)
                    }
                    _ => prefix.as_os_str().to_string_lossy().into_owned(),
                };
                Some(if cfg!(windows) {
                    raw.to_lowercase()
                } else {
                    raw
                })
            }
            other => {
                let s = other.as_os_str().to_string_lossy().into_owned();
                Some(if cfg!(windows) { s.to_lowercase() } else { s })
            }
        })
        .collect()
}

fn normalize_existing_or_lexical(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    let mut missing = Vec::new();
    let mut cur = path;
    loop {
        if cur.exists() {
            let mut base = fs::canonicalize(cur).unwrap_or_else(|_| cur.to_path_buf());
            for part in missing.into_iter().rev() {
                base.push(part);
            }
            return normalize_lexical(&base);
        }
        match (cur.file_name(), cur.parent()) {
            (Some(name), Some(parent)) if !parent.as_os_str().is_empty() => {
                missing.push(name.to_os_string());
                cur = parent;
            }
            _ => return normalize_lexical(path),
        }
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn now_epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn now_epoch_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn temp_dir(name: &str) -> PathBuf {
        let ts = now_epoch_ns();
        let seq = NEXT_ID_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("asetiq_library_ui_{name}_{ts}_{seq}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn media_item(
        id: u64,
        name: &str,
        media_type: MediaType,
        size_bytes: u64,
        dup: bool,
    ) -> MediaItem {
        MediaItem {
            id,
            name: name.into(),
            path: PathBuf::from(format!("images/{name}")),
            media_type,
            size_bytes,
            created_at_epoch: id * 100,
            tags: vec![name.into()],
            is_duplicate: dup,
        }
    }

    /// In-memory backend double that populates isolated per-library snapshots so tests can
    /// verify zero cross-contamination across gallery, dashboard, collections, and settings.
    #[derive(Default)]
    struct MockIsolatedBackend {
        registry: Vec<LibraryEntry>,
        active_id: Option<LibraryId>,
        snapshots: HashMap<LibraryId, LibrarySnapshot>,
        external_libraries: HashMap<PathBuf, LibraryEntry>,
        corrupt_ids: Vec<LibraryId>,
        tampered_snapshot_target: Option<(LibraryId, LibraryId)>,
        fail_save: bool,
    }

    impl LibraryBackend for MockIsolatedBackend {
        fn list_libraries(&self) -> Result<Vec<LibraryEntry>, LibraryError> {
            Ok(self.registry.clone())
        }

        fn load_active_library_id(&self) -> Result<Option<LibraryId>, LibraryError> {
            Ok(self.active_id.clone())
        }

        fn save_registry(
            &mut self,
            entries: &[LibraryEntry],
            active_id: Option<&LibraryId>,
        ) -> Result<(), LibraryError> {
            if self.fail_save {
                return Err(LibraryError::Backend("Simulated write failure".into()));
            }
            self.registry = entries.to_vec();
            self.active_id = active_id.cloned();
            Ok(())
        }

        fn init_library(
            &mut self,
            name: &str,
            location: &Path,
        ) -> Result<LibraryEntry, LibraryError> {
            let entry = LibraryEntry {
                id: LibraryId::generate(),
                name: name.to_string(),
                path: location.to_path_buf(),
                created_at_epoch_ms: 1_000,
                last_opened_at_epoch_ms: None,
            };
            self.snapshots
                .insert(entry.id.clone(), LibrarySnapshot::empty(entry.clone()));
            Ok(entry)
        }

        fn inspect_existing_library(&self, location: &Path) -> Result<LibraryEntry, LibraryError> {
            self.external_libraries
                .get(location)
                .cloned()
                .ok_or_else(|| LibraryError::NotALibrary(location.to_path_buf()))
        }

        fn rename_library_metadata(&mut self, entry: &LibraryEntry) -> Result<(), LibraryError> {
            if let Some(snap) = self.snapshots.get_mut(&entry.id) {
                snap.library.name = entry.name.clone();
            }
            Ok(())
        }

        fn load_library_snapshot(
            &self,
            entry: &LibraryEntry,
        ) -> Result<LibrarySnapshot, LibraryError> {
            if self.corrupt_ids.contains(&entry.id) {
                return Err(LibraryError::NotALibrary(entry.path.clone()));
            }
            if let Some((req_id, wrong_id)) = &self.tampered_snapshot_target {
                if &entry.id == req_id {
                    let mut wrong = entry.clone();
                    wrong.id = wrong_id.clone();
                    return Ok(LibrarySnapshot::empty(wrong));
                }
            }
            self.snapshots
                .get(&entry.id)
                .cloned()
                .ok_or_else(|| LibraryError::LibraryNotFound(entry.id.clone()))
        }

        fn save_settings(
            &mut self,
            id: &LibraryId,
            settings: &LibrarySettings,
        ) -> Result<(), LibraryError> {
            let snap = self
                .snapshots
                .get_mut(id)
                .ok_or_else(|| LibraryError::LibraryNotFound(id.clone()))?;
            snap.settings = settings.clone();
            Ok(())
        }
    }

    #[test]
    fn empty_library_list_state_and_no_active_library() {
        let ctrl = LibraryManagerController::new(MockIsolatedBackend::default()).unwrap();
        assert!(ctrl.libraries().is_empty());
        assert!(ctrl.active_context().is_none());
        assert!(ctrl.active_library().is_none());
        assert!(matches!(
            ctrl.selector_state(),
            LibrarySelectorState::Empty { .. }
        ));
        assert_eq!(ctrl.active_modal(), ActiveModal::None);
    }

    #[test]
    fn create_library_validates_name_and_location_and_activates() {
        let dir = temp_dir("create");
        let reg = dir.join("registry.json");
        let backend = LocalLibraryBackend::new(&reg);
        let mut ctrl = LibraryManagerController::new(backend).unwrap();

        ctrl.open_create_dialog();
        assert_eq!(ctrl.active_modal(), ActiveModal::CreateLibrary);

        // Missing name & location rejected.
        assert!(matches!(
            ctrl.submit_create_library(),
            Err(LibraryError::InvalidName(_))
        ));
        assert!(ctrl.create_form().validation_error.is_some());

        // Invalid Windows characters & reserved names rejected.
        ctrl.set_create_location(dir.join("personal"));
        for bad in [
            "   ",
            "my/lib",
            "work:2026",
            "CON",
            "nul.txt",
            "trailing.",
            "..",
        ] {
            ctrl.set_create_name(bad);
            assert!(
                matches!(
                    ctrl.submit_create_library(),
                    Err(LibraryError::InvalidName(_))
                ),
                "Expected InvalidName for {bad:?}"
            );
        }

        // Valid creation succeeds, initializes folders & manifest, registers, and activates.
        let lib_a_path = dir.join("personal");
        ctrl.set_create_name("  Personal Photos  ");
        ctrl.set_create_location(&lib_a_path);
        let created = ctrl.submit_create_library().unwrap().clone();
        assert_eq!(created.name, "Personal Photos");
        assert!(lib_a_path.join(LIBRARY_MANIFEST_FILE).is_file());
        assert!(lib_a_path.join("images").is_dir());
        assert!(lib_a_path.join("videos").is_dir());
        assert!(lib_a_path.join(THUMBNAIL_CACHE_DIR_NAME).is_dir());
        assert_eq!(ctrl.active_modal(), ActiveModal::None);
        assert_eq!(ctrl.active_library().unwrap().id, created.id);
        assert_eq!(ctrl.context_generation(), 1);

        // Duplicate name (case-insensitive) is rejected without changing active library.
        ctrl.open_create_dialog();
        ctrl.set_create_name("personal photos");
        ctrl.set_create_location(dir.join("other"));
        assert!(matches!(
            ctrl.submit_create_library(),
            Err(LibraryError::DuplicateName(_))
        ));
        assert_eq!(ctrl.active_library().unwrap().id, created.id);

        // Duplicate location is rejected.
        ctrl.set_create_name("Second Library");
        ctrl.set_create_location(&lib_a_path);
        assert!(matches!(
            ctrl.submit_create_library(),
            Err(LibraryError::AlreadyRegistered(_))
        ));

        // Registry survives restart and restores the active library.
        let reloaded = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();
        assert_eq!(reloaded.libraries().len(), 1);
        assert_eq!(reloaded.active_library().unwrap().id, created.id);
        assert_eq!(reloaded.active_library().unwrap().name, "Personal Photos");

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_existing_library_validates_registers_deduplicates_and_handles_name_conflict() {
        let dir = temp_dir("open");
        let reg = dir.join("registry.json");

        // Pre-create two separate valid libraries on disk.
        let lib1_path = dir.join("lib1");
        let lib2_path = dir.join("lib2");
        let mut init_backend = LocalLibraryBackend::new(dir.join("other_reg.json"));
        let lib1 = init_backend.init_library("Studio", &lib1_path).unwrap();
        let lib2 = init_backend.init_library("Studio", &lib2_path).unwrap();

        let empty_dir = dir.join("not_a_lib");
        fs::create_dir_all(&empty_dir).unwrap();
        let regular_file = dir.join("file.txt");
        fs::write(&regular_file, b"hello").unwrap();

        let mut ctrl = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();

        // Non-existent path, file, and empty folder fail cleanly.
        ctrl.open_existing_dialog();
        ctrl.set_open_path(dir.join("missing"));
        assert!(matches!(
            ctrl.submit_open_library(),
            Err(LibraryError::PathNotFound(_))
        ));
        ctrl.set_open_path(&regular_file);
        assert!(matches!(
            ctrl.submit_open_library(),
            Err(LibraryError::NotADirectory(_))
        ));
        ctrl.set_open_path(&empty_dir);
        assert!(matches!(
            ctrl.submit_open_library(),
            Err(LibraryError::NotALibrary(_))
        ));
        assert!(ctrl.active_library().is_none());

        // Valid existing library registers and activates.
        ctrl.set_open_path(&lib1_path);
        let opened1 = ctrl.submit_open_library().unwrap().clone();
        assert_eq!(opened1.id, lib1.id);
        assert_eq!(ctrl.libraries().len(), 1);

        // Re-opening the same folder activates without duplicating the registry entry.
        ctrl.open_existing_dialog();
        ctrl.set_open_path(&lib1_path);
        let reopened = ctrl.submit_open_library().unwrap().clone();
        assert_eq!(reopened.id, lib1.id);
        assert_eq!(ctrl.libraries().len(), 1);

        // Opening a different library with a conflicting name requires an override.
        ctrl.open_existing_dialog();
        ctrl.set_open_path(&lib2_path);
        assert!(matches!(
            ctrl.submit_open_library(),
            Err(LibraryError::DuplicateName(_))
        ));
        assert_eq!(ctrl.active_library().unwrap().id, lib1.id);

        ctrl.set_open_name_override("Studio Archive");
        let opened2 = ctrl.submit_open_library().unwrap().clone();
        assert_eq!(opened2.id, lib2.id);
        assert_eq!(opened2.name, "Studio Archive");
        assert_eq!(ctrl.libraries().len(), 2);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn switching_libraries_isolates_gallery_dashboard_collections_and_settings() {
        let mut backend = MockIsolatedBackend::default();
        let entry_a = LibraryEntry {
            id: LibraryId::new("lib_a"),
            name: "Personal".into(),
            path: PathBuf::from("C:/Libs/Personal"),
            created_at_epoch_ms: 100,
            last_opened_at_epoch_ms: None,
        };
        let entry_b = LibraryEntry {
            id: LibraryId::new("lib_b"),
            name: "Client Work".into(),
            path: PathBuf::from("C:/Libs/Work"),
            created_at_epoch_ms: 200,
            last_opened_at_epoch_ms: None,
        };
        backend.registry = vec![entry_a.clone(), entry_b.clone()];
        backend.active_id = Some(entry_a.id.clone());
        backend.snapshots.insert(
            entry_a.id.clone(),
            LibrarySnapshot {
                library: entry_a.clone(),
                media_items: vec![
                    media_item(1, "vacation.jpg", MediaType::Image, 1_000, false),
                    media_item(2, "birthday.mp4", MediaType::Video, 5_000, true),
                ],
                collections: vec![LibraryCollectionSummary {
                    id: 10,
                    name: "Family".into(),
                    item_count: 2,
                    is_smart: false,
                }],
                settings: LibrarySettings {
                    lightweight_mode: true,
                    watched_folders: vec![PathBuf::from("C:/Pictures")],
                    auto_watch: true,
                    gallery_page_size: 20,
                },
            },
        );
        backend.snapshots.insert(
            entry_b.id.clone(),
            LibrarySnapshot {
                library: entry_b.clone(),
                media_items: vec![media_item(
                    99,
                    "product_shot.png",
                    MediaType::Image,
                    3_000,
                    false,
                )],
                collections: vec![
                    LibraryCollectionSummary {
                        id: 20,
                        name: "Campaign Q4".into(),
                        item_count: 1,
                        is_smart: false,
                    },
                    LibraryCollectionSummary {
                        id: 21,
                        name: "Approved".into(),
                        item_count: 1,
                        is_smart: true,
                    },
                ],
                settings: LibrarySettings {
                    lightweight_mode: false,
                    watched_folders: vec![],
                    auto_watch: false,
                    gallery_page_size: 50,
                },
            },
        );

        let mut ctrl = LibraryManagerController::new(backend).unwrap();
        assert_eq!(ctrl.active_library().unwrap().id, entry_a.id);

        // Mutate Library A's gallery state (select item, apply filter).
        {
            let ctx_a = ctrl.active_context_mut().unwrap();
            assert_eq!(ctx_a.dashboard().total_items, 2);
            assert_eq!(ctx_a.dashboard().image_count, 1);
            assert_eq!(ctx_a.dashboard().video_count, 1);
            assert_eq!(ctx_a.dashboard().duplicate_count, 1);
            assert_eq!(ctx_a.dashboard().collection_count, 1);
            assert!(ctx_a.settings().lightweight_mode);
            ctx_a.gallery_mut().select_single(1);
            assert_eq!(ctx_a.gallery().selected_ids().len(), 1);
        }

        let gen_before = ctrl.context_generation();
        ctrl.switch_library(&entry_b.id).unwrap();
        assert!(ctrl.context_generation() > gen_before);

        // Verify zero stale data from Library A leaked into Library B.
        let ctx_b = ctrl.active_context().unwrap();
        assert_eq!(ctx_b.library_id(), &entry_b.id);
        assert_eq!(ctx_b.library_name(), "Client Work");
        assert!(ctx_b.gallery().selected_ids().is_empty());
        assert_eq!(ctx_b.gallery().total_matching(), 1);
        assert_eq!(ctx_b.gallery().visible_items()[0].name, "product_shot.png");
        assert_eq!(ctx_b.dashboard().total_items, 1);
        assert_eq!(ctx_b.dashboard().image_count, 1);
        assert_eq!(ctx_b.dashboard().video_count, 0);
        assert_eq!(ctx_b.dashboard().total_size_bytes, 3_000);
        assert_eq!(ctx_b.dashboard().collection_count, 2);
        assert!(!ctx_b.settings().lightweight_mode);
        assert!(ctx_b.settings().watched_folders.is_empty());

        // Selector marks only Library B as active.
        match ctrl.selector_state() {
            LibrarySelectorState::Ready { active, items } => {
                assert_eq!(active.unwrap().id, entry_b.id);
                assert_eq!(items.iter().filter(|i| i.is_active).count(), 1);
            }
            LibrarySelectorState::Empty { .. } => panic!("expected Ready selector state"),
        }
    }

    #[test]
    fn rejects_mismatched_snapshot_and_preserves_previous_active_library_on_error() {
        let mut backend = MockIsolatedBackend::default();
        let entry_a = LibraryEntry {
            id: LibraryId::new("lib_a"),
            name: "Alpha".into(),
            path: PathBuf::from("C:/Libs/Alpha"),
            created_at_epoch_ms: 1,
            last_opened_at_epoch_ms: None,
        };
        let entry_b = LibraryEntry {
            id: LibraryId::new("lib_b"),
            name: "Beta".into(),
            path: PathBuf::from("C:/Libs/Beta"),
            created_at_epoch_ms: 2,
            last_opened_at_epoch_ms: None,
        };
        backend.registry = vec![entry_a.clone(), entry_b.clone()];
        backend.active_id = Some(entry_a.id.clone());
        backend
            .snapshots
            .insert(entry_a.id.clone(), LibrarySnapshot::empty(entry_a.clone()));
        backend
            .snapshots
            .insert(entry_b.id.clone(), LibrarySnapshot::empty(entry_b.clone()));
        backend.tampered_snapshot_target = Some((entry_b.id.clone(), entry_a.id.clone()));

        let mut ctrl = LibraryManagerController::new(backend).unwrap();
        let err = ctrl.switch_library(&entry_b.id).unwrap_err();
        assert!(matches!(err, LibraryError::ContextMismatch { .. }));
        assert_eq!(ctrl.active_library().unwrap().id, entry_a.id);
        assert!(matches!(ctrl.status(), LibraryUiStatus::Error(_)));
    }

    #[test]
    fn rename_and_remove_keep_files_on_disk_and_maintain_valid_active_state() {
        let dir = temp_dir("manage");
        let reg = dir.join("registry.json");
        let lib_a_path = dir.join("alpha");
        let lib_b_path = dir.join("beta");

        let mut ctrl = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();
        ctrl.open_create_dialog();
        ctrl.set_create_name("Alpha");
        ctrl.set_create_location(&lib_a_path);
        let lib_a = ctrl.submit_create_library().unwrap().clone();

        // Write a user photo inside Library A to verify removal NEVER deletes files (BR-01).
        let photo_path = lib_a_path.join("images").join("precious.jpg");
        fs::write(&photo_path, b"do-not-delete").unwrap();

        ctrl.open_create_dialog();
        ctrl.set_create_name("Beta");
        ctrl.set_create_location(&lib_b_path);
        let lib_b = ctrl.submit_create_library().unwrap().clone();
        assert_eq!(ctrl.active_library().unwrap().id, lib_b.id);

        // Manage Libraries: rename validation prevents duplicates, allows renaming to new name.
        ctrl.open_manage_dialog();
        ctrl.begin_rename(&lib_b.id).unwrap();
        ctrl.set_rename_input("alpha");
        assert!(matches!(
            ctrl.confirm_rename(),
            Err(LibraryError::DuplicateName(_))
        ));
        assert!(ctrl.manage_view().rename_error.is_some());

        // Case-only rename of self is allowed.
        ctrl.set_rename_input("BETA");
        let renamed_self = ctrl.confirm_rename().unwrap().clone();
        assert_eq!(renamed_self.name, "BETA");
        assert_eq!(ctrl.active_library().unwrap().name, "BETA");

        ctrl.begin_rename(&lib_b.id).unwrap();
        ctrl.set_rename_input("Work Projects");
        ctrl.confirm_rename().unwrap();
        assert_eq!(ctrl.active_library().unwrap().name, "Work Projects");

        // Removing requires explicit confirmation.
        assert!(matches!(
            ctrl.confirm_remove(),
            Err(LibraryError::ConfirmationRequired)
        ));

        // Remove active library (Work Projects): automatically switches to Alpha so app stays valid.
        ctrl.request_remove_confirmation(&lib_b.id).unwrap();
        ctrl.cancel_remove();
        assert_eq!(ctrl.libraries().len(), 2);

        ctrl.request_remove_confirmation(&lib_b.id).unwrap();
        ctrl.confirm_remove().unwrap();
        assert_eq!(ctrl.libraries().len(), 1);
        assert_eq!(ctrl.active_library().unwrap().id, lib_a.id);
        assert!(lib_b_path.join(LIBRARY_MANIFEST_FILE).exists());

        // Remove last remaining library (Alpha): transitions cleanly to empty state, files kept.
        ctrl.request_remove_confirmation(&lib_a.id).unwrap();
        ctrl.confirm_remove().unwrap();
        assert!(ctrl.libraries().is_empty());
        assert!(ctrl.active_context().is_none());
        assert!(matches!(
            ctrl.selector_state(),
            LibrarySelectorState::Empty { .. }
        ));
        assert_eq!(fs::read(&photo_path).unwrap(), b"do-not-delete");

        // Removing from persisted registry also stays empty after restart.
        let reloaded = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();
        assert!(reloaded.libraries().is_empty());
        assert!(reloaded.active_context().is_none());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn manifest_and_registry_handle_windows_backslashes_quotes_and_unicode() {
        let dir = temp_dir("escaping");
        let reg = dir.join("registry.json");
        let lib_path = dir.join("Café Photos");

        let mut ctrl = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();
        ctrl.open_create_dialog();
        ctrl.set_create_name("Family & Friends — 2026");
        ctrl.set_create_location(&lib_path);
        let created = ctrl.submit_create_library().unwrap().clone();

        let reloaded = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();
        assert_eq!(reloaded.libraries().len(), 1);
        let active = reloaded.active_library().unwrap();
        assert_eq!(active.id, created.id);
        assert_eq!(active.name, "Family & Friends — 2026");
        assert!(paths_equal(&active.path, &lib_path));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn startup_falls_back_when_saved_active_library_is_corrupt() {
        let mut backend = MockIsolatedBackend::default();
        let entry_a = LibraryEntry {
            id: LibraryId::new("lib_a"),
            name: "Broken".into(),
            path: PathBuf::from("C:/Libs/Broken"),
            created_at_epoch_ms: 1,
            last_opened_at_epoch_ms: None,
        };
        let entry_b = LibraryEntry {
            id: LibraryId::new("lib_b"),
            name: "Healthy".into(),
            path: PathBuf::from("C:/Libs/Healthy"),
            created_at_epoch_ms: 2,
            last_opened_at_epoch_ms: None,
        };
        backend.registry = vec![entry_a.clone(), entry_b.clone()];
        backend.active_id = Some(entry_a.id.clone());
        backend.corrupt_ids.push(entry_a.id.clone());
        backend
            .snapshots
            .insert(entry_b.id.clone(), LibrarySnapshot::empty(entry_b.clone()));

        let ctrl = LibraryManagerController::new(backend).unwrap();
        assert_eq!(ctrl.active_library().unwrap().id, entry_b.id);
        assert!(matches!(ctrl.status(), LibraryUiStatus::Error(_)));
        assert!(ctrl.last_error().is_some());
    }

    #[test]
    fn rejects_nested_library_paths_in_both_directions_and_allows_siblings() {
        let dir = temp_dir("nested_paths");
        let reg = dir.join("registry.json");
        let photos_path = dir.join("Photos");
        let nested_child = photos_path.join("Work");
        let sibling_prefix = dir.join("Photos2");
        let parent_root = dir.join("AllLibraries");
        let child_existing = parent_root.join("Existing");

        let mut ctrl = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();

        // Create Library A at .../Photos.
        ctrl.open_create_dialog();
        ctrl.set_create_name("Photos");
        ctrl.set_create_location(&photos_path);
        let photos = ctrl.submit_create_library().unwrap().clone();

        // Creating a new library inside an existing library must be rejected.
        ctrl.open_create_dialog();
        ctrl.set_create_name("Work Inside Photos");
        ctrl.set_create_location(&nested_child);
        assert!(matches!(
            ctrl.submit_create_library(),
            Err(LibraryError::InvalidPath(_))
        ));
        assert!(!nested_child.exists());
        assert_eq!(ctrl.libraries().len(), 1);
        assert_eq!(ctrl.active_library().unwrap().id, photos.id);

        // Sibling sharing the same string prefix (.../Photos2) must be allowed.
        ctrl.set_create_name("Photos Archive");
        ctrl.set_create_location(&sibling_prefix);
        ctrl.submit_create_library().unwrap();
        assert_eq!(ctrl.libraries().len(), 2);

        // Create .../AllLibraries/Existing, then reject creating a library at its parent .../AllLibraries.
        ctrl.open_create_dialog();
        ctrl.set_create_name("Existing");
        ctrl.set_create_location(&child_existing);
        ctrl.submit_create_library().unwrap();

        ctrl.open_create_dialog();
        ctrl.set_create_name("Parent Wrapper");
        ctrl.set_create_location(&parent_root);
        assert!(matches!(
            ctrl.submit_create_library(),
            Err(LibraryError::InvalidPath(_))
        ));
        assert!(!parent_root.join(LIBRARY_MANIFEST_FILE).exists());
        assert_eq!(ctrl.libraries().len(), 3);

        // Direct backend init inside an existing library folder is also blocked.
        let mut backend = LocalLibraryBackend::new(&reg);
        assert!(matches!(
            backend.init_library("Sub", &nested_child),
            Err(LibraryError::InvalidPath(_))
        ));

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settings_persist_across_switches_and_restart() {
        let dir = temp_dir("settings_persist");
        let reg = dir.join("registry.json");
        let lib_a_path = dir.join("alpha");
        let lib_b_path = dir.join("beta");

        let mut ctrl = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();
        ctrl.open_create_dialog();
        ctrl.set_create_name("Alpha");
        ctrl.set_create_location(&lib_a_path);
        let lib_a = ctrl.submit_create_library().unwrap().clone();

        // Modify Library A settings and save.
        let expected_settings = LibrarySettings {
            lightweight_mode: true,
            watched_folders: vec![dir.join("Watches\\Camera Roll"), dir.join("Imports 2026")],
            auto_watch: true,
            gallery_page_size: 25,
        };
        *ctrl.active_context_mut().unwrap().settings_mut() = expected_settings.clone();
        ctrl.save_active_settings().unwrap();
        assert!(lib_a.settings_path().is_file());

        // Create and switch to Library B; confirm Library B keeps its own default settings.
        ctrl.open_create_dialog();
        ctrl.set_create_name("Beta");
        ctrl.set_create_location(&lib_b_path);
        let lib_b = ctrl.submit_create_library().unwrap().clone();
        assert_eq!(
            ctrl.active_context().unwrap().settings(),
            &LibrarySettings::default()
        );

        // Switch back to Library A and verify saved settings are restored.
        ctrl.switch_library(&lib_a.id).unwrap();
        assert_eq!(
            ctrl.active_context().unwrap().settings(),
            &expected_settings
        );

        // Reload from disk and verify settings survive full restart too.
        let mut reloaded = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();
        assert_eq!(reloaded.active_library().unwrap().id, lib_a.id);
        assert_eq!(
            reloaded.active_context().unwrap().settings(),
            &expected_settings
        );
        reloaded.switch_library(&lib_b.id).unwrap();
        assert_eq!(
            reloaded.active_context().unwrap().settings(),
            &LibrarySettings::default()
        );

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removing_inactive_library_preserves_active_context_generation_and_files() {
        let dir = temp_dir("remove_inactive");
        let reg = dir.join("registry.json");
        let lib_a_path = dir.join("alpha");
        let lib_b_path = dir.join("beta");

        let mut ctrl = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();
        ctrl.open_create_dialog();
        ctrl.set_create_name("Alpha");
        ctrl.set_create_location(&lib_a_path);
        let lib_a = ctrl.submit_create_library().unwrap().clone();
        let photo_in_a = lib_a_path.join("images").join("keep_me.jpg");
        fs::write(&photo_in_a, b"safe-bytes").unwrap();

        ctrl.open_create_dialog();
        ctrl.set_create_name("Beta");
        ctrl.set_create_location(&lib_b_path);
        let lib_b = ctrl.submit_create_library().unwrap().clone();

        let gen_before = ctrl.context_generation();
        let active_name_before = ctrl.active_library().unwrap().name.clone();

        ctrl.open_manage_dialog();
        ctrl.request_remove_confirmation(&lib_a.id).unwrap();
        ctrl.confirm_remove().unwrap();

        assert_eq!(ctrl.libraries().len(), 1);
        assert_eq!(ctrl.libraries()[0].id, lib_b.id);
        assert_eq!(ctrl.active_library().unwrap().id, lib_b.id);
        assert_eq!(ctrl.active_library().unwrap().name, active_name_before);
        assert_eq!(ctrl.context_generation(), gen_before);
        assert_eq!(ctrl.active_context().unwrap().generation(), gen_before);
        assert_eq!(fs::read(&photo_in_a).unwrap(), b"safe-bytes");
        assert!(lib_a_path.join(LIBRARY_MANIFEST_FILE).is_file());

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn switching_resets_gallery_selection_filter_sort_and_pagination() {
        use crate::gallery::{GalleryFilter, SortField, SortOrder};

        let mut backend = MockIsolatedBackend::default();
        let entry_a = LibraryEntry {
            id: LibraryId::new("lib_a"),
            name: "Alpha".into(),
            path: PathBuf::from("C:/Libs/Alpha"),
            created_at_epoch_ms: 1,
            last_opened_at_epoch_ms: None,
        };
        let entry_b = LibraryEntry {
            id: LibraryId::new("lib_b"),
            name: "Beta".into(),
            path: PathBuf::from("C:/Libs/Beta"),
            created_at_epoch_ms: 2,
            last_opened_at_epoch_ms: None,
        };
        backend.registry = vec![entry_a.clone(), entry_b.clone()];
        backend.active_id = Some(entry_a.id.clone());
        backend.snapshots.insert(
            entry_a.id.clone(),
            LibrarySnapshot {
                library: entry_a.clone(),
                media_items: vec![
                    media_item(1, "alpha_dup.mp4", MediaType::Video, 500, true),
                    media_item(2, "alpha_img.jpg", MediaType::Image, 300, false),
                    media_item(3, "alpha_other.jpg", MediaType::Image, 400, false),
                ],
                collections: vec![],
                settings: LibrarySettings {
                    gallery_page_size: 1,
                    ..LibrarySettings::default()
                },
            },
        );
        backend.snapshots.insert(
            entry_b.id.clone(),
            LibrarySnapshot {
                library: entry_b.clone(),
                media_items: vec![
                    media_item(10, "z_oldest.jpg", MediaType::Image, 100, false),
                    media_item(20, "a_mid.png", MediaType::Image, 200, false),
                    media_item(30, "m_newest.mp4", MediaType::Video, 300, false),
                    media_item(40, "b_even_newer.jpg", MediaType::Image, 400, false),
                ],
                collections: vec![],
                settings: LibrarySettings {
                    gallery_page_size: 2,
                    ..LibrarySettings::default()
                },
            },
        );

        let mut ctrl = LibraryManagerController::new(backend).unwrap();

        // Customize selection, filter, sort, and pagination on Library A.
        {
            let gallery_a = ctrl.active_context_mut().unwrap().gallery_mut();
            gallery_a.select_single(1);
            gallery_a.set_filter(GalleryFilter {
                media_type: Some(MediaType::Video),
                query: "dup".into(),
                duplicates_only: true,
            });
            gallery_a.set_sort(SortField::Name, SortOrder::Asc);
            gallery_a.load_more();
            assert_eq!(gallery_a.selected_ids().len(), 1);
        }

        // Switch to Library B and verify every gallery aspect resets to defaults.
        ctrl.switch_library(&entry_b.id).unwrap();
        let gallery_b = ctrl.active_context().unwrap().gallery();

        // Selection cleared.
        assert!(gallery_b.selected_ids().is_empty());
        // Filter reset to default (all 4 items of Library B match).
        assert_eq!(gallery_b.total_matching(), 4);
        // Pagination reset to page 1 (page size 2).
        let visible = gallery_b.visible_items();
        assert_eq!(visible.len(), 2);
        assert!(gallery_b.has_more());
        // Sort reset to default (Date Desc: ids 40, 30), not Name Asc.
        let visible_names: Vec<&str> = visible.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(visible_names, vec!["b_even_newer.jpg", "m_newest.mp4"]);
        // Zero items from Library A appear.
        assert!(visible.iter().all(|i| !i.name.starts_with("alpha_")));
    }

    #[test]
    fn save_registry_failure_leaves_state_unchanged_for_create_switch_rename_and_remove() {
        let mut backend = MockIsolatedBackend::default();
        let entry_a = LibraryEntry {
            id: LibraryId::new("lib_a"),
            name: "Alpha".into(),
            path: PathBuf::from("C:/Libs/Alpha"),
            created_at_epoch_ms: 1,
            last_opened_at_epoch_ms: None,
        };
        let entry_b = LibraryEntry {
            id: LibraryId::new("lib_b"),
            name: "Beta".into(),
            path: PathBuf::from("C:/Libs/Beta"),
            created_at_epoch_ms: 2,
            last_opened_at_epoch_ms: None,
        };
        backend.registry = vec![entry_a.clone(), entry_b.clone()];
        backend.active_id = Some(entry_a.id.clone());
        backend
            .snapshots
            .insert(entry_a.id.clone(), LibrarySnapshot::empty(entry_a.clone()));
        backend
            .snapshots
            .insert(entry_b.id.clone(), LibrarySnapshot::empty(entry_b.clone()));

        let mut ctrl = LibraryManagerController::new(backend).unwrap();
        let gen_baseline = ctrl.context_generation();
        let registry_baseline = ctrl.libraries().to_vec();

        // Force all save_registry calls to fail.
        ctrl.backend.fail_save = true;

        // 1. Create failure leaves registry, active library, and generation unchanged.
        ctrl.open_create_dialog();
        ctrl.set_create_name("Gamma");
        ctrl.set_create_location("C:/Libs/Gamma");
        assert!(matches!(
            ctrl.submit_create_library(),
            Err(LibraryError::Backend(_))
        ));
        assert_eq!(ctrl.libraries(), registry_baseline.as_slice());
        assert_eq!(ctrl.active_library().unwrap().id, entry_a.id);
        assert_eq!(ctrl.context_generation(), gen_baseline);

        // 2. Switch failure leaves active library, registry, and generation unchanged.
        assert!(matches!(
            ctrl.switch_library(&entry_b.id),
            Err(LibraryError::Backend(_))
        ));
        assert_eq!(ctrl.libraries(), registry_baseline.as_slice());
        assert_eq!(ctrl.active_library().unwrap().id, entry_a.id);
        assert_eq!(ctrl.context_generation(), gen_baseline);

        // 3. Rename failure leaves name, registry, active library, and generation unchanged.
        ctrl.open_manage_dialog();
        ctrl.begin_rename(&entry_a.id).unwrap();
        ctrl.set_rename_input("Alpha Renamed");
        assert!(matches!(
            ctrl.confirm_rename(),
            Err(LibraryError::Backend(_))
        ));
        assert_eq!(ctrl.libraries(), registry_baseline.as_slice());
        assert_eq!(ctrl.active_library().unwrap().name, "Alpha");
        assert_eq!(ctrl.context_generation(), gen_baseline);

        // 4. Remove failure leaves registry, active library, and generation unchanged.
        ctrl.request_remove_confirmation(&entry_a.id).unwrap();
        assert!(matches!(
            ctrl.confirm_remove(),
            Err(LibraryError::Backend(_))
        ));
        assert_eq!(ctrl.libraries(), registry_baseline.as_slice());
        assert_eq!(ctrl.active_library().unwrap().id, entry_a.id);
        assert_eq!(ctrl.context_generation(), gen_baseline);
    }

    #[test]
    fn open_existing_library_rejects_invalid_name_override_without_modifying_state() {
        let dir = temp_dir("bad_name_override");
        let reg = dir.join("registry.json");
        let lib1_path = dir.join("lib1");
        let lib2_path = dir.join("lib2");

        let mut init = LocalLibraryBackend::new(dir.join("seed_reg.json"));
        init.init_library("First", &lib1_path).unwrap();
        init.init_library("Second", &lib2_path).unwrap();

        let mut ctrl = LibraryManagerController::new(LocalLibraryBackend::new(&reg)).unwrap();
        ctrl.open_existing_dialog();
        ctrl.set_open_path(&lib1_path);
        let first = ctrl.submit_open_library().unwrap().clone();
        let gen_before = ctrl.context_generation();

        for bad_override in ["bad/name", "CON", "first", "trailing."] {
            ctrl.open_existing_dialog();
            ctrl.set_open_path(&lib2_path);
            ctrl.set_open_name_override(bad_override);
            let res = ctrl.submit_open_library();
            assert!(
                matches!(
                    res,
                    Err(LibraryError::InvalidName(_)) | Err(LibraryError::DuplicateName(_))
                ),
                "Expected validation error for override {bad_override:?}, got {res:?}"
            );
            assert_eq!(ctrl.libraries().len(), 1);
            assert_eq!(ctrl.active_library().unwrap().id, first.id);
            assert_eq!(ctrl.context_generation(), gen_before);
            assert!(ctrl.open_form().validation_error.is_some());
        }

        fs::remove_dir_all(&dir).unwrap();
    }
}
