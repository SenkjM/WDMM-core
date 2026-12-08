//! `wdmm-storage` — rusqlite library DB (schema v17, music + manga library).
//!
//! Schema v1 (Round 4): base tables.
//! Schema v2 (Round 5): artists/albums tables, extended `tracks` columns,
//!   search + delete.
//! Schema v3 (Round 12): `user_folders` column fix (`created` → `created_at`,
//!   add `sort_order`), new `user_folder_items` table + indexes. Migrations are
//!   idempotent: base DDL uses `IF NOT EXISTS`; v3 ALTER statements ignore
//!   duplicate-column errors so opening any DB version converges to v3.
//! Schema v4 (Wave D): replace manga stubs with real `mangas` / `manga_pages` /
//!   `manga_progress` / `deleted_mangas` tables.
//! Schema v5: CUE sheet support (`cue_albums`, `cue_slices` tables).
//! Schema v6: Music tombstones (`deleted_tracks`) + sync state cursors (`sync_state`).
//! Schema v7: Denormalized `album` and `album_artist` TEXT columns on `tracks` for
//!   aggregation; album/artist aggregation derived from track metadata.
//! Schema v8: FTS5 full-text search over track title/artist/album/album_artist.
//! Schema v9 (Round 12): `rev` column on `tracks` for library sync merge.
//! Schema v10: `cover_state` (0=Unknown,1=None,2=Present) on tracks/mangas/cue_slices;
//!   removes `cover_relpath` (mangas) and `cover_path` (cue_slices).
//! Schema v11–v16: see the migration blocks in [`LibraryDatabase::open`]
//!   (transcode presets, media links, remux modes).
//! Schema v17: durable task queue (`queue_tasks`, `queue_batches`) + cache access
//!   index (`cache_entries`, `cache_groups`) owned by `wdmm-queue`; replaces the
//!   old in-process stub and Dart's `cache_index.db`.
//! Schema v18: per-row `synced_rev` on `tracks` / `mangas` / `playlists`
//!   (last revision confirmed on the remote) — the sync engines reconcile with
//!   it instead of guessing from the global cursor, so a local row that was
//!   never synced always gets pushed and a clean row missing remotely is a
//!   remote deletion. `rev` itself becomes an HLC clock (`next_rev`).

#![forbid(unsafe_code)]

use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use std::collections::HashMap;
use std::sync::Mutex;
use thiserror::Error as ThisError;
use uuid::Uuid;

pub use wdmm_core::models::TranscodePreset;
use wdmm_core::models::{CloudAccount, LibraryAlbum, LibraryArtist, LibraryTrack};

/// KV key holding the revision high-water mark (`next_rev` / `observe_rev`).
const REV_WATERMARK_KEY: &str = "library_rev_watermark";

#[derive(Debug, ThisError)]
pub enum StorageError {
    #[error("database error: {0}")]
    Database(String),

    #[error("not found: {0}")]
    NotFound(String),

    /// A caller-supplied value was rejected before touching the database
    /// (e.g. an unknown transcode encoder). The message is user-facing.
    #[error("{0}")]
    Validation(String),
}

impl From<rusqlite::Error> for StorageError {
    fn from(e: rusqlite::Error) -> Self {
        StorageError::Database(e.to_string())
    }
}

pub type StorageResult<T> = std::result::Result<T, StorageError>;

/// Map a schema-v13 speed/quality tier onto the v14 `sw_video_preset` name.
///
/// The v13 model had three generic tiers for both encoders; v14 stores the
/// libx264 preset name directly. Contract §13.2 seeds both built-ins with
/// `veryfast`, so `fast` and the old `balanced` land there, `quality` gets the
/// next step down (`medium`), and anything else (including the empty string)
/// falls back to `veryfast` — the same value the factory presets use.
fn migrate_sw_video_preset(tier: &str) -> &'static str {
    match tier {
        "quality" => "medium",
        // `fast`, `balanced`, empty and unknown values all resolve to the
        // factory default.
        _ => "veryfast",
    }
}

/// Decode one `transcode_presets` row (schema v16 column order). Shared by
/// [`LibraryDatabase::list_transcode_presets`] and
/// [`LibraryDatabase::get_transcode_preset`] so the two can never drift.
fn transcode_preset_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TranscodePreset> {
    Ok(TranscodePreset {
        id: row.get(0)?,
        label: row.get(1)?,
        video_remux: row.get(2)?,
        audio_remux: row.get(3)?,
        hw_video_encoder: row.get(4)?,
        sw_video_encoder: row.get(5)?,
        sw_video_preset: row.get(6)?,
        video_max_w: row.get(7)?,
        video_max_h: row.get(8)?,
        video_max_bitrate: row.get(9)?,
        video_fps_cap: row.get(10)?,
        video_rate_control: row.get(11)?,
        video_quality: row.get::<_, Option<i64>>(12)?.map(|q| q as u8),
        audio_codec: row.get(13)?,
        audio_bitrate: row.get::<_, i64>(14)? as u32,
        audio_channels: row.get::<_, i64>(15)? as u8,
        audio_sample_rate: row.get(16)?,
        hls_segment_secs: row.get::<_, i64>(17)? as u32,
        sort_order: row.get(18)?,
        is_builtin: row.get::<_, i64>(19)? != 0,
        updated_at: row.get(20)?,
    })
}

/// Report from [`LibraryDatabase::compare_with_sqflite`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CompareReport {
    pub tracks: TableDiff,
    pub deleted_tracks: TableDiff,
    pub sync_state: TableDiff,
    /// `true` iff all tables match on compared fields.
    pub ok: bool,
}

/// Diff for one table.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TableDiff {
    /// Row count in sqflite (left).
    pub left_count: usize,
    /// Row count in Core (right).
    pub right_count: usize,
    /// Keys present in sqflite but missing in Core.
    pub only_left: Vec<String>,
    /// Keys present in Core but missing in sqflite.
    pub only_right: Vec<String>,
    /// Field mismatches for keys present in both (e.g. "src|path: rev 1!=2").
    pub field_mismatches: Vec<String>,
}

impl TableDiff {
    fn is_ok(&self) -> bool {
        self.left_count == self.right_count
            && self.only_left.is_empty()
            && self.only_right.is_empty()
            && self.field_mismatches.is_empty()
    }
}

mod dmr_prefs;
pub use dmr_prefs::{DmrPrefRow, DmrPrefsDatabase};
mod source_binding;
pub use source_binding::{
    account_name_key, MangaFileMove, MusicFileMove, SourceRebind, BACKFILL_ROOTS_KEY,
};

/// A signed media link issued by `POST /v1/media/link` (B4.5).
#[derive(Debug, Clone)]
pub struct MediaLinkRow {
    /// Opaque 128-bit link ID (hex, 32 chars).
    pub id: String,
    pub account_id: String,
    pub remote_path: String,
    /// `"direct"` or `"proxy"`.
    pub kind: String,
    /// Proxy token (only set when `kind == "proxy"`).
    pub proxy_token: Option<String>,
    pub ttl_secs: u64,
    /// Unix timestamp (seconds) when the link expires.
    pub expires_at: i64,
    pub revoked: bool,
    pub created_at: i64,
}

fn media_link_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<MediaLinkRow> {
    Ok(MediaLinkRow {
        id: row.get(0)?,
        account_id: row.get(1)?,
        remote_path: row.get(2)?,
        kind: row.get(3)?,
        proxy_token: row.get(4)?,
        ttl_secs: row.get::<_, i64>(5)? as u64,
        expires_at: row.get(6)?,
        revoked: row.get::<_, i64>(7)? != 0,
        created_at: row.get(8)?,
    })
}

/// Summary returned by [`LibraryDatabase::import_from_sqflite`].
///
/// The JSON shape is additive: `deleted_tracks` and `sync_state` (v6) were
/// appended after `entries`. Existing consumers that ignore unknown fields
/// keep working unchanged.
#[derive(Debug, Default, serde::Serialize)]
pub struct ImportSummary {
    /// `true` if the KV flag `sqflite_imported = 1` was already set on `dest`.
    /// For the v6 backfill pass this is also `true` (the tracks were imported
    /// earlier) while only the tombstone/sync-state counts are non-zero.
    pub already_done: bool,
    /// Number of tracks inserted.
    pub tracks: usize,
    /// Number of playlists inserted.
    pub playlists: usize,
    /// Number of playlist entries inserted.
    pub entries: usize,
    /// Number of tombstone rows (`deleted_tracks`) imported (v6).
    pub deleted_tracks: usize,
    /// Number of sync cursor rows (`sync_state`) imported (v6).
    pub sync_state: usize,
}

/// A manga item stored in the library.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Manga {
    pub id: String,
    pub source_name: String,
    pub remote_path: String,
    pub title: String,
    pub author: Option<String>,
    pub series: Option<String>,
    pub volume: Option<String>,
    pub chapter_number: Option<String>,
    pub page_count: i64,
    /// Cover art availability: 0=Unknown, 1=None, 2=Present.
    pub cover_state: i64,
    /// Format tag (e.g. `"cbz"`, `"pdf"`, `"images"`, `"unknown"`).
    pub format: String,
    /// Non-zero when the remote source no longer has this file.
    pub remote_missing: i64,
    pub page_turn: Option<String>,
    pub rev: i64,
    /// RFC-3339 timestamp string.
    pub updated_at: String,
}

/// A single page within a [`Manga`].
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MangaPage {
    pub manga_id: String,
    pub page_index: i64,
    pub rel_path: String,
}

/// Reading progress for a manga.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MangaProgress {
    pub manga_id: String,
    pub page_index: i64,
    /// RFC-3339 timestamp string.
    pub updated_at: String,
}

/// Tombstone appended to `deleted_mangas` when a manga is deleted locally.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeletedManga {
    pub manga_id: String,
    pub source_name: String,
    pub remote_path: String,
    pub sync_key: String,
    pub rev: Option<i64>,
    /// RFC-3339 timestamp string.
    pub deleted_at: String,
    /// `1` once the tombstone has been pushed to the sync server.
    pub pushed: i64,
}

/// Tombstone appended to `deleted_tracks` when a music track is deleted (v6).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeletedTrack {
    pub source_name: String,
    pub remote_path: String,
    pub rev: i64,
    /// RFC-3339 timestamp string.
    pub deleted_at: String,
    /// `1` once the tombstone has been pushed to the sync server.
    pub pushed: i64,
}

/// Sync cursor state for a remote key (v6).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SyncState {
    pub remote_key: String,
    pub last_seq: i64,
    pub base_up_to: i64,
    /// JSON object string (stored as TEXT in DB).
    pub parts: String,
    /// RFC-3339 timestamp string.
    pub updated_at: String,
}

/// A CUE sheet album (v5).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CueAlbum {
    pub cue_id: String,
    pub source_name: String,
    pub cue_remote_path: String,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub cache_group_id: Option<String>,
    /// RFC-3339 timestamp string.
    pub created_at: String,
}

/// A CUE sheet slice (virtual track) (v5).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CueSlice {
    pub music_id: String,
    pub cue_id: String,
    pub audio_music_id: String,
    pub source_name: String,
    pub remote_path: String,
    pub file_name: String,
    pub track_index: i64,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub duration_ms: Option<i64>,
    pub track_number: Option<i64>,
    pub track_total: Option<i64>,
    pub disc_number: Option<i64>,
    pub disc_total: Option<i64>,
    pub year: Option<i64>,
    pub genre: Option<String>,
    pub bitrate: Option<i64>,
    pub sample_rate: Option<i64>,
    /// Cover art availability: 0=Unknown, 1=None, 2=Present.
    pub cover_state: i64,
    pub audio_remote_path: Option<String>,
    pub clip_start_ms: Option<i64>,
    pub clip_end_ms: Option<i64>,
    pub cache_group_id: Option<String>,
    pub rev: i64,
    pub last_downloaded_at: String,
    pub last_tag_read_at: String,
    pub remote_missing: i64,
}

/// A distinct series tag with its derived id.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SeriesTag {
    /// SHA-1 hex of `"mangaSeries"` ‖ `title`. See [`series_id_for_title`].
    pub id: String,
    pub title: String,
}

/// Derive the series id from a series title.
///
/// Formula: `sha1(utf8("mangaSeries") || utf8(title))` encoded as lower-case hex.
/// Matches the client-side `mangaSeriesId` helper.
pub fn series_id_for_title(title: &str) -> String {
    use sha1::Digest as _;
    let mut h = sha1::Sha1::new();
    h.update(b"mangaSeries");
    h.update(title.as_bytes());
    hex::encode(h.finalize())
}

/// Normalise a manga remote path for Android-compatible sync.
///
/// Trims whitespace, converts `\` to `/`, ensures a leading `/`, and
/// collapses consecutive `/` characters.  Does NOT lowercase — Android
/// preserves path case.
pub fn normalize_manga_remote_path(path: &str) -> String {
    let replaced = path.trim().replace('\\', "/");
    let mut out = String::with_capacity(replaced.len() + 1);
    let mut last_slash = false;
    for ch in replaced.chars() {
        if ch == '/' {
            if !last_slash {
                out.push(ch);
            }
            last_slash = true;
        } else {
            out.push(ch);
            last_slash = false;
        }
    }
    if !out.starts_with('/') {
        out.insert(0, '/');
    }
    out
}

/// Normalise a manga source name: trim and collapse interior whitespace runs.
pub fn normalize_manga_source_name(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Derive the manga id from a remote source + path.
///
/// Formula: `sha1(utf8("manga") || 0x00 || source || 0x00 || path)` hex.
/// Matches Android `mangaIdForRemote`.
pub fn manga_id_for_remote(source: &str, path: &str) -> String {
    use sha1::Digest as _;
    let src = normalize_manga_source_name(source);
    let remote = normalize_manga_remote_path(path);
    let mut h = sha1::Sha1::new();
    h.update(b"manga");
    h.update(b"\x00");
    h.update(src.as_bytes());
    h.update(b"\x00");
    h.update(remote.as_bytes());
    hex::encode(h.finalize())
}

/// Compute the Android `mangaSyncKey` for a manga row.
///
/// - `format == "images"` → key is the manga `id` (surrogate; not path-bound)
/// - all other formats → `source + '\0' + normalize_manga_remote_path(path)`
pub fn manga_sync_key(id: &str, format: &str, source: &str, path: &str) -> String {
    if format == "images" {
        id.to_string()
    } else {
        format!("{}\x00{}", source, normalize_manga_remote_path(path))
    }
}

pub struct LibraryDatabase {
    conn: Mutex<Connection>,
}

// ── Queue + cache index rows (schema v17) ────────────────────────────────────
//
// `wdmm-storage` deliberately keeps these as plain column strings instead of
// depending on `wdmm-queue`: the queue crate converts to/from its domain enums,
// so the DDL is the only place that knows the column names (one authority for
// both sides). `u64` counters are stored as SQLite INTEGER, i.e. `i64`; the
// queue clamps them back on read.

/// One persisted [`wdmm_queue::model::QueueTask`] row.
///
/// Field order matches [`QUEUE_TASK_COLUMNS`].
#[derive(Debug, Clone, PartialEq)]
pub struct QueueTaskRow {
    pub id: String,
    pub kind: String,
    pub status: String,
    pub source_name: String,
    pub remote_path: String,
    pub file_name: String,
    pub account_id: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub local_path: Option<String>,
    pub local_uri: Option<String>,
    pub error_message: Option<String>,
    pub progress: f64,
    pub progress_mode: String,
    pub bytes_total: Option<i64>,
    pub bytes_done: i64,
    pub units_total: Option<i64>,
    pub units_done: i64,
    pub attempts: i64,
    pub attempts_cap: Option<i64>,
    pub next_retry_at: Option<i64>,
    pub batch_id: String,
    pub cache_group_id: Option<String>,
    pub target: String,
    pub priority: i64,
    pub payload_path: Option<String>,
    pub result_json: Option<String>,
    pub remote_size: Option<i64>,
    pub remote_modified: Option<i64>,
}

/// The canonical `queue_tasks` column list, shared by every SELECT/INSERT.
pub const QUEUE_TASK_COLUMNS: &str = "id, kind, status, source_name, remote_path, file_name, \
     account_id, created_at, updated_at, local_path, local_uri, error_message, progress, \
     progress_mode, bytes_total, bytes_done, units_total, units_done, attempts, attempts_cap, \
     next_retry_at, batch_id, cache_group_id, target, priority, payload_path, result_json, \
     remote_size, remote_modified";

impl QueueTaskRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            kind: row.get(1)?,
            status: row.get(2)?,
            source_name: row.get(3)?,
            remote_path: row.get(4)?,
            file_name: row.get(5)?,
            account_id: row.get(6)?,
            created_at: row.get(7)?,
            updated_at: row.get(8)?,
            local_path: row.get(9)?,
            local_uri: row.get(10)?,
            error_message: row.get(11)?,
            progress: row.get(12)?,
            progress_mode: row.get(13)?,
            bytes_total: row.get(14)?,
            bytes_done: row.get(15)?,
            units_total: row.get(16)?,
            units_done: row.get(17)?,
            attempts: row.get(18)?,
            attempts_cap: row.get(19)?,
            next_retry_at: row.get(20)?,
            batch_id: row.get(21)?,
            cache_group_id: row.get(22)?,
            target: row.get(23)?,
            priority: row.get(24)?,
            payload_path: row.get(25)?,
            result_json: row.get(26)?,
            remote_size: row.get(27)?,
            remote_modified: row.get(28)?,
        })
    }
}

/// One persisted [`wdmm_queue::model::QueueBatch`] row.
#[derive(Debug, Clone, PartialEq)]
pub struct QueueBatchRow {
    pub id: String,
    pub kind: String,
    pub origin: String,
    pub silent: bool,
    pub expected_total: Option<i64>,
    pub created_at: i64,
    pub closed_at: Option<i64>,
    pub label: Option<String>,
}

impl QueueBatchRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            kind: row.get(1)?,
            origin: row.get(2)?,
            silent: row.get::<_, i64>(3)? != 0,
            expected_total: row.get(4)?,
            created_at: row.get(5)?,
            closed_at: row.get(6)?,
            label: row.get(7)?,
        })
    }
}

/// One `cache_entries` row: best-effort LRU bookkeeping for a cache file.
#[derive(Debug, Clone, PartialEq)]
pub struct CacheEntryRow {
    pub path: String,
    pub kind: String,
    pub size: i64,
    pub accessed_at: i64,
    pub created_at: i64,
    pub account_id: Option<String>,
    pub remote_path: Option<String>,
}

impl CacheEntryRow {
    fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            path: row.get(0)?,
            kind: row.get(1)?,
            size: row.get(2)?,
            accessed_at: row.get(3)?,
            created_at: row.get(4)?,
            account_id: row.get(5)?,
            remote_path: row.get(6)?,
        })
    }
}

impl LibraryDatabase {
    /// Open or create the library database.
    ///
    /// Schema v1 (Round 4): base tables.
    /// Schema v2 (Round 5): artists, albums, extended tracks columns, manga stubs.
    /// Migrations are additive one-shot: all DDL uses `IF NOT EXISTS` / `IF NOT EXISTS`.
    pub fn open(path: &std::path::Path) -> StorageResult<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            r#"
            PRAGMA foreign_keys = ON;
            PRAGMA journal_mode = WAL;

            -- ── Schema version ────────────────────────────────────────────────
            CREATE TABLE IF NOT EXISTS _schema_version (
                version INTEGER PRIMARY KEY
            );

            -- ── Cloud accounts ────────────────────────────────────────────────
            CREATE TABLE IF NOT EXISTS accounts (
                id                    TEXT PRIMARY KEY,
                provider_type         TEXT NOT NULL,
                display_name          TEXT NOT NULL,
                base_url              TEXT,
                credentials_encrypted BLOB NOT NULL,
                created_at            INTEGER NOT NULL,
                updated_at            INTEGER NOT NULL
            );

            -- ── Artists (schema v2) ───────────────────────────────────────────
            CREATE TABLE IF NOT EXISTS artists (
                id         TEXT PRIMARY KEY,
                name       TEXT NOT NULL,
                sort_name  TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_artists_name ON artists (name COLLATE NOCASE);

            -- ── Albums (schema v2) ────────────────────────────────────────────
            CREATE TABLE IF NOT EXISTS albums (
                id         TEXT PRIMARY KEY,
                title      TEXT NOT NULL,
                artist_id  TEXT,
                year       INTEGER,
                art_url    TEXT,
                created_at INTEGER NOT NULL,
                FOREIGN KEY (artist_id) REFERENCES artists(id) ON DELETE SET NULL
            );
            CREATE INDEX IF NOT EXISTS idx_albums_artist ON albums (artist_id);

            -- ── Tracks (v1 columns + v2 columns all in one DDL) ───────────────
            --  The v2 extra columns have defaults so old rows stay valid.
            CREATE TABLE IF NOT EXISTS tracks (
                id            TEXT PRIMARY KEY,   -- SHA-1 identity
                title         TEXT NOT NULL,
                artist        TEXT,               -- denormalised display artist
                remote_path   TEXT NOT NULL,
                account_id    TEXT NOT NULL,
                size          INTEGER NOT NULL DEFAULT 0,
                modified      INTEGER,            -- Unix timestamp (s)
                created_at    INTEGER NOT NULL,   -- Unix timestamp (s)
                -- v2 columns ──────────────────────────────────────────────────
                album_id      TEXT,
                artist_id     TEXT,
                duration_ms   INTEGER NOT NULL DEFAULT 0,
                genre         TEXT,
                track_number  INTEGER,
                disc_number   INTEGER,
                year          INTEGER,
                mime_type     TEXT,
                -- v10 column ──────────────────────────────────────────────────
                cover_state   INTEGER NOT NULL DEFAULT 0,
                FOREIGN KEY (album_id)  REFERENCES albums(id)  ON DELETE SET NULL,
                FOREIGN KEY (artist_id) REFERENCES artists(id) ON DELETE SET NULL
            );
            CREATE INDEX IF NOT EXISTS idx_tracks_account  ON tracks (account_id);
            CREATE INDEX IF NOT EXISTS idx_tracks_album    ON tracks (album_id);
            CREATE INDEX IF NOT EXISTS idx_tracks_artist   ON tracks (artist_id);
            CREATE INDEX IF NOT EXISTS idx_tracks_title    ON tracks (title COLLATE NOCASE);

            -- ── User folders (v3: created_at + sort_order; ALTER migration handles old DBs) ──
            CREATE TABLE IF NOT EXISTS user_folders (
                id         TEXT PRIMARY KEY,
                name       TEXT NOT NULL,
                parent_id  TEXT,
                sort_order INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );

            -- ── Deleted items tombstone ───────────────────────────────────────
            CREATE TABLE IF NOT EXISTS deleted (
                id         TEXT PRIMARY KEY,
                deleted_at INTEGER NOT NULL
            );

            -- Queue tables live in the v17 migration below (they replaced the
            -- old in-process stub; see `queue-in-rust.md` §3).

            -- ── Playlists (Round 4) ───────────────────────────────────────────
            CREATE TABLE IF NOT EXISTS playlists (
                id         TEXT PRIMARY KEY,
                name       TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );

            -- ── Playlist entries ──────────────────────────────────────────────
            CREATE TABLE IF NOT EXISTS playlist_entries (
                playlist_id TEXT    NOT NULL,
                position    INTEGER NOT NULL,
                music_id    TEXT    NOT NULL,
                source_name TEXT    NOT NULL,
                remote_path TEXT    NOT NULL,
                title       TEXT    NOT NULL,
                duration_ms INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (playlist_id, position),
                FOREIGN KEY (playlist_id) REFERENCES playlists(id) ON DELETE CASCADE
            );

            -- ── KV store (Round 4: OpenAPI token persistence) ─────────────────
            CREATE TABLE IF NOT EXISTS kv_store (
                key        TEXT PRIMARY KEY,
                value      TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );

            -- ── Manga (schema v4) ─────────────────────────────────────────────
            CREATE TABLE IF NOT EXISTS mangas (
                id              TEXT NOT NULL PRIMARY KEY,
                source_name     TEXT NOT NULL,
                remote_path     TEXT NOT NULL,
                title           TEXT NOT NULL,
                author          TEXT,
                series          TEXT,
                volume          TEXT,
                chapter_number  TEXT,
                page_count      INTEGER NOT NULL DEFAULT 0,
                cover_state     INTEGER NOT NULL DEFAULT 0,
                format          TEXT NOT NULL DEFAULT 'unknown',
                remote_missing  INTEGER NOT NULL DEFAULT 0,
                page_turn       TEXT,
                rev             INTEGER NOT NULL DEFAULT 0,
                updated_at      TEXT NOT NULL
            );

            CREATE UNIQUE INDEX IF NOT EXISTS idx_mangas_source_path
                ON mangas (source_name, remote_path)
                WHERE format <> 'images';

            CREATE TABLE IF NOT EXISTS manga_pages (
                manga_id    TEXT    NOT NULL,
                page_index  INTEGER NOT NULL,
                rel_path    TEXT    NOT NULL,
                PRIMARY KEY (manga_id, page_index),
                FOREIGN KEY (manga_id) REFERENCES mangas(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS manga_progress (
                manga_id    TEXT    PRIMARY KEY,
                page_index   INTEGER NOT NULL DEFAULT 0,
                updated_at  TEXT    NOT NULL,
                FOREIGN KEY (manga_id) REFERENCES mangas(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS deleted_mangas (
                manga_id    TEXT    PRIMARY KEY,
                source_name TEXT    NOT NULL,
                remote_path TEXT    NOT NULL,
                sync_key    TEXT    NOT NULL,
                rev         INTEGER,
                deleted_at  TEXT    NOT NULL,
                pushed      INTEGER NOT NULL DEFAULT 0
            );

            -- ── Transcode presets (schema v11, B3.5) ─────────────────────────
            -- DLNA cast transcode profiles; seeded with 5 built-in presets.
            CREATE TABLE IF NOT EXISTS transcode_presets (
                id                TEXT PRIMARY KEY,
                label             TEXT NOT NULL,
                container         TEXT NOT NULL DEFAULT 'mpegts',
                -- video: NULL codec ⇒ audio-only (no video stream)
                video_codec       TEXT,
                video_hw_preferred INTEGER NOT NULL DEFAULT 1,
                video_max_w       INTEGER,
                video_max_h       INTEGER,
                video_max_bitrate INTEGER,        -- bits per second
                video_fps_cap     INTEGER,
                -- audio
                audio_codec       TEXT NOT NULL DEFAULT 'aac',
                audio_bitrate     INTEGER NOT NULL DEFAULT 128000,
                audio_channels    INTEGER NOT NULL DEFAULT 2,
                audio_sample_rate INTEGER,
                -- hls
                hls_segment_secs  INTEGER NOT NULL DEFAULT 4,
                remux_first       INTEGER NOT NULL DEFAULT 1,
                -- ui
                sort_order        INTEGER NOT NULL DEFAULT 0,
                is_builtin        INTEGER NOT NULL DEFAULT 0,
                updated_at        INTEGER NOT NULL
            );

            -- ── Media links (schema v12, B4.5) ───────────────────────────────
            -- Signed links issued by POST /v1/media/link (direct or proxy).
            CREATE TABLE IF NOT EXISTS media_links (
                id          TEXT PRIMARY KEY,
                account_id  TEXT NOT NULL,
                remote_path TEXT NOT NULL,
                kind        TEXT NOT NULL CHECK(kind IN ('direct','proxy')),
                proxy_token TEXT,
                ttl_secs    INTEGER NOT NULL,
                expires_at  INTEGER NOT NULL,
                revoked     INTEGER NOT NULL DEFAULT 0,
                created_at  INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS media_links_proxy_token
                ON media_links (proxy_token) WHERE proxy_token IS NOT NULL;
            CREATE INDEX IF NOT EXISTS media_links_expires
                ON media_links (expires_at);
            "#,
        )?;

        // Seed schema version rows for v1 and v2.
        conn.execute(
            "INSERT OR IGNORE INTO _schema_version (version) VALUES (1)",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO _schema_version (version) VALUES (2)",
            [],
        )?;

        // ── v3 migration: fix user_folders columns + create user_folder_items ──
        let current_ver: i64 = conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM _schema_version",
            [],
            |row| row.get(0),
        )?;
        if current_ver < 3 {
            // Rename old 'created' → 'created_at'. On fresh DBs the DDL
            // above already uses created_at, so the RENAME will fail and the
            // error is silently discarded (idempotent).
            let _ =
                conn.execute_batch("ALTER TABLE user_folders RENAME COLUMN created TO created_at;");
            // Add sort_order column. Silently discarded if already present.
            let _ = conn.execute_batch(
                "ALTER TABLE user_folders ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0;",
            );
            // Create user_folder_items table + indexes (all idempotent).
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS user_folder_items (
                    folder_id  TEXT    NOT NULL,
                    ref_kind   TEXT    NOT NULL,
                    ref_key    TEXT    NOT NULL,
                    sort_order INTEGER NOT NULL DEFAULT 0,
                    added_at   INTEGER NOT NULL,
                    PRIMARY KEY (folder_id, ref_kind, ref_key)
                );
                CREATE INDEX IF NOT EXISTS idx_user_folders_parent
                    ON user_folders (parent_id);
                CREATE INDEX IF NOT EXISTS idx_user_folder_items_folder
                    ON user_folder_items (folder_id);
                "#,
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (3)",
                [],
            )?;
        }

        // ── v4 migration: drop manga stubs; real tables live in base DDL above ──
        // The v1/v2 base DDL created `manga_series` / `manga_chapters` stubs. The
        // current base DDL instead creates the real `mangas` / `manga_pages` /
        // `manga_progress` / `deleted_mangas` tables with `IF NOT EXISTS`, so for
        // an upgrading DB they are already present by the time we reach here —
        // we only need to drop the obsolete stubs and record the new version.
        if current_ver < 4 {
            conn.execute_batch(
                r#"
                DROP TABLE IF EXISTS manga_chapters;
                DROP TABLE IF EXISTS manga_series;
                "#,
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (4)",
                [],
            )?;
        }

        // ── v5 migration: CUE sheet support ───────────────────────────────────
        if current_ver < 5 {
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS cue_albums (
                  cue_id TEXT PRIMARY KEY,
                  source_name TEXT NOT NULL,
                  cue_remote_path TEXT NOT NULL,
                  title TEXT,
                  performer TEXT,
                  cache_group_id TEXT,
                  created_at TEXT NOT NULL,
                  UNIQUE(source_name, cue_remote_path)
                );

                CREATE TABLE IF NOT EXISTS cue_slices (
                  music_id TEXT PRIMARY KEY,
                  cue_id TEXT NOT NULL,
                  audio_music_id TEXT NOT NULL,
                  source_name TEXT NOT NULL,
                  remote_path TEXT NOT NULL,
                  file_name TEXT NOT NULL,
                  track_index INTEGER NOT NULL,
                  title TEXT,
                  artist TEXT,
                  album_artist TEXT,
                  album TEXT,
                  duration_ms INTEGER,
                  track_number INTEGER,
                  track_total INTEGER,
                  disc_number INTEGER,
                  disc_total INTEGER,
                  year INTEGER,
                  genre TEXT,
                  bitrate INTEGER,
                  sample_rate INTEGER,
                  cover_state INTEGER NOT NULL DEFAULT 0,
                  audio_remote_path TEXT,
                  clip_start_ms INTEGER,
                  clip_end_ms INTEGER,
                  cache_group_id TEXT,
                  rev INTEGER NOT NULL DEFAULT 0,
                  last_downloaded_at TEXT NOT NULL DEFAULT '',
                  last_tag_read_at TEXT NOT NULL DEFAULT '',
                  remote_missing INTEGER NOT NULL DEFAULT 0,
                  UNIQUE(source_name, remote_path),
                  FOREIGN KEY (cue_id) REFERENCES cue_albums(cue_id) ON DELETE CASCADE
                );

                CREATE INDEX IF NOT EXISTS idx_cue_slices_cue ON cue_slices(cue_id);
                CREATE INDEX IF NOT EXISTS idx_cue_albums_source ON cue_albums(source_name);
                "#,
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (5)",
                [],
            )?;
        }

        // ── v6 migration: music tombstones + sync state ───────────────────────
        if current_ver < 6 {
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS deleted_tracks (
                  source_name TEXT NOT NULL,
                  remote_path TEXT NOT NULL,
                  rev INTEGER NOT NULL,
                  deleted_at TEXT NOT NULL,
                  pushed INTEGER NOT NULL DEFAULT 0,
                  PRIMARY KEY (source_name, remote_path)
                );

                CREATE TABLE IF NOT EXISTS sync_state (
                  remote_key TEXT PRIMARY KEY,
                  last_seq INTEGER NOT NULL DEFAULT 0,
                  base_up_to INTEGER NOT NULL DEFAULT 0,
                  parts TEXT NOT NULL DEFAULT '{}',
                  updated_at TEXT NOT NULL
                );
                "#,
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (6)",
                [],
            )?;
        }

        // ── v7 migration: denormalized album/album_artist columns on tracks ──
        if current_ver < 7 {
            let _ = conn.execute_batch(
                r#"
                ALTER TABLE tracks ADD COLUMN album TEXT;
                ALTER TABLE tracks ADD COLUMN album_artist TEXT;
                "#,
            );
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (7)",
                [],
            )?;
        }

        // ── v8 migration: FTS5 full-text search ──
        if current_ver < 8 {
            conn.execute_batch(
                r#"
                CREATE VIRTUAL TABLE IF NOT EXISTS tracks_fts USING fts5(
                  title, artist, album, album_artist, track_id UNINDEXED,
                  tokenize = 'unicode61'
                );
                "#,
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (8)",
                [],
            )?;
        }

        // ── v9 migration: track.rev column for library sync merge ──
        if current_ver < 9 {
            let _ = conn.execute_batch(
                r#"
                ALTER TABLE tracks ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;
                "#,
            );
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (9)",
                [],
            )?;
        }

        // ── v10 migration: cover_state on tracks/mangas/cue_slices ────────────
        // Fresh CREATE already has cover_state (no cover_relpath/cover_path).
        // Rebuild only when upgrading a pre-v10 DB that still has the old columns.
        // Non-empty old path → Present (2); NULL/empty → Unknown (0).
        if current_ver < 10 {
            // tracks: add cover_state if missing (fresh CREATE already has it).
            let track_cols = table_columns(&conn, "tracks").unwrap_or_default();
            if !track_cols.iter().any(|c| c == "cover_state") {
                conn.execute(
                    "ALTER TABLE tracks ADD COLUMN cover_state INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }

            let manga_cols = table_columns(&conn, "mangas").unwrap_or_default();
            if manga_cols.iter().any(|c| c == "cover_relpath") {
                conn.execute_batch(
                    r#"
                    CREATE TABLE mangas_v10 (
                        id              TEXT NOT NULL PRIMARY KEY,
                        source_name     TEXT NOT NULL,
                        remote_path     TEXT NOT NULL,
                        title           TEXT NOT NULL,
                        author          TEXT,
                        series          TEXT,
                        volume          TEXT,
                        chapter_number  TEXT,
                        page_count      INTEGER NOT NULL DEFAULT 0,
                        cover_state     INTEGER NOT NULL DEFAULT 0,
                        format          TEXT NOT NULL DEFAULT 'unknown',
                        remote_missing  INTEGER NOT NULL DEFAULT 0,
                        page_turn       TEXT,
                        rev             INTEGER NOT NULL DEFAULT 0,
                        updated_at      TEXT NOT NULL
                    );
                    INSERT INTO mangas_v10
                        SELECT id, source_name, remote_path, title, author, series, volume,
                               chapter_number, page_count,
                               CASE WHEN cover_relpath IS NOT NULL AND cover_relpath != '' THEN 2 ELSE 0 END,
                               format, remote_missing, page_turn, rev, updated_at
                        FROM mangas;
                    DROP TABLE mangas;
                    ALTER TABLE mangas_v10 RENAME TO mangas;
                    CREATE UNIQUE INDEX IF NOT EXISTS idx_mangas_source_path
                        ON mangas (source_name, remote_path)
                        WHERE format <> 'images';
                    "#,
                )?;
            } else if !manga_cols.iter().any(|c| c == "cover_state") {
                conn.execute(
                    "ALTER TABLE mangas ADD COLUMN cover_state INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }

            let cue_cols = table_columns(&conn, "cue_slices").unwrap_or_default();
            if cue_cols.iter().any(|c| c == "cover_path") {
                conn.execute_batch(
                    r#"
                    CREATE TABLE cue_slices_v10 (
                      music_id TEXT PRIMARY KEY,
                      cue_id TEXT NOT NULL,
                      audio_music_id TEXT NOT NULL,
                      source_name TEXT NOT NULL,
                      remote_path TEXT NOT NULL,
                      file_name TEXT NOT NULL,
                      track_index INTEGER NOT NULL,
                      title TEXT,
                      artist TEXT,
                      album_artist TEXT,
                      album TEXT,
                      duration_ms INTEGER,
                      track_number INTEGER,
                      track_total INTEGER,
                      disc_number INTEGER,
                      disc_total INTEGER,
                      year INTEGER,
                      genre TEXT,
                      bitrate INTEGER,
                      sample_rate INTEGER,
                      cover_state INTEGER NOT NULL DEFAULT 0,
                      audio_remote_path TEXT,
                      clip_start_ms INTEGER,
                      clip_end_ms INTEGER,
                      cache_group_id TEXT,
                      rev INTEGER NOT NULL DEFAULT 0,
                      last_downloaded_at TEXT NOT NULL DEFAULT '',
                      last_tag_read_at TEXT NOT NULL DEFAULT '',
                      remote_missing INTEGER NOT NULL DEFAULT 0,
                      UNIQUE(source_name, remote_path),
                      FOREIGN KEY (cue_id) REFERENCES cue_albums(cue_id) ON DELETE CASCADE
                    );
                    INSERT INTO cue_slices_v10
                        SELECT music_id, cue_id, audio_music_id, source_name, remote_path, file_name,
                               track_index, title, artist, album_artist, album, duration_ms,
                               track_number, track_total, disc_number, disc_total, year, genre,
                               bitrate, sample_rate,
                               CASE WHEN cover_path IS NOT NULL AND cover_path != '' THEN 2 ELSE 0 END,
                               audio_remote_path, clip_start_ms, clip_end_ms, cache_group_id, rev,
                               last_downloaded_at, last_tag_read_at, remote_missing
                        FROM cue_slices;
                    DROP TABLE cue_slices;
                    ALTER TABLE cue_slices_v10 RENAME TO cue_slices;
                    CREATE INDEX IF NOT EXISTS idx_cue_slices_cue ON cue_slices(cue_id);
                    "#,
                )?;
            } else if !cue_cols.is_empty() && !cue_cols.iter().any(|c| c == "cover_state") {
                // cue_slices table exists (v5+) but lacks cover_state and cover_path.
                conn.execute(
                    "ALTER TABLE cue_slices ADD COLUMN cover_state INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }

            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (10)",
                [],
            )?;
        }

        // ── v11 migration: transcode_presets table + 5 built-in presets ──────
        if current_ver < 11 {
            // The table is already created by the base DDL above (IF NOT EXISTS).
            // Just seed the 5 built-in presets if absent.
            let now = chrono::Utc::now().timestamp();
            conn.execute_batch(&format!(
                r#"
                INSERT OR IGNORE INTO transcode_presets
                    (id, label, container, video_codec, video_hw_preferred,
                     video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                     audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                     hls_segment_secs, remux_first, sort_order, is_builtin, updated_at)
                VALUES
                    ('passthrough',  'Direct / Pass-through',   'original', NULL,      0, NULL, NULL,    NULL,    NULL, 'copy', 0,      0, NULL, 4, 0, 0, 1, {now}),
                    ('dlna-compat',  'DLNA Compatible (default)','mpegts', 'h264', 1, 1280,  720,  2000000, 30,   'aac',  128000, 2,    44100, 4, 1, 1, 1, {now}),
                    ('balanced',     'Balanced',                 'mpegts', 'h264', 1, 1920, 1080, 4000000, 60,   'aac',  192000, 2,    48000, 4, 1, 2, 1, {now}),
                    ('high',         'High Quality',             'mpegts', 'h264', 1, 1920, 1080, 8000000, NULL, 'aac',  256000, 2,    48000, 4, 1, 3, 1, {now}),
                    ('audio-only',   'Audio Only',               'mpegts', NULL,   0, NULL, NULL,    NULL,    NULL, 'mp3',  320000, 2, 44100, 4, 0, 4, 1, {now});
                "#,
                now = now,
            ))?;
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (11)",
                [],
            )?;
        }

        // ── v12 migration: media_links table ─────────────────────────────────
        if current_ver < 12 {
            // Table + indexes already created by fresh-schema DDL; only needed
            // for existing DBs that started on v11.
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS media_links (
                    id          TEXT PRIMARY KEY,
                    account_id  TEXT NOT NULL,
                    remote_path TEXT NOT NULL,
                    kind        TEXT NOT NULL CHECK(kind IN ('direct','proxy')),
                    proxy_token TEXT,
                    ttl_secs    INTEGER NOT NULL,
                    expires_at  INTEGER NOT NULL,
                    revoked     INTEGER NOT NULL DEFAULT 0,
                    created_at  INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS media_links_proxy_token
                    ON media_links (proxy_token) WHERE proxy_token IS NOT NULL;
                CREATE INDEX IF NOT EXISTS media_links_expires
                    ON media_links (expires_at);
                "#,
            )?;
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (12)",
                [],
            )?;
        }

        // ── v13 migration: three-layer transcode presets ────────────────────
        //
        // v11 modelled a preset as one video codec + a hardware flag + a
        // "remux first" switch. v13 replaces that with the three explicit
        // layers (copy → hardware encoder → software encoder), the separate
        // audio copy switch, per-layer tiers and a real `updated_at` in the
        // model. There is also only one output format from here on (HLS /
        // MPEG-TS fragments), so the old `container` column is gone.
        //
        // Every DB — including a fresh install, whose base DDL still creates
        // the v11 shape above — runs through this same transform, so there is
        // exactly one schema authority.
        if current_ver < 13 {
            let now = chrono::Utc::now().timestamp();
            conn.execute_batch(&format!(
                r#"
                BEGIN;

                ALTER TABLE transcode_presets RENAME TO transcode_presets_v12;

                CREATE TABLE transcode_presets (
                    id                TEXT PRIMARY KEY,
                    label             TEXT NOT NULL,
                    -- ① copy layer: pass the source stream through when MPEG-TS
                    -- can carry it (highest priority)
                    video_copy        INTEGER NOT NULL DEFAULT 1,
                    audio_copy        INTEGER NOT NULL DEFAULT 1,
                    -- ② hardware (MediaCodec) encoder layer ('' = disabled)
                    hw_video_encoder  TEXT NOT NULL DEFAULT '',
                    hw_video_tier     TEXT NOT NULL DEFAULT 'balanced',
                    -- ③ software encoder fallback ('' = disabled)
                    sw_video_encoder  TEXT NOT NULL DEFAULT '',
                    sw_video_tier     TEXT NOT NULL DEFAULT 'balanced',
                    -- output envelope
                    video_max_w       INTEGER,
                    video_max_h       INTEGER,
                    video_max_bitrate INTEGER,        -- bits per second
                    video_fps_cap     INTEGER,
                    -- audio
                    audio_codec       TEXT NOT NULL DEFAULT 'aac',
                    audio_bitrate     INTEGER NOT NULL DEFAULT 128000,
                    audio_channels    INTEGER NOT NULL DEFAULT 2,
                    audio_sample_rate INTEGER,
                    -- hls
                    hls_segment_secs  INTEGER NOT NULL DEFAULT 4,
                    -- ui
                    sort_order        INTEGER NOT NULL DEFAULT 0,
                    is_builtin        INTEGER NOT NULL DEFAULT 0,
                    updated_at        INTEGER NOT NULL
                );

                -- Copy user-created rows only: the five old built-ins are
                -- dropped unconditionally, and so is any row that claims
                -- `is_builtin = 1` under another id (someone may have edited
                -- a built-in's id), so no duplicate built-ins survive.
                INSERT INTO transcode_presets
                    (id, label, video_copy, audio_copy,
                     hw_video_encoder, hw_video_tier, sw_video_encoder, sw_video_tier,
                     video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                     audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                     hls_segment_secs, sort_order, is_builtin, updated_at)
                SELECT
                    old.id,
                    old.label,
                    1,
                    CASE WHEN old.audio_codec = 'copy' THEN 1 ELSE 0 END,
                    CASE WHEN old.video_hw_preferred <> 0 THEN
                        CASE old.video_codec
                            WHEN 'h264'  THEN 'h264_mediacodec'
                            WHEN 'hevc'  THEN 'hevc_mediacodec'
                            WHEN 'mpeg4' THEN 'mpeg4_mediacodec'
                            ELSE ''
                        END
                    ELSE '' END,
                    'balanced',
                    CASE old.video_codec
                        WHEN 'h264'       THEN 'libx264'
                        WHEN 'hevc'       THEN 'libx264'
                        WHEN 'mpeg2video' THEN 'mpeg2video'
                        WHEN 'mpeg4'      THEN 'mpeg4'
                        ELSE ''
                    END,
                    'balanced',
                    old.video_max_w, old.video_max_h,
                    old.video_max_bitrate, old.video_fps_cap,
                    -- 'mp3' has no encoder in the new model and 'copy' is now
                    -- the separate audio_copy switch; both map to AAC.
                    CASE old.audio_codec
                        WHEN 'mp3'  THEN 'aac'
                        WHEN 'copy' THEN 'aac'
                        ELSE old.audio_codec
                    END,
                    old.audio_bitrate, old.audio_channels, old.audio_sample_rate,
                    old.hls_segment_secs, old.sort_order, 0, old.updated_at
                FROM transcode_presets_v12 AS old
                WHERE old.is_builtin = 0
                  AND old.id NOT IN ('passthrough', 'balanced', 'dlna-compat',
                                     'high', 'audio-only');

                -- Defensive net for the contract's "no video path" rule. Every
                -- migrated row has video_copy = 1, so this normally matches
                -- nothing.
                UPDATE transcode_presets
                   SET sw_video_encoder = 'libx264'
                 WHERE video_copy = 0
                   AND hw_video_encoder = ''
                   AND sw_video_encoder = '';

                DROP TABLE transcode_presets_v12;

                INSERT INTO transcode_presets
                    (id, label, video_copy, audio_copy,
                     hw_video_encoder, hw_video_tier, sw_video_encoder, sw_video_tier,
                     video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                     audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                     hls_segment_secs, sort_order, is_builtin, updated_at)
                VALUES
                    ('h264', 'H.264（兼容优先）', 1, 1,
                     'h264_mediacodec', 'balanced', 'libx264', 'balanced',
                     1920, 1080, 4000000, 60,
                     'aac', 128000, 2, 44100,
                     4, 0, 1, {now}),
                    ('hevc', 'H.265（更高压缩）', 1, 1,
                     'hevc_mediacodec', 'balanced', 'libx264', 'balanced',
                     1920, 1080, 3000000, 60,
                     'aac', 128000, 2, 44100,
                     4, 1, 1, {now});

                INSERT OR IGNORE INTO _schema_version (version) VALUES (13);

                COMMIT;
                "#,
                now = now,
            ))?;
        }

        // ── v14 migration: rate control + structured encoder options ─────────
        //
        // v14 deletes the hardware "tier" (it never affected the encoder), turns
        // the software tier into a real libx264 preset name, and adds the
        // rate-control mode, the CQ value and the two advanced AVOptions maps
        // (stored as JSON objects).
        //
        // Fresh installs run through v13 above and then this transform, so there
        // is exactly one schema authority.
        if current_ver < 14 {
            // Local shape of a v13 user row: the live `TranscodePreset` model no
            // longer carries the old copy flags, so the migration maps through
            // this intermediate struct instead.
            struct V14PresetRow {
                id: String,
                label: String,
                video_copy: bool,
                audio_copy: bool,
                hw_video_encoder: String,
                sw_video_encoder: String,
                sw_video_preset: String,
                video_max_w: Option<i64>,
                video_max_h: Option<i64>,
                video_max_bitrate: Option<i64>,
                video_fps_cap: Option<i64>,
                video_rate_control: String,
                video_quality: Option<u8>,
                audio_codec: String,
                audio_bitrate: u32,
                audio_channels: u8,
                audio_sample_rate: Option<i64>,
                hls_segment_secs: u32,
                sort_order: i64,
                is_builtin: bool,
                updated_at: i64,
            }

            let now = chrono::Utc::now().timestamp();
            conn.execute_batch(
                r#"
                BEGIN;

                ALTER TABLE transcode_presets RENAME TO transcode_presets_v13;

                CREATE TABLE transcode_presets (
                    id                 TEXT PRIMARY KEY,
                    label              TEXT NOT NULL,
                    -- ① copy layer: pass the source stream through when MPEG-TS
                    -- can carry it (highest priority)
                    video_copy         INTEGER NOT NULL DEFAULT 1,
                    audio_copy         INTEGER NOT NULL DEFAULT 1,
                    -- ② hardware (MediaCodec) encoder layer ('' = disabled)
                    hw_video_encoder   TEXT NOT NULL DEFAULT '',
                    hw_video_options   TEXT NOT NULL DEFAULT '{}',
                    -- ③ software encoder fallback ('' = disabled)
                    sw_video_encoder   TEXT NOT NULL DEFAULT '',
                    -- libx264 preset name; '' = the encoder has no preset ladder
                    -- (mpeg2video/mpeg4)
                    sw_video_preset    TEXT NOT NULL DEFAULT '',
                    sw_video_options   TEXT NOT NULL DEFAULT '{}',
                    -- output envelope
                    video_max_w        INTEGER,
                    video_max_h        INTEGER,
                    video_max_bitrate  INTEGER,        -- bits per second
                    video_fps_cap      INTEGER,
                    -- rate control
                    video_rate_control TEXT NOT NULL DEFAULT 'vbr',
                    video_quality      INTEGER,
                    -- audio
                    audio_codec        TEXT NOT NULL DEFAULT 'aac',
                    audio_bitrate      INTEGER NOT NULL DEFAULT 128000,
                    audio_channels     INTEGER NOT NULL DEFAULT 2,
                    audio_sample_rate  INTEGER,
                    -- hls
                    hls_segment_secs   INTEGER NOT NULL DEFAULT 4,
                    -- ui
                    sort_order         INTEGER NOT NULL DEFAULT 0,
                    is_builtin         INTEGER NOT NULL DEFAULT 0,
                    updated_at         INTEGER NOT NULL
                );
                "#,
            )?;

            // Copy user-created rows only: the old built-ins — including a row
            // that claims `is_builtin = 1` under an edited id — are dropped and
            // the two factory presets are re-seeded below. The v13-tier →
            // libx264-preset mapping is the Rust helper
            // `migrate_sw_video_preset` (unit-tested) rather than SQL.
            let mut migrated: Vec<V14PresetRow> = Vec::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT id, label, video_copy, audio_copy,
                            hw_video_encoder, sw_video_encoder, sw_video_tier,
                            video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                            audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                            hls_segment_secs, sort_order, updated_at
                       FROM transcode_presets_v13
                      WHERE is_builtin = 0
                        AND id NOT IN ('h264', 'hevc')",
                )?;
                let rows = stmt.query_map([], |row| {
                    let sw_video_encoder: String = row.get(5)?;
                    // The libx264 preset name only means something for libx264;
                    // mpeg2video/mpeg4 rows keep an empty preset ("no preset
                    // ladder") per the v14 contract.
                    let sw_video_preset = if sw_video_encoder == "libx264" {
                        migrate_sw_video_preset(&row.get::<_, String>(6)?).to_string()
                    } else {
                        String::new()
                    };
                    Ok(V14PresetRow {
                        id: row.get(0)?,
                        label: row.get(1)?,
                        video_copy: row.get::<_, i64>(2)? != 0,
                        audio_copy: row.get::<_, i64>(3)? != 0,
                        hw_video_encoder: row.get(4)?,
                        sw_video_encoder,
                        sw_video_preset,
                        video_max_w: row.get(7)?,
                        video_max_h: row.get(8)?,
                        video_max_bitrate: row.get(9)?,
                        video_fps_cap: row.get(10)?,
                        // v13 had no rate-control knob; `vbr` preserves the
                        // encoders' ABR behaviour.
                        video_rate_control: "vbr".to_string(),
                        video_quality: None,
                        audio_codec: row.get(11)?,
                        audio_bitrate: row.get::<_, i64>(12)? as u32,
                        audio_channels: row.get::<_, i64>(13)? as u8,
                        audio_sample_rate: row.get(14)?,
                        hls_segment_secs: row.get::<_, i64>(15)? as u32,
                        sort_order: row.get(16)?,
                        is_builtin: false,
                        updated_at: row.get(17)?,
                    })
                })?;
                for row in rows {
                    migrated.push(row?);
                }
            }

            // Defensive net for the "no video path" rule: a row that lost its
            // hardware flag in v13 and has no software encoder gets libx264 so
            // it stays usable, with the factory preset name.
            for preset in &mut migrated {
                if !preset.video_copy
                    && preset.hw_video_encoder.is_empty()
                    && preset.sw_video_encoder.is_empty()
                {
                    preset.sw_video_encoder = "libx264".to_string();
                    if preset.sw_video_preset.is_empty() {
                        preset.sw_video_preset = migrate_sw_video_preset("").to_string();
                    }
                }
            }

            for preset in &migrated {
                conn.execute(
                    "INSERT INTO transcode_presets
                     (id, label, video_copy, audio_copy,
                      hw_video_encoder, hw_video_options, sw_video_encoder, sw_video_preset,
                      sw_video_options, video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                      video_rate_control, video_quality,
                      audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                      hls_segment_secs, sort_order, is_builtin, updated_at)
                     VALUES (?1,?2,?3,?4, ?5,?6,?7,?8,?9, ?10,?11,?12,?13,
                             ?14,?15, ?16,?17,?18,?19, ?20,?21,?22,?23)",
                    params![
                        &preset.id,
                        &preset.label,
                        preset.video_copy as i64,
                        preset.audio_copy as i64,
                        &preset.hw_video_encoder,
                        "{}",
                        &preset.sw_video_encoder,
                        &preset.sw_video_preset,
                        "{}",
                        preset.video_max_w,
                        preset.video_max_h,
                        preset.video_max_bitrate,
                        preset.video_fps_cap,
                        &preset.video_rate_control,
                        preset.video_quality.map(i64::from),
                        &preset.audio_codec,
                        preset.audio_bitrate as i64,
                        preset.audio_channels as i64,
                        preset.audio_sample_rate,
                        preset.hls_segment_secs as i64,
                        preset.sort_order,
                        preset.is_builtin as i64,
                        preset.updated_at,
                    ],
                )?;
            }

            conn.execute_batch(&format!(
                r#"
                DROP TABLE transcode_presets_v13;

                INSERT INTO transcode_presets
                    (id, label, video_copy, audio_copy,
                     hw_video_encoder, hw_video_options, sw_video_encoder, sw_video_preset,
                     sw_video_options, video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                     video_rate_control, video_quality,
                     audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                     hls_segment_secs, sort_order, is_builtin, updated_at)
                VALUES
                    ('h264', 'H.264（兼容优先）', 1, 1,
                     'h264_mediacodec', '{{}}', 'libx264', 'veryfast', '{{}}',
                     1920, 1080, 4000000, 60,
                     'vbr', NULL,
                     'aac', 128000, 2, 44100,
                     4, 0, 1, {now}),
                    ('hevc', 'H.265（更高压缩）', 1, 1,
                     'hevc_mediacodec', '{{}}', 'libx264', 'veryfast', '{{}}',
                     1920, 1080, 3000000, 60,
                     'vbr', NULL,
                     'aac', 128000, 2, 44100,
                     4, 1, 1, {now});

                INSERT OR IGNORE INTO _schema_version (version) VALUES (14);

                COMMIT;
                "#,
                now = now,
            ))?;
        }

        // ── v15 migration: drop the advanced encoder options ────────────────
        //
        // The preset editor lost its free-form key=value rows; the encoder
        // options are now a fixed internal invariant (see `wdmm-ffmpeg`'s
        // `plan.rs`), so the two JSON TEXT columns are gone. Single
        // transaction: rename the v14 table, create the 21-column shape, copy
        // every column except the two options (old built-ins are dropped and
        // re-seeded below), drop the old table, re-insert the factory presets.
        if current_ver < 15 {
            let now = chrono::Utc::now().timestamp();
            conn.execute_batch(&format!(
                r#"
                BEGIN;

                ALTER TABLE transcode_presets RENAME TO transcode_presets_v14;

                CREATE TABLE transcode_presets (
                    id                 TEXT PRIMARY KEY,
                    label              TEXT NOT NULL,
                    -- ① copy layer: pass the source stream through when MPEG-TS
                    -- can carry it (highest priority)
                    video_copy         INTEGER NOT NULL DEFAULT 1,
                    audio_copy         INTEGER NOT NULL DEFAULT 1,
                    -- ② hardware (MediaCodec) encoder layer ('' = disabled)
                    hw_video_encoder   TEXT NOT NULL DEFAULT '',
                    -- ③ software encoder fallback ('' = disabled)
                    sw_video_encoder   TEXT NOT NULL DEFAULT '',
                    -- libx264 preset name; '' = the encoder has no preset ladder
                    -- (mpeg2video/mpeg4)
                    sw_video_preset    TEXT NOT NULL DEFAULT '',
                    -- output envelope
                    video_max_w        INTEGER,
                    video_max_h        INTEGER,
                    video_max_bitrate  INTEGER,        -- bits per second
                    video_fps_cap      INTEGER,
                    -- rate control
                    video_rate_control TEXT NOT NULL DEFAULT 'vbr',
                    video_quality      INTEGER,
                    -- audio
                    audio_codec        TEXT NOT NULL DEFAULT 'aac',
                    audio_bitrate      INTEGER NOT NULL DEFAULT 128000,
                    audio_channels     INTEGER NOT NULL DEFAULT 2,
                    audio_sample_rate  INTEGER,
                    -- hls
                    hls_segment_secs   INTEGER NOT NULL DEFAULT 4,
                    -- ui
                    sort_order         INTEGER NOT NULL DEFAULT 0,
                    is_builtin         INTEGER NOT NULL DEFAULT 0,
                    updated_at         INTEGER NOT NULL
                );

                INSERT INTO transcode_presets
                    (id, label, video_copy, audio_copy,
                     hw_video_encoder, sw_video_encoder, sw_video_preset,
                     video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                     video_rate_control, video_quality,
                     audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                     hls_segment_secs, sort_order, is_builtin, updated_at)
                SELECT id, label, video_copy, audio_copy,
                       hw_video_encoder, sw_video_encoder, sw_video_preset,
                       video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                       video_rate_control, video_quality,
                       audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                       hls_segment_secs, sort_order, is_builtin, updated_at
                  FROM transcode_presets_v14
                 WHERE is_builtin = 0
                   AND id NOT IN ('h264', 'hevc');

                DROP TABLE transcode_presets_v14;

                INSERT INTO transcode_presets
                    (id, label, video_copy, audio_copy,
                     hw_video_encoder, sw_video_encoder, sw_video_preset,
                     video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                     video_rate_control, video_quality,
                     audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                     hls_segment_secs, sort_order, is_builtin, updated_at)
                VALUES
                    ('h264', 'H.264（兼容优先）', 1, 1,
                     'h264_mediacodec', 'libx264', 'veryfast',
                     1920, 1080, 4000000, 60,
                     'vbr', NULL,
                     'aac', 128000, 2, 44100,
                     4, 0, 1, {now}),
                    ('hevc', 'H.265（更高压缩）', 1, 1,
                     'hevc_mediacodec', 'libx264', 'veryfast',
                     1920, 1080, 3000000, 60,
                     'vbr', NULL,
                     'aac', 128000, 2, 44100,
                     4, 1, 1, {now});

                INSERT OR IGNORE INTO _schema_version (version) VALUES (15);

                COMMIT;
                "#,
                now = now,
            ))?;
        }

        // ── v16 migration: copy flags become remux modes ─────────────────────
        //
        // `video_copy`/`audio_copy` (boolean, "copy whenever possible") become
        // `video_remux`/`audio_remux` with three modes (`off`/`strict`/`on`).
        // A row that used to copy maps to `on`; a row that did not maps to
        // `off`, which keeps yesterday's behaviour exactly (contract
        // `remux-modes.md` §5). Single transaction, same shape as v15: rename,
        // create, copy only user rows, drop, re-seed the factory presets.
        if current_ver < 16 {
            let now = chrono::Utc::now().timestamp();
            conn.execute_batch(&format!(
                r#"
                BEGIN;

                ALTER TABLE transcode_presets RENAME TO transcode_presets_v15;

                CREATE TABLE transcode_presets (
                    id                 TEXT PRIMARY KEY,
                    label              TEXT NOT NULL,
                    -- ① remux layer: 'off' | 'strict' | 'on' (independent for
                    -- video and audio; see contract `remux-modes.md`)
                    video_remux        TEXT NOT NULL DEFAULT 'on',
                    audio_remux        TEXT NOT NULL DEFAULT 'on',
                    -- ② hardware (MediaCodec) encoder layer ('' = disabled)
                    hw_video_encoder   TEXT NOT NULL DEFAULT '',
                    -- ③ software encoder fallback ('' = disabled)
                    sw_video_encoder   TEXT NOT NULL DEFAULT '',
                    -- libx264 preset name; '' = the encoder has no preset ladder
                    -- (mpeg2video/mpeg4)
                    sw_video_preset    TEXT NOT NULL DEFAULT '',
                    -- output envelope
                    video_max_w        INTEGER,
                    video_max_h        INTEGER,
                    video_max_bitrate  INTEGER,        -- bits per second
                    video_fps_cap      INTEGER,
                    -- rate control
                    video_rate_control TEXT NOT NULL DEFAULT 'vbr',
                    video_quality      INTEGER,
                    -- audio
                    audio_codec        TEXT NOT NULL DEFAULT 'aac',
                    audio_bitrate      INTEGER NOT NULL DEFAULT 128000,
                    audio_channels     INTEGER NOT NULL DEFAULT 2,
                    audio_sample_rate  INTEGER,
                    -- hls
                    hls_segment_secs   INTEGER NOT NULL DEFAULT 4,
                    -- ui
                    sort_order         INTEGER NOT NULL DEFAULT 0,
                    is_builtin         INTEGER NOT NULL DEFAULT 0,
                    updated_at         INTEGER NOT NULL
                );

                INSERT INTO transcode_presets
                    (id, label, video_remux, audio_remux,
                     hw_video_encoder, sw_video_encoder, sw_video_preset,
                     video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                     video_rate_control, video_quality,
                     audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                     hls_segment_secs, sort_order, is_builtin, updated_at)
                SELECT id, label,
                       CASE WHEN video_copy <> 0 THEN 'on' ELSE 'off' END,
                       CASE WHEN audio_copy <> 0 THEN 'on' ELSE 'off' END,
                       hw_video_encoder, sw_video_encoder, sw_video_preset,
                       video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                       video_rate_control, video_quality,
                       audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                       hls_segment_secs, sort_order, is_builtin, updated_at
                  FROM transcode_presets_v15
                 WHERE is_builtin = 0
                   AND id NOT IN ('h264', 'hevc');

                DROP TABLE transcode_presets_v15;

                INSERT INTO transcode_presets
                    (id, label, video_remux, audio_remux,
                     hw_video_encoder, sw_video_encoder, sw_video_preset,
                     video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                     video_rate_control, video_quality,
                     audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                     hls_segment_secs, sort_order, is_builtin, updated_at)
                VALUES
                    ('h264', 'H.264（兼容优先）', 'on', 'on',
                     'h264_mediacodec', 'libx264', 'veryfast',
                     1920, 1080, 4000000, 60,
                     'vbr', NULL,
                     'aac', 128000, 2, 44100,
                     4, 0, 1, {now}),
                    ('hevc', 'H.265（更高压缩）', 'on', 'on',
                     'hevc_mediacodec', 'libx264', 'veryfast',
                     1920, 1080, 3000000, 60,
                     'vbr', NULL,
                     'aac', 128000, 2, 44100,
                     4, 1, 1, {now});

                INSERT OR IGNORE INTO _schema_version (version) VALUES (16);

                COMMIT;
                "#,
                now = now,
            ))?;
        }

        // ── v17 migration: durable queue + cache access index ────────────────
        //
        // The queue state machine moved out of Dart and into `wdmm-queue`; the
        // old `queue_tasks` stub only ever held Dart-shaped columns and the live
        // rows were in Dart's KV store (`queue_task_*`), which is discarded by
        // user decision (contract `queue-in-rust.md` §3). The cache access index
        // replaces Dart's separate `cache_index.db`:
        //
        //   * `cache_entries` — one row per cache file, `accessed_at` drives LRU
        //     eviction/expiry, `size` removes a stat() per candidate;
        //   * `cache_groups`  — `(group_id, path)` membership for CUE albums.
        //
        // Both cache tables are best-effort bookkeeping (rebuildable), so they
        // are recreated here instead of migrated. The legacy KV keys are purged
        // in the same transaction so a restart can never replay stale Dart rows.
        if current_ver < 17 {
            conn.execute_batch(
                r#"
                BEGIN;

                DROP TABLE IF EXISTS queue_tasks;
                DROP TABLE IF EXISTS queue_batches;

                CREATE TABLE queue_tasks (
                    id              TEXT PRIMARY KEY,
                    kind            TEXT NOT NULL,
                    status          TEXT NOT NULL,
                    source_name     TEXT NOT NULL,
                    remote_path     TEXT NOT NULL,
                    file_name       TEXT NOT NULL,
                    account_id      TEXT NOT NULL,
                    created_at      INTEGER NOT NULL,
                    updated_at      INTEGER NOT NULL,
                    local_path      TEXT,
                    local_uri       TEXT,
                    error_message   TEXT,
                    progress        REAL NOT NULL DEFAULT 0,
                    progress_mode   TEXT NOT NULL,
                    bytes_total     INTEGER,
                    bytes_done      INTEGER NOT NULL DEFAULT 0,
                    units_total     INTEGER,
                    units_done      INTEGER NOT NULL DEFAULT 0,
                    attempts        INTEGER NOT NULL DEFAULT 0,
                    attempts_cap    INTEGER,
                    next_retry_at   INTEGER,
                    batch_id        TEXT NOT NULL,
                    cache_group_id  TEXT,
                    target          TEXT NOT NULL,
                    priority        INTEGER NOT NULL DEFAULT 0,
                    payload_path    TEXT,
                    result_json     TEXT,
                    remote_size     INTEGER,
                    remote_modified INTEGER
                );

                CREATE INDEX queue_tasks_batch
                    ON queue_tasks (batch_id);
                CREATE INDEX queue_tasks_status
                    ON queue_tasks (status, priority DESC, created_at ASC);
                -- One in-flight row per logical task (mirrors the queue's dedupe key).
                CREATE UNIQUE INDEX queue_tasks_dedupe
                    ON queue_tasks (account_id, remote_path, kind, target)
                    WHERE status NOT IN ('completed', 'partial', 'failed', 'cancelled');

                CREATE TABLE queue_batches (
                    id             TEXT PRIMARY KEY,
                    kind           TEXT NOT NULL,
                    origin         TEXT NOT NULL,
                    silent         INTEGER NOT NULL DEFAULT 0,
                    expected_total INTEGER,
                    created_at     INTEGER NOT NULL,
                    closed_at      INTEGER,
                    label          TEXT
                );

                -- The old library-side `cache_groups` (members BLOB from the
                -- sqflite era) cannot be mapped to paths without the cache path
                -- rules (they live in `wdmm-jobs`); membership is rebuilt when
                -- the CUE album is cached again.
                DROP TABLE IF EXISTS cache_entries;
                DROP TABLE IF EXISTS cache_groups;

                CREATE TABLE cache_entries (
                    path        TEXT PRIMARY KEY,
                    kind        TEXT NOT NULL,
                    size        INTEGER NOT NULL,
                    accessed_at INTEGER NOT NULL,
                    created_at  INTEGER NOT NULL,
                    account_id  TEXT,
                    remote_path TEXT
                );

                CREATE INDEX cache_entries_kind
                    ON cache_entries (kind);
                CREATE INDEX cache_entries_accessed
                    ON cache_entries (accessed_at);

                CREATE TABLE cache_groups (
                    group_id TEXT NOT NULL,
                    path     TEXT NOT NULL,
                    PRIMARY KEY (group_id, path)
                );

                -- One-shot purge of the Dart queue snapshot (ids index + rows).
                DELETE FROM kv_store
                 WHERE substr(key, 1, 11) = 'queue_task_'
                    OR substr(key, 1, 12) = 'queue_batch_';

                INSERT OR IGNORE INTO _schema_version (version) VALUES (17);

                COMMIT;
                "#,
            )?;
        }

        // ── v18 migration: per-row `synced_rev` + HLC revision clock ──────────
        // `synced_rev` is the local row's `rev` as last confirmed on the remote.
        // The sync engines use it to tell "dirty, must push" from "clean, so a
        // missing remote row means deleted remotely". It never goes over the
        // wire and never appears in the shard payloads.
        if current_ver < 18 {
            conn.execute_batch("BEGIN;")?;
            // `ALTER TABLE ... ADD COLUMN` has no `IF NOT EXISTS`; ignore
            // "duplicate column name" so a half-migrated DB converges instead of
            // refusing to open.
            for statement in [
                "ALTER TABLE tracks ADD COLUMN synced_rev INTEGER NOT NULL DEFAULT 0;",
                "ALTER TABLE mangas ADD COLUMN synced_rev INTEGER NOT NULL DEFAULT 0;",
                "ALTER TABLE playlists ADD COLUMN synced_rev INTEGER NOT NULL DEFAULT 0;",
            ] {
                if let Err(error) = conn.execute_batch(statement) {
                    if !error.to_string().contains("duplicate column name") {
                        let _ = conn.execute_batch("ROLLBACK;");
                        return Err(StorageError::from(error));
                    }
                }
            }
            conn.execute_batch(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (18); COMMIT;",
            )?;
        }

        if current_ver < 19 {
            // Playlist deletions must outlive the playlist document: without a
            // tombstone a peer that still has the row simply republishes it and
            // the playlist comes back on every sync.
            conn.execute_batch(
                "BEGIN;
                 CREATE TABLE IF NOT EXISTS deleted_playlists (
                     id         TEXT PRIMARY KEY,
                     deleted_at TEXT NOT NULL,
                     pushed     INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT OR IGNORE INTO _schema_version (version) VALUES (19);
                 COMMIT;",
            )?;
        }

        if current_ver < 20 {
            // Same reason as `deleted_playlists`: a peer that still holds the
            // account row republishes it, so a deletion only sticks when it is
            // recorded as a tombstone and carried on the wire.
            conn.execute_batch(
                "BEGIN;
                 CREATE TABLE IF NOT EXISTS deleted_accounts (
                     id         TEXT PRIMARY KEY,
                     deleted_at INTEGER NOT NULL,
                     pushed     INTEGER NOT NULL DEFAULT 0
                 );
                 INSERT OR IGNORE INTO _schema_version (version) VALUES (20);
                 COMMIT;",
            )?;
        }

        if current_ver < 21 {
            // Playlist entries need two display fields and, more importantly, a
            // tombstone of their own (v21). A whole-playlist tombstone cannot
            // express "this album was split across playlists and one track was
            // removed"; without per-entry tombstones a peer that still has the
            // entry republishes it on the next sync.
            conn.execute_batch("BEGIN;")?;
            // `ALTER TABLE ... ADD COLUMN` has no `IF NOT EXISTS`; ignore
            // "duplicate column name" so a half-migrated DB converges.
            for statement in [
                "ALTER TABLE playlist_entries ADD COLUMN cue_track_index INTEGER;",
                "ALTER TABLE playlist_entries ADD COLUMN remote_missing INTEGER NOT NULL DEFAULT 0;",
            ] {
                if let Err(error) = conn.execute_batch(statement) {
                    if !error.to_string().contains("duplicate column name") {
                        let _ = conn.execute_batch("ROLLBACK;");
                        return Err(StorageError::from(error));
                    }
                }
            }
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS deleted_playlist_entries (
                     playlist_id    TEXT NOT NULL,
                     entry_identity TEXT NOT NULL,
                     deleted_at     TEXT NOT NULL,
                     pushed         INTEGER NOT NULL DEFAULT 0,
                     PRIMARY KEY (playlist_id, entry_identity)
                 );
                 INSERT OR IGNORE INTO _schema_version (version) VALUES (21);
                 COMMIT;",
            )?;
        }

        if current_ver < 22 {
            // The file-source name is the only binding (see `source_binding`):
            // unique case-folded account names, and rows an older restore bound
            // to account UUIDs / legacy path-only ids are rebound and rehashed.
            source_binding::migrate_name_binding(&conn)?;
            conn.execute(
                "INSERT OR IGNORE INTO _schema_version (version) VALUES (22)",
                [],
            )?;
        }

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn schema_version(&self) -> StorageResult<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(
            conn.query_row("SELECT MAX(version) FROM _schema_version", [], |row| {
                row.get(0)
            })?,
        )
    }

    // ── Tracks ────────────────────────────────────────────────────────────────

    /// Upsert a track (insert or replace all columns).
    pub fn upsert_track(&self, track: &LibraryTrack) -> StorageResult<()> {
        // Derive artist_id and album_id from text fields if present
        let (artist_id, album_id) = self.ensure_aggregates_for_track(track)?;

        // `INSERT OR REPLACE` rewrites every column; `synced_rev` is local
        // bookkeeping and must survive a local edit, otherwise the row would
        // look "never synced" and be re-pushed on every sync.
        let synced_rev = self.track_synced_rev(&track.id)?;

        let now = Utc::now().timestamp();
        let modified_ts = track.modified.map(|dt| dt.timestamp());
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO tracks
             (id, title, artist, remote_path, account_id, size, modified, created_at,
              album_id, artist_id, duration_ms, genre, track_number, disc_number, year, mime_type,
              album, album_artist, rev, cover_state, synced_rev)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8, ?9,?10,?11,?12,?13,?14,?15,?16, ?17,?18,?19,?20,?21)",
            params![
                &track.id,
                &track.title,
                &track.artist,
                &track.remote_path,
                &track.account_id,
                track.size as i64,
                modified_ts,
                now,
                &album_id,
                &artist_id,
                track.duration_ms,
                &track.genre,
                &track.track_number,
                &track.disc_number,
                &track.year,
                &track.mime_type,
                &track.album,
                &track.album_artist,
                track.rev,
                track.cover_state,
                synced_rev,
            ],
        )?;
        drop(conn);
        self.fts_upsert_track(track)?;
        Ok(())
    }

    /// Upsert FTS row for a track (delete old row by track_id, insert new).
    fn fts_upsert_track(&self, track: &LibraryTrack) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        // Delete old FTS entry if exists
        conn.execute(
            "DELETE FROM tracks_fts WHERE track_id = ?1",
            params![&track.id],
        )?;
        // Insert new FTS entry
        conn.execute(
            "INSERT INTO tracks_fts (title, artist, album, album_artist, track_id)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                &track.title,
                &track.artist.as_deref().unwrap_or(""),
                &track.album.as_deref().unwrap_or(""),
                &track.album_artist.as_deref().unwrap_or(""),
                &track.id,
            ],
        )?;
        Ok(())
    }

    /// Delete FTS row for a track.
    fn fts_delete_track(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM tracks_fts WHERE track_id = ?1", params![id])?;
        Ok(())
    }

    /// Rebuild FTS index from all tracks.
    pub fn rebuild_fts_from_tracks(&self) -> StorageResult<()> {
        {
            let conn = self.conn.lock().unwrap();
            conn.execute("DELETE FROM tracks_fts", [])?;
        }
        let tracks = self.list_tracks()?;
        for track in tracks {
            self.fts_upsert_track(&track)?;
        }
        Ok(())
    }

    /// Backward-compat alias.
    pub fn insert_track(&self, track: &LibraryTrack) -> StorageResult<()> {
        self.upsert_track(track)
    }

    pub fn get_track(&self, id: &str) -> StorageResult<Option<LibraryTrack>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, artist, remote_path, account_id, size, modified,
                    album_id, artist_id, duration_ms, genre, track_number, disc_number, year, mime_type,
                    album, album_artist, rev, cover_state
             FROM tracks WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_track(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn delete_track(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM tracks WHERE id = ?1", params![id])?;
        drop(conn);
        self.fts_delete_track(id)?;
        self.prune_orphan_aggregates()?;
        Ok(())
    }

    /// Search tracks by title, artist, album, or album_artist using FTS5.
    /// Falls back to LIKE search on empty query or FTS error.
    pub fn search_tracks(&self, query: &str) -> StorageResult<Vec<LibraryTrack>> {
        // Empty query returns empty results (matching previous LIKE behavior with empty pattern)
        if query.trim().is_empty() {
            return Ok(vec![]);
        }

        // For single-token short queries, use LIKE for substring matching.
        // FTS5 only matches token prefixes, so "day" matches "Daydream" but not "Yesterday".
        // Multi-token queries use FTS for better performance.
        let tokens: Vec<_> = query.split_whitespace().collect();
        if tokens.len() == 1 && tokens[0].len() <= 4 {
            // Short single-token query: use LIKE for substring matching
            return self.search_tracks_like(query);
        }

        // Try FTS5 search first for multi-token or longer queries
        match self.search_tracks_fts(query) {
            Ok(tracks) if !tracks.is_empty() => Ok(tracks),
            _ => {
                // Fallback to LIKE search if FTS returns no results or errors
                self.search_tracks_like(query)
            }
        }
    }

    /// FTS5 search helper. Sanitizes query for FTS MATCH syntax.
    fn search_tracks_fts(&self, query: &str) -> StorageResult<Vec<LibraryTrack>> {
        // For FTS5 to match substrings (like "day" in "Yesterday"), we need to use
        // a more permissive approach. FTS5 matches tokens, so "day*" matches "daydream"
        // but not "Yesterday" (where "day" is mid-word).
        //
        // Strategy: use AND to match all tokens as prefixes anywhere in the indexed text.
        // Split query into tokens and create: token1* AND token2* AND ...
        let tokens: Vec<_> = query.split_whitespace().collect();
        if tokens.is_empty() {
            return Ok(vec![]);
        }

        // Build FTS query: each token as prefix match, AND'd together for multi-token queries
        let fts_query = tokens
            .iter()
            .map(|token| {
                let escaped = token.replace('"', "\"\"");
                format!("\"{}\"*", escaped)
            })
            .collect::<Vec<_>>()
            .join(" AND ");

        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT t.id, t.title, t.artist, t.remote_path, t.account_id, t.size, t.modified,
                    t.album_id, t.artist_id, t.duration_ms, t.genre, t.track_number, t.disc_number, t.year, t.mime_type,
                    t.album, t.album_artist, t.rev, t.cover_state
             FROM tracks_fts fts
             JOIN tracks t ON fts.track_id = t.id
             WHERE tracks_fts MATCH ?1
             ORDER BY rank, t.title COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![fts_query], row_to_track)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    /// LIKE-based search fallback (previous implementation).
    fn search_tracks_like(&self, query: &str) -> StorageResult<Vec<LibraryTrack>> {
        let conn = self.conn.lock().unwrap();
        let pattern = format!("%{}%", query.replace('%', "\\%").replace('_', "\\_"));
        let mut stmt = conn.prepare(
            "SELECT id, title, artist, remote_path, account_id, size, modified,
                    album_id, artist_id, duration_ms, genre, track_number, disc_number, year, mime_type,
                    album, album_artist, rev, cover_state
             FROM tracks
             WHERE title LIKE ?1 ESCAPE '\\'
                OR artist LIKE ?1 ESCAPE '\\'
                OR album LIKE ?1 ESCAPE '\\'
                OR album_artist LIKE ?1 ESCAPE '\\'
             ORDER BY title COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![pattern], row_to_track)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    // ── Accounts ──────────────────────────────────────────────────────────────

    pub fn insert_account(&self, account: &CloudAccount) -> StorageResult<()> {
        self.insert_account_at(account, Utc::now().timestamp())
    }

    /// Insert or replace an account with an explicit change clock.
    ///
    /// Adopting a peer record must keep the peer's `engine_updated_at`, or the
    /// very next sync would read the row as a fresh local edit and push it
    /// back.
    ///
    /// The name is the account's identity across devices: a row whose
    /// case-folded name ([`account_name_key`]) already belongs to another id is
    /// rejected with `err.accountNameTaken` instead of silently replacing it.
    pub fn insert_account_at(&self, account: &CloudAccount, updated_at: i64) -> StorageResult<()> {
        let name_key = account_name_key(&account.display_name);
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN;")?;
        let result = (|| -> StorageResult<()> {
            let clash: Option<String> = conn
                .query_row(
                    "SELECT id FROM accounts WHERE name_key = ?1 AND id <> ?2",
                    params![name_key, &account.id],
                    |row| row.get(0),
                )
                .optional()?;
            if clash.is_some() {
                return Err(StorageError::Validation("err.accountNameTaken".to_string()));
            }
            conn.execute(
                "INSERT INTO accounts (id, provider_type, display_name, base_url, credentials_encrypted, created_at, updated_at, name_key)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                     provider_type = excluded.provider_type,
                     display_name = excluded.display_name,
                     base_url = excluded.base_url,
                     credentials_encrypted = excluded.credentials_encrypted,
                     updated_at = excluded.updated_at,
                     name_key = excluded.name_key",
                params![
                    &account.id,
                    &account.provider_type,
                    &account.display_name,
                    &account.base_url,
                    &account.credentials_encrypted,
                    updated_at,
                    updated_at,
                    name_key,
                ],
            )?;
            // A live row supersedes a deletion tombstone, exactly like
            // `upsert_playlist`.
            conn.execute(
                "DELETE FROM deleted_accounts WHERE id = ?1",
                params![&account.id],
            )?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT;")?;
                Ok(())
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(error)
            }
        }
    }

    pub fn get_account(&self, id: &str) -> StorageResult<Option<CloudAccount>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, provider_type, display_name, base_url, credentials_encrypted FROM accounts WHERE id = ?1",
        )?;

        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(CloudAccount {
                id: row.get(0)?,
                provider_type: row.get(1)?,
                display_name: row.get(2)?,
                base_url: row.get(3)?,
                credentials_encrypted: row.get(4)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn list_accounts(&self) -> StorageResult<Vec<CloudAccount>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, provider_type, display_name, base_url, credentials_encrypted FROM accounts",
        )?;

        let rows = stmt.query_map([], |row| {
            Ok(CloudAccount {
                id: row.get(0)?,
                provider_type: row.get(1)?,
                display_name: row.get(2)?,
                base_url: row.get(3)?,
                credentials_encrypted: row.get(4)?,
            })
        })?;

        let mut accounts = Vec::new();
        for account in rows {
            accounts.push(account?);
        }
        Ok(accounts)
    }

    pub fn delete_account(&self, id: &str) -> StorageResult<()> {
        let now = Utc::now().timestamp();
        let conn = self.conn.lock().unwrap();
        conn.execute_batch("BEGIN;")?;
        let result = (|| -> StorageResult<()> {
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM accounts WHERE id = ?1)",
                params![id],
                |row| row.get(0),
            )?;
            if exists {
                conn.execute(
                    "INSERT OR REPLACE INTO deleted_accounts (id, deleted_at, pushed)
                     VALUES (?1, ?2, 0)",
                    params![id, now],
                )?;
            }
            conn.execute("DELETE FROM accounts WHERE id = ?1", params![id])?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                conn.execute_batch("COMMIT;")?;
                Ok(())
            }
            Err(error) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(error)
            }
        }
    }

    /// Remove an account because a peer deleted it: no local tombstone, the
    /// remote one is authoritative and already published.
    pub fn delete_account_quietly(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM accounts WHERE id = ?1", params![id])?;
        Ok(())
    }

    /// Epoch seconds of the account's last local write (`0` when missing).
    ///
    /// The credential sync engine uses this as its change clock: a row whose
    /// `updated_at` is newer than the last synced marker is a pending local
    /// edit, an older one is clean.
    pub fn account_updated_at(&self, id: &str) -> StorageResult<i64> {
        let conn = self.conn.lock().unwrap();
        let stamp: Option<i64> = conn
            .query_row(
                "SELECT updated_at FROM accounts WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(stamp.unwrap_or(0))
    }

    /// Every account's local change clock (see [`Self::account_updated_at`]).
    pub fn list_account_updated_at(&self) -> StorageResult<HashMap<String, i64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, updated_at FROM accounts")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut clocks = HashMap::new();
        for row in rows {
            let (id, stamp) = row?;
            clocks.insert(id, stamp);
        }
        Ok(clocks)
    }

    /// Every account tombstone as `(id, deleted_at epoch seconds)`.
    pub fn list_deleted_accounts(&self) -> StorageResult<Vec<(String, i64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, deleted_at FROM deleted_accounts")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut tombs = Vec::new();
        for row in rows {
            tombs.push(row?);
        }
        Ok(tombs)
    }

    pub fn list_unpushed_deleted_accounts(&self) -> StorageResult<Vec<(String, i64)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id, deleted_at FROM deleted_accounts WHERE pushed = 0")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut tombs = Vec::new();
        for row in rows {
            tombs.push(row?);
        }
        Ok(tombs)
    }

    pub fn mark_deleted_accounts_pushed(&self, ids: &[String]) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("UPDATE deleted_accounts SET pushed = 1 WHERE id = ?1")?;
        for id in ids {
            stmt.execute(params![id])?;
        }
        Ok(())
    }

    /// Drop published tombstones older than `cutoff` (epoch seconds).
    pub fn purge_deleted_accounts_before(&self, cutoff: i64) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "DELETE FROM deleted_accounts WHERE pushed = 1 AND deleted_at < ?1",
            params![cutoff],
        )?;
        Ok(changed)
    }

    /// Patch the stored credentials for an account in-place (token refresh).
    /// Only updates `credentials_encrypted` and `updated_at`; leaves all other
    /// fields (provider_type, display_name, base_url, etc.) unchanged.
    pub fn update_account_credentials(
        &self,
        id: &str,
        credentials_encrypted: &[u8],
    ) -> StorageResult<()> {
        let now = Utc::now().timestamp();
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE accounts SET credentials_encrypted = ?1, updated_at = ?2 WHERE id = ?3",
            params![credentials_encrypted, now, id],
        )?;
        Ok(())
    }

    // ── Tracks listing ─────────────────────────────────────────────────────────

    pub fn list_tracks(&self) -> StorageResult<Vec<LibraryTrack>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, artist, remote_path, account_id, size, modified,
                    album_id, artist_id, duration_ms, genre, track_number, disc_number, year, mime_type,
                    album, album_artist, rev, cover_state
             FROM tracks ORDER BY title COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], row_to_track)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    /// Library UI / FFI projection: physical tracks plus CUE virtual slices.
    ///
    /// When a file has cue slices, those slices are listed and the uncut
    /// container row is omitted. `list_tracks` itself stays the physical
    /// `tracks` table (sync / ingest counts).
    pub fn list_library_items(&self) -> StorageResult<Vec<LibraryListItem>> {
        let tracks = self.list_tracks()?;
        let slices = self.list_cue_slices()?;
        let albums = self.list_cue_albums()?;
        Ok(merge_library_items(tracks, slices, albums))
    }

    /// Search the library projection (physical tracks + CUE slices) by
    /// case-insensitive substring on title, artist, album, or album artist.
    pub fn search_library_items(&self, query: &str) -> StorageResult<Vec<LibraryListItem>> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(vec![]);
        }
        let slices = self.list_cue_slices()?;
        let albums = self.list_cue_albums()?;
        let needle = q.to_lowercase();
        let mut items: Vec<LibraryListItem> = self
            .search_tracks(q)?
            .into_iter()
            .filter(|t| !is_sliced_parent(t, &slices))
            .map(|t| LibraryListItem::from_track(&t))
            .collect();
        let existing: std::collections::HashSet<String> =
            items.iter().map(|item| item.id.clone()).collect();
        for slice in &slices {
            let cue_path = cue_remote_path_for(&albums, &slice.cue_id);
            let item = LibraryListItem::from_slice(slice, cue_path);
            if !existing.contains(&item.id) && library_item_matches(&item, &needle) {
                items.push(item);
            }
        }
        items.sort_by_key(|a| a.title.to_lowercase());
        Ok(items)
    }

    /// Fetch one library projection row by id (`tracks.id` or `cue_slices.music_id`).
    /// Hidden parent files that have cue slices are not returned.
    pub fn get_library_item(&self, id: &str) -> StorageResult<Option<LibraryListItem>> {
        let slices = self.list_cue_slices()?;
        if let Some(slice) = slices.iter().find(|s| s.music_id == id) {
            let albums = self.list_cue_albums()?;
            let cue_path = cue_remote_path_for(&albums, &slice.cue_id);
            return Ok(Some(LibraryListItem::from_slice(slice, cue_path)));
        }
        match self.get_track(id)? {
            Some(track) if !is_sliced_parent(&track, &slices) => {
                Ok(Some(LibraryListItem::from_track(&track)))
            }
            _ => Ok(None),
        }
    }

    // ── Album/Artist aggregation (schema v7) ────────────────────────────────────

    /// Generate stable artist ID from normalized name (SHA-1 hex prefixed with "art-").
    fn artist_id_from_name(name: &str) -> String {
        use sha1::{Digest, Sha1};
        let normalized = name.trim().to_lowercase();
        let hash = Sha1::digest(normalized.as_bytes());
        format!("art-{:x}", hash)
    }

    /// Generate stable album ID from (album_title, album_artist_or_artist) pair.
    fn album_id_from_pair(album_title: &str, artist_name: &str) -> String {
        use sha1::{Digest, Sha1};
        let normalized_title = album_title.trim().to_lowercase();
        let normalized_artist = artist_name.trim().to_lowercase();
        let combined = format!("{}|{}", normalized_title, normalized_artist);
        let hash = Sha1::digest(combined.as_bytes());
        format!("alb-{:x}", hash)
    }

    /// Ensure artists/albums rows exist for a track based on its text fields.
    /// Returns (artist_id, album_id) for FK assignment.
    /// Matching Android: empty/whitespace artist → no artist row, None artist_id.
    pub fn ensure_aggregates_for_track(
        &self,
        track: &LibraryTrack,
    ) -> StorageResult<(Option<String>, Option<String>)> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now();

        // Artist: only create if nonempty after trim
        let artist_id = if let Some(artist_name) = &track.artist {
            let trimmed = artist_name.trim();
            if !trimmed.is_empty() {
                let id = Self::artist_id_from_name(trimmed);
                conn.execute(
                    "INSERT OR IGNORE INTO artists (id, name, sort_name, created_at)
                     VALUES (?1, ?2, NULL, ?3)",
                    params![&id, trimmed, now.timestamp()],
                )?;
                Some(id)
            } else {
                None
            }
        } else {
            None
        };

        // Album: derive from album text + album_artist (fallback to artist)
        let album_id = if let Some(album_title) = &track.album {
            let trimmed_title = album_title.trim();
            if !trimmed_title.is_empty() {
                let album_artist = track
                    .album_artist
                    .as_ref()
                    .and_then(|aa| {
                        let t = aa.trim();
                        if t.is_empty() {
                            None
                        } else {
                            Some(t)
                        }
                    })
                    .or_else(|| {
                        track.artist.as_ref().and_then(|a| {
                            let t = a.trim();
                            if t.is_empty() {
                                None
                            } else {
                                Some(t)
                            }
                        })
                    })
                    .unwrap_or("");

                let id = Self::album_id_from_pair(trimmed_title, album_artist);
                // Upsert album (update year if track has newer year)
                conn.execute(
                    "INSERT INTO albums (id, title, artist_id, year, art_url, created_at)
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5)
                     ON CONFLICT(id) DO UPDATE SET
                       year = COALESCE(excluded.year, albums.year)",
                    params![&id, trimmed_title, &artist_id, &track.year, now.timestamp()],
                )?;
                Some(id)
            } else {
                None
            }
        } else {
            None
        };

        Ok((artist_id, album_id))
    }

    /// Remove artists/albums that have no referencing tracks.
    pub fn prune_orphan_aggregates(&self) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM artists WHERE id NOT IN (SELECT DISTINCT artist_id FROM tracks WHERE artist_id IS NOT NULL)",
            [],
        )?;
        conn.execute(
            "DELETE FROM albums WHERE id NOT IN (SELECT DISTINCT album_id FROM tracks WHERE album_id IS NOT NULL)",
            [],
        )?;
        Ok(())
    }

    /// Rebuild all artist/album aggregates from current track text fields.
    /// Clears artists+albums, walks all tracks, re-derives and updates FKs.
    pub fn rebuild_aggregates_from_tracks(&self) -> StorageResult<()> {
        {
            let conn = self.conn.lock().unwrap();
            conn.execute("DELETE FROM artists", [])?;
            conn.execute("DELETE FROM albums", [])?;
        }

        // Walk all tracks and ensure aggregates
        let tracks = self.list_tracks()?;
        for track in tracks {
            let (artist_id, album_id) = self.ensure_aggregates_for_track(&track)?;
            // Update the track's FKs
            let conn = self.conn.lock().unwrap();
            conn.execute(
                "UPDATE tracks SET artist_id = ?1, album_id = ?2 WHERE id = ?3",
                params![&artist_id, &album_id, &track.id],
            )?;
        }

        // Rebuild FTS index
        self.rebuild_fts_from_tracks()?;

        Ok(())
    }

    /// List distinct artist names (from artists table, NOCASE sort).
    pub fn list_distinct_artist_names(&self) -> StorageResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT name FROM artists ORDER BY name COLLATE NOCASE")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    /// List distinct album titles (from albums table, NOCASE sort).
    pub fn list_distinct_album_titles(&self) -> StorageResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT title FROM albums ORDER BY title COLLATE NOCASE")?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    /// Get tracks by artist name (match on tracks.artist display field).
    pub fn tracks_by_artist_name(&self, name: &str) -> StorageResult<Vec<LibraryTrack>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, artist, remote_path, account_id, size, modified,
                    album_id, artist_id, duration_ms, genre, track_number, disc_number, year, mime_type,
                    album, album_artist, rev, cover_state
             FROM tracks WHERE artist = ?1
             ORDER BY title COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![name], row_to_track)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    /// Get tracks by album title (match on tracks.album, sorted by disc/track/title).
    pub fn tracks_by_album_title(&self, title: &str) -> StorageResult<Vec<LibraryTrack>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, artist, remote_path, account_id, size, modified,
                    album_id, artist_id, duration_ms, genre, track_number, disc_number, year, mime_type,
                    album, album_artist, rev, cover_state
             FROM tracks WHERE album = ?1
             ORDER BY disc_number, track_number, title COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![title], row_to_track)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    // ── Artists (schema v2) ──────────────────────────────────────────────────────

    pub fn upsert_artist(&self, artist: &LibraryArtist) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO artists (id, name, sort_name, created_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                &artist.id,
                &artist.name,
                &artist.sort_name,
                artist.created_at.timestamp(),
            ],
        )?;
        Ok(())
    }

    pub fn get_artist(&self, id: &str) -> StorageResult<Option<LibraryArtist>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id, name, sort_name, created_at FROM artists WHERE id = ?1")?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(LibraryArtist {
                id: row.get(0)?,
                name: row.get(1)?,
                sort_name: row.get(2)?,
                created_at: ts_to_dt(row.get(3)?)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn list_artists(&self) -> StorageResult<Vec<LibraryArtist>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id, name, sort_name, created_at FROM artists ORDER BY name")?;
        let rows = stmt.query_map([], |row| {
            Ok(LibraryArtist {
                id: row.get(0)?,
                name: row.get(1)?,
                sort_name: row.get(2)?,
                created_at: ts_to_dt(row.get(3)?).unwrap_or_else(|_| Utc::now()),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_artist(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM artists WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ── Albums (schema v2) ──────────────────────────────────────────────────────

    pub fn upsert_album(&self, album: &LibraryAlbum) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO albums (id, title, artist_id, year, art_url, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                &album.id,
                &album.title,
                &album.artist_id,
                &album.year,
                &album.art_url,
                album.created_at.timestamp(),
            ],
        )?;
        Ok(())
    }

    pub fn get_album(&self, id: &str) -> StorageResult<Option<LibraryAlbum>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, artist_id, year, art_url, created_at FROM albums WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(LibraryAlbum {
                id: row.get(0)?,
                title: row.get(1)?,
                artist_id: row.get(2)?,
                year: row.get(3)?,
                art_url: row.get(4)?,
                created_at: ts_to_dt(row.get(5)?)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn list_albums(&self) -> StorageResult<Vec<LibraryAlbum>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, artist_id, year, art_url, created_at FROM albums ORDER BY title",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(LibraryAlbum {
                id: row.get(0)?,
                title: row.get(1)?,
                artist_id: row.get(2)?,
                year: row.get(3)?,
                art_url: row.get(4)?,
                created_at: ts_to_dt(row.get(5)?).unwrap_or_else(|_| Utc::now()),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_album(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM albums WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ── Playlists (Round 4: full CRUD + entries per docs/10-PLAYLIST-FORMAT.md) ─

    /// Insert or replace a playlist row (caller controls `updated_at`).
    ///
    /// A live row supersedes a recorded deletion: recreating a playlist (or
    /// adopting a newer copy from a peer) drops the tombstone, otherwise the
    /// sync engine would delete it again on the next run.
    pub fn upsert_playlist(&self, playlist: &Playlist) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        // Keep the entry rows: `set_playlist_entries` diffs them to record
        // per-entry tombstones, and an INSERT OR REPLACE would cascade the old
        // rows away first (a removal would then look like a fresh playlist).
        tx.execute(
            "INSERT INTO playlists (id, name, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(id) DO UPDATE SET
                 name = excluded.name,
                 updated_at = excluded.updated_at",
            params![
                &playlist.id,
                &playlist.name,
                playlist.created_at.timestamp(),
                playlist.updated_at.timestamp(),
            ],
        )?;
        tx.execute(
            "DELETE FROM deleted_playlists WHERE id = ?1",
            params![&playlist.id],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn get_playlist(&self, id: &str) -> StorageResult<Option<Playlist>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id, name, created_at, updated_at FROM playlists WHERE id = ?1")?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(Playlist {
                id: row.get(0)?,
                name: row.get(1)?,
                created_at: ts_to_dt(row.get(2)?)?,
                updated_at: ts_to_dt(row.get(3)?)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn list_playlists(&self) -> StorageResult<Vec<Playlist>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id, name, created_at, updated_at FROM playlists ORDER BY name")?;
        let rows = stmt.query_map([], |row| {
            Ok(Playlist {
                id: row.get(0)?,
                name: row.get(1)?,
                created_at: ts_to_dt(row.get(2)?).unwrap(),
                updated_at: ts_to_dt(row.get(3)?).unwrap(),
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Delete a playlist and remember the deletion for the sync engine.
    ///
    /// The row and the tombstone move in one transaction; deleting an id that
    /// does not exist records nothing (a stray id must not delete a peer's
    /// playlist).
    pub fn delete_playlist(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        let existed: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM playlists WHERE id = ?1)",
            params![id],
            |row| row.get(0),
        )?;
        if existed {
            tx.execute(
                "INSERT OR REPLACE INTO deleted_playlists (id, deleted_at, pushed)
                 VALUES (?1, ?2, 0)",
                params![id, now_iso8601()],
            )?;
            // ON DELETE CASCADE removes the entries; the whole-playlist
            // tombstone supersedes any per-entry ones.
            tx.execute("DELETE FROM playlists WHERE id = ?1", params![id])?;
            tx.execute(
                "DELETE FROM deleted_playlist_entries WHERE playlist_id = ?1",
                params![id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Drop a playlist row without recording a deletion.
    ///
    /// The sync engine applies a deletion that another device already
    /// published; recording it again would make the tombstone bounce back.
    pub fn delete_playlist_quietly(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM playlists WHERE id = ?1", params![id])?;
        conn.execute(
            "DELETE FROM deleted_playlist_entries WHERE playlist_id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Playlist deletions that still have to reach the remote snapshot.
    ///
    /// Returns `(playlist_id, deleted_at)` with RFC-3339 timestamps.
    pub fn list_unpushed_deleted_playlists(&self) -> StorageResult<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT id, deleted_at FROM deleted_playlists WHERE pushed = 0")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Every recorded playlist deletion, published or not.
    pub fn list_deleted_playlists(&self) -> StorageResult<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, deleted_at FROM deleted_playlists")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn mark_deleted_playlists_pushed(&self, ids: &[String]) -> StorageResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE deleted_playlists SET pushed = 1 WHERE id = ?1",
                params![id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Drop published playlist tombstones older than `cutoff` (RFC-3339).
    pub fn purge_deleted_playlists_before(&self, cutoff: &str) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        let removed = conn.execute(
            "DELETE FROM deleted_playlists WHERE pushed = 1 AND deleted_at < ?1",
            params![cutoff],
        )?;
        Ok(removed)
    }

    /// Replace all entries for a playlist in one shot.
    ///
    /// Entries that disappear are recorded in `deleted_playlist_entries` so the
    /// next sync can publish the removal; an identity that shows up again clears
    /// its tombstone (it is no longer deleted). The sync engine's adopt path
    /// calls [`Self::replace_playlist_entries_quietly`] instead: applying a
    /// peer's document must not look like a local edit.
    pub fn set_playlist_entries(
        &self,
        playlist_id: &str,
        entries: &[PlaylistEntry],
    ) -> StorageResult<()> {
        self.replace_playlist_entries(playlist_id, entries, true)
    }

    /// Replace entries without recording or clearing entry tombstones.
    pub fn replace_playlist_entries_quietly(
        &self,
        playlist_id: &str,
        entries: &[PlaylistEntry],
    ) -> StorageResult<()> {
        self.replace_playlist_entries(playlist_id, entries, false)
    }

    fn replace_playlist_entries(
        &self,
        playlist_id: &str,
        entries: &[PlaylistEntry],
        record_tombstones: bool,
    ) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        let previous: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT music_id FROM playlist_entries WHERE playlist_id = ?1")?;
            let rows = stmt.query_map(params![playlist_id], |row| row.get::<_, String>(0))?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row?);
            }
            out
        };
        let next: Vec<String> = entries.iter().map(|e| e.music_id.clone()).collect();
        if record_tombstones {
            let deleted_at = now_iso8601();
            for identity in &previous {
                if !next.contains(identity) {
                    tx.execute(
                        "INSERT OR REPLACE INTO deleted_playlist_entries
                         (playlist_id, entry_identity, deleted_at, pushed)
                         VALUES (?1, ?2, ?3, 0)",
                        params![playlist_id, identity, &deleted_at],
                    )?;
                }
            }
            for identity in &next {
                if !previous.contains(identity) {
                    tx.execute(
                        "DELETE FROM deleted_playlist_entries
                         WHERE playlist_id = ?1 AND entry_identity = ?2",
                        params![playlist_id, identity],
                    )?;
                }
            }
        }
        tx.execute(
            "DELETE FROM playlist_entries WHERE playlist_id = ?1",
            params![playlist_id],
        )?;
        for e in entries {
            tx.execute(
                "INSERT INTO playlist_entries
                 (playlist_id, position, music_id, source_name, remote_path, title,
                  duration_ms, cue_track_index, remote_missing)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    playlist_id,
                    e.position,
                    &e.music_id,
                    &e.source_name,
                    &e.remote_path,
                    &e.title,
                    e.duration_ms,
                    e.cue_track_index,
                    i64::from(e.remote_missing),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn list_playlist_entries(&self, playlist_id: &str) -> StorageResult<Vec<PlaylistEntry>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT playlist_id, position, music_id, source_name, remote_path, title,
                    duration_ms, cue_track_index, remote_missing
             FROM playlist_entries WHERE playlist_id = ?1 ORDER BY position",
        )?;
        let rows = stmt.query_map(params![playlist_id], |row| {
            Ok(PlaylistEntry {
                playlist_id: row.get(0)?,
                position: row.get(1)?,
                music_id: row.get(2)?,
                source_name: row.get(3)?,
                remote_path: row.get(4)?,
                title: row.get(5)?,
                duration_ms: row.get(6)?,
                cue_track_index: row.get(7)?,
                remote_missing: row.get::<_, i64>(8)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ── Playlist entry tombstones (v21) ──────────────────────────────────────

    /// Every recorded entry deletion: `(playlist_id, music_id, deleted_at, pushed)`.
    pub fn list_deleted_playlist_entries(
        &self,
    ) -> StorageResult<Vec<(String, String, String, bool)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT playlist_id, entry_identity, deleted_at, pushed
             FROM deleted_playlist_entries ORDER BY deleted_at",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)? != 0,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Entry deletions that still have to reach the remote packs.
    pub fn list_unpushed_deleted_playlist_entries(
        &self,
    ) -> StorageResult<Vec<(String, String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT playlist_id, entry_identity, deleted_at
             FROM deleted_playlist_entries WHERE pushed = 0 ORDER BY deleted_at",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn mark_deleted_playlist_entries_pushed(
        &self,
        keys: &[(String, String)],
    ) -> StorageResult<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for (playlist_id, identity) in keys {
            tx.execute(
                "UPDATE deleted_playlist_entries SET pushed = 1
                 WHERE playlist_id = ?1 AND entry_identity = ?2",
                params![playlist_id, identity],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Drop published entry tombstones older than `cutoff` (RFC-3339).
    pub fn purge_deleted_playlist_entries_before(&self, cutoff: &str) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        let removed = conn.execute(
            "DELETE FROM deleted_playlist_entries WHERE pushed = 1 AND deleted_at < ?1",
            params![cutoff],
        )?;
        Ok(removed)
    }

    /// Forget every whole-playlist tombstone (compaction).
    pub fn clear_deleted_playlists(&self) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM deleted_playlists", [])?)
    }

    /// Forget every entry tombstone (compaction).
    pub fn clear_deleted_playlist_entries(&self) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM deleted_playlist_entries", [])?)
    }

    // ── KV store (Round 4: OpenAPI token persistence; extensible for settings) ─

    /// Persist a key/value pair (insert or replace).
    pub fn save_kv(&self, key: &str, value: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let now = Utc::now().timestamp();
        conn.execute(
            "INSERT OR REPLACE INTO kv_store (key, value, updated_at) VALUES (?1, ?2, ?3)",
            params![key, value, now],
        )?;
        Ok(())
    }

    /// Load a value by key. Returns `Ok(None)` if the key is absent.
    pub fn load_kv(&self, key: &str) -> StorageResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT value FROM kv_store WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    /// Dump all KV pairs (for backup).
    pub fn list_kv(&self) -> StorageResult<Vec<(String, String)>> {
        let conn = self
            .conn
            .lock()
            .map_err(|e| StorageError::Database(e.to_string()))?;
        let mut stmt = conn.prepare("SELECT key, value FROM kv_store ORDER BY key")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn delete_kv(&self, key: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM kv_store WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// Delete every legacy Dart queue key (`queue_task_ids`, `queue_task_<id>`,
    /// `queue_batch_ids`, `queue_batch_<id>`). The v17 migration does this once;
    /// `wdmm-queue` calls it again on every start so a re-installed old build
    /// cannot replay its snapshot. Idempotent.
    pub fn queue_purge_legacy_kv(&self) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "DELETE FROM kv_store
              WHERE substr(key, 1, 11) = 'queue_task_'
                 OR substr(key, 1, 12) = 'queue_batch_'",
            [],
        )?;
        Ok(n)
    }

    // ── Queue persistence (schema v17) ───────────────────────────────────────

    /// Insert or fully replace one task row. The scheduler writes a full row on
    /// every state transition (≤ 1 write per 500 ms per task while running).
    pub fn queue_upsert_task(&self, t: &QueueTaskRow) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let updates = QUEUE_TASK_COLUMNS
            .split(", ")
            .map(|c| format!("{c}=excluded.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        conn.execute(
            &format!(
                "INSERT INTO queue_tasks ({QUEUE_TASK_COLUMNS})
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                         ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29)
                 ON CONFLICT(id) DO UPDATE SET {updates}"
            ),
            params![
                t.id,
                t.kind,
                t.status,
                t.source_name,
                t.remote_path,
                t.file_name,
                t.account_id,
                t.created_at,
                t.updated_at,
                t.local_path,
                t.local_uri,
                t.error_message,
                t.progress,
                t.progress_mode,
                t.bytes_total,
                t.bytes_done,
                t.units_total,
                t.units_done,
                t.attempts,
                t.attempts_cap,
                t.next_retry_at,
                t.batch_id,
                t.cache_group_id,
                t.target,
                t.priority,
                t.payload_path,
                t.result_json,
                t.remote_size,
                t.remote_modified,
            ],
        )?;
        Ok(())
    }

    pub fn queue_get_task(&self, id: &str) -> StorageResult<Option<QueueTaskRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {QUEUE_TASK_COLUMNS} FROM queue_tasks WHERE id = ?1"
        ))?;
        Ok(stmt
            .query_row(params![id], QueueTaskRow::from_row)
            .optional()?)
    }

    /// Every task in scheduling order (`created_at`, then id as tie-break).
    pub fn queue_list_tasks(&self) -> StorageResult<Vec<QueueTaskRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {QUEUE_TASK_COLUMNS} FROM queue_tasks ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], QueueTaskRow::from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn queue_list_tasks_for_batch(&self, batch_id: &str) -> StorageResult<Vec<QueueTaskRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {QUEUE_TASK_COLUMNS} FROM queue_tasks WHERE batch_id = ?1
              ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map(params![batch_id], QueueTaskRow::from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// In-flight lookup for enqueue dedupe (`account_id` + `remote_path`).
    pub fn queue_find_by_remote(
        &self,
        account_id: &str,
        remote_path: &str,
    ) -> StorageResult<Vec<QueueTaskRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {QUEUE_TASK_COLUMNS} FROM queue_tasks
              WHERE account_id = ?1 AND remote_path = ?2
              ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map(params![account_id, remote_path], QueueTaskRow::from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn queue_delete_task(&self, id: &str) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM queue_tasks WHERE id = ?1", params![id])?)
    }

    /// Bulk delete inside one transaction (batch pruning / clear_all).
    pub fn queue_delete_tasks(&self, ids: &[String]) -> StorageResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut n = 0;
        {
            let mut stmt = tx.prepare("DELETE FROM queue_tasks WHERE id = ?1")?;
            for id in ids {
                n += stmt.execute(params![id])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// Delete every task row (queue `clear_all`).
    pub fn queue_delete_all_tasks(&self) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM queue_tasks", [])?)
    }

    pub fn queue_upsert_batch(&self, b: &QueueBatchRow) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO queue_batches
                 (id, kind, origin, silent, expected_total, created_at, closed_at, label)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                b.id,
                b.kind,
                b.origin,
                b.silent as i64,
                b.expected_total,
                b.created_at,
                b.closed_at,
                b.label,
            ],
        )?;
        Ok(())
    }

    pub fn queue_get_batch(&self, id: &str) -> StorageResult<Option<QueueBatchRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, kind, origin, silent, expected_total, created_at, closed_at, label
               FROM queue_batches WHERE id = ?1",
        )?;
        Ok(stmt
            .query_row(params![id], QueueBatchRow::from_row)
            .optional()?)
    }

    pub fn queue_list_batches(&self) -> StorageResult<Vec<QueueBatchRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, kind, origin, silent, expected_total, created_at, closed_at, label
               FROM queue_batches ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], QueueBatchRow::from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn queue_delete_batch(&self, id: &str) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM queue_batches WHERE id = ?1", params![id])?)
    }

    pub fn queue_delete_all_batches(&self) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM queue_batches", [])?)
    }

    // ── Cache access index (schema v17; replaces Dart `cache_index.db`) ──────
    //
    // Best-effort bookkeeping, never a source of truth: a row for a file that
    // vanished is swept lazily, and a live file without a row falls back to its
    // mtime. `kind` matches Dart `CacheKind.name` ("audio" / "video" / "manga").

    /// Record (or refresh) a cache file: full upsert including `size`.
    pub fn cache_put_entry(&self, e: &CacheEntryRow) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO cache_entries
                 (path, kind, size, accessed_at, created_at, account_id, remote_path)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                e.path,
                e.kind,
                e.size,
                e.accessed_at,
                e.created_at,
                e.account_id,
                e.remote_path,
            ],
        )?;
        Ok(())
    }

    /// Record a read. Inserts a `size = 0` row when the path is not indexed yet
    /// (a first read must never be lost); existing rows only bump `accessed_at`
    /// and keep their known size.
    pub fn cache_touch(&self, path: &str, kind: &str, accessed_at: i64) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO cache_entries (path, kind, size, accessed_at, created_at)
             VALUES (?1, ?2, 0, ?3, ?3)
             ON CONFLICT(path) DO UPDATE SET accessed_at = excluded.accessed_at",
            params![path, kind, accessed_at],
        )?;
        Ok(())
    }

    pub fn cache_get_entry(&self, path: &str) -> StorageResult<Option<CacheEntryRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT path, kind, size, accessed_at, created_at, account_id, remote_path
               FROM cache_entries WHERE path = ?1",
        )?;
        Ok(stmt
            .query_row(params![path], CacheEntryRow::from_row)
            .optional()?)
    }

    pub fn cache_accessed_at(&self, path: &str) -> StorageResult<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT accessed_at FROM cache_entries WHERE path = ?1",
                params![path],
                |r| r.get::<_, i64>(0),
            )
            .optional()?)
    }

    /// All entries, oldest access first (LRU scan order).
    pub fn cache_list_entries(&self) -> StorageResult<Vec<CacheEntryRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT path, kind, size, accessed_at, created_at, account_id, remote_path
               FROM cache_entries ORDER BY accessed_at ASC, path ASC",
        )?;
        let rows = stmt.query_map([], CacheEntryRow::from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Every entry of one kind, oldest access first. Cleanup passes read this
    /// once instead of querying per file.
    pub fn cache_list_entries_by_kind(&self, kind: &str) -> StorageResult<Vec<CacheEntryRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT path, kind, size, accessed_at, created_at, account_id, remote_path
               FROM cache_entries WHERE kind = ?1 ORDER BY accessed_at ASC, path ASC",
        )?;
        let rows = stmt.query_map(params![kind], CacheEntryRow::from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Least-recently-used entries, oldest first (eviction candidate list).
    pub fn cache_lru(&self, limit: usize) -> StorageResult<Vec<CacheEntryRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT path, kind, size, accessed_at, created_at, account_id, remote_path
               FROM cache_entries ORDER BY accessed_at ASC, path ASC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], CacheEntryRow::from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn cache_total_size(&self) -> StorageResult<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM cache_entries",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn cache_total_size_by_kind(&self, kind: &str) -> StorageResult<i64> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row(
            "SELECT COALESCE(SUM(size), 0) FROM cache_entries WHERE kind = ?1",
            params![kind],
            |r| r.get(0),
        )?)
    }

    pub fn cache_delete_entry(&self, path: &str) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM cache_entries WHERE path = ?1", params![path])?)
    }

    /// Bulk forget inside one transaction.
    pub fn cache_delete_entries(&self, paths: &[String]) -> StorageResult<usize> {
        if paths.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut n = 0;
        {
            let mut stmt = tx.prepare("DELETE FROM cache_entries WHERE path = ?1")?;
            for path in paths {
                n += stmt.execute(params![path])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    pub fn cache_forget_kind(&self, kind: &str) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute("DELETE FROM cache_entries WHERE kind = ?1", params![kind])?)
    }

    /// Add `paths` to a cache group, keeping existing membership (idempotent).
    pub fn cache_bind_group(&self, group_id: &str, paths: &[String]) -> StorageResult<()> {
        if group_id.is_empty() || paths.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        {
            let mut stmt =
                tx.prepare("INSERT OR IGNORE INTO cache_groups (group_id, path) VALUES (?1, ?2)")?;
            for path in paths {
                if path.is_empty() {
                    continue;
                }
                stmt.execute(params![group_id, path])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn cache_group_paths(&self, group_id: &str) -> StorageResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT path FROM cache_groups WHERE group_id = ?1 ORDER BY path ASC")?;
        let rows = stmt.query_map(params![group_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Group ids a cache file belongs to (delete/evict keeps groups consistent).
    pub fn cache_groups_for_path(&self, path: &str) -> StorageResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT group_id FROM cache_groups WHERE path = ?1 ORDER BY group_id")?;
        let rows = stmt.query_map(params![path], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// All groups as `(group_id, paths)` ordered by group id.
    pub fn cache_list_groups(&self) -> StorageResult<Vec<(String, Vec<String>)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT group_id, path FROM cache_groups ORDER BY group_id ASC, path ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut out: Vec<(String, Vec<String>)> = Vec::new();
        for row in rows {
            let (group_id, path) = row?;
            match out.last_mut() {
                Some((last_id, paths)) if *last_id == group_id => paths.push(path),
                _ => out.push((group_id, vec![path])),
            }
        }
        Ok(out)
    }

    pub fn cache_delete_group(&self, group_id: &str) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "DELETE FROM cache_groups WHERE group_id = ?1",
            params![group_id],
        )?)
    }

    // ── Transcode presets (B3.5, schema v16) ─────────────────────────────────

    /// List all transcode presets ordered by sort_order.
    pub fn list_transcode_presets(&self) -> StorageResult<Vec<TranscodePreset>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, label,
                    video_remux, audio_remux,
                    hw_video_encoder, sw_video_encoder, sw_video_preset,
                    video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                    video_rate_control, video_quality,
                    audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                    hls_segment_secs, sort_order, is_builtin, updated_at
             FROM transcode_presets
             ORDER BY sort_order ASC, id ASC",
        )?;
        let rows = stmt.query_map([], transcode_preset_from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Get one preset by id.
    pub fn get_transcode_preset(&self, id: &str) -> StorageResult<Option<TranscodePreset>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, label,
                    video_remux, audio_remux,
                    hw_video_encoder, sw_video_encoder, sw_video_preset,
                    video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
                    video_rate_control, video_quality,
                    audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
                    hls_segment_secs, sort_order, is_builtin, updated_at
             FROM transcode_presets WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        match rows.next()? {
            Some(row) => Ok(Some(transcode_preset_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Upsert a transcode preset. `updated_at` is set to now.
    ///
    /// Built-in presets are editable like any other row, but the fields are
    /// validated first: unknown encoder/preset/rate-control/remux names, a `cq`
    /// mode without a quality value, and a preset with no video path at all are
    /// rejected with [`StorageError::Validation`] (the FFI layer prefixes the
    /// message with `error:`).
    pub fn save_transcode_preset(&self, preset: &TranscodePreset) -> StorageResult<()> {
        preset.validate().map_err(StorageError::Validation)?;
        let conn = self.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        conn.execute(
            "INSERT OR REPLACE INTO transcode_presets
             (id, label, video_remux, audio_remux,
              hw_video_encoder, sw_video_encoder, sw_video_preset,
              video_max_w, video_max_h, video_max_bitrate, video_fps_cap,
              video_rate_control, video_quality,
              audio_codec, audio_bitrate, audio_channels, audio_sample_rate,
              hls_segment_secs, sort_order, is_builtin, updated_at)
             VALUES (?1,?2,?3,?4, ?5,?6,?7, ?8,?9,?10,?11, ?12,?13,
                     ?14,?15,?16,?17, ?18,?19,?20,?21)",
            params![
                &preset.id,
                &preset.label,
                &preset.video_remux,
                &preset.audio_remux,
                &preset.hw_video_encoder,
                &preset.sw_video_encoder,
                &preset.sw_video_preset,
                preset.video_max_w,
                preset.video_max_h,
                preset.video_max_bitrate,
                preset.video_fps_cap,
                &preset.video_rate_control,
                preset.video_quality.map(i64::from),
                &preset.audio_codec,
                preset.audio_bitrate as i64,
                preset.audio_channels as i64,
                preset.audio_sample_rate,
                preset.hls_segment_secs as i64,
                preset.sort_order,
                preset.is_builtin as i64,
                now,
            ],
        )?;
        Ok(())
    }

    /// Delete a preset by id.
    ///
    /// Built-in presets (`h264`, `hevc`) cannot be deleted — the UI hides the
    /// delete action for them and offers "restore defaults" instead — so this
    /// returns [`StorageError::Validation`]`("builtin")`. Unknown ids are a
    /// no-op (idempotent delete).
    pub fn delete_transcode_preset(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let is_builtin: Option<i64> = conn
            .query_row(
                "SELECT is_builtin FROM transcode_presets WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .optional()?;
        match is_builtin {
            Some(flag) if flag != 0 => {
                return Err(StorageError::Validation("builtin".to_string()));
            }
            None => return Ok(()),
            Some(_) => {}
        }
        conn.execute("DELETE FROM transcode_presets WHERE id = ?1", params![id])?;
        Ok(())
    }

    // ── Media links (B4.5) ───────────────────────────────────────────────────

    /// Insert a new media link record.
    pub fn create_media_link(&self, link: &MediaLinkRow) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO media_links
             (id, account_id, remote_path, kind, proxy_token, ttl_secs,
              expires_at, revoked, created_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                link.id,
                link.account_id,
                link.remote_path,
                link.kind,
                link.proxy_token,
                link.ttl_secs as i64,
                link.expires_at,
                link.revoked as i64,
                link.created_at,
            ],
        )?;
        Ok(())
    }

    /// Look up a media link by its opaque `id`.
    pub fn get_media_link(&self, id: &str) -> StorageResult<Option<MediaLinkRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id,account_id,remote_path,kind,proxy_token,ttl_secs,
                    expires_at,revoked,created_at
             FROM media_links WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(media_link_from_row(row)?))
        } else {
            Ok(None)
        }
    }

    /// Look up a media link by its `proxy_token` (for proxy mode 410 checks).
    pub fn get_media_link_by_token(&self, token: &str) -> StorageResult<Option<MediaLinkRow>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id,account_id,remote_path,kind,proxy_token,ttl_secs,
                    expires_at,revoked,created_at
             FROM media_links WHERE proxy_token = ?1",
        )?;
        let mut rows = stmt.query(params![token])?;
        if let Some(row) = rows.next()? {
            Ok(Some(media_link_from_row(row)?))
        } else {
            Ok(None)
        }
    }

    /// Mark a link as revoked by its opaque `id`.
    pub fn revoke_media_link(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE media_links SET revoked = 1 WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Mark a link as revoked by its `proxy_token`.
    pub fn revoke_media_link_by_token(&self, token: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE media_links SET revoked = 1 WHERE proxy_token = ?1",
            params![token],
        )?;
        Ok(())
    }

    /// Delete expired links older than `before_ts` (Unix seconds).
    /// Call this periodically to keep the table small.
    pub fn cleanup_expired_media_links(&self, before_ts: i64) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "DELETE FROM media_links WHERE expires_at < ?1",
            params![before_ts],
        )?;
        Ok(n)
    }
}

/// KV key that stores this device's stable cloud-sync identity.
pub const DEVICE_ID_KV_KEY: &str = "wdmm_device_id";

/// Return the persisted device ID from KV, generating and saving a new UUID v4
/// if the key is absent or empty. Both sync engines share this helper so the
/// shard `deviceId` fields are consistent across music and manga.
pub fn device_id_or_generate(db: &LibraryDatabase) -> String {
    if let Ok(Some(id)) = db.load_kv(DEVICE_ID_KV_KEY) {
        if !id.is_empty() {
            return id;
        }
    }
    let id = Uuid::new_v4().to_string();
    let _ = db.save_kv(DEVICE_ID_KV_KEY, &id);
    id
}

impl LibraryDatabase {
    // ── sqflite migration ──────────────────────────────────────────────────────

    /// One-shot import from an old sqflite `music_library.db`.
    ///
    /// Opens `old_db_path` read-only and copies **five** surfaces into `dest`:
    /// tracks, playlists, playlist entries, music tombstones (`deleted_tracks`),
    /// and sync cursors (`sync_state`). The v6 tombstone/sync-state tables are
    /// read defensively — a missing table yields zero rows rather than an error.
    ///
    /// Two KV flags track progress:
    /// * `sqflite_imported` — set after the v1..v5 import (tracks/playlists/entries).
    /// * `sqflite_imported_v6` — set after the tombstones + sync_state import.
    ///
    /// Behaviour by flag state:
    /// * both set → full no-op, `already_done: true`, all counts `0`.
    /// * only `sqflite_imported` set → **v6 backfill**: import *only*
    ///   `deleted_tracks` + `sync_state` (devices that already ran the older
    ///   import have the tracks but empty Core tombstones/cursors). Returns
    ///   `already_done: true` with `tracks`/`playlists`/`entries` = 0 and
    ///   non-zero `deleted_tracks`/`sync_state`. Sets `sqflite_imported_v6`.
    /// * neither set → full import of all five surfaces, then sets **both** flags.
    ///
    /// The read is defensive: if expected columns are absent (old schema), the
    /// row is skipped and import continues.
    ///
    /// **Track column mapping (PRAGMA-detected, mirrors [`Self::compare_with_sqflite`]).**
    /// Real Android `music_library.db` stores tracks with `music_id` (PK) and
    /// `source_name` — there is no `id`, `account_id`, `size`, or `modified`
    /// column. Desktop/legacy DBs instead use `id` + `account_id` (plus `size` /
    /// `modified`). The columns are detected via `PRAGMA table_info(tracks)`:
    /// * source → `source_name` if present, else `account_id`
    /// * id → `music_id` if present, else `id`
    ///
    /// The detected source value is stored in the Core `LibraryTrack.account_id`
    /// field (the Core/FFI column name is intentionally unchanged — Android
    /// `source_name` == Core `account_id`). Optional columns default when absent:
    /// `title` → file basename of `remote_path`, `artist` → `None`, `size` → `0`,
    /// `modified` → `None`, `duration_ms` → `0`. A missing `tracks` table, or a
    /// table with neither a source nor an id column, yields **0 tracks** rather
    /// than an error.
    pub fn import_from_sqflite(
        old_db_path: &std::path::Path,
        dest: &LibraryDatabase,
    ) -> StorageResult<ImportSummary> {
        let imported = dest.load_kv("sqflite_imported")?.as_deref() == Some("1");
        let imported_v6 = dest.load_kv("sqflite_imported_v6")?.as_deref() == Some("1");

        // ── Full no-op once both imports have run ─────────────────────────────
        if imported && imported_v6 {
            return Ok(ImportSummary {
                already_done: true,
                ..Default::default()
            });
        }

        // ── Open old DB read-only ─────────────────────────────────────────────
        let old = Connection::open_with_flags(old_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| {
                StorageError::Database(format!("cannot open old db {}: {e}", old_db_path.display()))
            })?;

        let now = chrono::Utc::now().timestamp();

        // The three legacy surfaces are only read on the first (full) import.
        // On the v6 backfill pass they were already copied, so we skip them.
        //
        // Column mapping is detected via PRAGMA (same spirit as `compare_tracks`):
        // Android `music_library.db` stores tracks with `music_id` + `source_name`
        // (no `id` / `account_id` / `size` / `modified`), while Desktop/legacy DBs
        // use `id` + `account_id`. The detected source value is mapped into the
        // Core `LibraryTrack.account_id` field (the Core column name is unchanged).
        let tracks: Vec<wdmm_core::models::LibraryTrack> = if imported {
            Vec::new()
        } else if let (Some(source_col), Some(id_col)) =
            (tracks_source_column(&old), tracks_id_column(&old))
        {
            // Build the projection only from columns that actually exist.
            let cols = table_columns(&old, "tracks").unwrap_or_default();
            let has = |c: &str| cols.iter().any(|x| x == c);

            let title_expr = if has("title") { "title" } else { "NULL" };
            let artist_expr = if has("artist") { "artist" } else { "NULL" };
            let size_expr = if has("size") { "size" } else { "0" };
            let modified_expr = if has("modified") { "modified" } else { "NULL" };
            let duration_expr = if has("duration_ms") {
                "duration_ms"
            } else {
                "0"
            };
            let album_expr = if has("album") { "album" } else { "NULL" };
            let album_artist_expr = if has("album_artist") {
                "album_artist"
            } else {
                "NULL"
            };
            let rev_expr = if has("rev") { "rev" } else { "0" };

            let has_cover_path = has("cover_path");
            let cover_state_expr = if has_cover_path {
                "CASE WHEN cover_path IS NOT NULL AND cover_path != '' THEN 2 ELSE 0 END"
            } else {
                "0"
            };

            let sql = format!(
                "SELECT {id_col}, {title_expr}, {artist_expr}, remote_path, \
                 {source_col}, {size_expr}, {modified_expr}, {duration_expr}, \
                 {album_expr}, {album_artist_expr}, {rev_expr}, {cover_state_expr} FROM tracks"
            );

            let mut stmt = old
                .prepare(&sql)
                .map_err(|e| StorageError::Database(format!("tracks prepare: {e}")))?;

            let rows = stmt
                .query_map([], |row| {
                    let remote_path: String = row.get::<_, String>(3).unwrap_or_default();
                    // Title falls back to the file basename when absent/empty.
                    let mut title: String = row.get::<_, String>(1).unwrap_or_default();
                    if title.is_empty() {
                        title = basename_of(&remote_path);
                    }
                    Ok(wdmm_core::models::LibraryTrack {
                        id: row.get::<_, String>(0).unwrap_or_default(),
                        title,
                        artist: row.get::<_, Option<String>>(2).unwrap_or(None),
                        remote_path,
                        account_id: row.get::<_, String>(4).unwrap_or_default(),
                        size: row.get::<_, i64>(5).unwrap_or(0) as u64,
                        modified: row
                            .get::<_, Option<i64>>(6)
                            .unwrap_or(None)
                            .and_then(|ts| chrono::DateTime::from_timestamp(ts, 0)),
                        duration_ms: row.get::<_, i64>(7).unwrap_or(0),
                        album: row.get::<_, Option<String>>(8).unwrap_or(None),
                        album_artist: row.get::<_, Option<String>>(9).unwrap_or(None),
                        rev: row.get::<_, i64>(10).unwrap_or(0),
                        cover_state: row.get::<_, i64>(11).unwrap_or(0),
                        ..Default::default()
                    })
                })
                .map_err(|e| StorageError::Database(format!("tracks query: {e}")))?;

            let mut out = Vec::new();
            // skip malformed rows defensively (flatten drops Err)
            for t in rows.flatten() {
                out.push(t);
            }
            out
        } else {
            // No usable source or id column (or no `tracks` table at all):
            // treat as 0 tracks and continue with the other surfaces.
            Vec::new()
        };

        // ── Read old playlists ────────────────────────────────────────────────
        let playlists: Vec<Playlist> = if imported {
            Vec::new()
        } else {
            let mut stmt = old
                .prepare("SELECT id, name, created_at, updated_at FROM playlists")
                .map_err(|e| StorageError::Database(format!("playlists prepare: {e}")))?;

            let rows = stmt
                .query_map([], |row| {
                    let id: String = row.get(0)?;
                    let name: String = row.get(1)?;
                    let created_ts: i64 = row.get::<_, i64>(2).unwrap_or(0);
                    let updated_ts: i64 = row.get::<_, i64>(3).unwrap_or(0);
                    let created_at = chrono::DateTime::from_timestamp(created_ts, 0)
                        .unwrap_or_else(chrono::Utc::now);
                    let updated_at = chrono::DateTime::from_timestamp(updated_ts, 0)
                        .unwrap_or_else(chrono::Utc::now);
                    Ok(Playlist {
                        id,
                        name,
                        created_at,
                        updated_at,
                    })
                })
                .map_err(|e| StorageError::Database(format!("playlists query: {e}")))?;

            let mut out = Vec::new();
            for p in rows.flatten() {
                out.push(p)
            }
            out
        };

        // ── Read old playlist_entries ─────────────────────────────────────────
        let entries: Vec<PlaylistEntry> = if imported {
            Vec::new()
        } else {
            let mut stmt = old
                .prepare(
                    "SELECT playlist_id, position, music_id, source_name, remote_path, title, duration_ms \
                     FROM playlist_entries",
                )
                .map_err(|e| StorageError::Database(format!("playlist_entries prepare: {e}")))?;

            let rows = stmt
                .query_map([], |row| {
                    Ok(PlaylistEntry {
                        playlist_id: row.get::<_, String>(0).unwrap_or_default(),
                        position: row.get::<_, i64>(1).unwrap_or(0),
                        music_id: row.get::<_, String>(2).unwrap_or_default(),
                        source_name: row.get::<_, String>(3).unwrap_or_default(),
                        remote_path: row.get::<_, String>(4).unwrap_or_default(),
                        title: row.get::<_, String>(5).unwrap_or_default(),
                        duration_ms: row.get::<_, i64>(6).unwrap_or(0),
                        cue_track_index: None,
                        remote_missing: false,
                    })
                })
                .map_err(|e| StorageError::Database(format!("playlist_entries query: {e}")))?;

            let mut out = Vec::new();
            for e in rows.flatten() {
                out.push(e)
            }
            out
        };

        // ── Read old deleted_tracks (v6 tombstones — defensive) ───────────────
        let deleted_tracks: Vec<DeletedTrack> = {
            let exists: bool = old
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='deleted_tracks'",
                    [],
                    |row| row.get::<_, i64>(0).map(|c| c > 0),
                )
                .unwrap_or(false);

            if !exists {
                Vec::new()
            } else {
                let mut stmt = old
                    .prepare(
                        "SELECT source_name, remote_path, rev, deleted_at, pushed FROM deleted_tracks",
                    )
                    .map_err(|e| StorageError::Database(format!("deleted_tracks prepare: {e}")))?;

                let rows = stmt
                    .query_map([], |row| {
                        Ok(DeletedTrack {
                            source_name: row.get::<_, String>(0).unwrap_or_default(),
                            remote_path: row.get::<_, String>(1).unwrap_or_default(),
                            rev: row.get::<_, i64>(2).unwrap_or(0),
                            deleted_at: row
                                .get::<_, Option<String>>(3)
                                .unwrap_or(None)
                                .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
                            pushed: row.get::<_, i64>(4).unwrap_or(0),
                        })
                    })
                    .map_err(|e| StorageError::Database(format!("deleted_tracks query: {e}")))?;

                let mut out = Vec::new();
                // skip malformed rows defensively (flatten drops Err)
                for t in rows.flatten() {
                    out.push(t);
                }
                out
            }
        };

        // ── Read old sync_state (v6 cursors — defensive) ──────────────────────
        let sync_states: Vec<SyncState> = {
            let exists: bool = old
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sync_state'",
                    [],
                    |row| row.get::<_, i64>(0).map(|c| c > 0),
                )
                .unwrap_or(false);

            if !exists {
                Vec::new()
            } else {
                // `updated_at` may be absent in older sync_state schemas; fall
                // back to the current time rather than dropping the row.
                let has_updated_at: bool = {
                    let mut stmt = old
                        .prepare("PRAGMA table_info(sync_state)")
                        .map_err(|e| StorageError::Database(format!("sync_state pragma: {e}")))?;
                    let mut found = false;
                    let mut rows = stmt
                        .query([])
                        .map_err(|e| StorageError::Database(format!("sync_state pragma: {e}")))?;
                    while let Some(row) = rows.next().map_err(|e| {
                        StorageError::Database(format!("sync_state pragma row: {e}"))
                    })? {
                        if row.get::<_, String>(1).unwrap_or_default() == "updated_at" {
                            found = true;
                            break;
                        }
                    }
                    found
                };

                let sql = if has_updated_at {
                    "SELECT remote_key, last_seq, base_up_to, parts, updated_at FROM sync_state"
                } else {
                    "SELECT remote_key, last_seq, base_up_to, parts, NULL FROM sync_state"
                };
                let mut stmt = old
                    .prepare(sql)
                    .map_err(|e| StorageError::Database(format!("sync_state prepare: {e}")))?;

                let rows = stmt
                    .query_map([], |row| {
                        Ok(SyncState {
                            remote_key: row.get::<_, String>(0).unwrap_or_default(),
                            last_seq: row.get::<_, i64>(1).unwrap_or(0),
                            base_up_to: row.get::<_, i64>(2).unwrap_or(0),
                            parts: row.get::<_, String>(3).unwrap_or_else(|_| "{}".to_string()),
                            updated_at: row
                                .get::<_, Option<String>>(4)
                                .unwrap_or(None)
                                .unwrap_or_else(|| chrono::Utc::now().to_rfc3339()),
                        })
                    })
                    .map_err(|e| StorageError::Database(format!("sync_state query: {e}")))?;

                let mut out = Vec::new();
                // skip malformed rows defensively (flatten drops Err)
                for s in rows.flatten() {
                    out.push(s);
                }
                out
            }
        };

        // ── Write everything to dest in one logical batch ─────────────────────
        let track_count = tracks.len();
        let playlist_count = playlists.len();
        let entry_count = entries.len();
        let deleted_track_count = deleted_tracks.len();
        let sync_state_count = sync_states.len();

        for t in &tracks {
            dest.upsert_track(t)?;
        }

        for p in &playlists {
            dest.upsert_playlist(p)?;
        }

        // Group entries by playlist_id and call set_playlist_entries per playlist.
        let mut by_playlist: std::collections::HashMap<String, Vec<PlaylistEntry>> =
            std::collections::HashMap::new();
        for e in entries {
            by_playlist
                .entry(e.playlist_id.clone())
                .or_default()
                .push(e);
        }
        for (pid, mut ents) in by_playlist {
            ents.sort_by_key(|e| e.position);
            dest.set_playlist_entries(&pid, &ents)?;
        }

        // v6 surfaces — upsert tombstones and sync cursors.
        for t in &deleted_tracks {
            dest.upsert_deleted_track(t)?;
        }
        for s in &sync_states {
            dest.save_sync_state(s)?;
        }

        // Mark the completed stages. On a backfill pass the legacy flag is
        // already set, so this write is a harmless idempotent overwrite.
        dest.save_kv("sqflite_imported", "1")?;
        dest.save_kv("sqflite_imported_v6", "1")?;

        // Rebuild aggregates from imported tracks (schema v7).
        if track_count > 0 {
            dest.rebuild_aggregates_from_tracks()?;
        }

        // suppress unused-variable warning for `now`
        let _ = now;

        Ok(ImportSummary {
            already_done: imported,
            tracks: track_count,
            playlists: playlist_count,
            entries: entry_count,
            deleted_tracks: deleted_track_count,
            sync_state: sync_state_count,
        })
    }

    // ── User folders ──────────────────────────────────────────────────────────

    /// List direct children of a folder.
    ///
    /// `parent_id = None`, `""`, or `"root"` all mean the virtual root —
    /// returns folders whose `parent_id IS NULL`.
    pub fn list_user_folder_children(
        &self,
        parent_id: Option<&str>,
    ) -> StorageResult<Vec<UserFolder>> {
        let normalized = normalize_parent(parent_id);
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, parent_id, sort_order, created_at
             FROM user_folders WHERE parent_id IS ?1
             ORDER BY sort_order, name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map(params![normalized], row_to_folder)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    /// Fetch a single folder by id. Returns `None` if not found.
    pub fn get_user_folder(&self, id: &str) -> StorageResult<Option<UserFolder>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, parent_id, sort_order, created_at
             FROM user_folders WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_folder(row)?))
        } else {
            Ok(None)
        }
    }

    /// Create a folder with a generated UUID id. `sort_order` defaults to 0.
    pub fn create_user_folder(
        &self,
        name: &str,
        parent_id: Option<&str>,
        sort_order: Option<i64>,
    ) -> StorageResult<UserFolder> {
        let id = Uuid::new_v4().to_string();
        let now = Utc::now().timestamp();
        let sort = sort_order.unwrap_or(0);
        let normalized = normalize_parent(parent_id);
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO user_folders (id, name, parent_id, sort_order, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, name, normalized, sort, now],
        )?;
        Ok(UserFolder {
            id,
            name: name.to_string(),
            parent_id: normalized.map(|s| s.to_string()),
            sort_order: sort,
            created_at: now,
        })
    }

    /// Rename a folder. Returns `NotFound` if the id is absent.
    pub fn rename_user_folder(&self, id: &str, name: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "UPDATE user_folders SET name = ?1 WHERE id = ?2",
            params![name, id],
        )?;
        if n == 0 {
            return Err(StorageError::NotFound(id.to_string()));
        }
        Ok(())
    }

    /// Move a folder to a new parent. `new_parent_id = None / "" / "root"`
    /// places it under the virtual root. Rejects moves that would form a cycle.
    pub fn move_user_folder(&self, id: &str, new_parent_id: Option<&str>) -> StorageResult<()> {
        let normalized = normalize_parent(new_parent_id);
        let conn = self.conn.lock().unwrap();
        // Cycle guard: new parent must not be the folder itself or a descendant.
        if let Some(target) = normalized {
            if target == id {
                return Err(StorageError::Database(
                    "move would create a cycle (target is self)".to_string(),
                ));
            }
            let desc = collect_descendants(&conn, id)?;
            if desc.iter().any(|d| d == target) {
                return Err(StorageError::Database(
                    "move would create a cycle".to_string(),
                ));
            }
        }
        let n = conn.execute(
            "UPDATE user_folders SET parent_id = ?1 WHERE id = ?2",
            params![normalized, id],
        )?;
        if n == 0 {
            return Err(StorageError::NotFound(id.to_string()));
        }
        Ok(())
    }

    /// Delete a folder and recursively all descendants + their items.
    /// Deletion order is children-first; no FK cascade is assumed.
    pub fn delete_user_folder(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        // Delete all descendant items + folders plus the root in two parameterized
        // CTE-prefixed DELETE statements (M2 fix): no per-node execute() loop, no
        // string interpolation.  The recursive CTE collects all descendant IDs in
        // one round-trip; the DELETE consumes it via `IN (SELECT ...)`.
        tx.execute(
            "WITH RECURSIVE cte(id) AS (
                 SELECT id FROM user_folders WHERE parent_id = ?1
                 UNION ALL
                 SELECT uf.id FROM user_folders uf INNER JOIN cte ON uf.parent_id = cte.id
             )
             DELETE FROM user_folder_items
             WHERE folder_id IN (SELECT id FROM cte) OR folder_id = ?1",
            params![id],
        )?;
        tx.execute(
            "WITH RECURSIVE cte(id) AS (
                 SELECT id FROM user_folders WHERE parent_id = ?1
                 UNION ALL
                 SELECT uf.id FROM user_folders uf INNER JOIN cte ON uf.parent_id = cte.id
             )
             DELETE FROM user_folders
             WHERE id IN (SELECT id FROM cte) OR id = ?1",
            params![id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// List items in a folder. `folder_id = "root"` is valid (virtual root).
    pub fn list_user_folder_items(&self, folder_id: &str) -> StorageResult<Vec<UserFolderItem>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT folder_id, ref_kind, ref_key, sort_order, added_at
             FROM user_folder_items WHERE folder_id = ?1
             ORDER BY sort_order",
        )?;
        let rows = stmt.query_map(params![folder_id], row_to_folder_item)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    /// Insert an item (or replace its sort_order if the PK already exists).
    pub fn add_user_folder_item(&self, item: &UserFolderItem) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO user_folder_items
             (folder_id, ref_kind, ref_key, sort_order, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                &item.folder_id,
                &item.ref_kind,
                &item.ref_key,
                item.sort_order,
                item.added_at,
            ],
        )?;
        Ok(())
    }

    /// Remove a specific item by (folder_id, ref_kind, ref_key).
    pub fn remove_user_folder_item(
        &self,
        folder_id: &str,
        ref_kind: &str,
        ref_key: &str,
    ) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM user_folder_items
             WHERE folder_id = ?1 AND ref_kind = ?2 AND ref_key = ?3",
            params![folder_id, ref_kind, ref_key],
        )?;
        Ok(())
    }

    /// Atomically replace all items in a folder (delete-all + re-insert in one
    /// transaction). Mirrors [`set_playlist_entries`] semantics. Only items
    /// belonging to `folder_id` are touched; other folders are unaffected.
    ///
    /// The `folder_id` field of each item in `items` is ignored — the method
    /// always binds the explicit `folder_id` argument to avoid cross-folder writes.
    pub fn set_user_folder_items(
        &self,
        folder_id: &str,
        items: &[UserFolderItem],
    ) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM user_folder_items WHERE folder_id = ?1",
            params![folder_id],
        )?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO user_folder_items
                 (folder_id, ref_kind, ref_key, sort_order, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for item in items {
                insert.execute(params![
                    folder_id,
                    &item.ref_kind,
                    &item.ref_key,
                    item.sort_order,
                    item.added_at,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically replace the entire user-folder tree in a single transaction.
    ///
    /// This is the cloud-sync snapshot path: wipe all `user_folder_items` and
    /// `user_folders`, then re-insert the supplied folders and items verbatim,
    /// keeping their caller-provided ids, parent links, sort order, and
    /// timestamps.
    ///
    /// `parent_id` is normalized the same way as `create_user_folder` /
    /// `move_user_folder`: `None` / `""` / `"root"` are stored as SQL `NULL`
    /// (virtual root). Items may reference `folder_id = "root"` (virtual root);
    /// such rows are kept as-is.
    ///
    /// Does not touch `kv` / `folders_changed_at` — the caller (Android) owns
    /// stamping after mutations.
    pub fn replace_user_folders(
        &self,
        folders: &[UserFolder],
        items: &[UserFolderItem],
    ) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM user_folder_items", [])?;
        tx.execute("DELETE FROM user_folders", [])?;
        {
            let mut ins_folder = tx.prepare(
                "INSERT INTO user_folders (id, name, parent_id, sort_order, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for folder in folders {
                let normalized = normalize_parent(folder.parent_id.as_deref());
                ins_folder.execute(params![
                    &folder.id,
                    &folder.name,
                    normalized,
                    folder.sort_order,
                    folder.created_at,
                ])?;
            }
        }
        {
            let mut ins_item = tx.prepare(
                "INSERT INTO user_folder_items \
                 (folder_id, ref_kind, ref_key, sort_order, added_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )?;
            for item in items {
                ins_item.execute(params![
                    &item.folder_id,
                    &item.ref_kind,
                    &item.ref_key,
                    item.sort_order,
                    item.added_at,
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Return every user folder ordered by `sort_order` then name (for
    /// roundtrip tests and full-tree inspection — no parent filter).
    pub fn list_all_user_folders(&self) -> StorageResult<Vec<UserFolder>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, parent_id, sort_order, created_at
             FROM user_folders ORDER BY sort_order, name COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], row_to_folder)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    /// Return every user-folder item ordered by `folder_id` then `sort_order`
    /// (for roundtrip tests and full-tree inspection).
    pub fn list_all_user_folder_items(&self) -> StorageResult<Vec<UserFolderItem>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT folder_id, ref_kind, ref_key, sort_order, added_at
             FROM user_folder_items ORDER BY folder_id, sort_order",
        )?;
        let rows = stmt.query_map([], row_to_folder_item)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    // ── Manga (schema v4) ─────────────────────────────────────────────────────

    pub fn list_mangas(&self) -> StorageResult<Vec<Manga>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, source_name, remote_path, title, author, series, volume,
                    chapter_number, page_count, cover_state, format,
                    remote_missing, page_turn, rev, updated_at
             FROM mangas ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], row_to_manga)?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    pub fn get_manga(&self, id: &str) -> StorageResult<Option<Manga>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, source_name, remote_path, title, author, series, volume,
                    chapter_number, page_count, cover_state, format,
                    remote_missing, page_turn, rev, updated_at
             FROM mangas WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_manga(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn upsert_manga(&self, m: &Manga) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO mangas
             (id, source_name, remote_path, title, author, series, volume,
              chapter_number, page_count, cover_state, format,
              remote_missing, page_turn, rev, updated_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
            params![
                &m.id,
                &m.source_name,
                &m.remote_path,
                &m.title,
                &m.author,
                &m.series,
                &m.volume,
                &m.chapter_number,
                m.page_count,
                m.cover_state,
                &m.format,
                m.remote_missing,
                &m.page_turn,
                m.rev,
                &m.updated_at,
            ],
        )?;
        Ok(())
    }

    /// Update `cover_state` for a single manga row.
    /// Bumps `rev` only when the value actually changes; no-op otherwise.
    pub fn set_manga_cover_state(&self, id: &str, cover_state: i64) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let prev: Option<i64> = conn
            .query_row(
                "SELECT cover_state FROM mangas WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .ok();
        if prev == Some(cover_state) {
            return Ok(());
        }
        conn.execute(
            "UPDATE mangas SET cover_state = ?1, rev = rev + 1 WHERE id = ?2",
            params![cover_state, id],
        )?;
        Ok(())
    }

    /// Update `cover_state` for a single track row.
    /// Bumps `rev` only when the value actually changes; no-op otherwise.
    pub fn set_track_cover_state(&self, id: &str, cover_state: i64) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let prev: Option<i64> = conn
            .query_row(
                "SELECT cover_state FROM tracks WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .ok();
        if prev == Some(cover_state) {
            return Ok(());
        }
        conn.execute(
            "UPDATE tracks SET cover_state = ?1, rev = rev + 1 WHERE id = ?2",
            params![cover_state, id],
        )?;
        Ok(())
    }

    /// Update `cover_state` for a single CUE slice row.
    /// Bumps `rev` only when the value actually changes; no-op otherwise.
    pub fn set_cue_slice_cover_state(&self, music_id: &str, cover_state: i64) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let prev: Option<i64> = conn
            .query_row(
                "SELECT cover_state FROM cue_slices WHERE music_id = ?1",
                params![music_id],
                |row| row.get(0),
            )
            .ok();
        if prev == Some(cover_state) {
            return Ok(());
        }
        conn.execute(
            "UPDATE cue_slices SET cover_state = ?1, rev = rev + 1 WHERE music_id = ?2",
            params![cover_state, music_id],
        )?;
        Ok(())
    }

    /// Delete a manga. Cascades to `manga_pages` and `manga_progress`. Appends
    /// a tombstone row to `deleted_mangas` using `manga_sync_key` (Android-
    /// compatible: images format → manga id; containers → source + NUL + path).
    pub fn delete_manga(&self, id: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        // Look up the manga to build the tombstone.
        let (source_name, remote_path, format, rev) = {
            let mut stmt = conn.prepare(
                "SELECT source_name, remote_path, format, rev FROM mangas WHERE id = ?1",
            )?;
            let mut rows = stmt.query(params![id])?;
            match rows.next()? {
                Some(r) => (
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ),
                None => return Err(StorageError::NotFound(id.to_string())),
            }
        };
        let sync_key = manga_sync_key(id, &format, &source_name, &remote_path);
        let deleted_at = Utc::now().to_rfc3339();
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO deleted_mangas
             (manga_id, source_name, remote_path, sync_key, rev, deleted_at, pushed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
            params![id, &source_name, &remote_path, &sync_key, rev, &deleted_at],
        )?;
        // ON DELETE CASCADE removes manga_pages and manga_progress.
        tx.execute("DELETE FROM mangas WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn list_pages(&self, manga_id: &str) -> StorageResult<Vec<MangaPage>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT manga_id, page_index, rel_path
             FROM manga_pages WHERE manga_id = ?1 ORDER BY page_index",
        )?;
        let rows = stmt.query_map(params![manga_id], |row| {
            Ok(MangaPage {
                manga_id: row.get(0)?,
                page_index: row.get(1)?,
                rel_path: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Atomically replace all pages for a manga.
    pub fn replace_pages(&self, manga_id: &str, pages: &[MangaPage]) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM manga_pages WHERE manga_id = ?1",
            params![manga_id],
        )?;
        for p in pages {
            tx.execute(
                "INSERT INTO manga_pages (manga_id, page_index, rel_path) VALUES (?1, ?2, ?3)",
                params![&p.manga_id, p.page_index, &p.rel_path],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_progress(&self, manga_id: &str) -> StorageResult<Option<MangaProgress>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT manga_id, page_index, updated_at
             FROM manga_progress WHERE manga_id = ?1",
        )?;
        let mut rows = stmt.query(params![manga_id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(MangaProgress {
                manga_id: row.get(0)?,
                page_index: row.get(1)?,
                updated_at: row.get(2)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn set_progress(&self, manga_id: &str, page_index: i64) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let updated_at = Utc::now().to_rfc3339();
        conn.execute(
            "INSERT OR REPLACE INTO manga_progress (manga_id, page_index, updated_at)
             VALUES (?1, ?2, ?3)",
            params![manga_id, page_index, &updated_at],
        )?;
        Ok(())
    }

    pub fn list_progress(&self) -> StorageResult<Vec<MangaProgress>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT manga_id, page_index, updated_at
             FROM manga_progress ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(MangaProgress {
                manga_id: row.get(0)?,
                page_index: row.get(1)?,
                updated_at: row.get(2)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    // ── Deleted mangas (tombstones for sync) ──────────────────────────────────

    pub fn list_deleted_mangas(&self) -> StorageResult<Vec<DeletedManga>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT manga_id, source_name, remote_path, sync_key, rev, deleted_at, pushed
             FROM deleted_mangas ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(DeletedManga {
                manga_id: row.get(0)?,
                source_name: row.get(1)?,
                remote_path: row.get(2)?,
                sync_key: row.get(3)?,
                rev: row.get(4)?,
                deleted_at: row.get(5)?,
                pushed: row.get(6)?,
            })
        })?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    pub fn list_unpushed_deleted_mangas(&self) -> StorageResult<Vec<DeletedManga>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT manga_id, source_name, remote_path, sync_key, rev, deleted_at, pushed
             FROM deleted_mangas WHERE pushed = 0 ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(DeletedManga {
                manga_id: row.get(0)?,
                source_name: row.get(1)?,
                remote_path: row.get(2)?,
                sync_key: row.get(3)?,
                rev: row.get(4)?,
                deleted_at: row.get(5)?,
                pushed: row.get(6)?,
            })
        })?;
        rows.map(|r| r.map_err(StorageError::from)).collect()
    }

    /// Mark deleted_mangas rows as pushed, identified by `rev`.
    pub fn mark_deleted_mangas_pushed(&self, revs: &[i64]) -> StorageResult<()> {
        if revs.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for rev in revs {
            tx.execute(
                "UPDATE deleted_mangas SET pushed = 1 WHERE rev = ?1",
                params![rev],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Remove a single deleted_manga tombstone row by its `sync_key`.
    pub fn clear_deleted_manga(&self, sync_key: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM deleted_mangas WHERE sync_key = ?1",
            params![sync_key],
        )?;
        Ok(())
    }

    /// Insert or replace a `deleted_mangas` tombstone row.
    ///
    /// Mirrors [`upsert_deleted_track`] for the manga tombstone table. The
    /// `rev` column is nullable; pass `None` when the server-assigned rev is
    /// not yet known (the row will be assigned one on push).
    pub fn upsert_deleted_manga(&self, m: &DeletedManga) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO deleted_mangas
             (manga_id, source_name, remote_path, sync_key, rev, deleted_at, pushed)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &m.manga_id,
                &m.source_name,
                &m.remote_path,
                &m.sync_key,
                m.rev,
                &m.deleted_at,
                m.pushed,
            ],
        )?;
        Ok(())
    }

    /// Remove all deleted_manga tombstones (used after a full cloud rebuild).
    pub fn clear_all_deleted_mangas(&self) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM deleted_mangas", [])?;
        Ok(())
    }

    /// Upsert reading progress, preserving the caller's `updated_at` timestamp.
    ///
    /// Unlike [`set_progress`] (which stamps `Utc::now()`), this method is
    /// intended for adopting cloud-side progress entries where the remote
    /// timestamp must be preserved.
    pub fn upsert_progress(&self, progress: &MangaProgress) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO manga_progress (manga_id, page_index, updated_at)
             VALUES (?1, ?2, ?3)",
            params![
                &progress.manga_id,
                progress.page_index,
                &progress.updated_at
            ],
        )?;
        Ok(())
    }

    /// Return distinct non-null series tags with their derived IDs.
    pub fn list_series_tags(&self) -> StorageResult<Vec<SeriesTag>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT series FROM mangas
             WHERE series IS NOT NULL ORDER BY series COLLATE NOCASE",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            let title = r?;
            out.push(SeriesTag {
                id: series_id_for_title(&title),
                title,
            });
        }
        Ok(out)
    }

    // ── Track deletion by account (v5) ────────────────────────────────────────

    /// Delete all tracks for a given account_id. Returns number of rows deleted.
    pub fn delete_tracks_by_account(&self, account_id: &str) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "DELETE FROM tracks WHERE account_id = ?1",
            params![account_id],
        )?;
        drop(conn);
        // Rebuild FTS to remove deleted tracks
        self.rebuild_fts_from_tracks()?;
        self.prune_orphan_aggregates()?;
        Ok(n)
    }

    // ── Clear operations (v5) ─────────────────────────────────────────────────

    /// Clear all library-persisted data except accounts and non-library KV keys.
    ///
    /// Clears: tracks, albums, artists, cue_albums, cue_slices, playlists,
    /// playlist_entries, user_folders, user_folder_items, mangas, manga_pages,
    /// manga_progress, deleted_mangas, deleted tombstone table, FTS.
    ///
    /// Does NOT delete: accounts, kv_store.
    pub fn clear_library_all(&self) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;

        // Order matters: child tables first to satisfy FK constraints.
        tx.execute("DELETE FROM playlist_entries", [])?;
        tx.execute("DELETE FROM playlists", [])?;
        tx.execute("DELETE FROM user_folder_items", [])?;
        tx.execute("DELETE FROM user_folders", [])?;
        tx.execute("DELETE FROM cue_slices", [])?;
        tx.execute("DELETE FROM cue_albums", [])?;
        tx.execute("DELETE FROM tracks", [])?;
        tx.execute("DELETE FROM albums", [])?;
        tx.execute("DELETE FROM artists", [])?;
        tx.execute("DELETE FROM manga_pages", [])?;
        tx.execute("DELETE FROM manga_progress", [])?;
        tx.execute("DELETE FROM mangas", [])?;
        tx.execute("DELETE FROM deleted_mangas", [])?;
        tx.execute("DELETE FROM deleted_tracks", [])?;
        tx.execute("DELETE FROM deleted", [])?;
        tx.execute("DELETE FROM tracks_fts", [])?;

        tx.commit()?;
        Ok(())
    }

    /// Clear library index: tracks, CUE tables, track tombstones, and FTS.
    ///
    /// Does NOT clear: playlists, user_folders, mangas, accounts.
    pub fn clear_library_index(&self) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;

        tx.execute("DELETE FROM cue_slices", [])?;
        tx.execute("DELETE FROM cue_albums", [])?;
        tx.execute("DELETE FROM tracks", [])?;
        tx.execute("DELETE FROM albums", [])?;
        tx.execute("DELETE FROM artists", [])?;
        tx.execute("DELETE FROM deleted_tracks", [])?;
        tx.execute("DELETE FROM deleted", [])?;
        tx.execute("DELETE FROM tracks_fts", [])?;

        tx.commit()?;
        Ok(())
    }

    /// Wipe manga index only: mangas, pages, deleted_mangas, and manga sync_state
    /// cursor rows (`manga:` prefix). Keeps manga_progress (reading position) and
    /// does not touch music / accounts / playlists.
    pub fn clear_manga_index(&self) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;

        tx.execute("DELETE FROM manga_pages", [])?;
        tx.execute("DELETE FROM mangas", [])?;
        tx.execute("DELETE FROM deleted_mangas", [])?;
        tx.execute("DELETE FROM sync_state WHERE remote_key LIKE 'manga:%'", [])?;

        tx.commit()?;
        Ok(())
    }

    // ── CUE operations (v5) ───────────────────────────────────────────────────

    pub fn upsert_cue_album(&self, album: &CueAlbum) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO cue_albums
             (cue_id, source_name, cue_remote_path, title, performer, cache_group_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                &album.cue_id,
                &album.source_name,
                &album.cue_remote_path,
                &album.title,
                &album.performer,
                &album.cache_group_id,
                &album.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn upsert_cue_slice(&self, slice: &CueSlice) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO cue_slices
             (music_id, cue_id, audio_music_id, source_name, remote_path, file_name,
              track_index, title, artist, album_artist, album, duration_ms,
              track_number, track_total, disc_number, disc_total, year, genre,
              bitrate, sample_rate, cover_state, audio_remote_path,
              clip_start_ms, clip_end_ms, cache_group_id, rev,
              last_downloaded_at, last_tag_read_at, remote_missing)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29)",
            params![
                &slice.music_id,
                &slice.cue_id,
                &slice.audio_music_id,
                &slice.source_name,
                &slice.remote_path,
                &slice.file_name,
                slice.track_index,
                &slice.title,
                &slice.artist,
                &slice.album_artist,
                &slice.album,
                slice.duration_ms,
                slice.track_number,
                slice.track_total,
                slice.disc_number,
                slice.disc_total,
                slice.year,
                &slice.genre,
                slice.bitrate,
                slice.sample_rate,
                slice.cover_state,
                &slice.audio_remote_path,
                slice.clip_start_ms,
                slice.clip_end_ms,
                &slice.cache_group_id,
                slice.rev,
                &slice.last_downloaded_at,
                &slice.last_tag_read_at,
                slice.remote_missing,
            ],
        )?;
        Ok(())
    }

    /// Delete a CUE slice by music_id. Returns number of rows deleted.
    pub fn delete_cue_slice(&self, music_id: &str) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        let n = conn.execute(
            "DELETE FROM cue_slices WHERE music_id = ?1",
            params![music_id],
        )?;
        Ok(n)
    }

    /// Delete a CUE album and its slices (CASCADE handles slices).
    pub fn delete_cue_album(&self, source_name: &str, cue_remote_path: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM cue_albums WHERE source_name = ?1 AND cue_remote_path = ?2",
            params![source_name, cue_remote_path],
        )?;
        Ok(())
    }

    /// Count remaining slices for a CUE album.
    pub fn remaining_slices_for_cue(
        &self,
        source_name: &str,
        cue_remote_path: &str,
    ) -> StorageResult<i64> {
        let conn = self.conn.lock().unwrap();
        // Find the cue_id first
        let cue_id: Option<String> = conn
            .query_row(
                "SELECT cue_id FROM cue_albums WHERE source_name = ?1 AND cue_remote_path = ?2",
                params![source_name, cue_remote_path],
                |r| r.get(0),
            )
            .optional()?;

        match cue_id {
            Some(id) => {
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM cue_slices WHERE cue_id = ?1",
                    params![id],
                    |r| r.get(0),
                )?;
                Ok(count)
            }
            None => Ok(0),
        }
    }

    /// List all CUE albums (for backup create).
    pub fn list_cue_albums(&self) -> StorageResult<Vec<CueAlbum>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT cue_id, source_name, cue_remote_path, title, performer, cache_group_id, created_at
             FROM cue_albums ORDER BY cue_id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(CueAlbum {
                cue_id: row.get(0)?,
                source_name: row.get(1)?,
                cue_remote_path: row.get(2)?,
                title: row.get(3)?,
                performer: row.get(4)?,
                cache_group_id: row.get(5)?,
                created_at: row.get(6)?,
            })
        })?;
        let mut result = Vec::new();
        for r in rows {
            result.push(r?);
        }
        Ok(result)
    }

    /// List all CUE slices (for backup create).
    pub fn list_cue_slices(&self) -> StorageResult<Vec<CueSlice>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT music_id, cue_id, audio_music_id, source_name, remote_path, file_name,
                    track_index, title, artist, album_artist, album, duration_ms,
                    track_number, track_total, disc_number, disc_total, year, genre,
                    bitrate, sample_rate, cover_state, audio_remote_path,
                    clip_start_ms, clip_end_ms, cache_group_id, rev,
                    last_downloaded_at, last_tag_read_at, remote_missing
             FROM cue_slices ORDER BY cue_id ASC, track_index ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(CueSlice {
                music_id: row.get(0)?,
                cue_id: row.get(1)?,
                audio_music_id: row.get(2)?,
                source_name: row.get(3)?,
                remote_path: row.get(4)?,
                file_name: row.get(5)?,
                track_index: row.get(6)?,
                title: row.get(7)?,
                artist: row.get(8)?,
                album_artist: row.get(9)?,
                album: row.get(10)?,
                duration_ms: row.get(11)?,
                track_number: row.get(12)?,
                track_total: row.get(13)?,
                disc_number: row.get(14)?,
                disc_total: row.get(15)?,
                year: row.get(16)?,
                genre: row.get(17)?,
                bitrate: row.get(18)?,
                sample_rate: row.get(19)?,
                cover_state: row.get(20)?,
                audio_remote_path: row.get(21)?,
                clip_start_ms: row.get(22)?,
                clip_end_ms: row.get(23)?,
                cache_group_id: row.get(24)?,
                rev: row.get(25)?,
                last_downloaded_at: row.get(26)?,
                last_tag_read_at: row.get(27)?,
                remote_missing: row.get(28)?,
            })
        })?;
        let mut result = Vec::new();
        for r in rows {
            result.push(r?);
        }
        Ok(result)
    }

    /// Get a track by account_id (source name) and remote path.
    /// Returns `None` if no matching row exists.
    pub fn get_track_by_source_path(
        &self,
        account_id: &str,
        remote_path: &str,
    ) -> StorageResult<Option<LibraryTrack>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, title, artist, remote_path, account_id, size, modified,
                    album_id, artist_id, duration_ms, genre, track_number, disc_number, year, mime_type,
                    album, album_artist, rev, cover_state
             FROM tracks WHERE account_id = ?1 AND remote_path = ?2 LIMIT 1",
        )?;
        let mut rows = stmt.query(params![account_id, remote_path])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_track(row)?))
        } else {
            Ok(None)
        }
    }

    /// Get a CUE slice by source name and remote path.
    /// Returns `None` if no matching row exists.
    pub fn get_cue_slice_by_source_path(
        &self,
        source_name: &str,
        remote_path: &str,
    ) -> StorageResult<Option<CueSlice>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT music_id, cue_id, audio_music_id, source_name, remote_path, file_name,
                    track_index, title, artist, album_artist, album, duration_ms,
                    track_number, track_total, disc_number, disc_total, year, genre,
                    bitrate, sample_rate, cover_state, audio_remote_path,
                    clip_start_ms, clip_end_ms, cache_group_id, rev,
                    last_downloaded_at, last_tag_read_at, remote_missing
             FROM cue_slices WHERE source_name = ?1 AND remote_path = ?2 LIMIT 1",
        )?;
        let mut rows = stmt.query(params![source_name, remote_path])?;
        if let Some(row) = rows.next()? {
            Ok(Some(CueSlice {
                music_id: row.get(0)?,
                cue_id: row.get(1)?,
                audio_music_id: row.get(2)?,
                source_name: row.get(3)?,
                remote_path: row.get(4)?,
                file_name: row.get(5)?,
                track_index: row.get(6)?,
                title: row.get(7)?,
                artist: row.get(8)?,
                album_artist: row.get(9)?,
                album: row.get(10)?,
                duration_ms: row.get(11)?,
                track_number: row.get(12)?,
                track_total: row.get(13)?,
                disc_number: row.get(14)?,
                disc_total: row.get(15)?,
                year: row.get(16)?,
                genre: row.get(17)?,
                bitrate: row.get(18)?,
                sample_rate: row.get(19)?,
                cover_state: row.get(20)?,
                audio_remote_path: row.get(21)?,
                clip_start_ms: row.get(22)?,
                clip_end_ms: row.get(23)?,
                cache_group_id: row.get(24)?,
                rev: row.get(25)?,
                last_downloaded_at: row.get(26)?,
                last_tag_read_at: row.get(27)?,
                remote_missing: row.get(28)?,
            }))
        } else {
            Ok(None)
        }
    }

    /// Get the CUE album that owns the slice with the given `music_id`.
    /// Resolves `cue_id` from `cue_slices`, then loads from `cue_albums`.
    pub fn cue_album_for_slice(&self, slice_music_id: &str) -> StorageResult<Option<CueAlbum>> {
        let conn = self.conn.lock().unwrap();
        let cue_id: Option<String> = conn
            .query_row(
                "SELECT cue_id FROM cue_slices WHERE music_id = ?1",
                params![slice_music_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(cue_id) = cue_id else {
            return Ok(None);
        };
        Ok(conn
            .query_row(
                "SELECT cue_id, source_name, cue_remote_path, title, performer, cache_group_id, created_at
                 FROM cue_albums WHERE cue_id = ?1",
                params![cue_id],
                |row| {
                    Ok(CueAlbum {
                        cue_id: row.get(0)?,
                        source_name: row.get(1)?,
                        cue_remote_path: row.get(2)?,
                        title: row.get(3)?,
                        performer: row.get(4)?,
                        cache_group_id: row.get(5)?,
                        created_at: row.get(6)?,
                    })
                },
            )
            .optional()?)
    }

    /// List all slices for a CUE album by `cue_id`, ordered by `track_index ASC`.
    pub fn list_cue_slices_for_cue(&self, cue_id: &str) -> StorageResult<Vec<CueSlice>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT music_id, cue_id, audio_music_id, source_name, remote_path, file_name,
                    track_index, title, artist, album_artist, album, duration_ms,
                    track_number, track_total, disc_number, disc_total, year, genre,
                    bitrate, sample_rate, cover_state, audio_remote_path,
                    clip_start_ms, clip_end_ms, cache_group_id, rev,
                    last_downloaded_at, last_tag_read_at, remote_missing
             FROM cue_slices WHERE cue_id = ?1 ORDER BY track_index ASC",
        )?;
        let rows = stmt.query_map(params![cue_id], |row| {
            Ok(CueSlice {
                music_id: row.get(0)?,
                cue_id: row.get(1)?,
                audio_music_id: row.get(2)?,
                source_name: row.get(3)?,
                remote_path: row.get(4)?,
                file_name: row.get(5)?,
                track_index: row.get(6)?,
                title: row.get(7)?,
                artist: row.get(8)?,
                album_artist: row.get(9)?,
                album: row.get(10)?,
                duration_ms: row.get(11)?,
                track_number: row.get(12)?,
                track_total: row.get(13)?,
                disc_number: row.get(14)?,
                disc_total: row.get(15)?,
                year: row.get(16)?,
                genre: row.get(17)?,
                bitrate: row.get(18)?,
                sample_rate: row.get(19)?,
                cover_state: row.get(20)?,
                audio_remote_path: row.get(21)?,
                clip_start_ms: row.get(22)?,
                clip_end_ms: row.get(23)?,
                cache_group_id: row.get(24)?,
                rev: row.get(25)?,
                last_downloaded_at: row.get(26)?,
                last_tag_read_at: row.get(27)?,
                remote_missing: row.get(28)?,
            })
        })?;
        let mut result = Vec::new();
        for r in rows {
            result.push(r?);
        }
        Ok(result)
    }

    // ── Deleted tracks (v6 tombstones) ────────────────────────────────────────

    pub fn upsert_deleted_track(&self, track: &DeletedTrack) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO deleted_tracks
             (source_name, remote_path, rev, deleted_at, pushed)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                &track.source_name,
                &track.remote_path,
                track.rev,
                &track.deleted_at,
                track.pushed,
            ],
        )?;
        Ok(())
    }

    pub fn clear_deleted_track(&self, source_name: &str, remote_path: &str) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM deleted_tracks WHERE source_name = ?1 AND remote_path = ?2",
            params![source_name, remote_path],
        )?;
        Ok(())
    }

    pub fn list_deleted_tracks(&self) -> StorageResult<Vec<DeletedTrack>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT source_name, remote_path, rev, deleted_at, pushed
             FROM deleted_tracks ORDER BY rev ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(DeletedTrack {
                source_name: row.get(0)?,
                remote_path: row.get(1)?,
                rev: row.get(2)?,
                deleted_at: row.get(3)?,
                pushed: row.get(4)?,
            })
        })?;
        let mut result = Vec::new();
        for r in rows {
            result.push(r?);
        }
        Ok(result)
    }

    pub fn list_unpushed_deleted_tracks(&self) -> StorageResult<Vec<DeletedTrack>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT source_name, remote_path, rev, deleted_at, pushed
             FROM deleted_tracks WHERE pushed = 0 ORDER BY rev ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(DeletedTrack {
                source_name: row.get(0)?,
                remote_path: row.get(1)?,
                rev: row.get(2)?,
                deleted_at: row.get(3)?,
                pushed: row.get(4)?,
            })
        })?;
        let mut result = Vec::new();
        for r in rows {
            result.push(r?);
        }
        Ok(result)
    }

    pub fn mark_deleted_tracks_pushed(&self, revs: &[i64]) -> StorageResult<()> {
        if revs.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for rev in revs {
            tx.execute(
                "UPDATE deleted_tracks SET pushed = 1 WHERE rev = ?1",
                params![rev],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn purge_deleted_tracks_up_to(&self, up_to: i64) -> StorageResult<usize> {
        let conn = self.conn.lock().unwrap();
        let deleted = conn.execute(
            "DELETE FROM deleted_tracks WHERE pushed = 1 AND rev <= ?1",
            params![up_to],
        )?;
        Ok(deleted)
    }

    pub fn tombstoned_remote_paths(&self, source_name: &str) -> StorageResult<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT remote_path FROM deleted_tracks WHERE source_name = ?1")?;
        let rows = stmt.query_map(params![source_name], |row| row.get(0))?;
        let mut result = Vec::new();
        for r in rows {
            result.push(r?);
        }
        Ok(result)
    }

    // ── Revision clock + sync bookkeeping (v18) ───────────────────────────────

    /// Strictly increasing revision for library rows (a hybrid logical clock).
    ///
    /// `rev = max(now_millis, high_water + 1)` with the high-water mark persisted
    /// in `kv_store`: a wall clock that jumps backwards (or two writes in the
    /// same millisecond) can no longer make a newer row look older than an older
    /// one — that was §2.7 of the sync-correctness contract.
    pub fn next_rev(&self) -> StorageResult<i64> {
        let now = Utc::now().timestamp_millis();
        let rev = now.max(self.rev_high_water()? + 1);
        self.save_kv(REV_WATERMARK_KEY, &rev.to_string())?;
        Ok(rev)
    }

    /// Raise the revision high-water mark to a revision received from another
    /// device, so subsequently generated local revisions stay strictly greater.
    pub fn observe_rev(&self, rev: i64) -> StorageResult<()> {
        if rev > 0 && rev > self.rev_high_water()? {
            self.save_kv(REV_WATERMARK_KEY, &rev.to_string())?;
        }
        Ok(())
    }

    fn rev_high_water(&self) -> StorageResult<i64> {
        Ok(self
            .load_kv(REV_WATERMARK_KEY)?
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(0))
    }

    /// The `rev` a track had when it was last confirmed on the remote.
    /// `0` means "never synced".
    pub fn track_synced_rev(&self, id: &str) -> StorageResult<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT synced_rev FROM tracks WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
        .map(|value| value.unwrap_or(0))
        .map_err(StorageError::from)
    }

    /// Every live track's `synced_rev`, keyed by row id (one query per sync).
    pub fn list_track_synced_revs(&self) -> StorageResult<HashMap<String, i64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, synced_rev FROM tracks")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, rev) = row?;
            out.insert(id, rev);
        }
        Ok(out)
    }

    pub fn set_track_synced_rev(&self, id: &str, rev: i64) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE tracks SET synced_rev = ?1 WHERE id = ?2",
            params![rev, id],
        )?;
        Ok(())
    }

    /// Batch form used by the sync engines (single transaction).
    pub fn set_track_synced_revs(&self, revs: &HashMap<String, i64>) -> StorageResult<()> {
        if revs.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for (id, rev) in revs {
            tx.execute(
                "UPDATE tracks SET synced_rev = ?1 WHERE id = ?2",
                params![rev, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The `rev` a manga had when it was last confirmed on the remote.
    pub fn manga_synced_rev(&self, id: &str) -> StorageResult<i64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT synced_rev FROM mangas WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .optional()
        .map(|value| value.unwrap_or(0))
        .map_err(StorageError::from)
    }

    /// Every live manga's `synced_rev`, keyed by row id.
    pub fn list_manga_synced_revs(&self) -> StorageResult<HashMap<String, i64>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT id, synced_rev FROM mangas")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, rev) = row?;
            out.insert(id, rev);
        }
        Ok(out)
    }

    pub fn set_manga_synced_rev(&self, id: &str, rev: i64) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE mangas SET synced_rev = ?1 WHERE id = ?2",
            params![rev, id],
        )?;
        Ok(())
    }

    /// Batch form used by the manga sync engine (single transaction).
    pub fn set_manga_synced_revs(&self, revs: &HashMap<String, i64>) -> StorageResult<()> {
        if revs.is_empty() {
            return Ok(());
        }
        let conn = self.conn.lock().unwrap();
        let tx = conn.unchecked_transaction()?;
        for (id, rev) in revs {
            tx.execute(
                "UPDATE mangas SET synced_rev = ?1 WHERE id = ?2",
                params![rev, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    // ── Sync state (v6 cursors) ───────────────────────────────────────────────

    pub fn get_sync_state(&self, remote_key: &str) -> StorageResult<Option<SyncState>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT remote_key, last_seq, base_up_to, parts, updated_at
             FROM sync_state WHERE remote_key = ?1",
            params![remote_key],
            |row| {
                Ok(SyncState {
                    remote_key: row.get(0)?,
                    last_seq: row.get(1)?,
                    base_up_to: row.get(2)?,
                    parts: row.get(3)?,
                    updated_at: row.get(4)?,
                })
            },
        )
        .optional()
        .map_err(StorageError::from)
    }

    pub fn save_sync_state(&self, state: &SyncState) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO sync_state
             (remote_key, last_seq, base_up_to, parts, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                &state.remote_key,
                state.last_seq,
                state.base_up_to,
                &state.parts,
                &state.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn clear_sync_state(&self, prefix: Option<&str>) -> StorageResult<()> {
        let conn = self.conn.lock().unwrap();
        match prefix {
            None => {
                conn.execute("DELETE FROM sync_state", [])?;
            }
            Some(p) => {
                let pattern = format!("{}%", p);
                conn.execute(
                    "DELETE FROM sync_state WHERE remote_key LIKE ?1",
                    params![pattern],
                )?;
            }
        }
        Ok(())
    }

    // ── Migration / verify tooling ─────────────────────────────────────────────

    /// Compare an Android-schema sqflite DB against this Core DB.
    ///
    /// Reads the old DB at `old_db_path` and compares tables: tracks,
    /// deleted_tracks, sync_state. Does not import or mutate either DB.
    ///
    /// Returns a report showing row counts, missing/extra keys, and field mismatches.
    pub fn compare_with_sqflite(
        old_db_path: &std::path::Path,
        dest: &LibraryDatabase,
    ) -> StorageResult<CompareReport> {
        // ── Open old DB read-only ─────────────────────────────────────────────
        let old = Connection::open_with_flags(old_db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|e| {
                StorageError::Database(format!("cannot open old db {}: {e}", old_db_path.display()))
            })?;

        let tracks_diff = compare_tracks(&old, dest)?;
        let deleted_tracks_diff = compare_deleted_tracks(&old, dest)?;
        let sync_state_diff = compare_sync_state(&old, dest)?;

        let ok = tracks_diff.is_ok() && deleted_tracks_diff.is_ok() && sync_state_diff.is_ok();

        Ok(CompareReport {
            tracks: tracks_diff,
            deleted_tracks: deleted_tracks_diff,
            sync_state: sync_state_diff,
            ok,
        })
    }
}

// ── Playlist models (storage-local; identity aligns with wdmm-core) ──────────

/// A playlist row. `updated_at` drives last-write-wins sync semantics.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A playlist entry — a reference to a track (identity + display fields),
/// per docs/10-PLAYLIST-FORMAT.md §4.2 ENTRIES. Tags are never copied; the
/// library resolves display data from `music_id`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PlaylistEntry {
    pub playlist_id: String,
    /// Zero-based position within the playlist.
    pub position: i64,
    /// SHA-1 track identity (wdmm-core::identity::track_identity).
    pub music_id: String,
    pub source_name: String,
    pub remote_path: String,
    pub title: String,
    /// Duration in milliseconds (0 if unknown).
    pub duration_ms: i64,
    /// CUE slice number when this entry came from a cue sheet (v21).
    #[serde(default)]
    pub cue_track_index: Option<i64>,
    /// True once the remote source no longer holds this file (v21).
    #[serde(default)]
    pub remote_missing: bool,
}

// ── User folder models (schema v3) ─────────────────────────────────────────

/// A user-created folder in the library hierarchy.
///
/// `parent_id = None` means the folder is a direct child of the virtual root
/// (`我的文件夹` / Android `kUserFolderRootId = "root"`). The virtual root has
/// no DB row; its leaf references live in `user_folder_items` with
/// `folder_id = "root"`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UserFolder {
    pub id: String,
    pub name: String,
    pub parent_id: Option<String>,
    pub sort_order: i64,
    /// Unix timestamp (seconds).
    pub created_at: i64,
}

/// An item reference within a user folder.
///
/// `folder_id` may be `"root"` (the virtual root; no corresponding DB row).
/// `ref_kind` is one of `"album"`, `"artist"`, `"genre"`, `"track"`, `"manga"`,
/// or `"mangaSeries"` (mirrors Android `UserFolderRefKind`). Storage accepts any
/// non-empty string; the above values are the canonical Android set.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct UserFolderItem {
    pub folder_id: String,
    pub ref_kind: String,
    pub ref_key: String,
    pub sort_order: i64,
    /// Unix timestamp (seconds).
    pub added_at: i64,
}

/// RFC-3339 timestamp with milliseconds, the format the sync documents use.
fn now_iso8601() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn ts_to_dt(ts: i64) -> StorageResult<DateTime<Utc>> {
    DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.with_timezone(&Utc))
        .ok_or_else(|| StorageError::Database(format!("invalid timestamp {ts}")))
}

/// Map a rusqlite `Row` (15-column manga select) to a [`Manga`].
fn row_to_manga(row: &rusqlite::Row<'_>) -> rusqlite::Result<Manga> {
    Ok(Manga {
        id: row.get(0)?,
        source_name: row.get(1)?,
        remote_path: row.get(2)?,
        title: row.get(3)?,
        author: row.get(4)?,
        series: row.get(5)?,
        volume: row.get(6)?,
        chapter_number: row.get(7)?,
        page_count: row.get(8)?,
        cover_state: row.get(9)?,
        format: row.get(10)?,
        remote_missing: row.get(11)?,
        page_turn: row.get(12)?,
        rev: row.get(13)?,
        updated_at: row.get(14)?,
    })
}

/// FFI / Dart library-list row: a physical [`LibraryTrack`] or a CUE slice
/// with the clip and cue identity fields Dart [`LibraryTrack`] needs.
#[derive(Debug, Clone, serde::Serialize)]
pub struct LibraryListItem {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist: Option<String>,
    pub remote_path: String,
    pub account_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_name: Option<String>,
    pub size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artist_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album_artist: Option<String>,
    pub duration_ms: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub genre: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_number: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub rev: i64,
    pub cover_state: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_total: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disc_total: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cue_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cue_remote_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cue_track_index: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_music_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_remote_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_start_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_end_ms: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_group_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_missing: Option<i64>,
}

impl LibraryListItem {
    fn from_track(track: &LibraryTrack) -> Self {
        Self {
            id: track.id.clone(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            remote_path: track.remote_path.clone(),
            account_id: track.account_id.clone(),
            source_name: Some(track.account_id.clone()),
            size: track.size,
            modified: track.modified,
            album_id: track.album_id.clone(),
            artist_id: track.artist_id.clone(),
            album: track.album.clone(),
            album_artist: track.album_artist.clone(),
            duration_ms: track.duration_ms,
            genre: track.genre.clone(),
            track_number: track.track_number,
            disc_number: track.disc_number,
            year: track.year,
            mime_type: track.mime_type.clone(),
            rev: track.rev,
            cover_state: track.cover_state,
            file_name: None,
            bitrate: None,
            sample_rate: None,
            track_total: None,
            disc_total: None,
            cue_id: None,
            cue_remote_path: None,
            cue_track_index: None,
            audio_music_id: None,
            audio_remote_path: None,
            clip_start_ms: None,
            clip_end_ms: None,
            cache_group_id: None,
            remote_missing: None,
        }
    }

    fn from_slice(slice: &CueSlice, cue_remote_path: Option<String>) -> Self {
        let title = slice
            .title
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| slice.file_name.clone());
        Self {
            id: slice.music_id.clone(),
            title,
            artist: slice.artist.clone(),
            remote_path: slice.remote_path.clone(),
            account_id: slice.source_name.clone(),
            source_name: Some(slice.source_name.clone()),
            size: 0,
            modified: None,
            album_id: None,
            artist_id: None,
            album: slice.album.clone(),
            album_artist: slice.album_artist.clone(),
            duration_ms: slice.duration_ms.unwrap_or(0),
            genre: slice.genre.clone(),
            track_number: slice.track_number.map(|n| n as i32),
            disc_number: slice.disc_number.map(|n| n as i32),
            year: slice.year.map(|n| n as i32),
            mime_type: None,
            rev: slice.rev,
            cover_state: slice.cover_state,
            file_name: Some(slice.file_name.clone()),
            bitrate: slice.bitrate,
            sample_rate: slice.sample_rate,
            track_total: slice.track_total,
            disc_total: slice.disc_total,
            cue_id: Some(slice.cue_id.clone()),
            cue_remote_path,
            cue_track_index: Some(slice.track_index),
            audio_music_id: Some(slice.audio_music_id.clone()),
            audio_remote_path: slice.audio_remote_path.clone(),
            clip_start_ms: slice.clip_start_ms,
            clip_end_ms: slice.clip_end_ms,
            cache_group_id: slice.cache_group_id.clone(),
            remote_missing: Some(slice.remote_missing),
        }
    }
}

fn cue_remote_path_for(albums: &[CueAlbum], cue_id: &str) -> Option<String> {
    albums
        .iter()
        .find(|a| a.cue_id == cue_id)
        .map(|a| a.cue_remote_path.clone())
}

fn is_sliced_parent(track: &LibraryTrack, slices: &[CueSlice]) -> bool {
    slices.iter().any(|s| {
        s.audio_music_id == track.id
            || (s.source_name == track.account_id
                && s.audio_remote_path
                    .as_deref()
                    .is_some_and(|p| p == track.remote_path))
    })
}

fn merge_library_items(
    tracks: Vec<LibraryTrack>,
    slices: Vec<CueSlice>,
    albums: Vec<CueAlbum>,
) -> Vec<LibraryListItem> {
    let mut items: Vec<LibraryListItem> = tracks
        .into_iter()
        .filter(|t| !is_sliced_parent(t, &slices))
        .map(|t| LibraryListItem::from_track(&t))
        .collect();
    for slice in &slices {
        let cue_path = cue_remote_path_for(&albums, &slice.cue_id);
        items.push(LibraryListItem::from_slice(slice, cue_path));
    }
    items.sort_by_key(|a| a.title.to_lowercase());
    items
}

fn library_item_matches(item: &LibraryListItem, needle: &str) -> bool {
    fn contains(value: &Option<String>, needle: &str) -> bool {
        value
            .as_deref()
            .is_some_and(|s| s.to_lowercase().contains(needle))
    }
    item.title.to_lowercase().contains(needle)
        || contains(&item.artist, needle)
        || contains(&item.album, needle)
        || contains(&item.album_artist, needle)
}

/// Map a rusqlite `Row` (in the v7 column order) to a `LibraryTrack`.
fn row_to_track(row: &rusqlite::Row<'_>) -> rusqlite::Result<LibraryTrack> {
    let modified_ts: Option<i64> = row.get(6)?;
    let modified = modified_ts.and_then(|ts| DateTime::from_timestamp(ts, 0));
    Ok(LibraryTrack {
        id: row.get(0)?,
        title: row.get(1)?,
        artist: row.get(2)?,
        remote_path: row.get(3)?,
        account_id: row.get(4)?,
        size: row.get::<_, i64>(5)? as u64,
        modified,
        album_id: row.get(7)?,
        artist_id: row.get(8)?,
        duration_ms: row.get(9)?,
        genre: row.get(10)?,
        track_number: row.get(11)?,
        disc_number: row.get(12)?,
        year: row.get(13)?,
        mime_type: row.get(14)?,
        album: row.get(15)?,
        album_artist: row.get(16)?,
        rev: row.get(17)?,
        cover_state: row.get(18)?,
    })
}

fn row_to_folder(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserFolder> {
    Ok(UserFolder {
        id: row.get(0)?,
        name: row.get(1)?,
        parent_id: row.get(2)?,
        sort_order: row.get(3)?,
        created_at: row.get(4)?,
    })
}

fn row_to_folder_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserFolderItem> {
    Ok(UserFolderItem {
        folder_id: row.get(0)?,
        ref_kind: row.get(1)?,
        ref_key: row.get(2)?,
        sort_order: row.get(3)?,
        added_at: row.get(4)?,
    })
}

/// Normalise virtual-root sentinels (`None`, `""`, `"root"`) to `None`
/// so SQL can use `parent_id IS NULL`.
fn normalize_parent(parent_id: Option<&str>) -> Option<&str> {
    match parent_id {
        None | Some("") | Some("root") => None,
        Some(s) => Some(s),
    }
}

/// Collect all descendant folder IDs of `root_id` (not including root) using
/// a single recursive CTE — O(1) round-trips regardless of tree depth.
fn collect_descendants(conn: &Connection, root_id: &str) -> StorageResult<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE cte(id) AS (
             SELECT id FROM user_folders WHERE parent_id = ?1
             UNION ALL
             SELECT uf.id FROM user_folders uf INNER JOIN cte ON uf.parent_id = cte.id
         )
         SELECT id FROM cte",
    )?;
    let ids: Vec<String> = stmt
        .query_map(params![root_id], |row| row.get(0))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(ids)
}

// ── Comparison helpers ───────────────────────────────────────────────────────

/// Column names of `table` on `conn`, or `None` if the table does not exist.
/// Used to bridge the Core schema (`account_id` / `id`) with the Android
/// sqflite schema (`source_name` / `music_id`) without hardcoding either.
fn table_columns(conn: &Connection, table: &str) -> Option<Vec<String>> {
    let exists: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            params![table],
            |row| row.get::<_, i64>(0).map(|c| c > 0),
        )
        .unwrap_or(false);
    if !exists {
        return None;
    }
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({})", table))
        .ok()?;
    let cols = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .ok()?
        .filter_map(|r| r.ok())
        .collect();
    Some(cols)
}

/// The old-side tracks source column: `source_name` on Android, else
/// `account_id` on Desktop/legacy, else `None` when neither is present.
fn tracks_source_column(conn: &Connection) -> Option<&'static str> {
    let cols = table_columns(conn, "tracks")?;
    if cols.iter().any(|c| c == "source_name") {
        Some("source_name")
    } else if cols.iter().any(|c| c == "account_id") {
        Some("account_id")
    } else {
        None
    }
}

/// The old-side tracks id column: `music_id` on Android, else `id` on
/// Desktop/legacy, else `None` when neither is present.
fn tracks_id_column(conn: &Connection) -> Option<&'static str> {
    let cols = table_columns(conn, "tracks")?;
    if cols.iter().any(|c| c == "music_id") {
        Some("music_id")
    } else if cols.iter().any(|c| c == "id") {
        Some("id")
    } else {
        None
    }
}

/// File basename of a remote path (last non-empty `/`-segment), used as a
/// title fallback when the old DB has no `title`/empty title.
fn basename_of(remote_path: &str) -> String {
    remote_path
        .rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or(remote_path)
        .to_string()
}

fn compare_tracks(old: &Connection, dest: &LibraryDatabase) -> StorageResult<TableDiff> {
    use std::collections::{HashMap, HashSet};

    // Read sqflite tracks
    let left_map: HashMap<String, (String, String, i64)> = {
        // Check if table exists
        let exists: bool = old
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='tracks'",
                [],
                |row| row.get::<_, i64>(0).map(|c| c > 0),
            )
            .unwrap_or(false);

        if !exists {
            HashMap::new()
        } else {
            // Detect columns via PRAGMA table_info
            let mut has_source_name = false;
            let mut has_account_id = false;
            {
                let mut stmt = old
                    .prepare("PRAGMA table_info(tracks)")
                    .map_err(|e| StorageError::Database(format!("PRAGMA table_info: {e}")))?;
                let rows = stmt.query_map([], |row| {
                    let col_name: String = row.get(1)?;
                    Ok(col_name)
                })?;
                for name in rows.flatten() {
                    if name == "source_name" {
                        has_source_name = true;
                    } else if name == "account_id" {
                        has_account_id = true;
                    }
                }
            }

            // Build SQL based on detected columns
            let sql = if has_source_name {
                "SELECT remote_path, source_name, title, COALESCE(duration_ms, 0) FROM tracks"
            } else if has_account_id {
                "SELECT remote_path, account_id, title, COALESCE(duration_ms, 0) FROM tracks"
            } else {
                // No usable source column; return empty map
                return Ok(TableDiff {
                    left_count: 0,
                    right_count: 0,
                    only_left: vec![],
                    only_right: vec![],
                    field_mismatches: vec![],
                });
            };

            let mut stmt = old
                .prepare(sql)
                .map_err(|e| StorageError::Database(format!("tracks prepare: {e}")))?;

            let rows = stmt
                .query_map([], |row| {
                    let remote_path: String = row.get(0).unwrap_or_default();
                    let src: String = row.get(1).unwrap_or_default();
                    let title: String = row.get(2).unwrap_or_default();
                    let duration_ms: i64 = row.get(3).unwrap_or(0);
                    let key = format!("{}|{}", src, remote_path);
                    Ok((key, (src, title, duration_ms)))
                })
                .map_err(|e| StorageError::Database(format!("tracks query: {e}")))?;

            let mut map = HashMap::new();
            for (k, v) in rows.flatten() {
                map.insert(k, v);
            }
            map
        }
    };

    // Read Core tracks
    let right_map: HashMap<String, (String, String, i64)> = {
        let conn = dest.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT remote_path, account_id, title, COALESCE(duration_ms, 0) FROM tracks",
        )?;
        let rows = stmt.query_map([], |row| {
            let remote_path: String = row.get(0)?;
            let account_id: String = row.get(1)?;
            let title: String = row.get(2)?;
            let duration_ms: i64 = row.get(3)?;
            let key = format!("{}|{}", account_id, remote_path);
            Ok((key, (account_id, title, duration_ms)))
        })?;
        let mut map = HashMap::new();
        for (k, v) in rows.flatten() {
            map.insert(k, v);
        }
        map
    };

    let left_keys: HashSet<_> = left_map.keys().cloned().collect();
    let right_keys: HashSet<_> = right_map.keys().cloned().collect();

    let only_left: Vec<String> = left_keys.difference(&right_keys).cloned().collect();
    let only_right: Vec<String> = right_keys.difference(&left_keys).cloned().collect();

    let mut field_mismatches = Vec::new();
    for key in left_keys.intersection(&right_keys) {
        let (_, l_title, l_dur) = &left_map[key];
        let (_, r_title, r_dur) = &right_map[key];
        if l_title != r_title {
            field_mismatches.push(format!("{}: title {:?}!={:?}", key, l_title, r_title));
        }
        if l_dur != r_dur {
            field_mismatches.push(format!("{}: duration_ms {}!={}", key, l_dur, r_dur));
        }
    }

    Ok(TableDiff {
        left_count: left_map.len(),
        right_count: right_map.len(),
        only_left,
        only_right,
        field_mismatches,
    })
}

fn compare_deleted_tracks(old: &Connection, dest: &LibraryDatabase) -> StorageResult<TableDiff> {
    use std::collections::{HashMap, HashSet};

    // Read sqflite deleted_tracks
    let left_map: HashMap<String, (i64, i64)> = {
        let exists: bool = old
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='deleted_tracks'",
                [],
                |row| row.get::<_, i64>(0).map(|c| c > 0),
            )
            .unwrap_or(false);

        if !exists {
            HashMap::new()
        } else {
            let mut stmt = old
                .prepare("SELECT source_name, remote_path, rev, pushed FROM deleted_tracks")
                .map_err(|e| StorageError::Database(format!("deleted_tracks prepare: {e}")))?;

            let rows = stmt
                .query_map([], |row| {
                    let source_name: String = row.get(0).unwrap_or_default();
                    let remote_path: String = row.get(1).unwrap_or_default();
                    let rev: i64 = row.get(2).unwrap_or(0);
                    let pushed: i64 = row.get(3).unwrap_or(0);
                    let key = format!("{}|{}", source_name, remote_path);
                    Ok((key, (rev, pushed)))
                })
                .map_err(|e| StorageError::Database(format!("deleted_tracks query: {e}")))?;

            let mut map = HashMap::new();
            for (k, v) in rows.flatten() {
                map.insert(k, v);
            }
            map
        }
    };

    // Read Core deleted_tracks
    let right_map: HashMap<String, (i64, i64)> = {
        let tracks = dest.list_deleted_tracks()?;
        let mut map = HashMap::new();
        for t in tracks {
            let key = format!("{}|{}", t.source_name, t.remote_path);
            map.insert(key, (t.rev, t.pushed));
        }
        map
    };

    let left_keys: HashSet<_> = left_map.keys().cloned().collect();
    let right_keys: HashSet<_> = right_map.keys().cloned().collect();

    let only_left: Vec<String> = left_keys.difference(&right_keys).cloned().collect();
    let only_right: Vec<String> = right_keys.difference(&left_keys).cloned().collect();

    let mut field_mismatches = Vec::new();
    for key in left_keys.intersection(&right_keys) {
        let (l_rev, l_pushed) = left_map[key];
        let (r_rev, r_pushed) = right_map[key];
        if l_rev != r_rev {
            field_mismatches.push(format!("{}: rev {}!={}", key, l_rev, r_rev));
        }
        if l_pushed != r_pushed {
            field_mismatches.push(format!("{}: pushed {}!={}", key, l_pushed, r_pushed));
        }
    }

    Ok(TableDiff {
        left_count: left_map.len(),
        right_count: right_map.len(),
        only_left,
        only_right,
        field_mismatches,
    })
}

fn compare_sync_state(old: &Connection, dest: &LibraryDatabase) -> StorageResult<TableDiff> {
    use std::collections::{HashMap, HashSet};

    // Read sqflite sync_state
    let left_map: HashMap<String, (i64, i64, String)> = {
        let exists: bool = old
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='sync_state'",
                [],
                |row| row.get::<_, i64>(0).map(|c| c > 0),
            )
            .unwrap_or(false);

        if !exists {
            HashMap::new()
        } else {
            let mut stmt = old
                .prepare("SELECT remote_key, last_seq, base_up_to, parts FROM sync_state")
                .map_err(|e| StorageError::Database(format!("sync_state prepare: {e}")))?;

            let rows = stmt
                .query_map([], |row| {
                    let remote_key: String = row.get(0).unwrap_or_default();
                    let last_seq: i64 = row.get(1).unwrap_or(0);
                    let base_up_to: i64 = row.get(2).unwrap_or(0);
                    let parts: String = row.get(3).unwrap_or_else(|_| "{}".to_string());
                    Ok((remote_key.clone(), (last_seq, base_up_to, parts)))
                })
                .map_err(|e| StorageError::Database(format!("sync_state query: {e}")))?;

            let mut map = HashMap::new();
            for (k, v) in rows.flatten() {
                map.insert(k, v);
            }
            map
        }
    };

    // Read Core sync_state
    let right_map: HashMap<String, (i64, i64, String)> = {
        let conn = dest.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT remote_key, last_seq, base_up_to, parts FROM sync_state")?;
        let rows = stmt.query_map([], |row| {
            let remote_key: String = row.get(0)?;
            let last_seq: i64 = row.get(1)?;
            let base_up_to: i64 = row.get(2)?;
            let parts: String = row.get(3)?;
            Ok((remote_key, (last_seq, base_up_to, parts)))
        })?;
        let mut map = HashMap::new();
        for (k, v) in rows.flatten() {
            map.insert(k, v);
        }
        map
    };

    let left_keys: HashSet<_> = left_map.keys().cloned().collect();
    let right_keys: HashSet<_> = right_map.keys().cloned().collect();

    let only_left: Vec<String> = left_keys.difference(&right_keys).cloned().collect();
    let only_right: Vec<String> = right_keys.difference(&left_keys).cloned().collect();

    let mut field_mismatches = Vec::new();
    for key in left_keys.intersection(&right_keys) {
        let (l_seq, l_up_to, l_parts) = &left_map[key];
        let (r_seq, r_up_to, r_parts) = &right_map[key];
        if l_seq != r_seq {
            field_mismatches.push(format!("{}: last_seq {}!={}", key, l_seq, r_seq));
        }
        if l_up_to != r_up_to {
            field_mismatches.push(format!("{}: base_up_to {}!={}", key, l_up_to, r_up_to));
        }
        if l_parts != r_parts {
            field_mismatches.push(format!("{}: parts {:?}!={:?}", key, l_parts, r_parts));
        }
    }

    Ok(TableDiff {
        left_count: left_map.len(),
        right_count: right_map.len(),
        only_left,
        only_right,
        field_mismatches,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_v4() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        assert_eq!(db.schema_version().unwrap(), 22);
    }

    #[test]
    fn manga_stubs_dropped() {
        // The v4 migration must remove the obsolete manga_series / manga_chapters
        // stub tables from older schemas.
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let conn = db.conn.lock().unwrap();
        let exists = |name: &str| -> bool {
            conn.query_row::<i64, _, _>(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap()
                > 0
        };
        assert!(!exists("manga_series"), "manga_series must be dropped");
        assert!(!exists("manga_chapters"), "manga_chapters must be dropped");
        assert!(exists("mangas"));
        assert!(exists("manga_pages"));
        assert!(exists("manga_progress"));
        assert!(exists("deleted_mangas"));
    }

    #[test]
    fn manga_crud_and_pages_and_progress() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        let mk = |i: usize, src: &str, path: &str, fmt: &str| Manga {
            id: format!("m-{i}"),
            source_name: src.into(),
            remote_path: path.into(),
            title: format!("Title {i}"),
            author: Some("Author".into()),
            series: Some("Saga One".into()),
            volume: Some("1".into()),
            chapter_number: Some(format!("{i}")),
            page_count: 2,
            cover_state: 2,
            format: fmt.into(),
            remote_missing: 0,
            page_turn: Some("ltr".into()),
            rev: 0,
            updated_at: now.clone(),
        };

        // upsert two mangas sharing the same series tag
        db.upsert_manga(&mk(1, "nas", "/m/a.cbz", "cbz")).unwrap();
        db.upsert_manga(&mk(2, "nas", "/m/b.cbz", "cbz")).unwrap();
        assert_eq!(db.list_mangas().unwrap().len(), 2);
        assert_eq!(db.get_manga("m-1").unwrap().unwrap().title, "Title 1");
        assert!(db.get_manga("nope").unwrap().is_none());

        // partial unique index: two 'cbz' entries with same (source, path) collapse
        db.upsert_manga(&mk(1, "nas", "/m/a.cbz", "cbz")).unwrap();
        assert_eq!(db.list_mangas().unwrap().len(), 2);
        // 'images' format is exempt from the unique constraint
        db.upsert_manga(&mk(3, "nas", "/m/b.cbz", "images"))
            .unwrap();
        assert_eq!(db.list_mangas().unwrap().len(), 3);

        // pages replace
        let pages = vec![
            MangaPage {
                manga_id: "m-1".into(),
                page_index: 0,
                rel_path: "p0.jpg".into(),
            },
            MangaPage {
                manga_id: "m-1".into(),
                page_index: 1,
                rel_path: "p1.jpg".into(),
            },
        ];
        db.replace_pages("m-1", &pages).unwrap();
        assert_eq!(db.list_pages("m-1").unwrap().len(), 2);
        db.replace_pages(
            "m-1",
            &[MangaPage {
                manga_id: "m-1".into(),
                page_index: 0,
                rel_path: "only.jpg".into(),
            }],
        )
        .unwrap();
        assert_eq!(db.list_pages("m-1").unwrap().len(), 1);

        // progress round-trip
        assert!(db.get_progress("m-1").unwrap().is_none());
        db.set_progress("m-1", 1).unwrap();
        assert_eq!(db.get_progress("m-1").unwrap().unwrap().page_index, 1);
        db.set_progress("m-1", 0).unwrap();
        assert_eq!(db.get_progress("m-1").unwrap().unwrap().page_index, 0);
        assert_eq!(db.list_progress().unwrap().len(), 1);

        // series derived
        let series = db.list_series_tags().unwrap();
        assert_eq!(series.len(), 1);
        assert_eq!(series[0].title, "Saga One");
        assert_eq!(series[0].id, series_id_for_title("Saga One"));

        // delete cascades pages+progress and writes a tombstone
        db.delete_manga("m-1").unwrap();
        assert!(db.get_manga("m-1").unwrap().is_none());
        assert!(db.list_pages("m-1").unwrap().is_empty());
        assert!(db.get_progress("m-1").unwrap().is_none());
        // verify the deleted_mangas tombstone
        let conn = db.conn.lock().unwrap();
        let (sync_key, pushed): (String, i64) = conn
            .query_row(
                "SELECT sync_key, pushed FROM deleted_mangas WHERE manga_id = ?1",
                params!["m-1"],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(sync_key, "nas\x00/m/a.cbz");
        assert_eq!(pushed, 0);
        drop(conn);

        // series tag persists for the remaining manga
        assert_eq!(db.list_series_tags().unwrap().len(), 1);
    }

    #[test]
    fn manga_sync_key_variants() {
        // images format → key is the manga id (surrogate; not path-bound)
        assert_eq!(manga_sync_key("abc-id", "images", "nas", "/m/a"), "abc-id");
        // cbz format → source + NUL + normalized path
        assert_eq!(
            manga_sync_key("x", "cbz", "nas", "/m/a.cbz"),
            "nas\x00/m/a.cbz"
        );
        // path normalization is applied for container formats
        assert_eq!(
            manga_sync_key("x", "pdf", "nas", "//m\\a.pdf"),
            "nas\x00/m/a.pdf"
        );
    }

    #[test]
    fn normalize_manga_remote_path_cases() {
        assert_eq!(normalize_manga_remote_path("/m/a.cbz"), "/m/a.cbz");
        assert_eq!(normalize_manga_remote_path("m/a.cbz"), "/m/a.cbz");
        assert_eq!(normalize_manga_remote_path("  /m/a.cbz  "), "/m/a.cbz");
        assert_eq!(normalize_manga_remote_path("\\m\\a.cbz"), "/m/a.cbz");
        assert_eq!(normalize_manga_remote_path("//m//a.cbz"), "/m/a.cbz");
    }

    #[test]
    fn manga_id_for_remote_stable() {
        // Deterministic and matches the documented formula.
        let id = manga_id_for_remote("nas", "/m/a.cbz");
        assert_eq!(id.len(), 40); // sha1 hex
        assert_eq!(id, manga_id_for_remote("nas", "/m/a.cbz"));
        // Different inputs yield different ids.
        assert_ne!(id, manga_id_for_remote("nas", "/m/b.cbz"));
        assert_ne!(id, manga_id_for_remote("other", "/m/a.cbz"));
    }

    fn mk_manga(i: usize, src: &str, path: &str, fmt: &str, rev: i64) -> Manga {
        let now = Utc::now().to_rfc3339();
        Manga {
            id: format!("m-{i}"),
            source_name: src.into(),
            remote_path: path.into(),
            title: format!("Title {i}"),
            author: Some("Author".into()),
            series: Some("Saga One".into()),
            volume: Some("1".into()),
            chapter_number: Some(format!("{i}")),
            page_count: 2,
            cover_state: 2,
            format: fmt.into(),
            remote_missing: 0,
            page_turn: Some("ltr".into()),
            rev,
            updated_at: now,
        }
    }

    #[test]
    fn manga_deleted_unpushed_mark_clear() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        // rev=1 cbz row → sync_key = "nas\0/m/a.cbz"
        db.upsert_manga(&mk_manga(1, "nas", "/m/a.cbz", "cbz", 1))
            .unwrap();
        db.delete_manga("m-1").unwrap();

        // list_deleted_mangas
        let all = db.list_deleted_mangas().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].sync_key, "nas\x00/m/a.cbz");
        assert_eq!(all[0].rev, Some(1));

        // list_unpushed_deleted_mangas
        let unpushed = db.list_unpushed_deleted_mangas().unwrap();
        assert_eq!(unpushed.len(), 1);

        // mark_deleted_mangas_pushed — marks by rev
        db.mark_deleted_mangas_pushed(&[1]).unwrap();
        assert_eq!(db.list_unpushed_deleted_mangas().unwrap().len(), 0);
        assert_eq!(db.list_deleted_mangas().unwrap().len(), 1);

        // clear_deleted_manga by sync_key
        db.clear_deleted_manga("nas\x00/m/a.cbz").unwrap();
        assert_eq!(db.list_deleted_mangas().unwrap().len(), 0);
    }

    #[test]
    fn upsert_deleted_manga_roundtrip() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        // Insert a tombstone directly via upsert (rev = None, pushed = 0).
        let m = DeletedManga {
            manga_id: "m-7".into(),
            source_name: "nas".into(),
            remote_path: "/m/x.cbz".into(),
            sync_key: "nas\x00/m/x.cbz".into(),
            rev: None,
            deleted_at: "2024-02-03T04:05:06Z".into(),
            pushed: 0,
        };
        db.upsert_deleted_manga(&m).unwrap();

        let all = db.list_deleted_mangas().unwrap();
        assert_eq!(all.len(), 1);
        let got = &all[0];
        assert_eq!(got.manga_id, "m-7");
        assert_eq!(got.source_name, "nas");
        assert_eq!(got.remote_path, "/m/x.cbz");
        assert_eq!(got.sync_key, "nas\x00/m/x.cbz");
        assert_eq!(got.rev, None);
        assert_eq!(got.deleted_at, "2024-02-03T04:05:06Z");
        assert_eq!(got.pushed, 0);

        // Replace it: same sync_key, new rev + pushed = 1.
        db.upsert_deleted_manga(&DeletedManga {
            manga_id: "m-7".into(),
            source_name: "nas".into(),
            remote_path: "/m/x.cbz".into(),
            sync_key: "nas\x00/m/x.cbz".into(),
            rev: Some(42),
            deleted_at: "2024-02-03T04:05:06Z".into(),
            pushed: 1,
        })
        .unwrap();

        let all = db.list_deleted_mangas().unwrap();
        assert_eq!(all.len(), 1, "INSERT OR REPLACE must not duplicate the row");
        assert_eq!(all[0].rev, Some(42));
        assert_eq!(all[0].pushed, 1);
    }

    #[test]
    fn manga_deleted_images_format_sync_key_is_id() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_manga(&mk_manga(2, "nas", "/m/img", "images", 2))
            .unwrap();
        db.delete_manga("m-2").unwrap();
        let all = db.list_deleted_mangas().unwrap();
        assert_eq!(all.len(), 1);
        // images → sync_key is the manga id, not source\0path
        assert_eq!(all[0].sync_key, "m-2");
    }

    #[test]
    fn manga_deleted_clear_all() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        for i in 1..=3usize {
            db.upsert_manga(&mk_manga(i, "nas", &format!("/m/{i}.cbz"), "cbz", i as i64))
                .unwrap();
            db.delete_manga(&format!("m-{i}")).unwrap();
        }
        assert_eq!(db.list_deleted_mangas().unwrap().len(), 3);

        db.clear_all_deleted_mangas().unwrap();
        assert_eq!(db.list_deleted_mangas().unwrap().len(), 0);
    }

    #[test]
    fn upsert_progress_preserves_timestamp() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        // manga_progress has a FK → mangas(id); insert the parent row first.
        db.upsert_manga(&mk_manga(1, "nas", "/m/a.cbz", "cbz", 1))
            .unwrap();

        let p1 = MangaProgress {
            manga_id: "m-1".into(),
            page_index: 5,
            updated_at: "2026-01-01T00:00:00Z".into(),
        };
        db.upsert_progress(&p1).unwrap();
        let got = db.get_progress("m-1").unwrap().unwrap();
        assert_eq!(got.page_index, 5);
        assert_eq!(got.updated_at, "2026-01-01T00:00:00Z");

        let p2 = MangaProgress {
            manga_id: "m-1".into(),
            page_index: 10,
            updated_at: "2026-06-01T00:00:00Z".into(),
        };
        db.upsert_progress(&p2).unwrap();
        let got2 = db.get_progress("m-1").unwrap().unwrap();
        assert_eq!(got2.page_index, 10);
        assert_eq!(got2.updated_at, "2026-06-01T00:00:00Z");
    }

    #[test]
    fn create_and_query() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        let track = LibraryTrack {
            id: "test-id".into(),
            title: "Test Track".into(),
            artist: Some("Artist".into()),
            remote_path: "/music/test.mp3".into(),
            account_id: "acc1".into(),
            size: 12345,
            modified: None,
            ..Default::default()
        };
        db.insert_track(&track).unwrap();

        let loaded = db.get_track("test-id").unwrap().unwrap();
        assert_eq!(loaded.title, "Test Track");
    }

    #[test]
    fn track_crud_v2_fields() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now();

        // Parents must exist before the track (FK constraints are enforced).
        db.upsert_artist(&LibraryArtist {
            id: "art1".into(),
            name: "Artist".into(),
            sort_name: None,
            created_at: now,
        })
        .unwrap();
        db.upsert_album(&LibraryAlbum {
            id: "alb1".into(),
            title: "Album".into(),
            artist_id: Some("art1".into()),
            year: Some(2024),
            art_url: None,
            created_at: now,
        })
        .unwrap();

        let track = LibraryTrack {
            id: "t1".into(),
            title: "Song".into(),
            artist: Some("Artist".into()),
            remote_path: "/music/song.mp3".into(),
            account_id: "acc1".into(),
            size: 5000,
            modified: None,
            album_id: Some("alb1".into()),
            artist_id: Some("art1".into()),
            duration_ms: 210_000,
            genre: Some("Rock".into()),
            track_number: Some(3),
            disc_number: Some(1),
            year: Some(2024),
            mime_type: Some("audio/mpeg".into()),
            album: Some("Album".into()),
            album_artist: None,
            rev: 0,
            cover_state: 0,
        };
        db.upsert_track(&track).unwrap();

        let loaded = db.get_track("t1").unwrap().unwrap();
        // album_id is now derived from album text, not the passed-in value
        assert!(loaded.album_id.is_some());
        assert_eq!(loaded.duration_ms, 210_000);
        assert_eq!(loaded.genre.as_deref(), Some("Rock"));
        assert_eq!(loaded.track_number, Some(3));
        assert_eq!(loaded.mime_type.as_deref(), Some("audio/mpeg"));

        // Delete
        db.delete_track("t1").unwrap();
        assert!(db.get_track("t1").unwrap().is_none());
    }

    #[test]
    fn search_tracks() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        let tracks = [
            ("a", "Yesterday", Some("The Beatles")),
            ("b", "Tomorrow", Some("Silver Sun")),
            ("c", "Daydream", Some("Beatles Solo")),
        ];
        for (id, title, artist) in tracks {
            db.upsert_track(&LibraryTrack {
                id: id.into(),
                title: title.into(),
                artist: artist.map(Into::into),
                remote_path: format!("/m/{id}.mp3"),
                account_id: "acc".into(),
                size: 1,
                modified: None,
                ..Default::default()
            })
            .unwrap();
        }

        // Title match
        let r = db.search_tracks("day").unwrap();
        assert_eq!(r.len(), 2, "title 'Day' + 'daydream'");

        // Artist match (case-insensitive)
        let r = db.search_tracks("beatles").unwrap();
        assert_eq!(r.len(), 2, "two beatles artists");

        // No match
        assert!(db.search_tracks("zzz").unwrap().is_empty());
    }

    #[test]
    fn fts_search_tracks() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        let tracks = [
            (
                "t1",
                "Yesterday",
                Some("The Beatles"),
                Some("Abbey Road"),
                None,
            ),
            (
                "t2",
                "Tomorrow Never Knows",
                Some("The Beatles"),
                Some("Revolver"),
                None,
            ),
            (
                "t3",
                "Daydream",
                Some("Beatles Solo"),
                Some("Solo Album"),
                Some("John Lennon"),
            ),
            (
                "t4",
                "Abbey Road Medley",
                Some("Various"),
                Some("Covers"),
                None,
            ),
        ];
        for (id, title, artist, album, album_artist) in tracks {
            db.upsert_track(&LibraryTrack {
                id: id.into(),
                title: title.into(),
                artist: artist.map(Into::into),
                album: album.map(Into::into),
                album_artist: album_artist.map(Into::into),
                remote_path: format!("/m/{id}.mp3"),
                account_id: "acc".into(),
                size: 1,
                modified: None,
                ..Default::default()
            })
            .unwrap();
        }

        // Title match
        let r = db.search_tracks("Yesterday").unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].id, "t1");

        // Artist match
        let r = db.search_tracks("beatles").unwrap();
        assert_eq!(r.len(), 3, "should find 'The Beatles' and 'Beatles Solo'");

        // Album match
        let r = db.search_tracks("abbey").unwrap();
        assert_eq!(
            r.len(),
            2,
            "should find album 'Abbey Road' and title 'Abbey Road Medley'"
        );

        // Album artist match
        let r = db.search_tracks("lennon").unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].id, "t3");

        // Multi-token search
        let r = db.search_tracks("the beatles").unwrap();
        assert_eq!(r.len(), 2, "should find both Beatles tracks");

        // Empty query
        assert!(db.search_tracks("").unwrap().is_empty());
        assert!(db.search_tracks("   ").unwrap().is_empty());

        // No match
        assert!(db.search_tracks("nonexistent").unwrap().is_empty());
    }

    #[test]
    fn fts_delete_track() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        db.upsert_track(&LibraryTrack {
            id: "t1".into(),
            title: "Test Track".into(),
            artist: Some("Artist".into()),
            remote_path: "/m/t1.mp3".into(),
            account_id: "acc".into(),
            size: 1,
            modified: None,
            ..Default::default()
        })
        .unwrap();

        // Track is searchable
        let r = db.search_tracks("test").unwrap();
        assert_eq!(r.len(), 1);

        // Delete track
        db.delete_track("t1").unwrap();

        // Track is no longer searchable
        assert!(db.search_tracks("test").unwrap().is_empty());
    }

    #[test]
    fn fts_rebuild() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        db.upsert_track(&LibraryTrack {
            id: "t1".into(),
            title: "Track One".into(),
            artist: Some("Artist".into()),
            remote_path: "/m/t1.mp3".into(),
            account_id: "acc".into(),
            size: 1,
            modified: None,
            ..Default::default()
        })
        .unwrap();

        db.upsert_track(&LibraryTrack {
            id: "t2".into(),
            title: "Track Two".into(),
            artist: Some("Artist".into()),
            remote_path: "/m/t2.mp3".into(),
            account_id: "acc".into(),
            size: 1,
            modified: None,
            ..Default::default()
        })
        .unwrap();

        // Rebuild FTS
        db.rebuild_fts_from_tracks().unwrap();

        // Both tracks are searchable
        let r = db.search_tracks("track").unwrap();
        assert_eq!(r.len(), 2);

        // Rebuild again (idempotent)
        db.rebuild_fts_from_tracks().unwrap();
        let r = db.search_tracks("track").unwrap();
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn artists_and_albums_crud() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now();

        let artist = LibraryArtist {
            id: "art1".into(),
            name: "The Beatles".into(),
            sort_name: Some("Beatles, The".into()),
            created_at: now,
        };
        db.upsert_artist(&artist).unwrap();
        assert_eq!(db.list_artists().unwrap().len(), 1);
        assert_eq!(
            db.get_artist("art1").unwrap().unwrap().sort_name.as_deref(),
            Some("Beatles, The")
        );

        let album = LibraryAlbum {
            id: "alb1".into(),
            title: "Abbey Road".into(),
            artist_id: Some("art1".into()),
            year: Some(1969),
            art_url: None,
            created_at: now,
        };
        db.upsert_album(&album).unwrap();
        assert_eq!(db.list_albums().unwrap().len(), 1);
        assert_eq!(db.get_album("alb1").unwrap().unwrap().year, Some(1969));

        db.delete_album("alb1").unwrap();
        db.delete_artist("art1").unwrap();
        assert!(db.list_albums().unwrap().is_empty());
        assert!(db.list_artists().unwrap().is_empty());
    }

    #[test]
    fn kv_store_roundtrip() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        assert_eq!(db.load_kv("missing").unwrap(), None);

        db.save_kv("openapi_token", "tok-abc-123").unwrap();
        assert_eq!(
            db.load_kv("openapi_token").unwrap(),
            Some("tok-abc-123".into())
        );

        // Overwrite
        db.save_kv("openapi_token", "tok-new").unwrap();
        assert_eq!(db.load_kv("openapi_token").unwrap(), Some("tok-new".into()));

        db.delete_kv("openapi_token").unwrap();
        assert_eq!(db.load_kv("openapi_token").unwrap(), None);
    }

    #[test]
    fn playlist_crud() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        assert!(db.list_playlists().unwrap().is_empty());

        let now = Utc::now();
        let pl = Playlist {
            id: "pl-1".into(),
            name: "Favourites".into(),
            created_at: now,
            updated_at: now,
        };
        db.upsert_playlist(&pl).unwrap();
        assert_eq!(db.list_playlists().unwrap().len(), 1);
        assert_eq!(db.get_playlist("pl-1").unwrap().unwrap().name, "Favourites");

        // Entries
        let entries = vec![
            PlaylistEntry {
                playlist_id: "pl-1".into(),
                position: 0,
                music_id: "aa".repeat(20),
                source_name: "my_nas".into(),
                remote_path: "/music/a.mp3".into(),
                title: "Track A".into(),
                duration_ms: 180_000,
                cue_track_index: None,
                remote_missing: false,
            },
            PlaylistEntry {
                playlist_id: "pl-1".into(),
                position: 1,
                music_id: "bb".repeat(20),
                source_name: "my_nas".into(),
                remote_path: "/music/b.mp3".into(),
                title: "Track B".into(),
                duration_ms: 240_000,
                cue_track_index: None,
                remote_missing: false,
            },
        ];
        db.set_playlist_entries("pl-1", &entries).unwrap();
        let loaded = db.list_playlist_entries("pl-1").unwrap();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].title, "Track A");
        assert_eq!(loaded[1].duration_ms, 240_000);

        // Delete playlist cascades entries
        db.delete_playlist("pl-1").unwrap();
        assert!(db.list_playlists().unwrap().is_empty());
        assert!(db.list_playlist_entries("pl-1").unwrap().is_empty());
    }

    #[test]
    fn import_from_sqflite_roundtrip() {
        // Build old DB in a temp file (open_with_flags requires a real path).
        let mut old_path = std::env::temp_dir();
        old_path.push("wdmm_sqflite_import_test.db");
        let _ = std::fs::remove_file(&old_path);

        {
            let old = Connection::open(&old_path).expect("create old db");
            old.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS tracks (
                    id          TEXT PRIMARY KEY,
                    title       TEXT NOT NULL,
                    artist      TEXT,
                    remote_path TEXT NOT NULL,
                    account_id  TEXT NOT NULL,
                    size        INTEGER NOT NULL DEFAULT 0,
                    modified    INTEGER
                );
                CREATE TABLE IF NOT EXISTS playlists (
                    id         TEXT PRIMARY KEY,
                    name       TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS playlist_entries (
                    playlist_id TEXT    NOT NULL,
                    position    INTEGER NOT NULL,
                    music_id    TEXT    NOT NULL,
                    source_name TEXT    NOT NULL,
                    remote_path TEXT    NOT NULL,
                    title       TEXT    NOT NULL,
                    duration_ms INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE IF NOT EXISTS deleted_tracks (
                    source_name TEXT    NOT NULL,
                    remote_path TEXT    NOT NULL,
                    rev         INTEGER NOT NULL,
                    deleted_at  TEXT    NOT NULL,
                    pushed      INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (source_name, remote_path)
                );
                CREATE TABLE IF NOT EXISTS sync_state (
                    remote_key TEXT PRIMARY KEY,
                    last_seq   INTEGER NOT NULL DEFAULT 0,
                    base_up_to INTEGER NOT NULL DEFAULT 0,
                    parts      TEXT    NOT NULL DEFAULT '{}',
                    updated_at TEXT    NOT NULL
                );

                INSERT INTO tracks VALUES ('t1','Song One','Artist A','/m/1.mp3','acc1',1000,NULL);
                INSERT INTO tracks VALUES ('t2','Song Two','Artist B','/m/2.mp3','acc1',2000,NULL);
                INSERT INTO tracks VALUES ('t3','Song Three',NULL,'/m/3.mp3','acc2',3000,NULL);

                INSERT INTO playlists VALUES ('pl1','My Playlist',1700000000,1700000001);
                INSERT INTO playlists VALUES ('pl2','Another',1700000002,1700000003);

                INSERT INTO playlist_entries VALUES ('pl1',0,'t1','acc1','/m/1.mp3','Song One',180000);
                INSERT INTO playlist_entries VALUES ('pl1',1,'t2','acc1','/m/2.mp3','Song Two',240000);
                INSERT INTO playlist_entries VALUES ('pl2',0,'t3','acc2','/m/3.mp3','Song Three',300000);

                INSERT INTO deleted_tracks VALUES ('acc1','/m/gone1.mp3',101,'2024-01-02T03:04:05.000Z',0);
                INSERT INTO deleted_tracks VALUES ('acc2','/m/gone2.mp3',102,'2024-01-03T03:04:05.000Z',1);

                INSERT INTO sync_state VALUES ('library:x',42,10,'{"a":1}','2024-01-01T00:00:00.000Z');
                "#,
            )
            .expect("seed old db");
        }

        let dest = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        // First import.
        let summary = LibraryDatabase::import_from_sqflite(&old_path, &dest).unwrap();
        assert!(!summary.already_done);
        assert_eq!(summary.tracks, 3);
        assert_eq!(summary.playlists, 2);
        assert_eq!(summary.entries, 3);
        assert_eq!(summary.deleted_tracks, 2);
        assert_eq!(summary.sync_state, 1);

        // Verify data landed.
        assert_eq!(dest.list_tracks().unwrap().len(), 3);
        assert_eq!(dest.list_playlists().unwrap().len(), 2);
        assert_eq!(dest.list_playlist_entries("pl1").unwrap().len(), 2);

        // Verify tombstones + sync cursors landed (v6 roundtrip).
        let tombs = dest.list_deleted_tracks().unwrap();
        assert_eq!(tombs.len(), 2);
        let t1 = tombs
            .iter()
            .find(|t| t.remote_path == "/m/gone1.mp3")
            .expect("tombstone 1 present");
        assert_eq!(t1.source_name, "acc1");
        assert_eq!(t1.rev, 101);
        assert_eq!(t1.deleted_at, "2024-01-02T03:04:05.000Z");
        assert_eq!(t1.pushed, 0);
        let t2 = tombs
            .iter()
            .find(|t| t.remote_path == "/m/gone2.mp3")
            .expect("tombstone 2 present");
        assert_eq!(t2.pushed, 1);

        let ss = dest
            .get_sync_state("library:x")
            .unwrap()
            .expect("sync_state present");
        assert_eq!(ss.last_seq, 42);
        assert_eq!(ss.base_up_to, 10);
        assert_eq!(ss.parts, "{\"a\":1}");
        assert_eq!(ss.updated_at, "2024-01-01T00:00:00.000Z");

        // Second call must be a full no-op (both flags set).
        let summary2 = LibraryDatabase::import_from_sqflite(&old_path, &dest).unwrap();
        assert!(summary2.already_done);
        assert_eq!(summary2.tracks, 0);
        assert_eq!(summary2.playlists, 0);
        assert_eq!(summary2.entries, 0);
        assert_eq!(summary2.deleted_tracks, 0);
        assert_eq!(summary2.sync_state, 0);

        // Clean up temp file (best-effort).
        let _ = std::fs::remove_file(&old_path);
    }

    #[test]
    fn import_from_sqflite_android_source_name() {
        use std::fs;

        // Android `music_library.db` tracks DDL — `music_id` + `source_name`,
        // NO `id` / `account_id` / `size` / `modified`. Mirrors compare's
        // Android-ish fixture. `import_from_sqflite` must PRAGMA-detect these
        // and map the `source_name` value into Core `LibraryTrack.account_id`.
        let mut old_path = std::env::temp_dir();
        old_path.push(format!("wdmm_sqflite_android_{}.db", uuid::Uuid::new_v4()));

        {
            let old = Connection::open(&old_path).expect("create old db");
            old.execute_batch(
                r#"
                CREATE TABLE tracks (
                    music_id    TEXT PRIMARY KEY,
                    source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL,
                    file_name   TEXT NOT NULL,
                    title       TEXT,
                    artist      TEXT,
                    duration_ms INTEGER,
                    UNIQUE(source_name, remote_path)
                );
                CREATE TABLE playlists (
                    id TEXT PRIMARY KEY, name TEXT NOT NULL,
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                );
                CREATE TABLE playlist_entries (
                    playlist_id TEXT NOT NULL, position INTEGER NOT NULL,
                    music_id TEXT NOT NULL, source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL, title TEXT NOT NULL,
                    duration_ms INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO tracks VALUES
                    ('m1','MyAccount','/music/a.mp3','a.mp3','A Song','Artist A',180000);
                INSERT INTO tracks VALUES
                    ('m2','MyAccount','/music/b.mp3','b.mp3',NULL,NULL,NULL);
                "#,
            )
            .expect("seed old db");
        }

        let dest = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let summary = LibraryDatabase::import_from_sqflite(&old_path, &dest).unwrap();
        assert!(!summary.already_done);
        assert_eq!(summary.tracks, 2);

        let tracks = dest.list_tracks().unwrap();
        assert_eq!(tracks.len(), 2);

        let a = tracks.iter().find(|t| t.id == "m1").expect("m1 imported");
        // Android `source_name` maps into Core `account_id`.
        assert_eq!(a.account_id, "MyAccount");
        assert_eq!(a.remote_path, "/music/a.mp3");
        assert_eq!(a.title, "A Song");
        assert_eq!(a.artist.as_deref(), Some("Artist A"));
        assert_eq!(a.duration_ms, 180000);
        assert_eq!(a.size, 0); // no `size` column → 0

        // NULL title → falls back to the remote-path basename; NULL duration → 0.
        let b = tracks.iter().find(|t| t.id == "m2").expect("m2 imported");
        assert_eq!(b.account_id, "MyAccount");
        assert_eq!(b.title, "b.mp3");
        assert_eq!(b.duration_ms, 0);

        let _ = fs::remove_file(&old_path);
    }

    #[test]
    fn import_from_sqflite_no_source_column_yields_zero_tracks() {
        use std::fs;

        // A `tracks` table with neither `source_name` nor `account_id` (and no
        // `music_id`/`id`) must yield 0 tracks — not an error — while the other
        // surfaces still import.
        let mut old_path = std::env::temp_dir();
        old_path.push(format!("wdmm_sqflite_nosrc_{}.db", uuid::Uuid::new_v4()));

        {
            let old = Connection::open(&old_path).expect("create old db");
            old.execute_batch(
                r#"
                CREATE TABLE tracks (
                    remote_path TEXT NOT NULL,
                    title       TEXT
                );
                INSERT INTO tracks VALUES ('/x/1.mp3','One');
                CREATE TABLE playlists (
                    id TEXT PRIMARY KEY, name TEXT NOT NULL,
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                );
                INSERT INTO playlists VALUES ('pl1','P',1700000000,1700000001);
                CREATE TABLE playlist_entries (
                    playlist_id TEXT NOT NULL, position INTEGER NOT NULL,
                    music_id TEXT NOT NULL, source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL, title TEXT NOT NULL,
                    duration_ms INTEGER NOT NULL DEFAULT 0
                );
                "#,
            )
            .expect("seed old db");
        }

        let dest = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let summary = LibraryDatabase::import_from_sqflite(&old_path, &dest).unwrap();
        assert!(!summary.already_done);
        assert_eq!(summary.tracks, 0);
        assert_eq!(summary.playlists, 1); // other surfaces still import
        assert!(dest.list_tracks().unwrap().is_empty());

        let _ = fs::remove_file(&old_path);
    }

    #[test]
    fn import_from_sqflite_v6_backfill() {
        use std::fs;

        // Old DB with all five surfaces, but the destination has already run the
        // pre-v6 import (tracks flag set) with empty Core tombstones/sync_state.
        let mut old_path = std::env::temp_dir();
        old_path.push(format!("wdmm_sqflite_backfill_{}.db", uuid::Uuid::new_v4()));

        {
            let old = Connection::open(&old_path).expect("create old db");
            old.execute_batch(
                r#"
                CREATE TABLE tracks (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, artist TEXT,
                    remote_path TEXT NOT NULL, account_id TEXT NOT NULL,
                    size INTEGER NOT NULL DEFAULT 0, modified INTEGER
                );
                CREATE TABLE playlists (
                    id TEXT PRIMARY KEY, name TEXT NOT NULL,
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                );
                CREATE TABLE playlist_entries (
                    playlist_id TEXT NOT NULL, position INTEGER NOT NULL,
                    music_id TEXT NOT NULL, source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL, title TEXT NOT NULL,
                    duration_ms INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE deleted_tracks (
                    source_name TEXT NOT NULL, remote_path TEXT NOT NULL,
                    rev INTEGER NOT NULL, deleted_at TEXT NOT NULL,
                    pushed INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (source_name, remote_path)
                );
                CREATE TABLE sync_state (
                    remote_key TEXT PRIMARY KEY, last_seq INTEGER NOT NULL DEFAULT 0,
                    base_up_to INTEGER NOT NULL DEFAULT 0,
                    parts TEXT NOT NULL DEFAULT '{}', updated_at TEXT NOT NULL
                );
                INSERT INTO tracks VALUES ('t1','Song One','A','/m/1.mp3','acc1',1000,NULL);
                INSERT INTO deleted_tracks VALUES ('acc1','/m/gone.mp3',7,'2024-02-02T00:00:00.000Z',0);
                INSERT INTO sync_state VALUES ('library:y',5,1,'{}','2024-02-01T00:00:00.000Z');
                "#,
            )
            .expect("seed old db");
        }

        let dest = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        // Simulate a device that already ran the pre-v6 import.
        dest.save_kv("sqflite_imported", "1").unwrap();
        // Pre-existing track from the earlier import.
        dest.upsert_track(&wdmm_core::models::LibraryTrack {
            id: "t1".to_string(),
            title: "Song One".to_string(),
            remote_path: "/m/1.mp3".to_string(),
            account_id: "acc1".to_string(),
            ..Default::default()
        })
        .unwrap();
        assert!(dest.list_deleted_tracks().unwrap().is_empty());
        assert!(dest.get_sync_state("library:y").unwrap().is_none());

        // Backfill call: only tombstones + sync_state, already_done = true.
        let summary = LibraryDatabase::import_from_sqflite(&old_path, &dest).unwrap();
        assert!(summary.already_done);
        assert_eq!(summary.tracks, 0);
        assert_eq!(summary.playlists, 0);
        assert_eq!(summary.entries, 0);
        assert_eq!(summary.deleted_tracks, 1);
        assert_eq!(summary.sync_state, 1);

        // Data present.
        assert_eq!(dest.list_deleted_tracks().unwrap().len(), 1);
        let ss = dest.get_sync_state("library:y").unwrap().unwrap();
        assert_eq!(ss.last_seq, 5);
        // v6 flag now set.
        assert_eq!(
            dest.load_kv("sqflite_imported_v6").unwrap().as_deref(),
            Some("1")
        );

        // Third call: full no-op, all zero.
        let summary2 = LibraryDatabase::import_from_sqflite(&old_path, &dest).unwrap();
        assert!(summary2.already_done);
        assert_eq!(summary2.tracks, 0);
        assert_eq!(summary2.deleted_tracks, 0);
        assert_eq!(summary2.sync_state, 0);

        let _ = fs::remove_file(&old_path);
    }

    #[test]
    fn import_from_sqflite_missing_v6_tables() {
        use std::fs;

        // Old DB lacks deleted_tracks / sync_state entirely — import still
        // succeeds with zero counts (defensive).
        let mut old_path = std::env::temp_dir();
        old_path.push(format!("wdmm_sqflite_nov6_{}.db", uuid::Uuid::new_v4()));

        {
            let old = Connection::open(&old_path).expect("create old db");
            old.execute_batch(
                r#"
                CREATE TABLE tracks (
                    id TEXT PRIMARY KEY, title TEXT NOT NULL, artist TEXT,
                    remote_path TEXT NOT NULL, account_id TEXT NOT NULL,
                    size INTEGER NOT NULL DEFAULT 0, modified INTEGER
                );
                CREATE TABLE playlists (
                    id TEXT PRIMARY KEY, name TEXT NOT NULL,
                    created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
                );
                CREATE TABLE playlist_entries (
                    playlist_id TEXT NOT NULL, position INTEGER NOT NULL,
                    music_id TEXT NOT NULL, source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL, title TEXT NOT NULL,
                    duration_ms INTEGER NOT NULL DEFAULT 0
                );
                "#,
            )
            .expect("seed old db");
        }

        let dest = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let summary = LibraryDatabase::import_from_sqflite(&old_path, &dest).unwrap();
        assert!(!summary.already_done);
        assert_eq!(summary.deleted_tracks, 0);
        assert_eq!(summary.sync_state, 0);
        assert_eq!(
            dest.load_kv("sqflite_imported_v6").unwrap().as_deref(),
            Some("1")
        );

        let _ = fs::remove_file(&old_path);
    }

    // ── User folder tests (schema v3) ─────────────────────────────────────────

    #[test]
    fn user_folder_tree_crud() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        // Virtual root is empty initially.
        assert!(db.list_user_folder_children(None).unwrap().is_empty());
        assert!(db
            .list_user_folder_children(Some("root"))
            .unwrap()
            .is_empty());
        assert!(db.list_user_folder_children(Some("")).unwrap().is_empty());

        // Create two root-level folders.
        let f1 = db.create_user_folder("Music", None, None).unwrap();
        let f2 = db.create_user_folder("Playlists", None, Some(1)).unwrap();
        assert_eq!(db.list_user_folder_children(None).unwrap().len(), 2);

        // Create a child under f1.
        let f3 = db.create_user_folder("Rock", Some(&f1.id), None).unwrap();
        let children = db.list_user_folder_children(Some(&f1.id)).unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].name, "Rock");

        // get_user_folder returns correct fields.
        let fetched = db.get_user_folder(&f2.id).unwrap().unwrap();
        assert_eq!(fetched.name, "Playlists");
        assert_eq!(fetched.sort_order, 1);
        assert!(db.get_user_folder("nonexistent").unwrap().is_none());

        // Rename.
        db.rename_user_folder(&f1.id, "Musik").unwrap();
        assert_eq!(db.get_user_folder(&f1.id).unwrap().unwrap().name, "Musik");
        // NotFound.
        assert!(db.rename_user_folder("bad-id", "X").is_err());

        // Move f3 from under f1 to under f2.
        db.move_user_folder(&f3.id, Some(&f2.id)).unwrap();
        assert!(db
            .list_user_folder_children(Some(&f1.id))
            .unwrap()
            .is_empty());
        assert_eq!(db.list_user_folder_children(Some(&f2.id)).unwrap().len(), 1);

        // Move to virtual root using "" sentinel.
        db.move_user_folder(&f3.id, Some("")).unwrap();
        assert_eq!(db.list_user_folder_children(None).unwrap().len(), 3);

        // Cycle rejection: create f4 under f1, then try to move f1 under f4.
        let f4 = db.create_user_folder("Sub", Some(&f1.id), None).unwrap();
        let cycle = db.move_user_folder(&f1.id, Some(&f4.id));
        assert!(cycle.is_err(), "move into own descendant must fail");
        // Self-move also rejected.
        assert!(db.move_user_folder(&f1.id, Some(&f1.id)).is_err());

        // Recursive delete: f1 and f4 (child of f1) both removed.
        db.delete_user_folder(&f1.id).unwrap();
        assert!(db.get_user_folder(&f1.id).unwrap().is_none());
        assert!(db.get_user_folder(&f4.id).unwrap().is_none());
    }

    #[test]
    fn user_folder_items_crud() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let folder = db.create_user_folder("Favs", None, None).unwrap();
        let now = Utc::now().timestamp();

        // Add item to virtual root (folder_id = "root").
        db.add_user_folder_item(&UserFolderItem {
            folder_id: "root".to_string(),
            ref_kind: "track".to_string(),
            ref_key: "sha1abc".to_string(),
            sort_order: 0,
            added_at: now,
        })
        .unwrap();

        // Add item to named folder.
        db.add_user_folder_item(&UserFolderItem {
            folder_id: folder.id.clone(),
            ref_kind: "album".to_string(),
            ref_key: "alb-001".to_string(),
            sort_order: 0,
            added_at: now,
        })
        .unwrap();

        let root_items = db.list_user_folder_items("root").unwrap();
        assert_eq!(root_items.len(), 1);
        assert_eq!(root_items[0].ref_kind, "track");

        let folder_items = db.list_user_folder_items(&folder.id).unwrap();
        assert_eq!(folder_items.len(), 1);
        assert_eq!(folder_items[0].ref_key, "alb-001");

        // Remove item from root.
        db.remove_user_folder_item("root", "track", "sha1abc")
            .unwrap();
        assert!(db.list_user_folder_items("root").unwrap().is_empty());

        // Delete folder — items inside are cleaned up too.
        db.delete_user_folder(&folder.id).unwrap();
        assert!(db.list_user_folder_items(&folder.id).unwrap().is_empty());
    }

    #[test]
    fn user_folder_recursive_delete_removes_items() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().timestamp();

        let parent = db.create_user_folder("P", None, None).unwrap();
        let child = db.create_user_folder("C", Some(&parent.id), None).unwrap();

        db.add_user_folder_item(&UserFolderItem {
            folder_id: child.id.clone(),
            ref_kind: "artist".to_string(),
            ref_key: "art-x".to_string(),
            sort_order: 0,
            added_at: now,
        })
        .unwrap();

        // Delete parent → child and its items must also vanish.
        db.delete_user_folder(&parent.id).unwrap();
        assert!(db.get_user_folder(&child.id).unwrap().is_none());
        assert!(db.list_user_folder_items(&child.id).unwrap().is_empty());
    }

    #[test]
    fn replace_user_folders_roundtrip() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let ts1: i64 = 1_700_000_000;
        let ts2: i64 = 1_700_010_000;

        // ── First snapshot: two folders, two items ─────────────────────────────
        let folders = vec![
            UserFolder {
                id: "f-root-1".to_string(),
                name: "Music".to_string(),
                parent_id: None, // virtual root
                sort_order: 0,
                created_at: ts1,
            },
            UserFolder {
                id: "f-child-1".to_string(),
                name: "Rock".to_string(),
                parent_id: Some("f-root-1".to_string()),
                sort_order: 0,
                created_at: ts2,
            },
        ];
        let items = vec![
            UserFolderItem {
                folder_id: "root".to_string(),
                ref_kind: "track".to_string(),
                ref_key: "sha1-abc".to_string(),
                sort_order: 0,
                added_at: ts1,
            },
            UserFolderItem {
                folder_id: "f-child-1".to_string(),
                ref_kind: "album".to_string(),
                ref_key: "alb-001".to_string(),
                sort_order: 1,
                added_at: ts2,
            },
        ];

        db.replace_user_folders(&folders, &items).unwrap();

        // Verify folders are present via list_all_user_folders.
        let all_folders = db.list_all_user_folders().unwrap();
        assert_eq!(
            all_folders.len(),
            2,
            "expected 2 folders after first replace"
        );
        let music = all_folders.iter().find(|f| f.id == "f-root-1").unwrap();
        assert_eq!(music.name, "Music");
        assert!(music.parent_id.is_none(), "Music should be at virtual root");
        assert_eq!(music.created_at, ts1);

        let rock = all_folders.iter().find(|f| f.id == "f-child-1").unwrap();
        assert_eq!(rock.name, "Rock");
        assert_eq!(rock.parent_id.as_deref(), Some("f-root-1"));
        assert_eq!(rock.created_at, ts2);

        // Verify items via list_all_user_folder_items.
        let all_items = db.list_all_user_folder_items().unwrap();
        assert_eq!(all_items.len(), 2, "expected 2 items after first replace");
        assert!(all_items
            .iter()
            .any(|i| i.folder_id == "root" && i.ref_key == "sha1-abc"));
        assert!(all_items
            .iter()
            .any(|i| i.folder_id == "f-child-1" && i.ref_key == "alb-001"));

        // parent_id "root" sentinel normalises to NULL via replace.
        let folders_root = vec![UserFolder {
            id: "f-root-2".to_string(),
            name: "Sentinel".to_string(),
            parent_id: Some("root".to_string()), // "root" → NULL
            sort_order: 0,
            created_at: ts1,
        }];
        db.replace_user_folders(&folders_root, &[]).unwrap();
        let check = db.list_all_user_folders().unwrap();
        let sentinel = check.iter().find(|f| f.id == "f-root-2").unwrap();
        assert!(
            sentinel.parent_id.is_none(),
            "parent_id 'root' must normalise to NULL"
        );

        // ── Wipe: replace with empty sets ─────────────────────────────────────
        db.replace_user_folders(&[], &[]).unwrap();
        assert!(
            db.list_all_user_folders().unwrap().is_empty(),
            "folders should be empty after wipe"
        );
        assert!(
            db.list_all_user_folder_items().unwrap().is_empty(),
            "items should be empty after wipe"
        );

        // ── Second snapshot replaces first ────────────────────────────────────
        let folders2 = vec![UserFolder {
            id: "f-new-1".to_string(),
            name: "NewFolder".to_string(),
            parent_id: None,
            sort_order: 0,
            created_at: ts2,
        }];
        let items2 = vec![UserFolderItem {
            folder_id: "f-new-1".to_string(),
            ref_kind: "genre".to_string(),
            ref_key: "genre-jazz".to_string(),
            sort_order: 0,
            added_at: ts2,
        }];
        db.replace_user_folders(&folders2, &items2).unwrap();

        let all2 = db.list_all_user_folders().unwrap();
        assert_eq!(all2.len(), 1);
        assert_eq!(all2[0].id, "f-new-1");
        // Old folder f-root-1 must be gone.
        assert!(db.get_user_folder("f-root-1").unwrap().is_none());

        let all_items2 = db.list_all_user_folder_items().unwrap();
        assert_eq!(all_items2.len(), 1);
        assert_eq!(all_items2[0].ref_key, "genre-jazz");
    }

    #[test]
    fn playlist_crud_unchanged() {
        // Quick sanity: existing playlist API still works after schema v3.
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now();
        let pl = Playlist {
            id: "pl-v3".into(),
            name: "v3 Test".into(),
            created_at: now,
            updated_at: now,
        };
        db.upsert_playlist(&pl).unwrap();
        assert_eq!(db.get_playlist("pl-v3").unwrap().unwrap().name, "v3 Test");
        db.delete_playlist("pl-v3").unwrap();
        assert!(db.get_playlist("pl-v3").unwrap().is_none());
    }

    // ── v5 tests: CUE + clear + delete-by-account ────────────────────────────

    #[test]
    fn cue_crud_and_slice_remaining() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        let album = CueAlbum {
            cue_id: "cue-001".into(),
            source_name: "nas".into(),
            cue_remote_path: "/music/album.cue".into(),
            title: Some("Album Title".into()),
            performer: Some("Artist".into()),
            cache_group_id: None,
            created_at: now.clone(),
        };
        db.upsert_cue_album(&album).unwrap();

        let slice1 = CueSlice {
            music_id: "slice-001".into(),
            cue_id: "cue-001".into(),
            audio_music_id: "audio-001".into(),
            source_name: "nas".into(),
            remote_path: "/music/track1.mp3".into(),
            file_name: "track1.mp3".into(),
            track_index: 1,
            title: Some("Track 1".into()),
            artist: Some("Artist".into()),
            album_artist: None,
            album: Some("Album Title".into()),
            duration_ms: Some(180_000),
            track_number: Some(1),
            track_total: Some(3),
            disc_number: Some(1),
            disc_total: Some(1),
            year: Some(2024),
            genre: Some("Rock".into()),
            bitrate: Some(320),
            sample_rate: Some(44100),
            cover_state: 0,
            audio_remote_path: Some("/music/album.flac".into()),
            clip_start_ms: Some(0),
            clip_end_ms: Some(180_000),
            cache_group_id: None,
            rev: 0,
            last_downloaded_at: now.clone(),
            last_tag_read_at: now.clone(),
            remote_missing: 0,
        };
        db.upsert_cue_slice(&slice1).unwrap();

        let slice2 = CueSlice {
            music_id: "slice-002".into(),
            remote_path: "/music/track2.mp3".into(),
            file_name: "track2.mp3".into(),
            track_index: 2,
            title: Some("Track 2".into()),
            ..slice1.clone()
        };
        db.upsert_cue_slice(&slice2).unwrap();

        // Remaining slices
        assert_eq!(
            db.remaining_slices_for_cue("nas", "/music/album.cue")
                .unwrap(),
            2
        );

        // Delete one slice
        assert_eq!(db.delete_cue_slice("slice-001").unwrap(), 1);
        assert_eq!(
            db.remaining_slices_for_cue("nas", "/music/album.cue")
                .unwrap(),
            1
        );

        // Delete album (cascades to remaining slice)
        db.delete_cue_album("nas", "/music/album.cue").unwrap();
        assert_eq!(
            db.remaining_slices_for_cue("nas", "/music/album.cue")
                .unwrap(),
            0
        );
    }

    #[test]
    fn cue_json_roundtrip_schema() {
        /// Documents the expected CueAlbum/CueSlice JSON field set and validates
        /// roundtrip: upsert → remaining_slices → delete.
        /// This test serves as a parity harness for Android dual-write — the
        /// JSON shapes built by Android helpers must match this schema.
        use serde_json::json;

        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now();

        // CueAlbum JSON shape (snake_case)
        let album_json = json!({
            "cue_id": "cue-test",
            "source_name": "test-source",
            "cue_remote_path": "/path/album.cue",
            "title": "Test Album",
            "performer": "Test Artist",
            "cache_group_id": "cache-grp-001",
            "created_at": now.to_rfc3339(),
        });

        let album = serde_json::from_value::<CueAlbum>(album_json.clone()).unwrap();
        db.upsert_cue_album(&album).unwrap();

        // CueSlice JSON shape (snake_case, all fields)
        let slice_json = json!({
            "music_id": "slice-test-001",
            "cue_id": "cue-test",
            "audio_music_id": "audio-test-001",
            "source_name": "test-source",
            "remote_path": "/path/track01.mp3",
            "file_name": "track01.mp3",
            "track_index": 1,
            "title": "Track 1",
            "artist": "Track Artist",
            "album_artist": "Album Artist",
            "album": "Test Album",
            "duration_ms": 240_000,
            "track_number": 1,
            "track_total": 10,
            "disc_number": 1,
            "disc_total": 1,
            "year": 2024,
            "genre": "Rock",
            "bitrate": 320,
            "sample_rate": 44100,
            "cover_state": 2,
            "audio_remote_path": "/path/album.flac",
            "clip_start_ms": 0,
            "clip_end_ms": 240_000,
            "cache_group_id": "cache-grp-001",
            "rev": 12345,
            "last_downloaded_at": now.to_rfc3339(),
            "last_tag_read_at": now.to_rfc3339(),
            "remote_missing": 0,
        });

        let slice = serde_json::from_value::<CueSlice>(slice_json.clone()).unwrap();
        db.upsert_cue_slice(&slice).unwrap();

        // Verify fields are present and correct types
        assert_eq!(slice.music_id, "slice-test-001");
        assert_eq!(slice.track_index, 1);
        assert_eq!(slice.audio_music_id, "audio-test-001");
        assert_eq!(slice.title, Some("Track 1".into()));

        // Verify remaining_slices works
        assert_eq!(
            db.remaining_slices_for_cue("test-source", "/path/album.cue")
                .unwrap(),
            1
        );

        // Delete and verify
        db.delete_cue_slice("slice-test-001").unwrap();
        assert_eq!(
            db.remaining_slices_for_cue("test-source", "/path/album.cue")
                .unwrap(),
            0
        );
        db.delete_cue_album("test-source", "/path/album.cue")
            .unwrap();
    }

    #[test]
    fn library_items_project_cue_slices_and_hide_parent() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now();

        db.insert_track(&LibraryTrack {
            id: "audio-test-001".into(),
            title: "Album File".into(),
            remote_path: "/path/album.flac".into(),
            account_id: "test-source".into(),
            size: 1000,
            ..Default::default()
        })
        .unwrap();
        db.insert_track(&LibraryTrack {
            id: "plain-1".into(),
            title: "Zebra Song".into(),
            artist: Some("Solo".into()),
            remote_path: "/path/zebra.mp3".into(),
            account_id: "test-source".into(),
            size: 500,
            ..Default::default()
        })
        .unwrap();

        db.upsert_cue_album(&CueAlbum {
            cue_id: "cue-test".into(),
            source_name: "test-source".into(),
            cue_remote_path: "/path/album.cue".into(),
            title: Some("Test Album".into()),
            performer: Some("Test Artist".into()),
            cache_group_id: Some("cache-grp-001".into()),
            created_at: now.to_rfc3339(),
        })
        .unwrap();
        db.upsert_cue_slice(&CueSlice {
            music_id: "slice-test-001".into(),
            cue_id: "cue-test".into(),
            audio_music_id: "audio-test-001".into(),
            source_name: "test-source".into(),
            remote_path: "/path/album.flac#cue:1".into(),
            file_name: "track01.mp3".into(),
            track_index: 1,
            title: Some("Track 1".into()),
            artist: Some("Track Artist".into()),
            album: Some("Test Album".into()),
            duration_ms: Some(240_000),
            clip_start_ms: Some(0),
            clip_end_ms: Some(240_000),
            audio_remote_path: Some("/path/album.flac".into()),
            last_downloaded_at: now.to_rfc3339(),
            last_tag_read_at: now.to_rfc3339(),
            ..Default::default()
        })
        .unwrap();

        // Physical table still lists the container file.
        let physical = db.list_tracks().unwrap();
        assert_eq!(physical.len(), 2);
        assert!(physical.iter().any(|t| t.id == "audio-test-001"));

        let items = db.list_library_items().unwrap();
        let ids: Vec<_> = items.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, vec!["slice-test-001", "plain-1"]);
        let slice = items.iter().find(|i| i.id == "slice-test-001").unwrap();
        assert_eq!(slice.cue_remote_path.as_deref(), Some("/path/album.cue"));
        assert_eq!(slice.cue_track_index, Some(1));
        assert_eq!(slice.clip_start_ms, Some(0));
        assert_eq!(slice.clip_end_ms, Some(240_000));
        assert_eq!(slice.audio_remote_path.as_deref(), Some("/path/album.flac"));
        assert_eq!(slice.source_name.as_deref(), Some("test-source"));
        assert_eq!(slice.remote_path, "/path/album.flac#cue:1");

        assert!(db.get_library_item("audio-test-001").unwrap().is_none());
        assert_eq!(
            db.get_library_item("slice-test-001")
                .unwrap()
                .unwrap()
                .title,
            "Track 1"
        );
        assert_eq!(
            db.get_library_item("plain-1").unwrap().unwrap().title,
            "Zebra Song"
        );

        let found = db.search_library_items("track 1").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "slice-test-001");
        let found = db.search_library_items("zebra").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "plain-1");
        assert!(db.search_library_items("album file").unwrap().is_empty());
    }

    #[test]
    fn delete_tracks_by_account() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        for (i, acc) in ["acc1", "acc2", "acc1"].iter().enumerate() {
            db.upsert_track(&LibraryTrack {
                id: format!("t{}", i),
                title: format!("Track {}", i),
                artist: None,
                remote_path: format!("/m/{}.mp3", i),
                account_id: acc.to_string(),
                size: 1000,
                modified: None,
                ..Default::default()
            })
            .unwrap();
        }

        assert_eq!(db.list_tracks().unwrap().len(), 3);

        let deleted = db.delete_tracks_by_account("acc1").unwrap();
        assert_eq!(deleted, 2);
        assert_eq!(db.list_tracks().unwrap().len(), 1);
        assert_eq!(db.list_tracks().unwrap()[0].account_id, "acc2");
    }

    #[test]
    fn clear_library_all_keeps_accounts() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now();

        // Insert data across multiple tables
        db.insert_account(&CloudAccount {
            id: "acc1".into(),
            provider_type: "webdav".into(),
            display_name: "Test".into(),
            base_url: Some("http://nas".into()),
            credentials_encrypted: vec![1, 2, 3],
        })
        .unwrap();

        db.upsert_track(&LibraryTrack {
            id: "t1".into(),
            title: "Song".into(),
            artist: None,
            remote_path: "/m/s.mp3".into(),
            account_id: "acc1".into(),
            size: 1000,
            modified: None,
            ..Default::default()
        })
        .unwrap();

        db.upsert_playlist(&Playlist {
            id: "pl1".into(),
            name: "Playlist".into(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();

        db.save_kv("some_key", "some_value").unwrap();

        // Clear library
        db.clear_library_all().unwrap();

        // Accounts and KV survive
        assert!(db.get_account("acc1").unwrap().is_some());
        assert_eq!(db.load_kv("some_key").unwrap(), Some("some_value".into()));

        // Library data gone
        assert!(db.list_tracks().unwrap().is_empty());
        assert!(db.list_playlists().unwrap().is_empty());
    }

    #[test]
    fn clear_library_index_keeps_playlists() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now();

        db.upsert_track(&LibraryTrack {
            id: "t1".into(),
            title: "Song".into(),
            artist: None,
            remote_path: "/m/s.mp3".into(),
            account_id: "acc1".into(),
            size: 1000,
            modified: None,
            ..Default::default()
        })
        .unwrap();

        db.upsert_playlist(&Playlist {
            id: "pl1".into(),
            name: "Playlist".into(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();

        db.clear_library_index().unwrap();

        // Tracks cleared
        assert!(db.list_tracks().unwrap().is_empty());

        // Playlists survive
        assert_eq!(db.list_playlists().unwrap().len(), 1);
    }

    #[test]
    fn schema_v6() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        assert_eq!(db.schema_version().unwrap(), 22);

        let conn = db.conn.lock().unwrap();
        let exists = |name: &str| -> bool {
            conn.query_row::<i64, _, _>(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name=?1",
                params![name],
                |r| r.get(0),
            )
            .unwrap()
                > 0
        };
        assert!(exists("deleted_tracks"));
        assert!(exists("sync_state"));
    }

    #[test]
    fn deleted_tracks_crud() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        let t1 = DeletedTrack {
            source_name: "source1".into(),
            remote_path: "/music/a.flac".into(),
            rev: 1,
            deleted_at: now.clone(),
            pushed: 0,
        };

        db.upsert_deleted_track(&t1).unwrap();
        let all = db.list_deleted_tracks().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].source_name, "source1");
        assert_eq!(all[0].rev, 1);

        let unpushed = db.list_unpushed_deleted_tracks().unwrap();
        assert_eq!(unpushed.len(), 1);

        db.mark_deleted_tracks_pushed(&[1]).unwrap();
        let unpushed = db.list_unpushed_deleted_tracks().unwrap();
        assert_eq!(unpushed.len(), 0);

        let purged = db.purge_deleted_tracks_up_to(1).unwrap();
        assert_eq!(purged, 1);
        assert_eq!(db.list_deleted_tracks().unwrap().len(), 0);
    }

    #[test]
    fn deleted_tracks_clear() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        let t1 = DeletedTrack {
            source_name: "source1".into(),
            remote_path: "/music/a.flac".into(),
            rev: 1,
            deleted_at: now.clone(),
            pushed: 0,
        };
        db.upsert_deleted_track(&t1).unwrap();
        assert_eq!(db.list_deleted_tracks().unwrap().len(), 1);

        db.clear_deleted_track("source1", "/music/a.flac").unwrap();
        assert_eq!(db.list_deleted_tracks().unwrap().len(), 0);
    }

    #[test]
    fn deleted_tracks_tombstoned_paths() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        db.upsert_deleted_track(&DeletedTrack {
            source_name: "src1".into(),
            remote_path: "/a.mp3".into(),
            rev: 1,
            deleted_at: now.clone(),
            pushed: 0,
        })
        .unwrap();

        db.upsert_deleted_track(&DeletedTrack {
            source_name: "src1".into(),
            remote_path: "/b.mp3".into(),
            rev: 2,
            deleted_at: now.clone(),
            pushed: 0,
        })
        .unwrap();

        let paths = db.tombstoned_remote_paths("src1").unwrap();
        assert_eq!(paths.len(), 2);
        assert!(paths.contains(&"/a.mp3".to_string()));
        assert!(paths.contains(&"/b.mp3".to_string()));
    }

    #[test]
    fn clear_library_index_clears_deleted_tracks() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        db.upsert_deleted_track(&DeletedTrack {
            source_name: "src1".into(),
            remote_path: "/music/x.flac".into(),
            rev: 1,
            deleted_at: now.clone(),
            pushed: 0,
        })
        .unwrap();
        assert_eq!(db.list_deleted_tracks().unwrap().len(), 1);

        db.clear_library_index().unwrap();
        assert_eq!(db.list_deleted_tracks().unwrap().len(), 0);
    }

    #[test]
    fn sync_state_crud() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        let state = SyncState {
            remote_key: "library:source1".into(),
            last_seq: 10,
            base_up_to: 5,
            parts: r#"{"a":1}"#.into(),
            updated_at: now.clone(),
        };

        db.save_sync_state(&state).unwrap();
        let loaded = db.get_sync_state("library:source1").unwrap();
        assert!(loaded.is_some());
        let s = loaded.unwrap();
        assert_eq!(s.last_seq, 10);
        assert_eq!(s.base_up_to, 5);
        assert_eq!(s.parts, r#"{"a":1}"#);

        let missing = db.get_sync_state("missing").unwrap();
        assert!(missing.is_none());
    }

    #[test]
    fn sync_state_clear() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        db.save_sync_state(&SyncState {
            remote_key: "library:s1".into(),
            last_seq: 1,
            base_up_to: 0,
            parts: "{}".into(),
            updated_at: now.clone(),
        })
        .unwrap();

        db.save_sync_state(&SyncState {
            remote_key: "manga:s2".into(),
            last_seq: 2,
            base_up_to: 0,
            parts: "{}".into(),
            updated_at: now.clone(),
        })
        .unwrap();

        // Clear by prefix
        db.clear_sync_state(Some("library:")).unwrap();
        assert!(db.get_sync_state("library:s1").unwrap().is_none());
        assert!(db.get_sync_state("manga:s2").unwrap().is_some());

        // Clear all
        db.clear_sync_state(None).unwrap();
        assert!(db.get_sync_state("manga:s2").unwrap().is_none());
    }

    #[test]
    fn deleted_tracks_json_roundtrip() {
        let now = Utc::now().to_rfc3339();

        let track = DeletedTrack {
            source_name: "src".into(),
            remote_path: "/path.mp3".into(),
            rev: 42,
            deleted_at: now.clone(),
            pushed: 1,
        };

        let json = serde_json::to_string(&track).unwrap();
        let parsed: DeletedTrack = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.source_name, "src");
        assert_eq!(parsed.rev, 42);
        assert_eq!(parsed.pushed, 1);
    }

    #[test]
    fn sync_state_json_roundtrip() {
        let now = Utc::now().to_rfc3339();

        let state = SyncState {
            remote_key: "library:x".into(),
            last_seq: 100,
            base_up_to: 50,
            parts: r#"{"foo":"bar"}"#.into(),
            updated_at: now.clone(),
        };

        let json = serde_json::to_string(&state).unwrap();
        let parsed: SyncState = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.remote_key, "library:x");
        assert_eq!(parsed.last_seq, 100);
        assert_eq!(parsed.base_up_to, 50);
        assert_eq!(parsed.parts, r#"{"foo":"bar"}"#);
    }

    #[test]
    fn compare_with_sqflite_match() {
        use std::fs;

        // Create temp files
        let temp_dir = std::env::temp_dir();
        let left_path = temp_dir.join(format!("test_left_{}.db", uuid::Uuid::new_v4()));
        let right_path = temp_dir.join(format!("test_right_{}.db", uuid::Uuid::new_v4()));

        // Create left DB with Android-ish schema (source_name)
        let left_conn = Connection::open(&left_path).unwrap();
        left_conn
            .execute_batch(
                r#"
                CREATE TABLE tracks (
                    music_id TEXT PRIMARY KEY,
                    source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL,
                    title TEXT NOT NULL,
                    duration_ms INTEGER
                );
                CREATE TABLE deleted_tracks (
                    source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL,
                    rev INTEGER NOT NULL,
                    deleted_at TEXT NOT NULL,
                    pushed INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (source_name, remote_path)
                );
                CREATE TABLE sync_state (
                    remote_key TEXT PRIMARY KEY,
                    last_seq INTEGER NOT NULL DEFAULT 0,
                    base_up_to INTEGER NOT NULL DEFAULT 0,
                    parts TEXT NOT NULL DEFAULT '{}',
                    updated_at TEXT NOT NULL
                );
                "#,
            )
            .unwrap();

        // Insert sample data
        left_conn
            .execute(
                "INSERT INTO tracks (music_id, source_name, remote_path, title, duration_ms) \
                 VALUES ('id1', 'wd-main', '/music/track1.flac', 'Track One', 180000)",
                [],
            )
            .unwrap();
        left_conn
            .execute(
                "INSERT INTO deleted_tracks (source_name, remote_path, rev, deleted_at, pushed) \
                 VALUES ('wd-main', '/music/deleted.mp3', 100, '2024-01-02T03:04:05.000Z', 0)",
                [],
            )
            .unwrap();
        left_conn
            .execute(
                "INSERT INTO sync_state (remote_key, last_seq, base_up_to, parts, updated_at) \
                 VALUES ('library:x', 42, 10, '{\"a\":1}', '2024-01-01T00:00:00.000Z')",
                [],
            )
            .unwrap();
        drop(left_conn);

        // Create Core LibraryDatabase on right path
        let right_db = LibraryDatabase::open(&right_path).unwrap();

        // Upsert matching track (account_id = source_name)
        right_db
            .upsert_track(&LibraryTrack {
                id: "id1".to_string(),
                title: "Track One".to_string(),
                artist: None,
                remote_path: "/music/track1.flac".to_string(),
                account_id: "wd-main".to_string(),
                size: 0,
                modified: None,
                album_id: None,
                artist_id: None,
                duration_ms: 180000,
                genre: None,
                track_number: None,
                disc_number: None,
                year: None,
                mime_type: None,
                album: None,
                album_artist: None,
                rev: 0,
                cover_state: 0,
            })
            .unwrap();

        // Upsert matching DeletedTrack
        right_db
            .upsert_deleted_track(&DeletedTrack {
                source_name: "wd-main".to_string(),
                remote_path: "/music/deleted.mp3".to_string(),
                rev: 100,
                deleted_at: "2024-01-02T03:04:05.000Z".to_string(),
                pushed: 0,
            })
            .unwrap();

        // Upsert matching SyncState
        right_db
            .save_sync_state(&SyncState {
                remote_key: "library:x".to_string(),
                last_seq: 42,
                base_up_to: 10,
                parts: "{\"a\":1}".to_string(),
                updated_at: "2024-01-01T00:00:00.000Z".to_string(),
            })
            .unwrap();

        // Compare
        let report = LibraryDatabase::compare_with_sqflite(&left_path, &right_db).unwrap();

        assert!(report.ok, "report should be ok: {:?}", report);
        assert_eq!(report.tracks.left_count, 1);
        assert_eq!(report.tracks.right_count, 1);
        assert!(report.tracks.only_left.is_empty());
        assert!(report.tracks.only_right.is_empty());
        assert!(report.tracks.field_mismatches.is_empty());

        assert_eq!(report.deleted_tracks.left_count, 1);
        assert_eq!(report.deleted_tracks.right_count, 1);
        assert!(report.deleted_tracks.only_left.is_empty());
        assert!(report.deleted_tracks.only_right.is_empty());
        assert!(report.deleted_tracks.field_mismatches.is_empty());

        assert_eq!(report.sync_state.left_count, 1);
        assert_eq!(report.sync_state.right_count, 1);
        assert!(report.sync_state.only_left.is_empty());
        assert!(report.sync_state.only_right.is_empty());
        assert!(report.sync_state.field_mismatches.is_empty());

        // Clean up
        drop(right_db);
        let _ = fs::remove_file(&left_path);
        let _ = fs::remove_file(&right_path);
    }

    #[test]
    fn compare_with_sqflite_mismatch() {
        use std::fs;

        let temp_dir = std::env::temp_dir();
        let left_path = temp_dir.join(format!("test_left_{}.db", uuid::Uuid::new_v4()));
        let right_path = temp_dir.join(format!("test_right_{}.db", uuid::Uuid::new_v4()));

        // Create left DB
        let left_conn = Connection::open(&left_path).unwrap();
        left_conn
            .execute_batch(
                r#"
                CREATE TABLE tracks (
                    music_id TEXT PRIMARY KEY,
                    source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL,
                    title TEXT NOT NULL,
                    duration_ms INTEGER
                );
                CREATE TABLE deleted_tracks (
                    source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL,
                    rev INTEGER NOT NULL,
                    deleted_at TEXT NOT NULL,
                    pushed INTEGER NOT NULL DEFAULT 0,
                    PRIMARY KEY (source_name, remote_path)
                );
                CREATE TABLE sync_state (
                    remote_key TEXT PRIMARY KEY,
                    last_seq INTEGER NOT NULL DEFAULT 0,
                    base_up_to INTEGER NOT NULL DEFAULT 0,
                    parts TEXT NOT NULL DEFAULT '{}',
                    updated_at TEXT NOT NULL
                );
                "#,
            )
            .unwrap();

        // Insert track + extra tombstone
        left_conn
            .execute(
                "INSERT INTO tracks (music_id, source_name, remote_path, title, duration_ms) \
                 VALUES ('id1', 'wd-main', '/music/track1.flac', 'Track One', 180000)",
                [],
            )
            .unwrap();
        left_conn
            .execute(
                "INSERT INTO deleted_tracks (source_name, remote_path, rev, deleted_at, pushed) \
                 VALUES ('wd-main', '/music/deleted.mp3', 100, '2024-01-02T03:04:05.000Z', 0)",
                [],
            )
            .unwrap();
        left_conn
            .execute(
                "INSERT INTO deleted_tracks (source_name, remote_path, rev, deleted_at, pushed) \
                 VALUES ('wd-main', '/music/extra.mp3', 200, '2024-01-03T00:00:00.000Z', 1)",
                [],
            )
            .unwrap();
        left_conn
            .execute(
                "INSERT INTO sync_state (remote_key, last_seq, base_up_to, parts, updated_at) \
                 VALUES ('library:x', 42, 10, '{\"a\":1}', '2024-01-01T00:00:00.000Z')",
                [],
            )
            .unwrap();
        drop(left_conn);

        // Create Core DB with matching track but not the extra tombstone
        let right_db = LibraryDatabase::open(&right_path).unwrap();
        right_db
            .upsert_track(&LibraryTrack {
                id: "id1".to_string(),
                title: "Track One".to_string(),
                artist: None,
                remote_path: "/music/track1.flac".to_string(),
                account_id: "wd-main".to_string(),
                size: 0,
                modified: None,
                album_id: None,
                artist_id: None,
                duration_ms: 180000,
                genre: None,
                track_number: None,
                disc_number: None,
                year: None,
                mime_type: None,
                album: None,
                album_artist: None,
                rev: 0,
                cover_state: 0,
            })
            .unwrap();
        right_db
            .upsert_deleted_track(&DeletedTrack {
                source_name: "wd-main".to_string(),
                remote_path: "/music/deleted.mp3".to_string(),
                rev: 100,
                deleted_at: "2024-01-02T03:04:05.000Z".to_string(),
                pushed: 0,
            })
            .unwrap();
        right_db
            .save_sync_state(&SyncState {
                remote_key: "library:x".to_string(),
                last_seq: 42,
                base_up_to: 10,
                parts: "{\"a\":1}".to_string(),
                updated_at: "2024-01-01T00:00:00.000Z".to_string(),
            })
            .unwrap();

        // Compare
        let report = LibraryDatabase::compare_with_sqflite(&left_path, &right_db).unwrap();

        assert!(!report.ok, "report should be not ok due to extra tombstone");
        assert_eq!(report.deleted_tracks.left_count, 2);
        assert_eq!(report.deleted_tracks.right_count, 1);
        assert_eq!(report.deleted_tracks.only_left.len(), 1);
        assert!(report.deleted_tracks.only_left[0].contains("extra.mp3"));

        // Clean up
        drop(right_db);
        let _ = fs::remove_file(&left_path);
        let _ = fs::remove_file(&right_path);
    }

    #[test]
    fn compare_with_sqflite_missing_table() {
        use std::fs;

        let temp_dir = std::env::temp_dir();
        let left_path = temp_dir.join(format!("test_left_{}.db", uuid::Uuid::new_v4()));
        let right_path = temp_dir.join(format!("test_right_{}.db", uuid::Uuid::new_v4()));

        // Create left DB WITHOUT deleted_tracks table
        let left_conn = Connection::open(&left_path).unwrap();
        left_conn
            .execute_batch(
                r#"
                CREATE TABLE tracks (
                    music_id TEXT PRIMARY KEY,
                    source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL,
                    title TEXT NOT NULL,
                    duration_ms INTEGER
                );
                CREATE TABLE sync_state (
                    remote_key TEXT PRIMARY KEY,
                    last_seq INTEGER NOT NULL DEFAULT 0,
                    base_up_to INTEGER NOT NULL DEFAULT 0,
                    parts TEXT NOT NULL DEFAULT '{}',
                    updated_at TEXT NOT NULL
                );
                "#,
            )
            .unwrap();
        drop(left_conn);

        // Create Core DB
        let right_db = LibraryDatabase::open(&right_path).unwrap();

        // Compare
        let report = LibraryDatabase::compare_with_sqflite(&left_path, &right_db).unwrap();

        // Should succeed with left_count 0 for deleted_tracks, not an error
        assert_eq!(report.deleted_tracks.left_count, 0);
        assert_eq!(report.deleted_tracks.right_count, 0);

        // Clean up
        drop(right_db);
        let _ = fs::remove_file(&left_path);
        let _ = fs::remove_file(&right_path);
    }

    #[test]
    fn schema_v7_aggregation() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        assert_eq!(db.schema_version().unwrap(), 22);

        // Upsert track with album + album_artist
        db.upsert_track(&LibraryTrack {
            id: "t1".into(),
            title: "Song One".into(),
            artist: Some("Artist A".into()),
            album: Some("Album X".into()),
            album_artist: Some("Artist A".into()),
            remote_path: "/music/song1.mp3".into(),
            account_id: "acc1".into(),
            size: 5000,
            modified: None,
            album_id: None,
            artist_id: None,
            duration_ms: 180_000,
            genre: None,
            track_number: Some(1),
            disc_number: None,
            year: Some(2024),
            mime_type: None,
            rev: 0,
            cover_state: 0,
        })
        .unwrap();

        // Second track, same artist different album
        db.upsert_track(&LibraryTrack {
            id: "t2".into(),
            title: "Song Two".into(),
            artist: Some("Artist A".into()),
            album: Some("Album Y".into()),
            album_artist: None,
            remote_path: "/music/song2.mp3".into(),
            account_id: "acc1".into(),
            size: 6000,
            modified: None,
            album_id: None,
            artist_id: None,
            duration_ms: 200_000,
            genre: None,
            track_number: Some(2),
            disc_number: None,
            year: None,
            mime_type: None,
            rev: 0,
            cover_state: 0,
        })
        .unwrap();

        // Check aggregates were created
        let artists = db.list_artists().unwrap();
        assert_eq!(artists.len(), 1);
        assert_eq!(artists[0].name, "Artist A");

        let albums = db.list_albums().unwrap();
        assert_eq!(albums.len(), 2);

        // Query by artist name
        let tracks = db.tracks_by_artist_name("Artist A").unwrap();
        assert_eq!(tracks.len(), 2);

        // Query by album title
        let tracks_x = db.tracks_by_album_title("Album X").unwrap();
        assert_eq!(tracks_x.len(), 1);
        assert_eq!(tracks_x[0].id, "t1");

        // Delete one track, album should be pruned
        db.delete_track("t1").unwrap();
        let albums = db.list_albums().unwrap();
        assert_eq!(albums.len(), 1);

        // Delete last track, artist should be pruned
        db.delete_track("t2").unwrap();
        let artists = db.list_artists().unwrap();
        assert_eq!(artists.len(), 0);
        let albums = db.list_albums().unwrap();
        assert_eq!(albums.len(), 0);
    }

    #[test]
    fn rebuild_aggregates_from_tracks() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        // Insert tracks directly without triggering aggregation
        let conn = db.conn.lock().unwrap();
        let now = chrono::Utc::now().timestamp();
        conn.execute(
            "INSERT INTO tracks (id, title, artist, album, album_artist, remote_path, account_id, size, modified, duration_ms, created_at)
             VALUES ('t1', 'Song One', 'Artist A', 'Album X', NULL, '/music/song1.mp3', 'acc1', 5000, NULL, 180000, ?1)",
            params![now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tracks (id, title, artist, album, album_artist, remote_path, account_id, size, modified, duration_ms, created_at)
             VALUES ('t2', 'Song Two', 'Artist A', 'Album Y', NULL, '/music/song2.mp3', 'acc1', 6000, NULL, 200000, ?1)",
            params![now],
        )
        .unwrap();
        drop(conn);

        // No aggregates yet
        assert_eq!(db.list_artists().unwrap().len(), 0);
        assert_eq!(db.list_albums().unwrap().len(), 0);

        // Rebuild
        db.rebuild_aggregates_from_tracks().unwrap();

        // Now we have aggregates
        assert_eq!(db.list_artists().unwrap().len(), 1);
        assert_eq!(db.list_albums().unwrap().len(), 2);

        // And the tracks have FKs set
        let track = db.get_track("t1").unwrap().unwrap();
        assert!(track.artist_id.is_some());
        assert!(track.album_id.is_some());
    }

    #[test]
    fn get_track_by_source_path_hit_and_miss() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        db.upsert_track(&LibraryTrack {
            id: "t-src-1".into(),
            title: "Source Track".into(),
            artist: None,
            album: None,
            album_artist: None,
            remote_path: "/music/source.mp3".into(),
            account_id: "acc-src".into(),
            size: 1000,
            modified: None,
            album_id: None,
            artist_id: None,
            duration_ms: 120_000,
            genre: None,
            track_number: None,
            disc_number: None,
            year: None,
            mime_type: None,
            rev: 0,
            cover_state: 0,
        })
        .unwrap();

        // Hit
        let result = db
            .get_track_by_source_path("acc-src", "/music/source.mp3")
            .unwrap();
        assert!(result.is_some());
        let t = result.unwrap();
        assert_eq!(t.id, "t-src-1");
        assert_eq!(t.account_id, "acc-src");
        assert_eq!(t.remote_path, "/music/source.mp3");

        // Miss — wrong path
        assert!(db
            .get_track_by_source_path("acc-src", "/music/other.mp3")
            .unwrap()
            .is_none());
        // Miss — wrong account
        assert!(db
            .get_track_by_source_path("other-acc", "/music/source.mp3")
            .unwrap()
            .is_none());
    }

    #[test]
    fn get_cue_slice_by_source_path_hit_and_miss() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        let album = CueAlbum {
            cue_id: "cue-sp-1".into(),
            source_name: "nas".into(),
            cue_remote_path: "/music/album.cue".into(),
            title: Some("SP Album".into()),
            performer: None,
            cache_group_id: None,
            created_at: now.clone(),
        };
        db.upsert_cue_album(&album).unwrap();

        let slice = CueSlice {
            music_id: "slice-sp-1".into(),
            cue_id: "cue-sp-1".into(),
            audio_music_id: "audio-sp-1".into(),
            source_name: "nas".into(),
            remote_path: "/music/track1.cue_virtual".into(),
            file_name: "track1".into(),
            track_index: 1,
            title: Some("SP Track 1".into()),
            artist: None,
            album_artist: None,
            album: Some("SP Album".into()),
            duration_ms: Some(200_000),
            track_number: Some(1),
            track_total: Some(2),
            disc_number: None,
            disc_total: None,
            year: None,
            genre: None,
            bitrate: None,
            sample_rate: None,
            cover_state: 0,
            audio_remote_path: Some("/music/album.flac".into()),
            clip_start_ms: Some(0),
            clip_end_ms: Some(200_000),
            cache_group_id: None,
            rev: 0,
            last_downloaded_at: now.clone(),
            last_tag_read_at: now.clone(),
            remote_missing: 0,
        };
        db.upsert_cue_slice(&slice).unwrap();

        // Hit
        let result = db
            .get_cue_slice_by_source_path("nas", "/music/track1.cue_virtual")
            .unwrap();
        assert!(result.is_some());
        let s = result.unwrap();
        assert_eq!(s.music_id, "slice-sp-1");
        assert_eq!(s.cue_id, "cue-sp-1");

        // Miss
        assert!(db
            .get_cue_slice_by_source_path("nas", "/music/nonexistent")
            .unwrap()
            .is_none());
    }

    #[test]
    fn cue_album_for_slice_and_list_slices_for_cue() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        let album = CueAlbum {
            cue_id: "cue-lsc-1".into(),
            source_name: "wd".into(),
            cue_remote_path: "/cue/disc.cue".into(),
            title: Some("Disc Title".into()),
            performer: Some("Performer".into()),
            cache_group_id: None,
            created_at: now.clone(),
        };
        db.upsert_cue_album(&album).unwrap();

        for i in 1u32..=3 {
            db.upsert_cue_slice(&CueSlice {
                music_id: format!("slice-lsc-{i}"),
                cue_id: "cue-lsc-1".into(),
                audio_music_id: "audio-lsc".into(),
                source_name: "wd".into(),
                remote_path: format!("/cue/track{i}.virtual"),
                file_name: format!("track{i}"),
                track_index: i as i64,
                title: Some(format!("Track {i}")),
                artist: None,
                album_artist: None,
                album: Some("Disc Title".into()),
                duration_ms: Some(60_000),
                track_number: Some(i as i64),
                track_total: Some(3),
                disc_number: None,
                disc_total: None,
                year: None,
                genre: None,
                bitrate: None,
                sample_rate: None,
                cover_state: 0,
                audio_remote_path: Some("/cue/disc.flac".into()),
                clip_start_ms: Some((i as i64 - 1) * 60_000),
                clip_end_ms: Some(i as i64 * 60_000),
                cache_group_id: None,
                rev: 0,
                last_downloaded_at: now.clone(),
                last_tag_read_at: now.clone(),
                remote_missing: 0,
            })
            .unwrap();
        }

        // cue_album_for_slice — hit
        let found = db.cue_album_for_slice("slice-lsc-2").unwrap();
        assert!(found.is_some());
        let a = found.unwrap();
        assert_eq!(a.cue_id, "cue-lsc-1");
        assert_eq!(a.title.as_deref(), Some("Disc Title"));

        // cue_album_for_slice — miss
        assert!(db.cue_album_for_slice("no-such-slice").unwrap().is_none());

        // list_cue_slices_for_cue — count and order
        let slices = db.list_cue_slices_for_cue("cue-lsc-1").unwrap();
        assert_eq!(slices.len(), 3);
        assert_eq!(slices[0].track_index, 1);
        assert_eq!(slices[1].track_index, 2);
        assert_eq!(slices[2].track_index, 3);

        // list_cue_slices_for_cue — unknown cue_id returns empty vec
        let empty = db.list_cue_slices_for_cue("no-such-cue").unwrap();
        assert!(empty.is_empty());
    }

    // ── v10 cover_state migration tests ──────────────────────────────────────

    /// Build a DB at schema v9 (tracks+rev, mangas with cover_relpath, cue_slices with
    /// cover_path) via raw SQL, then open it through LibraryDatabase to trigger the
    /// v10 migration and verify cover_state is set correctly.
    #[test]
    fn migrate_v10_cover_columns() {
        use rusqlite::Connection;

        let mut path = std::env::temp_dir();
        path.push("wdmm_migrate_v10_cover_test.db");
        let _ = std::fs::remove_file(&path);

        // Build a schema-v9 database by hand (cover_relpath / cover_path as TEXT).
        {
            let conn = Connection::open(&path).expect("create v9 db");
            conn.execute_batch(
                r#"
                CREATE TABLE IF NOT EXISTS _schema_version (version INTEGER PRIMARY KEY);
                INSERT OR IGNORE INTO _schema_version VALUES (9);

                CREATE TABLE IF NOT EXISTS tracks (
                    id          TEXT PRIMARY KEY,
                    title       TEXT NOT NULL DEFAULT '',
                    artist      TEXT,
                    remote_path TEXT NOT NULL DEFAULT '',
                    account_id  TEXT NOT NULL DEFAULT '',
                    size        INTEGER NOT NULL DEFAULT 0,
                    modified    INTEGER,
                    created_at  INTEGER NOT NULL DEFAULT 0,
                    album_id    TEXT,
                    artist_id   TEXT,
                    duration_ms INTEGER NOT NULL DEFAULT 0,
                    genre       TEXT,
                    track_number INTEGER,
                    disc_number  INTEGER,
                    year         INTEGER,
                    mime_type    TEXT,
                    album        TEXT,
                    album_artist TEXT,
                    rev         INTEGER NOT NULL DEFAULT 0
                );

                CREATE TABLE IF NOT EXISTS mangas (
                    id              TEXT NOT NULL PRIMARY KEY,
                    source_name     TEXT NOT NULL,
                    remote_path     TEXT NOT NULL,
                    title           TEXT NOT NULL,
                    author          TEXT,
                    series          TEXT,
                    volume          TEXT,
                    chapter_number  TEXT,
                    page_count      INTEGER NOT NULL DEFAULT 0,
                    cover_relpath   TEXT,
                    format          TEXT NOT NULL DEFAULT 'unknown',
                    remote_missing  INTEGER NOT NULL DEFAULT 0,
                    page_turn       TEXT,
                    rev             INTEGER NOT NULL DEFAULT 0,
                    updated_at      TEXT NOT NULL
                );

                CREATE TABLE IF NOT EXISTS cue_slices (
                    music_id TEXT PRIMARY KEY,
                    cue_id TEXT NOT NULL,
                    audio_music_id TEXT NOT NULL,
                    source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL,
                    file_name TEXT NOT NULL,
                    track_index INTEGER NOT NULL,
                    title TEXT,
                    artist TEXT,
                    album_artist TEXT,
                    album TEXT,
                    duration_ms INTEGER,
                    track_number INTEGER,
                    track_total INTEGER,
                    disc_number INTEGER,
                    disc_total INTEGER,
                    year INTEGER,
                    genre TEXT,
                    bitrate INTEGER,
                    sample_rate INTEGER,
                    cover_path TEXT,
                    audio_remote_path TEXT,
                    clip_start_ms INTEGER,
                    clip_end_ms INTEGER,
                    cache_group_id TEXT,
                    rev INTEGER NOT NULL DEFAULT 0,
                    last_downloaded_at TEXT NOT NULL DEFAULT '',
                    last_tag_read_at TEXT NOT NULL DEFAULT '',
                    remote_missing INTEGER NOT NULL DEFAULT 0
                );

                CREATE TABLE IF NOT EXISTS cue_albums (
                    cue_id TEXT PRIMARY KEY,
                    source_name TEXT NOT NULL,
                    cue_remote_path TEXT NOT NULL,
                    title TEXT,
                    performer TEXT,
                    cache_group_id TEXT,
                    created_at TEXT NOT NULL DEFAULT ''
                );

                -- manga with non-empty cover_relpath → should become present (2)
                INSERT INTO mangas VALUES (
                    'mg-with', 'nas', '/m/a.cbz', 'With Cover', NULL, NULL, NULL, NULL,
                    10, 'covers/a.jpg', 'cbz', 0, NULL, 5, '2026-01-01T00:00:00Z'
                );
                -- manga with NULL cover_relpath → unknown (0)
                INSERT INTO mangas VALUES (
                    'mg-null', 'nas', '/m/b.cbz', 'Null Cover', NULL, NULL, NULL, NULL,
                    5, NULL, 'cbz', 0, NULL, 3, '2026-01-01T00:00:00Z'
                );
                -- manga with empty cover_relpath → unknown (0)
                INSERT INTO mangas VALUES (
                    'mg-empty', 'nas', '/m/c.cbz', 'Empty Cover', NULL, NULL, NULL, NULL,
                    5, '', 'cbz', 0, NULL, 1, '2026-01-01T00:00:00Z'
                );

                INSERT INTO cue_albums VALUES (
                    'cue-v10', 'nas', '/m/a.cue', 'Album', NULL, NULL, '2026-01-01T00:00:00Z'
                );
                -- cue slice with non-empty cover_path → present (2)
                INSERT INTO cue_slices VALUES (
                    'sl-with', 'cue-v10', 'aud-1', 'nas', '/sl/t1.virt', 'T1', 1,
                    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
                    NULL, NULL, 'covers/t1.jpg', NULL, NULL, NULL, NULL, 0, '', '', 0
                );
                -- cue slice with NULL cover_path → unknown (0)
                INSERT INTO cue_slices VALUES (
                    'sl-null', 'cue-v10', 'aud-1', 'nas', '/sl/t2.virt', 'T2', 2,
                    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
                    NULL, NULL, NULL, NULL, NULL, NULL, NULL, 0, '', '', 0
                );
            "#,
            )
            .expect("seed v9 db");
        }

        // Open through LibraryDatabase — triggers v10 migration.
        let db = LibraryDatabase::open(&path).unwrap();
        assert_eq!(db.schema_version().unwrap(), 22, "schema must reach v22");

        let mangas = db.list_mangas().unwrap();
        let find = |id: &str| mangas.iter().find(|m| m.id == id).expect("manga not found");

        assert_eq!(
            find("mg-with").cover_state,
            2,
            "non-empty cover_relpath → present(2)"
        );
        assert_eq!(
            find("mg-null").cover_state,
            0,
            "NULL cover_relpath → unknown(0)"
        );
        assert_eq!(
            find("mg-empty").cover_state,
            0,
            "empty cover_relpath → unknown(0)"
        );

        // v22 rehashes the fixture's made-up CUE ids, so look slices up by path.
        let slices = db.list_cue_slices().unwrap();
        let find_sl = |id: &str| {
            let path = if id == "sl-with" { "/sl/t1.virt" } else { "/sl/t2.virt" };
            slices
                .iter()
                .find(|s| s.remote_path == path)
                .expect("slice not found")
        };

        assert_eq!(
            find_sl("sl-with").cover_state,
            2,
            "non-empty cover_path → present(2)"
        );
        assert_eq!(
            find_sl("sl-null").cover_state,
            0,
            "NULL cover_path → unknown(0)"
        );
    }

    /// import_from_sqflite maps a non-empty `cover_path` column to cover_state=2.
    #[test]
    fn import_from_sqflite_cover_path_mapping() {
        use rusqlite::Connection;

        let mut path = std::env::temp_dir();
        path.push("wdmm_import_cover_path_test.db");
        let _ = std::fs::remove_file(&path);

        {
            let old = Connection::open(&path).expect("create old db");
            old.execute_batch(r#"
                CREATE TABLE IF NOT EXISTS tracks (
                    id          TEXT PRIMARY KEY,
                    title       TEXT NOT NULL,
                    artist      TEXT,
                    remote_path TEXT NOT NULL,
                    account_id  TEXT NOT NULL,
                    size        INTEGER NOT NULL DEFAULT 0,
                    modified    INTEGER,
                    cover_path  TEXT
                );
                CREATE TABLE IF NOT EXISTS playlists (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS playlist_entries (
                    playlist_id TEXT NOT NULL,
                    position INTEGER NOT NULL,
                    music_id TEXT NOT NULL,
                    source_name TEXT NOT NULL,
                    remote_path TEXT NOT NULL,
                    title TEXT NOT NULL,
                    duration_ms INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO tracks VALUES ('t-cov', 'Covered', NULL, '/m/c.mp3', 'acc', 1000, NULL, 'thumbs/c.jpg');
                INSERT INTO tracks VALUES ('t-none', 'Bare', NULL, '/m/b.mp3', 'acc', 2000, NULL, NULL);
                INSERT INTO tracks VALUES ('t-empty', 'EmptyCov', NULL, '/m/e.mp3', 'acc', 3000, NULL, '');
            "#).expect("seed cover_path db");
        }

        let dest = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        LibraryDatabase::import_from_sqflite(&path, &dest).unwrap();

        let tracks = dest.list_tracks().unwrap();
        let find = |id: &str| {
            tracks
                .iter()
                .find(|t| t.id == id)
                .expect("track not found")
                .clone()
        };

        assert_eq!(
            find("t-cov").cover_state,
            2,
            "non-empty cover_path → present(2)"
        );
        assert_eq!(
            find("t-none").cover_state,
            0,
            "NULL cover_path → unknown(0)"
        );
        assert_eq!(
            find("t-empty").cover_state,
            0,
            "empty cover_path → unknown(0)"
        );
    }

    /// cover_state survives upsert→get roundtrip for tracks, slices, mangas; setters work.
    #[test]
    fn cover_state_upsert_and_setters_roundtrip() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = Utc::now().to_rfc3339();

        // Track
        let track = LibraryTrack {
            id: "cs-t1".into(),
            title: "CS Track".into(),
            remote_path: "/m/cs.mp3".into(),
            account_id: "acc".into(),
            size: 100,
            cover_state: 2,
            ..Default::default()
        };
        db.upsert_track(&track).unwrap();
        assert_eq!(
            db.get_track("cs-t1").unwrap().unwrap().cover_state,
            2,
            "track upsert should keep cover_state=2"
        );

        db.set_track_cover_state("cs-t1", 1).unwrap();
        assert_eq!(
            db.get_track("cs-t1").unwrap().unwrap().cover_state,
            1,
            "set_track_cover_state(1) should work"
        );

        // CueSlice
        let album = CueAlbum {
            cue_id: "cs-cue".into(),
            source_name: "nas".into(),
            cue_remote_path: "/m/cs.cue".into(),
            title: None,
            performer: None,
            cache_group_id: None,
            created_at: now.clone(),
        };
        db.upsert_cue_album(&album).unwrap();

        let slice = CueSlice {
            music_id: "cs-sl1".into(),
            cue_id: "cs-cue".into(),
            audio_music_id: "cs-aud".into(),
            source_name: "nas".into(),
            remote_path: "/m/cs_t1.virt".into(),
            file_name: "t1".into(),
            track_index: 1,
            cover_state: 2,
            rev: 0,
            last_downloaded_at: now.clone(),
            last_tag_read_at: now.clone(),
            ..Default::default()
        };
        db.upsert_cue_slice(&slice).unwrap();
        let got_sl = db
            .get_cue_slice_by_source_path("nas", "/m/cs_t1.virt")
            .unwrap()
            .unwrap();
        assert_eq!(
            got_sl.cover_state, 2,
            "slice upsert should keep cover_state=2"
        );

        db.set_cue_slice_cover_state("cs-sl1", 0).unwrap();
        let got_sl2 = db
            .get_cue_slice_by_source_path("nas", "/m/cs_t1.virt")
            .unwrap()
            .unwrap();
        assert_eq!(
            got_sl2.cover_state, 0,
            "set_cue_slice_cover_state(0) should work"
        );

        // Manga
        let manga = Manga {
            id: "cs-mg1".into(),
            source_name: "nas".into(),
            remote_path: "/m/cs.cbz".into(),
            title: "CS Manga".into(),
            author: None,
            series: None,
            volume: None,
            chapter_number: None,
            page_count: 5,
            cover_state: 2,
            format: "cbz".into(),
            remote_missing: 0,
            page_turn: None,
            rev: 1,
            updated_at: now.clone(),
        };
        db.upsert_manga(&manga).unwrap();
        assert_eq!(
            db.get_manga("cs-mg1").unwrap().unwrap().cover_state,
            2,
            "manga upsert should keep cover_state=2"
        );

        db.set_manga_cover_state("cs-mg1", 0).unwrap();
        assert_eq!(
            db.get_manga("cs-mg1").unwrap().unwrap().cover_state,
            0,
            "set_manga_cover_state(0) should work"
        );
    }

    // ── v13 three-layer preset migration / CRUD tests ────────────────────────

    /// Build a schema-v12 database (old one-video-codec preset table) with two
    /// user rows and old built-ins (one under a renamed id), then verify the
    /// v13 mapping: built-ins are dropped unconditionally, user rows are
    /// mapped to the three-layer fields; v14 then applies its defaults, v15
    /// drops the advanced-option columns, and v16 replaces the copy flags with
    /// remux modes, so the chain ends at schema v16.
    #[test]
    fn migrate_v13_three_layer_presets() {
        use rusqlite::Connection;

        let mut path = std::env::temp_dir();
        path.push(format!("wdmm_migrate_v13_test_{}.db", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_file(&path);

        {
            let conn = Connection::open(&path).expect("create v12 db");
            conn.execute_batch(
                r#"
                CREATE TABLE _schema_version (version INTEGER PRIMARY KEY);
                INSERT INTO _schema_version VALUES (12);

                CREATE TABLE transcode_presets (
                    id                TEXT PRIMARY KEY,
                    label             TEXT NOT NULL,
                    container         TEXT NOT NULL DEFAULT 'mpegts',
                    video_codec       TEXT,
                    video_hw_preferred INTEGER NOT NULL DEFAULT 1,
                    video_max_w       INTEGER,
                    video_max_h       INTEGER,
                    video_max_bitrate INTEGER,
                    video_fps_cap     INTEGER,
                    audio_codec       TEXT NOT NULL DEFAULT 'aac',
                    audio_bitrate     INTEGER NOT NULL DEFAULT 128000,
                    audio_channels    INTEGER NOT NULL DEFAULT 2,
                    audio_sample_rate INTEGER,
                    hls_segment_secs  INTEGER NOT NULL DEFAULT 4,
                    remux_first       INTEGER NOT NULL DEFAULT 1,
                    sort_order        INTEGER NOT NULL DEFAULT 0,
                    is_builtin        INTEGER NOT NULL DEFAULT 0,
                    updated_at        INTEGER NOT NULL
                );

                -- Old built-ins: one by id, one under a renamed id. Both are
                -- `is_builtin = 1`, so both must be dropped and replaced by the
                -- two new factory presets (no duplicates, no stale rows).
                INSERT INTO transcode_presets VALUES
                    ('passthrough', 'Direct',  'original', NULL, 0, NULL,NULL,NULL,NULL, 'copy',0,0,NULL,4,0,0,1,11),
                    ('renamed-old', 'Renamed', 'mpegts',   'h264',1, 1280,720,2000000,30,'aac',128000,2,44100,4,1,1,1,12),
                    -- User row, hardware preferred: h264 → h264_mediacodec / libx264.
                    ('my-h264', 'My H264', 'mpegts', 'h264', 1, 1280,720,2500000,30,
                     'copy', 96000, 2, 48000, 6, 1, 7, 0, 13),
                    -- User row, hardware off, MPEG-2 software: hw '' / sw mpeg2video.
                    ('my-mpeg2', 'My MPEG-2', 'mpegts', 'mpeg2video', 0, 720,576,1500000,25,
                     'mp3', 64000, 1, 44100, 4, 1, 8, 0, 14);
                "#,
            )
            .expect("seed v12 db");
        }

        let db = LibraryDatabase::open(&path).expect("open db and migrate");
        let _ = std::fs::remove_file(&path);

        assert_eq!(db.schema_version().unwrap(), 22);

        let all = db.list_transcode_presets().unwrap();
        assert_eq!(
            all.len(),
            4,
            "two built-ins + two migrated user rows: {all:?}"
        );
        let mut ids: Vec<&str> = all.iter().map(|p| p.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["h264", "hevc", "my-h264", "my-mpeg2"]);

        // New factory built-ins (v14: no hardware tier, real x264 preset name).
        let h264 = db.get_transcode_preset("h264").unwrap().unwrap();
        assert!(h264.is_builtin);
        assert_eq!(h264.label, "H.264（兼容优先）");
        assert_eq!(h264.video_remux, "on");
        assert_eq!(h264.audio_remux, "on");
        assert_eq!(h264.hw_video_encoder, "h264_mediacodec");
        assert_eq!(h264.sw_video_encoder, "libx264");
        assert_eq!(h264.sw_video_preset, "veryfast");
        assert_eq!(h264.video_rate_control, "vbr");
        assert_eq!(h264.video_quality, None);
        assert_eq!(h264.video_max_bitrate, Some(4_000_000));
        assert_eq!(h264.hls_segment_secs, 4);
        assert_eq!(h264.sort_order, 0);

        let hevc = db.get_transcode_preset("hevc").unwrap().unwrap();
        assert!(hevc.is_builtin);
        assert_eq!(hevc.hw_video_encoder, "hevc_mediacodec");
        assert_eq!(hevc.sw_video_preset, "veryfast");
        assert_eq!(hevc.video_max_bitrate, Some(3_000_000));
        assert_eq!(hevc.sort_order, 1);

        // Migrated user row: copy both layers, hw+sw encoders, 'copy' audio → AAC.
        // Its v13 tier `balanced` maps to the factory `veryfast` preset.
        let custom = db.get_transcode_preset("my-h264").unwrap().unwrap();
        assert!(!custom.is_builtin);
        assert_eq!(custom.video_remux, "on");
        assert_eq!(custom.audio_remux, "on");
        assert_eq!(custom.hw_video_encoder, "h264_mediacodec");
        assert_eq!(custom.sw_video_encoder, "libx264");
        assert_eq!(custom.sw_video_preset, "veryfast");
        assert_eq!(custom.video_rate_control, "vbr");
        assert_eq!(custom.audio_codec, "aac");
        assert_eq!(custom.audio_bitrate, 96_000);
        assert_eq!(custom.hls_segment_secs, 6);
        assert_eq!(custom.sort_order, 7);
        assert_eq!(custom.updated_at, 13);

        // Migrated row with the hardware switch off: no hardware path, MPEG-2
        // software encoder, 'mp3' → AAC. mpeg2video has no preset ladder, so
        // `sw_video_preset` stays empty.
        let mpeg2 = db.get_transcode_preset("my-mpeg2").unwrap().unwrap();
        assert_eq!(mpeg2.hw_video_encoder, "");
        assert_eq!(mpeg2.sw_video_encoder, "mpeg2video");
        assert_eq!(mpeg2.sw_video_preset, "");
        assert_eq!(mpeg2.video_rate_control, "vbr");
        assert_eq!(mpeg2.audio_codec, "aac");
        assert_eq!(mpeg2.audio_channels, 1);
        assert!(mpeg2.has_usable_video_path());
        assert_eq!(mpeg2.updated_at, 14);
    }

    #[test]
    fn migrate_sw_video_preset_maps_v13_tiers() {
        // `fast`/`balanced` collapse onto the factory default `veryfast`; the old
        // `quality` tier becomes x264's `medium`; anything unrecognised (including
        // an empty string) falls back to `veryfast` so a migrated preset is never
        // left without a usable preset name.
        assert_eq!(migrate_sw_video_preset("fast"), "veryfast");
        assert_eq!(migrate_sw_video_preset("balanced"), "veryfast");
        assert_eq!(migrate_sw_video_preset("quality"), "medium");
        assert_eq!(migrate_sw_video_preset(""), "veryfast");
        assert_eq!(migrate_sw_video_preset("turbo"), "veryfast");
        assert_eq!(migrate_sw_video_preset("FAST"), "veryfast");
    }

    /// Build a schema-v13 database (three-layer presets with the generic
    /// `hw_video_tier` / `sw_video_tier`) and verify the v14 transform: tiers
    /// become libx264 preset names, rate control defaults to `vbr`, the old
    /// built-ins are replaced (never duplicated); v15 then drops the
    /// advanced-option columns and v16 turns the copy flags into remux modes,
    /// so the schema reaches v16.
    #[test]
    fn migrate_v14_rate_control_and_encoder_options() {
        use rusqlite::Connection;

        let mut path = std::env::temp_dir();
        path.push(format!("wdmm_migrate_v14_test_{}.db", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_file(&path);

        {
            let conn = Connection::open(&path).expect("create v13 db");
            conn.execute_batch(
                r#"
                CREATE TABLE _schema_version (version INTEGER PRIMARY KEY);
                INSERT INTO _schema_version VALUES (13);

                CREATE TABLE transcode_presets (
                    id                TEXT PRIMARY KEY,
                    label             TEXT NOT NULL,
                    video_copy        INTEGER NOT NULL DEFAULT 1,
                    audio_copy        INTEGER NOT NULL DEFAULT 1,
                    hw_video_encoder  TEXT NOT NULL DEFAULT '',
                    hw_video_tier     TEXT NOT NULL DEFAULT 'balanced',
                    sw_video_encoder  TEXT NOT NULL DEFAULT '',
                    sw_video_tier     TEXT NOT NULL DEFAULT 'balanced',
                    video_max_w       INTEGER,
                    video_max_h       INTEGER,
                    video_max_bitrate INTEGER,
                    video_fps_cap     INTEGER,
                    audio_codec       TEXT NOT NULL DEFAULT 'aac',
                    audio_bitrate     INTEGER NOT NULL DEFAULT 128000,
                    audio_channels    INTEGER NOT NULL DEFAULT 2,
                    audio_sample_rate INTEGER,
                    hls_segment_secs  INTEGER NOT NULL DEFAULT 4,
                    sort_order        INTEGER NOT NULL DEFAULT 0,
                    is_builtin        INTEGER NOT NULL DEFAULT 0,
                    updated_at        INTEGER NOT NULL
                );

                -- v13 built-ins: one under its normal id, one under an edited
                -- id. Both carry is_builtin = 1 and must be replaced by the two
                -- fresh factory presets rather than duplicated.
                INSERT INTO transcode_presets VALUES
                    ('h264', 'Old H264', 1,1,'h264_mediacodec','balanced','libx264','balanced',
                     1920,1080,4000000,60,'aac',128000,2,44100,4,0,1,21),
                    ('renamed-old', 'Renamed', 1,1,'hevc_mediacodec','quality','libx264','quality',
                     1920,1080,3000000,60,'aac',128000,2,44100,4,9,1,22),
                    -- User rows, one per v13 tier.
                    ('user-fast', 'Fast', 1,1,'h264_mediacodec','fast','libx264','fast',
                     1280,720,2000000,30,'aac',96000,2,48000,6,5,0,31),
                    ('user-quality', 'Quality', 0,1,'','','libx264','quality',
                     1920,1080,8000000,30,'ac3',192000,6,48000,4,6,0,32),
                    ('user-invalid-tier', 'Odd', 0,0,'h264_mediacodec','fast','libx264','weird',
                     640,480,500000,25,'mp2',64000,2,44100,4,7,0,33),
                    ('user-mpeg2', 'Mpeg2', 0,0,'','fast','mpeg2video','balanced',
                     720,576,1500000,25,'aac',64000,1,44100,4,8,0,34),
                    ('user-no-path', 'NoPath', 0,0,'','fast','','fast',
                     640,480,500000,25,'aac',64000,2,44100,4,9,0,35);
                "#,
            )
            .expect("seed v13 db");
        }

        let db = LibraryDatabase::open(&path).expect("open db and migrate");
        let _ = std::fs::remove_file(&path);

        assert_eq!(db.schema_version().unwrap(), 22);

        let all = db.list_transcode_presets().unwrap();
        let mut ids: Vec<&str> = all.iter().map(|p| p.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(
            ids,
            [
                "h264",
                "hevc",
                "user-fast",
                "user-invalid-tier",
                "user-mpeg2",
                "user-no-path",
                "user-quality",
            ]
        );

        // Fresh factory built-ins with the v14 rate-control defaults.
        let h264 = db.get_transcode_preset("h264").unwrap().unwrap();
        assert!(h264.is_builtin);
        assert_eq!(h264.label, "H.264（兼容优先）");
        assert_eq!(h264.hw_video_encoder, "h264_mediacodec");
        assert_eq!(h264.sw_video_preset, "veryfast");
        assert_eq!(h264.video_rate_control, "vbr");
        assert_eq!(h264.video_quality, None);
        let hevc = db.get_transcode_preset("hevc").unwrap().unwrap();
        assert_eq!(hevc.label, "H.265（更高压缩）");
        assert_eq!(hevc.sw_video_preset, "veryfast");
        assert!(db.get_transcode_preset("renamed-old").unwrap().is_none());

        // v13 tier → x264 preset name.
        let fast = db.get_transcode_preset("user-fast").unwrap().unwrap();
        assert_eq!(fast.sw_video_preset, "veryfast");
        assert_eq!(fast.video_rate_control, "vbr");
        assert_eq!(fast.hls_segment_secs, 6);
        assert_eq!(fast.sort_order, 5);
        assert_eq!(fast.updated_at, 31);
        let quality = db.get_transcode_preset("user-quality").unwrap().unwrap();
        assert_eq!(quality.sw_video_preset, "medium");
        let odd = db
            .get_transcode_preset("user-invalid-tier")
            .unwrap()
            .unwrap();
        assert_eq!(odd.sw_video_preset, "veryfast");
        // A non-libx264 software encoder has no preset ladder.
        let mpeg2 = db.get_transcode_preset("user-mpeg2").unwrap().unwrap();
        assert_eq!(mpeg2.sw_video_encoder, "mpeg2video");
        assert_eq!(mpeg2.sw_video_preset, "");
        // Defensive net: no video path at all → libx264 with the factory preset.
        let no_path = db.get_transcode_preset("user-no-path").unwrap().unwrap();
        assert_eq!(no_path.sw_video_encoder, "libx264");
        assert_eq!(no_path.sw_video_preset, "veryfast");
        assert!(no_path.has_usable_video_path());
    }

    /// Build a schema-v14 database (three-layer presets *with* the two
    /// advanced-option columns) and verify the chain: v15 drops both columns,
    /// v16 replaces the copy flags with remux modes, a user row keeps every
    /// other value, and the edited v14 built-in is replaced by the factory row.
    #[test]
    fn migrate_v15_drops_advanced_options() {
        use rusqlite::Connection;

        let mut path = std::env::temp_dir();
        path.push(format!("wdmm_migrate_v15_test_{}.db", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_file(&path);

        {
            let conn = Connection::open(&path).expect("create v14 db");
            conn.execute_batch(
                r#"
                CREATE TABLE _schema_version (version INTEGER PRIMARY KEY);
                INSERT INTO _schema_version VALUES (14);

                CREATE TABLE transcode_presets (
                    id                 TEXT PRIMARY KEY,
                    label              TEXT NOT NULL,
                    video_copy         INTEGER NOT NULL DEFAULT 1,
                    audio_copy         INTEGER NOT NULL DEFAULT 1,
                    hw_video_encoder   TEXT NOT NULL DEFAULT '',
                    hw_video_options   TEXT NOT NULL DEFAULT '{}',
                    sw_video_encoder   TEXT NOT NULL DEFAULT '',
                    sw_video_preset    TEXT NOT NULL DEFAULT '',
                    sw_video_options   TEXT NOT NULL DEFAULT '{}',
                    video_max_w        INTEGER,
                    video_max_h        INTEGER,
                    video_max_bitrate  INTEGER,
                    video_fps_cap      INTEGER,
                    video_rate_control TEXT NOT NULL DEFAULT 'vbr',
                    video_quality      INTEGER,
                    audio_codec        TEXT NOT NULL DEFAULT 'aac',
                    audio_bitrate      INTEGER NOT NULL DEFAULT 128000,
                    audio_channels     INTEGER NOT NULL DEFAULT 2,
                    audio_sample_rate  INTEGER,
                    hls_segment_secs   INTEGER NOT NULL DEFAULT 4,
                    sort_order         INTEGER NOT NULL DEFAULT 0,
                    is_builtin         INTEGER NOT NULL DEFAULT 0,
                    updated_at         INTEGER NOT NULL
                );

                -- A v14 built-in (dropped and re-seeded) plus a user preset whose
                -- advanced options were actually filled in.
                INSERT INTO transcode_presets VALUES
                    ('hevc', 'Old H.265', 1,1,'hevc_mediacodec','{"profile":"main"}',
                     'libx264','medium','{"crf":"23"}',
                     1920,1080,3000000,60,'cq',23,'aac',128000,2,44100,4,1,1,41),
                    ('user-tuned', 'Tuned', 0,1,'h264_mediacodec','{"profile":"high"}',
                     'libx264','slow','{"tune":"film"}',
                     1280,720,2500000,30,'cq',20,'ac3',192000,6,48000,6,5,0,42);
                "#,
            )
            .expect("seed v14 db");
        }

        let db = LibraryDatabase::open(&path).expect("open db and migrate");
        let _ = std::fs::remove_file(&path);

        // The two option columns no longer exist in the table.
        {
            let conn = db.conn.lock().unwrap();
            let mut stmt = conn
                .prepare("PRAGMA table_info(transcode_presets)")
                .expect("read table info");
            let columns: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(columns.len(), 21, "v15 table has 21 columns: {columns:?}");
            assert!(
                !columns
                    .iter()
                    .any(|c| c == "hw_video_options" || c == "sw_video_options"),
                "v15 drops both advanced-option columns: {columns:?}"
            );
        }

        assert_eq!(db.schema_version().unwrap(), 22);

        let all = db.list_transcode_presets().unwrap();
        let mut ids: Vec<&str> = all.iter().map(|p| p.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["h264", "hevc", "user-tuned"]);

        // The edited v14 built-in is replaced by the fresh factory row.
        let hevc = db.get_transcode_preset("hevc").unwrap().unwrap();
        assert!(hevc.is_builtin);
        assert_eq!(hevc.label, "H.265（更高压缩）");
        assert_eq!(hevc.sw_video_encoder, "libx264");
        assert_eq!(hevc.sw_video_preset, "veryfast");
        assert_eq!(hevc.video_rate_control, "vbr");
        assert_eq!(hevc.video_quality, None);

        // The user row survives with every value except the dropped options.
        let user = db.get_transcode_preset("user-tuned").unwrap().unwrap();
        assert!(!user.is_builtin);
        assert_eq!(user.video_remux, "off");
        assert_eq!(user.audio_remux, "on");
        assert_eq!(user.hw_video_encoder, "h264_mediacodec");
        assert_eq!(user.sw_video_encoder, "libx264");
        assert_eq!(user.sw_video_preset, "slow");
        assert_eq!(user.video_rate_control, "cq");
        assert_eq!(user.video_quality, Some(20));
        assert_eq!(user.audio_codec, "ac3");
        assert_eq!(user.audio_bitrate, 192_000);
        assert_eq!(user.audio_channels, 6);
        assert_eq!(user.hls_segment_secs, 6);
        assert_eq!(user.sort_order, 5);
        assert_eq!(user.updated_at, 42);
    }

    /// Build a schema-v15 database (three-layer presets with the boolean
    /// `video_copy` / `audio_copy` flags) and verify the v16 transform: the
    /// flags become per-stream remux modes (`on` keeps yesterday's behaviour,
    /// `off` keeps a non-copying preset non-copying), the edited built-in is
    /// replaced by the factory row, and every other column survives untouched.
    #[test]
    fn migrate_v16_remux_modes() {
        use rusqlite::Connection;

        let mut path = std::env::temp_dir();
        path.push(format!("wdmm_migrate_v16_test_{}.db", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_file(&path);

        {
            let conn = Connection::open(&path).expect("create v15 db");
            conn.execute_batch(
                r#"
                CREATE TABLE _schema_version (version INTEGER PRIMARY KEY);
                INSERT INTO _schema_version VALUES (15);

                CREATE TABLE transcode_presets (
                    id                TEXT PRIMARY KEY,
                    label             TEXT NOT NULL,
                    video_copy        INTEGER NOT NULL DEFAULT 1,
                    audio_copy        INTEGER NOT NULL DEFAULT 1,
                    hw_video_encoder  TEXT NOT NULL DEFAULT '',
                    sw_video_encoder  TEXT NOT NULL DEFAULT '',
                    sw_video_preset   TEXT NOT NULL DEFAULT '',
                    video_max_w       INTEGER,
                    video_max_h       INTEGER,
                    video_max_bitrate INTEGER,
                    video_fps_cap     INTEGER,
                    video_rate_control TEXT NOT NULL DEFAULT 'vbr',
                    video_quality     INTEGER,
                    audio_codec       TEXT NOT NULL DEFAULT 'aac',
                    audio_bitrate     INTEGER NOT NULL DEFAULT 128000,
                    audio_channels    INTEGER NOT NULL DEFAULT 2,
                    audio_sample_rate INTEGER,
                    hls_segment_secs  INTEGER NOT NULL DEFAULT 4,
                    sort_order        INTEGER NOT NULL DEFAULT 0,
                    is_builtin        INTEGER NOT NULL DEFAULT 0,
                    updated_at        INTEGER NOT NULL
                );

                -- Edited built-in under its real id: replaced by factory values.
                INSERT INTO transcode_presets VALUES
                    ('hevc', 'Old H.265', 0, 0, 'hevc_mediacodec', 'libx264', 'slow',
                     1920,1080,3000000,60,'cq',23,'aac',128000,2,44100,4,1,1,51),
                    -- User row that copied audio but not video.
                    ('user-off', 'Keep my bitrate', 0, 1, '', 'mpeg2video', '',
                     720,576,1500000,25,'vbr',NULL,'mp3',96000,1,44100,6,7,0,52),
                    -- User row that copied both streams.
                    ('user-both', 'Copy everything', 1, 1, 'h264_mediacodec', 'libx264', 'veryfast',
                     1280,720,2500000,30,'vbr',NULL,'aac',128000,2,48000,4,8,0,53);
                "#,
            )
            .expect("seed v15 db");
        }

        let db = LibraryDatabase::open(&path).expect("open db and migrate");
        let _ = std::fs::remove_file(&path);

        // The table now carries the two remux-mode strings instead of the flags.
        {
            let conn = db.conn.lock().unwrap();
            let mut stmt = conn
                .prepare("PRAGMA table_info(transcode_presets)")
                .expect("read table info");
            let columns: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(columns.len(), 21, "v16 table has 21 columns: {columns:?}");
            assert!(columns.iter().any(|c| c == "video_remux"), "{columns:?}");
            assert!(columns.iter().any(|c| c == "audio_remux"), "{columns:?}");
            assert!(
                !columns
                    .iter()
                    .any(|c| c == "video_copy" || c == "audio_copy"),
                "v16 replaces both copy flags: {columns:?}"
            );
        }

        assert_eq!(db.schema_version().unwrap(), 22);

        let all = db.list_transcode_presets().unwrap();
        let mut ids: Vec<&str> = all.iter().map(|p| p.id.as_str()).collect();
        ids.sort_unstable();
        assert_eq!(ids, ["h264", "hevc", "user-both", "user-off"]);

        // The edited built-in comes back as the factory row: remux enabled.
        for id in ["h264", "hevc"] {
            let builtin = db.get_transcode_preset(id).unwrap().unwrap();
            assert!(builtin.is_builtin);
            assert_eq!(builtin.video_remux, "on");
            assert_eq!(builtin.audio_remux, "on");
            assert_eq!(builtin.sw_video_preset, "veryfast");
        }

        // Flags map 1:1 to modes: copy = on, no copy = off.
        let off = db.get_transcode_preset("user-off").unwrap().unwrap();
        assert_eq!(off.video_remux, "off");
        assert_eq!(off.audio_remux, "on");
        assert_eq!(off.sw_video_encoder, "mpeg2video");
        assert_eq!(off.video_max_w, Some(720));
        assert_eq!(off.audio_bitrate, 96_000);
        assert_eq!(off.audio_channels, 1);
        assert_eq!(off.hls_segment_secs, 6);
        assert_eq!(off.sort_order, 7);
        assert_eq!(off.updated_at, 52);

        let both = db.get_transcode_preset("user-both").unwrap().unwrap();
        assert_eq!(both.video_remux, "on");
        assert_eq!(both.audio_remux, "on");
        assert_eq!(both.hw_video_encoder, "h264_mediacodec");
        assert_eq!(both.updated_at, 53);
    }

    #[test]
    fn builtin_presets_are_editable_but_not_deletable() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();

        // Fresh install: exactly the two factory built-ins.
        let all = db.list_transcode_presets().unwrap();
        assert_eq!(all.len(), 2);
        assert!(all.iter().all(|p| p.is_builtin));
        for builtin in &all {
            // v14 factory values: real x264 preset name and VBR (the advanced
            // option maps were dropped again in v15); v16 turns both copy
            // flags into the per-stream remux mode `on`.
            assert_eq!(builtin.sw_video_preset, "veryfast", "{builtin:?}");
            assert_eq!(builtin.video_rate_control, "vbr");
            assert_eq!(builtin.video_quality, None);
            assert_eq!(builtin.video_remux, "on");
            assert_eq!(builtin.audio_remux, "on");
        }

        // A built-in can be edited and saved.
        let mut edited = db.get_transcode_preset("h264").unwrap().unwrap();
        edited.label = "My H.264".into();
        edited.sw_video_preset = "medium".into();
        edited.video_rate_control = "cq".into();
        edited.video_quality = Some(23);
        edited.video_max_bitrate = Some(2_500_000);
        db.save_transcode_preset(&edited).unwrap();
        let got = db.get_transcode_preset("h264").unwrap().unwrap();
        assert_eq!(got.label, "My H.264");
        assert_eq!(got.sw_video_preset, "medium");
        assert_eq!(got.video_rate_control, "cq");
        assert_eq!(got.video_quality, Some(23));
        assert_eq!(got.video_max_bitrate, Some(2_500_000));

        // ...but it cannot be deleted.
        let err = db.delete_transcode_preset("h264").unwrap_err();
        assert!(
            matches!(err, StorageError::Validation(ref m) if m == "builtin"),
            "built-in delete must be refused, got {err:?}"
        );
        assert!(db.get_transcode_preset("h264").unwrap().is_some());

        // User presets are deletable; unknown ids are a no-op.
        let mut user = db.get_transcode_preset("hevc").unwrap().unwrap();
        user.id = "user-1".into();
        user.is_builtin = false;
        db.save_transcode_preset(&user).unwrap();
        db.delete_transcode_preset("user-1").unwrap();
        assert!(db.get_transcode_preset("user-1").unwrap().is_none());
        db.delete_transcode_preset("user-1").unwrap();
    }

    #[test]
    fn save_stamps_updated_at_itself() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        // The editor's JSON carries no timestamp (serde defaults it to 0), so the
        // storage layer has to supply one; otherwise every row would read back as
        // "last edited at the epoch".
        let mut preset = db.get_transcode_preset("h264").unwrap().unwrap();
        preset.id = "user-stamp".into();
        preset.is_builtin = false;
        preset.label = "Stamp".into();
        preset.updated_at = 0;
        db.save_transcode_preset(&preset).unwrap();

        let stored = db.get_transcode_preset("user-stamp").unwrap().unwrap();
        assert!(
            stored.updated_at > 1_700_000_000,
            "save must stamp updated_at, got {}",
            stored.updated_at
        );
    }

    #[test]
    fn save_rejects_invalid_presets_with_user_facing_messages() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let base = db.get_transcode_preset("hevc").unwrap().unwrap();

        let mut bad_encoder = base.clone();
        bad_encoder.sw_video_encoder = "libx265".into();
        let err = db.save_transcode_preset(&bad_encoder).unwrap_err();
        assert!(
            matches!(err, StorageError::Validation(ref m) if m == "unknown encoder: libx265"),
            "got {err:?}"
        );

        let mut bad_preset = base.clone();
        bad_preset.sw_video_preset = "turbo".into();
        let err = db.save_transcode_preset(&bad_preset).unwrap_err();
        assert!(
            matches!(err, StorageError::Validation(ref m) if m == "unknown encoder preset: turbo"),
            "got {err:?}"
        );

        let mut bad_rate_control = base.clone();
        bad_rate_control.video_rate_control = "crf".into();
        let err = db.save_transcode_preset(&bad_rate_control).unwrap_err();
        assert!(
            matches!(err, StorageError::Validation(ref m) if m == "unknown rate control: crf"),
            "got {err:?}"
        );

        let mut cq_without_quality = base.clone();
        cq_without_quality.video_rate_control = "cq".into();
        cq_without_quality.video_quality = None;
        let err = db.save_transcode_preset(&cq_without_quality).unwrap_err();
        assert!(
            matches!(err, StorageError::Validation(ref m) if m == "cq rate control needs a quality value"),
            "got {err:?}"
        );

        let mut bad_remux = base.clone();
        bad_remux.video_remux = "maybe".into();
        let err = db.save_transcode_preset(&bad_remux).unwrap_err();
        assert!(
            matches!(err, StorageError::Validation(ref m) if m == "unknown remux mode: maybe"),
            "got {err:?}"
        );

        let mut bad_audio_remux = base.clone();
        bad_audio_remux.audio_remux = "Off".into();
        let err = db.save_transcode_preset(&bad_audio_remux).unwrap_err();
        assert!(
            matches!(err, StorageError::Validation(ref m) if m == "unknown remux mode: Off"),
            "got {err:?}"
        );

        let mut no_path = base;
        no_path.video_remux = "off".into();
        no_path.hw_video_encoder = String::new();
        no_path.sw_video_encoder = String::new();
        let err = db.save_transcode_preset(&no_path).unwrap_err();
        assert!(
            matches!(err, StorageError::Validation(ref m) if m == "no usable video path"),
            "got {err:?}"
        );

        // Rejected rows never reach the database.
        let hevc = db.get_transcode_preset("hevc").unwrap().unwrap();
        assert_eq!(hevc.sw_video_encoder, "libx264");
        assert_eq!(hevc.sw_video_preset, "veryfast");
    }
}

#[cfg(test)]
mod v17_queue_cache_tests {
    use super::*;

    fn open_temp(tag: &str) -> (std::path::PathBuf, LibraryDatabase) {
        let mut path = std::env::temp_dir();
        path.push(format!("wdmm_{tag}_{}.db", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_file(&path);
        let db = LibraryDatabase::open(&path).expect("open temp db");
        (path, db)
    }

    fn task_row(id: &str) -> QueueTaskRow {
        QueueTaskRow {
            id: id.into(),
            kind: "download_cache".into(),
            status: "pending".into(),
            source_name: "nas".into(),
            remote_path: format!("/music/{id}.flac"),
            file_name: format!("{id}.flac"),
            account_id: "acc-1".into(),
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_000_100,
            local_path: Some(format!("/cache/{id}.flac")),
            local_uri: None,
            error_message: None,
            progress: 0.25,
            progress_mode: "bytes".into(),
            bytes_total: Some(1_000),
            bytes_done: 250,
            units_total: None,
            units_done: 0,
            attempts: 1,
            attempts_cap: Some(5),
            next_retry_at: None,
            batch_id: "batch-1".into(),
            cache_group_id: None,
            target: "cache".into(),
            priority: 3,
            payload_path: None,
            result_json: None,
            remote_size: Some(1_000),
            remote_modified: Some(1_699_000_000),
        }
    }

    fn batch_row(id: &str) -> QueueBatchRow {
        QueueBatchRow {
            id: id.into(),
            kind: "download".into(),
            origin: "user".into(),
            silent: false,
            expected_total: Some(2),
            created_at: 1_700_000_000_000,
            closed_at: None,
            label: Some("Album".into()),
        }
    }

    /// A v16 database keeps Dart's queue snapshot in the KV store and the old
    /// `queue_tasks` stub; v17 must replace both with the durable tables and
    /// purge the snapshot in the same open().
    #[test]
    fn migrate_v17_creates_queue_and_cache_tables() {
        use rusqlite::Connection;

        let mut path = std::env::temp_dir();
        path.push(format!("wdmm_migrate_v17_test_{}.db", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_file(&path);

        {
            let conn = Connection::open(&path).expect("create v16 db");
            conn.execute_batch(
                r#"
                CREATE TABLE _schema_version (version INTEGER PRIMARY KEY);
                INSERT INTO _schema_version VALUES (16);

                CREATE TABLE queue_tasks (
                    id      TEXT PRIMARY KEY,
                    kind    TEXT NOT NULL,
                    status  TEXT NOT NULL,
                    created INTEGER NOT NULL
                );
                INSERT INTO queue_tasks VALUES ('old', 'download_cache', 'pending', 1);

                CREATE TABLE kv_store (
                    key        TEXT PRIMARY KEY,
                    value      TEXT NOT NULL,
                    updated_at INTEGER NOT NULL
                );
                INSERT INTO kv_store VALUES
                    ('queue_task_ids', '["old"]', 1),
                    ('queue_task_old', '{"id":"old"}', 1),
                    ('queue_batch_ids', '["b1"]', 1),
                    ('queue_batch_b1', '{"id":"b1"}', 1),
                    ('openapi_token', 'keep-me', 1);

                -- sqflite-era CUE membership (members blob) from the Dart index.
                CREATE TABLE cache_groups (
                    group_id   TEXT PRIMARY KEY,
                    members    TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                );
                INSERT INTO cache_groups VALUES ('cue1', 'a', 'now');
                "#,
            )
            .expect("seed v16 db");
        }

        let db = LibraryDatabase::open(&path).expect("open db and migrate");
        assert_eq!(db.schema_version().unwrap(), 22);

        {
            let conn = db.conn.lock().unwrap();
            let mut stmt = conn.prepare("PRAGMA table_info(queue_tasks)").unwrap();
            let columns: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(columns.len(), 29, "v17 queue_tasks columns: {columns:?}");
            assert!(columns.iter().any(|c| c == "batch_id"));
            assert!(columns.iter().any(|c| c == "next_retry_at"));
            assert!(!columns.iter().any(|c| c == "created"), "{columns:?}");

            let mut stmt = conn.prepare("PRAGMA table_info(cache_groups)").unwrap();
            let columns: Vec<String> = stmt
                .query_map([], |row| row.get::<_, String>(1))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert_eq!(columns, ["group_id", "path"]);

            // The old stub rows are gone and the index exists.
            let n: i64 = conn
                .query_row("SELECT COUNT(*) FROM queue_tasks", [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0);
            let idx: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
                      AND name IN ('queue_tasks_batch', 'queue_tasks_status',
                                   'cache_entries_kind', 'cache_entries_accessed')",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(idx, 4);
        }

        // Legacy queue keys purged, unrelated KV untouched.
        let keys: Vec<String> = db.list_kv().unwrap().into_iter().map(|(k, _)| k).collect();
        assert_eq!(keys, ["openapi_token"]);
        assert_eq!(
            db.load_kv("openapi_token").unwrap().as_deref(),
            Some("keep-me")
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn queue_task_rows_round_trip() {
        let (path, db) = open_temp("queue_tasks");
        let _ = std::fs::remove_file(&path);

        let mut t = task_row("t1");
        db.queue_upsert_task(&t).unwrap();
        assert_eq!(db.queue_get_task("t1").unwrap().as_ref(), Some(&t));

        // Upsert keeps the primary key and replaces every column.
        t.status = "completed".into();
        t.progress = 1.0;
        t.bytes_done = 1_000;
        db.queue_upsert_task(&t).unwrap();
        let got = db.queue_get_task("t1").unwrap().unwrap();
        assert_eq!(got.status, "completed");
        assert_eq!(got.bytes_done, 1_000);

        let mut t2 = task_row("t2");
        t2.created_at = 1_700_000_000_001;
        t2.remote_path = "/other/x.mp3".into();
        t2.account_id = "acc-2".into();
        db.queue_upsert_task(&t2).unwrap();

        let all = db.queue_list_tasks().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "t1");
        assert_eq!(all[1].id, "t2");

        let by_remote = db.queue_find_by_remote("acc-1", "/music/t1.flac").unwrap();
        assert_eq!(by_remote.len(), 1);
        assert_eq!(by_remote[0].id, "t1");
        assert!(db
            .queue_find_by_remote("acc-2", "/music/t1.flac")
            .unwrap()
            .is_empty());

        assert_eq!(db.queue_delete_task("t2").unwrap(), 1);
        assert!(db.queue_get_task("t2").unwrap().is_none());
        assert_eq!(db.queue_delete_tasks(&["t1".into()]).unwrap(), 1);
        assert!(db.queue_list_tasks().unwrap().is_empty());
    }

    #[test]
    fn queue_batch_rows_round_trip() {
        let (path, db) = open_temp("queue_batches");
        let _ = std::fs::remove_file(&path);

        let mut b = batch_row("b1");
        db.queue_upsert_batch(&b).unwrap();
        assert_eq!(db.queue_get_batch("b1").unwrap().as_ref(), Some(&b));

        b.closed_at = Some(1_700_000_001_000);
        b.silent = true;
        db.queue_upsert_batch(&b).unwrap();
        let got = db.queue_get_batch("b1").unwrap().unwrap();
        assert_eq!(got.closed_at, Some(1_700_000_001_000));
        assert!(got.silent);

        db.queue_upsert_batch(&batch_row("b2")).unwrap();
        let all = db.queue_list_batches().unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(db.queue_delete_batch("b1").unwrap(), 1);
        assert_eq!(db.queue_delete_all_batches().unwrap(), 1);
        assert!(db.queue_list_batches().unwrap().is_empty());
    }

    #[test]
    fn legacy_kv_purge_is_idempotent() {
        let (path, db) = open_temp("legacy_kv");
        let _ = std::fs::remove_file(&path);

        db.save_kv("queue_task_ids", "[]").unwrap();
        db.save_kv("queue_task_abc", "{}").unwrap();
        db.save_kv("queue_batch_x", "{}").unwrap();
        db.save_kv("api-token", "t").unwrap();

        assert_eq!(db.queue_purge_legacy_kv().unwrap(), 3);
        assert_eq!(db.queue_purge_legacy_kv().unwrap(), 0);
        assert_eq!(db.load_kv("api-token").unwrap().as_deref(), Some("t"));
    }

    fn entry(path: &str, kind: &str, size: i64, accessed_at: i64) -> CacheEntryRow {
        CacheEntryRow {
            path: path.into(),
            kind: kind.into(),
            size,
            accessed_at,
            created_at: accessed_at - 10,
            account_id: Some("acc-1".into()),
            remote_path: Some("/remote/x".into()),
        }
    }

    #[test]
    fn cache_entries_register_touch_and_lru() {
        let (path, db) = open_temp("cache_entries");
        let _ = std::fs::remove_file(&path);

        db.cache_put_entry(&entry("/c/a.flac", "audio", 100, 10))
            .unwrap();
        db.cache_put_entry(&entry("/c/b.flac", "audio", 200, 20))
            .unwrap();
        db.cache_put_entry(&entry("/c/v.mkv", "video", 300, 5))
            .unwrap();

        // A read of an unknown path creates a size-less row.
        db.cache_touch("/c/new.flac", "audio", 30).unwrap();
        let got = db.cache_get_entry("/c/new.flac").unwrap().unwrap();
        assert_eq!(got.size, 0);
        assert_eq!(got.accessed_at, 30);

        // A read of a known path only bumps accessed_at and keeps the size.
        db.cache_touch("/c/b.flac", "audio", 40).unwrap();
        let got = db.cache_get_entry("/c/b.flac").unwrap().unwrap();
        assert_eq!(got.size, 200);
        assert_eq!(got.accessed_at, 40);
        assert_eq!(db.cache_accessed_at("/c/b.flac").unwrap(), Some(40));

        assert_eq!(db.cache_total_size().unwrap(), 600);
        assert_eq!(db.cache_total_size_by_kind("audio").unwrap(), 300);

        // LRU order: oldest access first.
        let lru = db.cache_lru(2).unwrap();
        assert_eq!(
            lru.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            ["/c/v.mkv", "/c/a.flac"]
        );
        let audio = db.cache_list_entries_by_kind("audio").unwrap();
        assert_eq!(
            audio.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            ["/c/a.flac", "/c/new.flac", "/c/b.flac"]
        );

        assert_eq!(db.cache_delete_entry("/c/v.mkv").unwrap(), 1);
        assert_eq!(
            db.cache_delete_entries(&["/c/a.flac".into(), "/c/missing".into()])
                .unwrap(),
            1
        );
        assert_eq!(db.cache_forget_kind("audio").unwrap(), 2);
        assert_eq!(db.cache_total_size().unwrap(), 0);
    }

    #[test]
    fn cache_groups_keep_membership() {
        let (path, db) = open_temp("cache_groups");
        let _ = std::fs::remove_file(&path);

        db.cache_bind_group("cue1", &["/c/1.flac".into(), "/c/2.flac".into()])
            .unwrap();
        // Idempotent merge, empty ids/paths ignored.
        db.cache_bind_group("cue1", &["/c/2.flac".into(), "/c/3.flac".into(), "".into()])
            .unwrap();
        db.cache_bind_group("", &["/c/x.flac".into()]).unwrap();
        db.cache_bind_group("cue2", &[]).unwrap();

        assert_eq!(
            db.cache_group_paths("cue1").unwrap(),
            ["/c/1.flac", "/c/2.flac", "/c/3.flac"]
        );
        assert_eq!(db.cache_groups_for_path("/c/2.flac").unwrap(), ["cue1"]);

        let groups = db.cache_list_groups().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].0, "cue1");
        assert_eq!(groups[0].1.len(), 3);

        assert_eq!(db.cache_delete_group("cue1").unwrap(), 3);
        assert!(db.cache_group_paths("cue1").unwrap().is_empty());
    }
}

#[cfg(test)]
mod rev_clock_tests {
    use super::*;

    #[test]
    fn next_rev_is_monotonic_and_observes_remote_revs() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let first = db.next_rev().unwrap();
        let second = db.next_rev().unwrap();
        assert!(second > first, "revisions must strictly increase");
        db.observe_rev(9_000_000_000).unwrap();
        let third = db.next_rev().unwrap();
        assert!(
            third > 9_000_000_000,
            "an adopted remote rev must raise the watermark"
        );
    }

    #[test]
    fn synced_rev_survives_upserts() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        db.insert_track(&LibraryTrack {
            id: "t1".into(),
            title: "T".into(),
            remote_path: "/m/t1.mp3".into(),
            account_id: "nas".into(),
            rev: 700,
            ..Default::default()
        })
        .unwrap();
        assert_eq!(db.track_synced_rev("t1").unwrap(), 0);
        db.set_track_synced_rev("t1", 700).unwrap();
        assert_eq!(db.track_synced_rev("t1").unwrap(), 700);
        assert_eq!(
            db.list_track_synced_revs().unwrap().get("t1").copied(),
            Some(700)
        );
        let mut row = db.get_track("t1").unwrap().unwrap();
        row.title = "T2".into();
        row.rev = 800;
        db.upsert_track(&row).unwrap();
        assert_eq!(
            db.track_synced_rev("t1").unwrap(),
            700,
            "upsert must not clear synced_rev"
        );
    }

    #[test]
    fn playlist_entries_keep_cue_and_missing_flags() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = ts_to_dt(1_700_000_000).unwrap();
        db.upsert_playlist(&Playlist {
            id: "pl-1".into(),
            name: "Cue album".into(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();
        db.set_playlist_entries(
            "pl-1",
            &[PlaylistEntry {
                playlist_id: "pl-1".into(),
                position: 0,
                music_id: "aa".repeat(20),
                source_name: "nas".into(),
                remote_path: "/music/album.flac#cue:3".into(),
                title: "Track 3".into(),
                duration_ms: 1234,
                cue_track_index: Some(3),
                remote_missing: true,
            }],
        )
        .unwrap();
        let entries = db.list_playlist_entries("pl-1").unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].cue_track_index, Some(3));
        assert!(entries[0].remote_missing);
    }

    #[test]
    fn dropping_an_entry_records_a_tombstone_and_readding_clears_it() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = ts_to_dt(1_700_000_000).unwrap();
        db.upsert_playlist(&Playlist {
            id: "pl-1".into(),
            name: "Mix".into(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();
        let entry = |position: i64, music_id: &str| PlaylistEntry {
            playlist_id: "pl-1".into(),
            position,
            music_id: music_id.into(),
            source_name: "nas".into(),
            remote_path: format!("/music/{music_id}.mp3"),
            title: music_id.into(),
            duration_ms: 1000,
            cue_track_index: None,
            remote_missing: false,
        };
        db.set_playlist_entries("pl-1", &[entry(0, "aa"), entry(1, "bb")])
            .unwrap();
        assert!(db.list_deleted_playlist_entries().unwrap().is_empty());

        // Removing "bb" is a local deletion: it must be remembered.
        db.set_playlist_entries("pl-1", &[entry(0, "aa")]).unwrap();
        let tombstones = db.list_unpushed_deleted_playlist_entries().unwrap();
        assert_eq!(tombstones.len(), 1);
        assert_eq!(tombstones[0].0, "pl-1");
        assert_eq!(tombstones[0].1, "bb");

        // A quiet replace (peer adopt) writes rows but records nothing.
        db.replace_playlist_entries_quietly("pl-1", &[entry(0, "aa")])
            .unwrap();
        assert_eq!(db.list_deleted_playlist_entries().unwrap().len(), 1);

        // Bringing "bb" back cancels its tombstone.
        db.set_playlist_entries("pl-1", &[entry(0, "aa"), entry(1, "bb")])
            .unwrap();
        assert!(db.list_deleted_playlist_entries().unwrap().is_empty());
    }

    #[test]
    fn deleting_a_playlist_drops_its_entry_tombstones() {
        let db = LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap();
        let now = ts_to_dt(1_700_000_000).unwrap();
        db.upsert_playlist(&Playlist {
            id: "pl-1".into(),
            name: "Mix".into(),
            created_at: now,
            updated_at: now,
        })
        .unwrap();
        db.set_playlist_entries(
            "pl-1",
            &[PlaylistEntry {
                playlist_id: "pl-1".into(),
                position: 0,
                music_id: "aa".repeat(20),
                source_name: "nas".into(),
                remote_path: "/music/a.mp3".into(),
                title: "A".into(),
                duration_ms: 1,
                cue_track_index: None,
                remote_missing: false,
            }],
        )
        .unwrap();
        db.set_playlist_entries("pl-1", &[]).unwrap();
        assert_eq!(db.list_deleted_playlist_entries().unwrap().len(), 1);
        db.delete_playlist("pl-1").unwrap();
        assert!(db.list_deleted_playlist_entries().unwrap().is_empty());
        assert_eq!(db.list_deleted_playlists().unwrap().len(), 1);
    }
}
