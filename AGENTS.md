# AGENTS.md

Repository guidelines, architecture boundaries, business rules, and conventions for **Asetiq** — an AI-powered, local-first desktop media manager.

> Traceability: `FR-01`–`FR-33`, `NFR-01`–`NFR-12`, `BR-01`–`BR-09`, and `UC-01`–`UC-08`.
> Authoritative source: `Asetiq_SRS-1.docx` (Asetiq Software Requirements Specification, 34 pages). Detailed module interfaces are tracked in issue `#28`.

## 1. Project Overview & Privacy Principles

- Asetiq is a native Windows desktop application (first release: 64-bit Windows 10/11) that organizes, searches, and manages photos and videos locally.
- **Local-first privacy (`NFR-01`, `NFR-02`, `BR-08`):** Core operations (import, analysis, search, filtering, file management) work completely offline. No user media, thumbnails, metadata, face embeddings, or analysis results may leave the device without explicit user consent.
- **Permitted network calls (SRS 4.4):** Only two features may access the network:
  1. Application update checks.
  2. AI model downloads (managed separately from app updates per `BR-09`).
- Any new network call added anywhere in the codebase must be explicitly documented and justified. Any future online service that transmits personal media requires explicit user consent (`NFR-02`).

## 2. Six-Module Architecture & Boundaries (`NFR-08`)

Asetiq is organized into six loosely coupled modules with explicit interfaces. Each module must be testable in isolation and must not bypass another module's public interface to read its internals.

1. **UI** — Dashboard, gallery, inspector, duplicate review, people view, collections, processing queue, recycle bin, history, storage dashboard, backup/restore, settings, themes, and keyboard navigation (e.g., `gallery`, `rename_ui`, `drag_export`, `backup_ui`). Must not block during background work (`NFR-03`) or read queue/database internals directly.
2. **File Management** — Safe disk operations: copy-on-import, media-type organization, folder monitoring, safe rename, recycle bin, local backup/restore (`file_safety`), and thumbnail caching.
3. **Database** — Per-library SQLite storage, migrations, repository layer, metadata, tags/categories, virtual folders/smart collections, identity data, job state, and operation history/undo records.
4. **Search** — Keyword search, semantic vector search, hybrid ranking, visual similarity, metadata/date/duplicate filters, people search, and GPS location filtering.
5. **AI Inference** — Image/video analysis, OCR, embeddings, face detection/grouping, inference runtime (GPU acceleration with CPU fallback), and AI model manager. Models load only when needed, unload when idle, and never load while Lightweight Mode (`FR-33`) is enabled.
6. **Processing Queue** — Persistent job queue, background worker pool, pipeline stage orchestration, prioritization, pause/resume, resource limits, retry/error reporting, interrupted-job recovery, incremental tracking (`incremental`), and progress events.

### Boundary Rules

- Keep Windows-specific code isolated from core cross-platform modules (`NFR-09`).
- Communicate across modules through documented public types and functions, never private fields or internal storage files.
- Do not add an embedded web browser, WebView, or Chromium layer (SRS 3.6, 3.11).

## 3. Target Technology Stack & Scope (SRS 3.5, 3.8.2, 3.11–3.13)

Core modules currently use zero external crates in `Cargo.toml` while pure-Rust logic and state controllers are built first. The SRS specifies the following target stack:

| Layer | SRS Choice |
| --- | --- |
| Core language | Rust (`edition = "2021"`, native desktop app; no WebView/Chromium) |
| UI | `egui` (`eframe`); `iced` is the alternative |
| Database | SQLite via `rusqlite` with FTS5 (one DB file per library) |
| File management | `std::fs` and `notify` |
| Exact hashing | BLAKE3 (or SHA-256 via `sha2`) |
| AI inference | ONNX Runtime via `ort` (on-demand quantized models) |
| Video decoding | Windows Media Foundation via `windows` crate |

- **Candidate AI models (SRS 3.13, subject to verification):** Florence-2 base quantized (descriptions/tags/filename suggestions; heaviest, loaded alone), CLIP ViT-B/32 quantized (semantic search), PaddleOCR mobile (English OCR; Amharic is a future extension), YuNet and SFace (OpenCV Zoo, face detection/grouping).
- **Lightweight Mode (`FR-33`, Must):** "Disable AI Analysis (Lightweight Mode)" loads 0 AI models (0 MB AI model memory). Import, gallery, manual tags, keyword search, and exact duplicate detection must continue working. Turning it off queues unanalyzed files.
- **Supported media formats (SRS 3.12):**
  - Images: `.jpg`, `.jpeg`, `.png`, `.webp`, `.bmp`, `.gif`, `.tif`, `.tiff` (animated files use first frame).
  - Videos: `.mp4`, `.mov` (H.264/AAC), `.mkv`, `.avi`, `.webm` (when a Windows decoder is present; otherwise listed with file metadata only).
- **Hardware targets (SRS 3.5):** Minimum: 64-bit Windows 10/11, dual-core x86-64 CPU, 4 GB RAM, 2 GB free disk (GPU optional). Recommended: quad-core CPU, 8 GB RAM, SSD, optional GPU with ≥ 4 GB VRAM.
- **Excluded from Release 1 (SRS 3.8.2):** Mobile app, web app, cloud backup, required cloud AI processing, automatic duplicate deletion, full image/video editing, interactive map view, scene-by-scene video analysis, and browser extension.

## 4. Core Business Rules (`BR-01`–`BR-09`)

These safety constraints are **non-negotiable**:

- **`BR-01` (Never modify source files):** The system never modifies or moves the user's original source files (`FR-03`).
- **`BR-02` (No automatic duplicate deletion):** The system never deletes duplicate files automatically. Removal happens only through explicit user action (`FR-12`).
- **`BR-03` (Safe filename renames):** Every file rename keeps the file extension, never overwrites another file, and records the original name (`FR-08`, `NFR-06`).
- **`BR-04` (Recycle bin first):** Deleted media goes to the recycle bin first. It is removed permanently only by an explicit permanent-delete action (`FR-26`).
- **`BR-05` (Zero-copy collections):** Virtual folders and smart collections reference files and never create additional copies (`FR-19`).
- **`BR-06` (Reviewable & undoable changes):** AI-generated changes, user metadata changes, and safe filename operations can be reviewed in the history and undone (`FR-25`).
- **`BR-07` (Deletable identity data):** Identity data belongs to the user and can be deleted by the user without deleting media files (`FR-09`).
- **`BR-08` (Consent before leaving device):** Media is sent off the user's computer only with the user's explicit consent (`NFR-01`, `NFR-02`).
- **`BR-09` (Separate model & app updates):** AI model downloads are managed separately from application updates (`FR-32`).

## 5. Data, Backup & Performance Rules (SRS 7.2, 8.2, 8.3)

- **Per-library SQLite schema (SRS 8.3):** `media`, `media_fts` (FTS5), `ocr_text`, `embeddings`, `tags` / `media_tags`, `collections` / `collection_items`, `identities` / `faces`, `jobs`, `history`, `recycle_bin`, `backups`, `settings`.
- **Backup rules (SRS 8.2, `FR-27`):**
  - Scheduled backups default to **Off** (`Off`, `Daily`, `Weekly`, `Monthly`); a missed backup runs at the next start.
  - Backup folders must be **outside** the library folder, preferably on another drive (warn if on the same drive).
  - Keep the **last 5 backups** by default.
  - Backups contain the database, settings, and library media — **not** AI models or thumbnails.
- **Proposed performance & capacity targets (SRS 7.2, 50,000 items; 100,000 capacity):**
  - App start ≤ 3 s (indexed); gallery first screen ≤ 1 s (thumbnails cached).
  - Keyword search/filter ≤ 500 ms (p95); semantic search ≤ 3 s (p95, model loaded).
  - Import without AI ≥ 300 images/min (≤ 12 MP JPEG on SSD); CPU AI analysis ≤ 30 s/image.
  - Memory: ≤ 300 MB browsing in Lightweight Mode; ~15–30 MB idle estimate; ≤ 2 GB AI processing (one heavy model at a time).

## 6. Coding & Repository Conventions

- **Language & edition:** Rust (`edition = "2021"`).
- **Module layout:** Place each feature module in `src/<module_name>/mod.rs` and export it via `pub mod <module_name>;` in `src/lib.rs`.
- **Module doc comment:** Start each `mod.rs` with a `//!` summary listing the SRS requirement IDs it implements (e.g., `//! Safe File Rename Workflow UI state & controller (FR-08, BR-03, NFR-06).`).
- **Error handling:** Return typed `Result<T, E>` values implementing `Debug`, `Display`, and `std::error::Error`. Never panic in library code on recoverable user or I/O errors.
- **Formatting & lints:** Keep code idiomatic and free of compiler warnings.

## 7. Testing Conventions (`NFR-10`)

- Add unit tests in `#[cfg(test)] mod tests` within each module covering happy paths, error paths, and business-rule invariants.
- Use isolated temporary directories under `std::env::temp_dir()` for filesystem tests and clean them up at the end of the test.
- Never run tests against real user media or modify shared fixtures.
- Run `cargo test` before pushing changes. Once CI is configured (`#27`), all tests must pass there as well.

## 8. UI, Usability & Accessibility Conventions (`NFR-07`, `NFR-12`)

- **Responsiveness (`NFR-03`):** Long-running imports, backups, restores, and AI processing must report progress/status and never block the UI.
- **Clarity (`NFR-07`):** Provide clear navigation, readable typography, adaptive light/dark themes, and explicit empty/loading/error state views.
- **Safety confirmations:** Destructive or overwriting actions (permanent delete, restore from backup, identity deletion) must require explicit confirmation before executing.
- **Keyboard accessibility (`NFR-12`):** Essential actions must be reachable via keyboard navigation, maintain logical tab order, and have documented shortcuts.

## 9. Git Workflow, Issues & SRS Traceability

- Commit messages should reference the issue number, matching repository history:
  - Example: `Implement #<num>: <concise summary>`
- Keep each change scoped to its issue; avoid unrelated refactors.
- Reference the relevant `FR-*`, `NFR-*`, `BR-*`, and `UC-*` IDs in module comments, PR descriptions, and tests.
- Open pull requests against `main` linking the corresponding issue (e.g., `Closes #<num>`).
- Verify all checks/tests pass before pushing and note any unverified items explicitly if a tool or dependency is unavailable.
