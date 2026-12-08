//! 网盘名 binding: the file-source **name** is the only persisted reference to a
//! source.
//!
//! Library rows (`tracks.account_id`, `cue_*.source_name`, `mangas.source_name`,
//! tombstones, playlist entries, queue rows, the auto-backfill roots) store the
//! account's display name, and every id derived from it (`music_id`, `cue_id`,
//! `manga_id`, cover/cache stems) hashes that name. `accounts.id` is a
//! device-local handle for drivers, secrets and the queue; it is never written
//! into library data or exported as a binding, and two accounts can never share
//! a case-folded name ([`account_name_key`], enforced by a unique index).
//!
//! [`LibraryDatabase::rebind_source`] moves every name-bound row from one name
//! to another in one transaction (rename, or "delete a source but keep its
//! entries on another source"); the v22 migration uses the same machinery to
//! repair rows an older restore bound to account UUIDs.

use std::collections::{HashMap, HashSet};

use rusqlite::{params, Connection, OptionalExtension};
use wdmm_core::track_identity::{
    cue_id_for, music_id_for_cue_slice, music_id_for_remote, normalize_remote_path,
    normalize_source_name,
};

use crate::{manga_id_for_remote, manga_sync_key, LibraryDatabase, StorageError, StorageResult};

/// KV key of the music auto-backfill roots (`[{ "sourceName", "path" }]`).
pub const BACKFILL_ROOTS_KEY: &str = "music_library_backfill_roots";

/// Case-folded uniqueness key of an account name.
///
/// `normalize_source_name(name).to_lowercase()`; mirrors Dart
/// `accountNameKey`. Two accounts with the same key cannot coexist.
pub fn account_name_key(name: &str) -> String {
    normalize_source_name(name).to_lowercase()
}

/// One library file whose name-derived stem moved (cover thumb, audio cache).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MusicFileMove {
    pub from_source: String,
    pub to_source: String,
    pub remote_path: String,
}

/// One manga whose id/source moved (cover file, page dir, archive cache).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct MangaFileMove {
    pub from_id: String,
    pub to_id: String,
    pub from_source: String,
    pub to_source: String,
    pub remote_path: String,
}

/// What [`LibraryDatabase::rebind_source`] (or the v22 repair) changed.
///
/// The row counts are rows moved onto the new name (including ones merged into
/// an existing row). `music_files` / `manga_files` list the local files whose
/// names derive from the old binding; the host renames them because it owns
/// those directories.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct SourceRebind {
    pub tracks: usize,
    pub cue_slices: usize,
    pub mangas: usize,
    pub music_files: Vec<MusicFileMove>,
    pub manga_files: Vec<MangaFileMove>,
}

impl LibraryDatabase {
    /// Move every row bound to source name `from` onto name `to`, rehashing
    /// all name-derived ids, in one transaction.
    ///
    /// Covers tracks, CUE albums/slices, mangas (+ pages/progress), music and
    /// manga tombstones, playlist entries, user-folder refs, queue rows, CUE
    /// cache groups and the backfill roots. When `to` already has a row for the
    /// same item the one with the higher `rev` wins and the other is dropped.
    /// Names compare after [`normalize_source_name`]; `from == to` is a no-op.
    pub fn rebind_source(&self, from: &str, to: &str) -> StorageResult<SourceRebind> {
        let from = normalize_source_name(from);
        let to = normalize_source_name(to);
        if from.is_empty() || to.is_empty() {
            return Err(StorageError::Validation("err.sourceNameEmpty".to_string()));
        }
        if from == to {
            return Ok(SourceRebind::default());
        }
        let conn = self.conn.lock().unwrap();
        in_transaction(&conn, |conn| {
            let map = |source: &str| (normalize_source_name(source) == from).then(|| to.clone());
            let report = rehome(conn, &map)?;
            rewrite_backfill_roots(conn, &map)?;
            Ok(report)
        })
    }

    /// Device-local id of the account whose name matches `name` case-folded.
    pub fn account_id_for_name(&self, name: &str) -> StorageResult<Option<String>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT id FROM accounts WHERE name_key = ?1",
                params![account_name_key(name)],
                |row| row.get(0),
            )
            .optional()?)
    }
}

/// Run `body` inside `BEGIN … COMMIT` with deferred foreign keys (ids of
/// parent rows change before their children follow).
pub(crate) fn in_transaction<T>(
    conn: &Connection,
    body: impl FnOnce(&Connection) -> StorageResult<T>,
) -> StorageResult<T> {
    conn.execute_batch("BEGIN; PRAGMA defer_foreign_keys = ON;")?;
    match body(conn) {
        Ok(value) => {
            conn.execute_batch("COMMIT;")?;
            Ok(value)
        }
        Err(error) => {
            let _ = conn.execute_batch("ROLLBACK;");
            Err(error)
        }
    }
}

/// Schema v22: name-key uniqueness and the UUID → name repair.
///
/// 1. `accounts.name_key` is filled and made unique; same-key rows collapse to
///    the most recently updated one.
/// 2. Rows bound to an account **id** (older restores wrote UUIDs into
///    `tracks.account_id`) are rebound to that account's name, and every
///    name-derived id is recomputed (older restores also used the legacy
///    path-only hash). Duplicates keep the higher `rev`.
/// 3. The backfill roots switch from `accountId` to `sourceName`.
pub(crate) fn migrate_name_binding(conn: &Connection) -> StorageResult<SourceRebind> {
    in_transaction(conn, |conn| {
        if let Err(error) = conn.execute_batch("ALTER TABLE accounts ADD COLUMN name_key TEXT;") {
            if !error.to_string().contains("duplicate column name") {
                return Err(error.into());
            }
        }
        let accounts: Vec<(String, String, i64)> = {
            let mut stmt =
                conn.prepare("SELECT id, display_name, updated_at FROM accounts ORDER BY id")?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
            rows.collect::<Result<_, _>>()?
        };
        let mut keep: HashMap<String, (String, i64)> = HashMap::new();
        for (id, name, updated_at) in &accounts {
            let key = account_name_key(name);
            match keep.get(&key) {
                Some((_, kept_at)) if *kept_at >= *updated_at => {}
                _ => {
                    keep.insert(key, (id.clone(), *updated_at));
                }
            }
        }
        let kept: HashSet<&str> = keep.values().map(|(id, _)| id.as_str()).collect();
        let mut id_to_name: HashMap<String, String> = HashMap::new();
        for (id, name, _) in &accounts {
            id_to_name.insert(id.clone(), normalize_source_name(name));
            if kept.contains(id.as_str()) {
                conn.execute(
                    "UPDATE accounts SET name_key = ?1 WHERE id = ?2",
                    params![account_name_key(name), id],
                )?;
            } else {
                conn.execute("DELETE FROM accounts WHERE id = ?1", params![id])?;
            }
        }
        conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_accounts_name_key ON accounts (name_key);",
        )?;

        let map = |source: &str| {
            Some(
                id_to_name
                    .get(source)
                    .cloned()
                    .unwrap_or_else(|| normalize_source_name(source)),
            )
        };
        let report = rehome(conn, &map)?;
        let names: HashSet<String> = id_to_name.values().cloned().collect();
        rewrite_backfill_roots(conn, &|source: &str| {
            id_to_name.get(source).cloned().or_else(|| {
                let name = normalize_source_name(source);
                names.contains(&name).then_some(name)
            })
        })?;
        Ok(report)
    })
}

type SourceMap<'a> = dyn Fn(&str) -> Option<String> + 'a;

/// Rebind every name-bound row through `map` (`None` = leave the row alone).
///
/// Tables an older (pre-v17) database never created are skipped, so the
/// migration also converges on partially upgraded files.
fn rehome(conn: &Connection, map: &SourceMap<'_>) -> StorageResult<SourceRebind> {
    let mut report = SourceRebind::default();
    let mut ids: HashMap<String, String> = HashMap::new();
    let has = |table: &str| -> StorageResult<bool> {
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            params![table],
            |row| row.get(0),
        )?)
    };
    if has("tracks")? {
        rehome_tracks(conn, map, &mut ids, &mut report)?;
    }
    if has("cue_slices")? && has("cue_albums")? {
        rehome_cue(conn, map, &mut ids, &mut report, has("cache_groups")?)?;
    }
    if has("mangas")? {
        rehome_mangas(conn, map, &mut ids, &mut report)?;
    }
    if has("deleted_tracks")? && has("deleted_mangas")? {
        rehome_tombstones(conn, map)?;
    }
    if has("playlist_entries")? {
        rehome_playlists(conn, map, &ids)?;
    }
    if has("user_folder_items")? {
        for (old, new) in &ids {
            conn.execute(
                "UPDATE OR REPLACE user_folder_items SET ref_key = ?1 WHERE ref_key = ?2",
                params![new, old],
            )?;
        }
    }
    if !has("queue_tasks")? {
        return Ok(report);
    }
    let queue_sources: Vec<String> = {
        let mut stmt = conn.prepare("SELECT DISTINCT source_name FROM queue_tasks")?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        rows.collect::<Result<_, _>>()?
    };
    for source in queue_sources {
        if let Some(target) = map(&source).filter(|target| *target != source) {
            conn.execute(
                "UPDATE queue_tasks SET source_name = ?1 WHERE source_name = ?2",
                params![target, source],
            )?;
        }
    }
    Ok(report)
}

fn rehome_tracks(
    conn: &Connection,
    map: &SourceMap<'_>,
    ids: &mut HashMap<String, String>,
    report: &mut SourceRebind,
) -> StorageResult<()> {
    let rows: Vec<(String, String, String, i64)> = {
        // Pre-v8 files have no `rev` column yet (it is added later in the chain).
        let has_rev = crate::table_columns(conn, "tracks")
            .unwrap_or_default()
            .iter()
            .any(|column| column == "rev");
        let sql = if has_rev {
            "SELECT id, account_id, remote_path, rev FROM tracks"
        } else {
            "SELECT id, account_id, remote_path, 0 FROM tracks"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, source, path, rev) in rows {
        let Some(target) = map(&source) else { continue };
        let new_id = music_id_for_remote(&target, &path);
        if target == source && new_id == id {
            continue;
        }
        report.tracks += 1;
        if source != target {
            report.music_files.push(MusicFileMove {
                from_source: source.clone(),
                to_source: target.clone(),
                remote_path: path.clone(),
            });
        }
        if new_id != id {
            ids.insert(id.clone(), new_id.clone());
            let existing: Option<i64> = conn
                .query_row(
                    "SELECT rev FROM tracks WHERE id = ?1",
                    params![new_id],
                    |row| row.get(0),
                )
                .optional()?;
            match existing {
                Some(existing_rev) if existing_rev >= rev => {
                    conn.execute("DELETE FROM tracks WHERE id = ?1", params![id])?;
                    continue;
                }
                Some(_) => {
                    conn.execute("DELETE FROM tracks WHERE id = ?1", params![new_id])?;
                }
                None => {}
            }
        }
        conn.execute(
            "UPDATE tracks SET id = ?1, account_id = ?2 WHERE id = ?3",
            params![new_id, target, id],
        )?;
    }
    Ok(())
}

fn cue_group(source: &str, cue_path: &str) -> String {
    format!(
        "cue\u{0}{}\u{0}{}",
        normalize_source_name(source),
        normalize_remote_path(cue_path)
    )
}

fn album_rev(conn: &Connection, cue_id: &str) -> StorageResult<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(rev), 0) FROM cue_slices WHERE cue_id = ?1",
        params![cue_id],
        |row| row.get(0),
    )?)
}

fn rehome_cue(
    conn: &Connection,
    map: &SourceMap<'_>,
    ids: &mut HashMap<String, String>,
    report: &mut SourceRebind,
    cache_groups: bool,
) -> StorageResult<()> {
    let albums: Vec<(String, String, String)> = {
        let mut stmt =
            conn.prepare("SELECT cue_id, source_name, cue_remote_path FROM cue_albums")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut audio_moved: HashSet<(String, String)> = HashSet::new();
    for (cue_id, source, cue_path) in albums {
        let Some(target) = map(&source) else { continue };
        let new_cue = cue_id_for(&target, &cue_path);
        let slices: Vec<(String, i64, Option<String>)> = {
            let mut stmt = conn.prepare(
                "SELECT music_id, track_index, audio_remote_path FROM cue_slices WHERE cue_id = ?1",
            )?;
            let rows = stmt.query_map(params![cue_id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?;
            rows.collect::<Result<_, _>>()?
        };
        let slice_id = |index: i64| {
            music_id_for_cue_slice(&target, &cue_path, u32::try_from(index).unwrap_or(0))
        };
        let stale = slices
            .iter()
            .any(|(music_id, index, _)| *music_id != slice_id(*index));
        if target == source && new_cue == cue_id && !stale {
            continue;
        }
        if source != target && cache_groups {
            conn.execute(
                "DELETE FROM cache_groups WHERE group_id = ?1",
                params![cue_group(&source, &cue_path)],
            )?;
        }
        let clash: Option<String> = conn
            .query_row(
                "SELECT cue_id FROM cue_albums
                 WHERE cue_id <> ?4 AND (cue_id = ?1 OR (source_name = ?2 AND cue_remote_path = ?3))",
                params![new_cue, target, cue_path, cue_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(other) = clash {
            if album_rev(conn, &other)? >= album_rev(conn, &cue_id)? {
                report.cue_slices += slices.len();
                conn.execute("DELETE FROM cue_slices WHERE cue_id = ?1", params![cue_id])?;
                conn.execute("DELETE FROM cue_albums WHERE cue_id = ?1", params![cue_id])?;
                for (music_id, index, _) in &slices {
                    ids.insert(music_id.clone(), slice_id(*index));
                }
                continue;
            }
            conn.execute("DELETE FROM cue_slices WHERE cue_id = ?1", params![other])?;
            conn.execute("DELETE FROM cue_albums WHERE cue_id = ?1", params![other])?;
        }
        conn.execute(
            "UPDATE cue_albums SET cue_id = ?1, source_name = ?2, cache_group_id = ?3 WHERE cue_id = ?4",
            params![new_cue, target, cue_group(&target, &cue_path), cue_id],
        )?;
        for (music_id, index, audio) in slices {
            let new_id = slice_id(index);
            let audio_path = audio.unwrap_or_default();
            conn.execute(
                "UPDATE OR REPLACE cue_slices
                 SET music_id = ?1, cue_id = ?2, source_name = ?3, audio_music_id = ?4,
                     cache_group_id = ?5
                 WHERE music_id = ?6",
                params![
                    new_id,
                    new_cue,
                    target,
                    music_id_for_remote(&target, &audio_path),
                    cue_group(&target, &cue_path),
                    music_id
                ],
            )?;
            report.cue_slices += 1;
            if new_id != music_id {
                ids.insert(music_id, new_id);
            }
            if source != target
                && !audio_path.is_empty()
                && audio_moved.insert((source.clone(), audio_path.clone()))
            {
                report.music_files.push(MusicFileMove {
                    from_source: source.clone(),
                    to_source: target.clone(),
                    remote_path: audio_path,
                });
            }
        }
    }
    Ok(())
}

fn rehome_mangas(
    conn: &Connection,
    map: &SourceMap<'_>,
    ids: &mut HashMap<String, String>,
    report: &mut SourceRebind,
) -> StorageResult<()> {
    let rows: Vec<(String, String, String, String, i64)> = {
        let mut stmt =
            conn.prepare("SELECT id, source_name, remote_path, format, rev FROM mangas")?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, source, path, format, rev) in rows {
        // Manga ids were always derived from the stored name, so only a change
        // of binding rehashes them.
        let Some(target) = map(&source).filter(|target| *target != source) else {
            continue;
        };
        let new_id = if format == "images" {
            id.clone()
        } else {
            manga_id_for_remote(&target, &path)
        };
        if target == source && new_id == id {
            continue;
        }
        report.mangas += 1;
        report.manga_files.push(MangaFileMove {
            from_id: id.clone(),
            to_id: new_id.clone(),
            from_source: source.clone(),
            to_source: target.clone(),
            remote_path: path.clone(),
        });
        if new_id != id {
            ids.insert(id.clone(), new_id.clone());
            let existing: Option<i64> = conn
                .query_row(
                    "SELECT rev FROM mangas WHERE id = ?1",
                    params![new_id],
                    |row| row.get(0),
                )
                .optional()?;
            match existing {
                Some(existing_rev) if existing_rev >= rev => {
                    conn.execute("DELETE FROM mangas WHERE id = ?1", params![id])?;
                    continue;
                }
                Some(_) => {
                    conn.execute("DELETE FROM mangas WHERE id = ?1", params![new_id])?;
                }
                None => {}
            }
            conn.execute(
                "UPDATE OR REPLACE manga_pages SET manga_id = ?1 WHERE manga_id = ?2",
                params![new_id, id],
            )?;
            conn.execute(
                "UPDATE OR REPLACE manga_progress SET manga_id = ?1 WHERE manga_id = ?2",
                params![new_id, id],
            )?;
        }
        conn.execute(
            "UPDATE mangas SET id = ?1, source_name = ?2 WHERE id = ?3",
            params![new_id, target, id],
        )?;
    }
    Ok(())
}

fn rehome_tombstones(conn: &Connection, map: &SourceMap<'_>) -> StorageResult<()> {
    let tracks: Vec<(String, String)> = {
        let mut stmt = conn.prepare("SELECT source_name, remote_path FROM deleted_tracks")?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (source, path) in tracks {
        if let Some(target) = map(&source).filter(|target| *target != source) {
            conn.execute(
                "UPDATE OR REPLACE deleted_tracks SET source_name = ?1
                 WHERE source_name = ?2 AND remote_path = ?3",
                params![target, source, path],
            )?;
        }
    }
    let mangas: Vec<(String, String, String, String)> = {
        let mut stmt = conn
            .prepare("SELECT manga_id, source_name, remote_path, sync_key FROM deleted_mangas")?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, source, path, sync_key) in mangas {
        let Some(target) = map(&source).filter(|target| *target != source) else {
            continue;
        };
        // A loose-image manga's sync key is its own (path-free) id.
        let images = sync_key == id;
        let format = if images { "images" } else { "archive" };
        let new_id = if images {
            id.clone()
        } else {
            manga_id_for_remote(&target, &path)
        };
        conn.execute(
            "UPDATE OR REPLACE deleted_mangas SET manga_id = ?1, source_name = ?2, sync_key = ?3
             WHERE manga_id = ?4",
            params![
                new_id,
                target,
                manga_sync_key(&new_id, format, &target, &path),
                id
            ],
        )?;
    }
    Ok(())
}

type PlaylistRow = (String, i64, String, String, String, Option<i64>);

fn rehome_playlists(
    conn: &Connection,
    map: &SourceMap<'_>,
    ids: &HashMap<String, String>,
) -> StorageResult<()> {
    let rows: Vec<PlaylistRow> = {
        let mut stmt = conn.prepare(
            "SELECT playlist_id, position, music_id, source_name, remote_path, cue_track_index
             FROM playlist_entries",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?;
        rows.collect::<Result<_, _>>()?
    };
    for (playlist, position, music_id, source, path, cue_index) in rows {
        let target = map(&source).unwrap_or_else(|| source.clone());
        let new_id = ids.get(&music_id).cloned().unwrap_or_else(|| {
            if cue_index.is_none() && target != source {
                music_id_for_remote(&target, &path)
            } else {
                music_id.clone()
            }
        });
        if target == source && new_id == music_id {
            continue;
        }
        conn.execute(
            "UPDATE playlist_entries SET music_id = ?1, source_name = ?2
             WHERE playlist_id = ?3 AND position = ?4",
            params![new_id, target, playlist, position],
        )?;
    }
    Ok(())
}

/// Rewrite the backfill roots to `{ "sourceName", "path" }` through `map`
/// (applied to `sourceName`, or to a legacy `accountId`). Unresolvable legacy
/// roots are dropped; duplicates collapse.
fn rewrite_backfill_roots(conn: &Connection, map: &SourceMap<'_>) -> StorageResult<()> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM kv_store WHERE key = ?1",
            params![BACKFILL_ROOTS_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else { return Ok(()) };
    let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(&raw)
    else {
        return Ok(());
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for item in items {
        let field = |key: &str| {
            item.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_string()
        };
        let path = field("path");
        let named = field("sourceName");
        let (bound, legacy) = if named.is_empty() {
            (field("accountId"), true)
        } else {
            (named, false)
        };
        let source = match map(&bound) {
            Some(target) => target,
            None if !legacy => bound,
            None => continue,
        };
        if source.is_empty() || !seen.insert((source.clone(), path.clone())) {
            continue;
        }
        out.push(serde_json::json!({ "sourceName": source, "path": path }));
    }
    let encoded = serde_json::Value::Array(out).to_string();
    if encoded != raw {
        conn.execute(
            "UPDATE kv_store SET value = ?1, updated_at = ?2 WHERE key = ?3",
            params![encoded, chrono::Utc::now().timestamp(), BACKFILL_ROOTS_KEY],
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> LibraryDatabase {
        LibraryDatabase::open(std::path::Path::new(":memory:")).unwrap()
    }

    fn exec(db: &LibraryDatabase, sql: &str, args: &[&dyn rusqlite::ToSql]) {
        db.conn.lock().unwrap().execute(sql, args).unwrap();
    }

    fn account(db: &LibraryDatabase, id: &str, name: &str) {
        db.insert_account(&wdmm_core::models::CloudAccount {
            id: id.to_string(),
            provider_type: "webdav".to_string(),
            display_name: name.to_string(),
            base_url: Some("https://dav".to_string()),
            credentials_encrypted: Vec::new(),
        })
        .unwrap();
    }

    fn track(db: &LibraryDatabase, id: &str, source: &str, path: &str, rev: i64) {
        exec(
            db,
            "INSERT INTO tracks (id, title, remote_path, account_id, created_at, rev)
             VALUES (?1, 't', ?2, ?3, 0, ?4)",
            &[&id, &path, &source, &rev],
        );
    }

    fn tracks(db: &LibraryDatabase) -> Vec<(String, String, String, i64)> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, account_id, remote_path, rev FROM tracks ORDER BY remote_path, rev",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })
            .unwrap();
        rows.map(Result::unwrap).collect()
    }

    fn migrate(db: &LibraryDatabase) -> SourceRebind {
        let conn = db.conn.lock().unwrap();
        migrate_name_binding(&conn).unwrap()
    }

    #[test]
    fn account_names_are_unique_case_folded() {
        let db = db();
        account(&db, "a1", "NAS");
        let error = db
            .insert_account(&wdmm_core::models::CloudAccount {
                id: "a2".to_string(),
                provider_type: "webdav".to_string(),
                display_name: " nas ".to_string(),
                base_url: None,
                credentials_encrypted: Vec::new(),
            })
            .unwrap_err();
        assert!(error.to_string().contains("err.accountNameTaken"));
        // Updating the owner's own row is fine.
        account(&db, "a1", "nas");
        assert_eq!(
            db.account_id_for_name("NAS").unwrap().as_deref(),
            Some("a1")
        );
        assert_eq!(db.list_accounts().unwrap().len(), 1);
    }

    #[test]
    fn migration_rebinds_uuid_rows_to_names_and_rehashes() {
        let db = db();
        account(&db, "uuid-1", "NAS");
        // What the old restore wrote: UUID binding + legacy path-only id.
        let legacy = wdmm_core::identity::track_identity("/m/a.flac");
        track(&db, &legacy, "uuid-1", "/m/a.flac", 5);
        // The same file already re-scanned under the name, older rev.
        let good = music_id_for_remote("NAS", "/m/a.flac");
        track(&db, &good, "NAS", "/m/a.flac", 3);
        // A name-bound row with a stale id.
        track(&db, "stale", "NAS", "/m/b.flac", 1);
        exec(
            &db,
            "INSERT INTO playlists (id, name, created_at, updated_at) VALUES ('p', 'p', 0, 0)",
            &[],
        );
        exec(
            &db,
            "INSERT INTO playlist_entries (playlist_id, position, music_id, source_name, remote_path, title)
             VALUES ('p', 0, ?1, 'uuid-1', '/m/a.flac', 't')",
            &[&legacy],
        );
        exec(
            &db,
            "INSERT INTO user_folder_items (folder_id, ref_kind, ref_key, added_at)
             VALUES ('root', 'track', 'stale', 0)",
            &[],
        );
        db.save_kv(
            BACKFILL_ROOTS_KEY,
            r#"[{"accountId":"uuid-1","path":"/m"},{"accountId":"gone","path":"/x"}]"#,
        )
        .unwrap();

        let report = migrate(&db);
        assert_eq!(report.music_files.len(), 1);

        assert_eq!(
            tracks(&db),
            vec![
                (good.clone(), "NAS".to_string(), "/m/a.flac".to_string(), 5),
                (
                    music_id_for_remote("NAS", "/m/b.flac"),
                    "NAS".to_string(),
                    "/m/b.flac".to_string(),
                    1
                ),
            ]
        );
        let entries = db.list_playlist_entries("p").unwrap();
        assert_eq!(entries[0].music_id, good);
        assert_eq!(entries[0].source_name, "NAS");
        let items = db.list_user_folder_items("root").unwrap();
        assert_eq!(items[0].ref_key, music_id_for_remote("NAS", "/m/b.flac"));
        assert_eq!(
            db.load_kv(BACKFILL_ROOTS_KEY).unwrap().unwrap(),
            r#"[{"sourceName":"NAS","path":"/m"}]"#
        );
        // Idempotent.
        assert_eq!(migrate(&db).tracks, 0);
    }

    #[test]
    fn migration_collapses_same_name_accounts() {
        let db = db();
        account(&db, "a", "NAS");
        let conn = db.conn.lock().unwrap();
        conn.execute_batch(
            "DROP INDEX idx_accounts_name_key;
             INSERT INTO accounts (id, provider_type, display_name, credentials_encrypted, created_at, updated_at)
             VALUES ('b', 'webdav', 'nas', x'', 0, 99999999999);",
        )
        .unwrap();
        migrate_name_binding(&conn).unwrap();
        let ids: Vec<String> = conn
            .prepare("SELECT id FROM accounts")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(ids, vec!["b".to_string()]);
    }

    #[test]
    fn rebind_moves_every_name_bound_row_consistently() {
        let db = db();
        track(
            &db,
            &music_id_for_remote("Old", "/m/a.flac"),
            "Old",
            "/m/a.flac",
            2,
        );
        track(
            &db,
            &music_id_for_remote("Other", "/m/z.flac"),
            "Other",
            "/m/z.flac",
            1,
        );
        let cue_id = cue_id_for("Old", "/m/album.cue");
        exec(
            &db,
            "INSERT INTO cue_albums (cue_id, source_name, cue_remote_path, cache_group_id, created_at)
             VALUES (?1, 'Old', '/m/album.cue', ?2, '')",
            &[&cue_id, &cue_group("Old", "/m/album.cue")],
        );
        exec(
            &db,
            "INSERT INTO cue_slices (music_id, cue_id, audio_music_id, source_name, remote_path,
                                     file_name, track_index, audio_remote_path)
             VALUES (?1, ?2, ?3, 'Old', '/m/album.flac#cue:1', 'x', 1, '/m/album.flac')",
            &[
                &music_id_for_cue_slice("Old", "/m/album.cue", 1),
                &cue_id,
                &music_id_for_remote("Old", "/m/album.flac"),
            ],
        );
        let manga_id = manga_id_for_remote("Old", "/c/v1.cbz");
        exec(
            &db,
            "INSERT INTO mangas (id, source_name, remote_path, title, format, updated_at)
             VALUES (?1, 'Old', '/c/v1.cbz', 'v1', 'cbz', '')",
            &[&manga_id],
        );
        exec(
            &db,
            "INSERT INTO manga_progress (manga_id, page_index, updated_at) VALUES (?1, 4, '')",
            &[&manga_id],
        );
        exec(
            &db,
            "INSERT INTO deleted_tracks (source_name, remote_path, rev, deleted_at) VALUES ('Old', '/m/gone.flac', 1, '')",
            &[],
        );

        let report = db.rebind_source("Old", "New").unwrap();
        assert_eq!((report.tracks, report.cue_slices, report.mangas), (1, 1, 1));
        let moved: Vec<&str> = report
            .music_files
            .iter()
            .map(|m| m.remote_path.as_str())
            .collect();
        assert_eq!(moved, vec!["/m/a.flac", "/m/album.flac"]);
        assert_eq!(
            report.manga_files[0].to_id,
            manga_id_for_remote("New", "/c/v1.cbz")
        );

        let rows = tracks(&db);
        assert!(rows.contains(&(
            music_id_for_remote("New", "/m/a.flac"),
            "New".to_string(),
            "/m/a.flac".to_string(),
            2
        )));
        assert!(rows.iter().any(|row| row.1 == "Other"));
        let slices = db.list_cue_slices().unwrap();
        assert_eq!(
            slices[0].music_id,
            music_id_for_cue_slice("New", "/m/album.cue", 1)
        );
        assert_eq!(slices[0].cue_id, cue_id_for("New", "/m/album.cue"));
        assert_eq!(
            slices[0].audio_music_id,
            music_id_for_remote("New", "/m/album.flac")
        );
        assert_eq!(slices[0].source_name, "New");
        let albums = db.list_cue_albums().unwrap();
        assert_eq!(
            albums[0].cache_group_id.as_deref(),
            Some(cue_group("New", "/m/album.cue").as_str())
        );
        let manga = db
            .get_manga(&manga_id_for_remote("New", "/c/v1.cbz"))
            .unwrap()
            .unwrap();
        assert_eq!(manga.source_name, "New");
        assert!(db.get_manga(&manga_id).unwrap().is_none());
        let progress: i64 = db
            .conn
            .lock()
            .unwrap()
            .query_row(
                "SELECT page_index FROM manga_progress WHERE manga_id = ?1",
                params![manga_id_for_remote("New", "/c/v1.cbz")],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(progress, 4);
        let tomb: String = db
            .conn
            .lock()
            .unwrap()
            .query_row("SELECT source_name FROM deleted_tracks", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(tomb, "New");
    }

    #[test]
    fn rebind_onto_an_existing_source_keeps_the_higher_rev() {
        let db = db();
        track(
            &db,
            &music_id_for_remote("A", "/m/a.flac"),
            "A",
            "/m/a.flac",
            1,
        );
        track(
            &db,
            &music_id_for_remote("B", "/m/a.flac"),
            "B",
            "/m/a.flac",
            7,
        );
        db.rebind_source("A", "B").unwrap();
        assert_eq!(
            tracks(&db),
            vec![(
                music_id_for_remote("B", "/m/a.flac"),
                "B".to_string(),
                "/m/a.flac".to_string(),
                7
            )]
        );
    }
}
