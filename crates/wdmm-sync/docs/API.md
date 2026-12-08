# wdmm-sync — Public API

Incremental sync engine for credentials, library tracks, and playlists.
Uses a `WdmmVfs` as the remote store; merge strategy is last-write-wins
at the entity level. Payload format: JSON (binary `WDMMPL01` containers are
a future milestone).

---

## Error types

### `enum SyncError`
`Driver(String)`, `Storage(#[from] StorageError)`, `Serde(String)`,
`Conflict { local: u64, remote: u64 }`, `Other(String)`.

### `type SyncResult<T> = std::result::Result<T, SyncError>`

---

## Outcome types

### `struct SyncOutcome`
Fields: `entity_id: String`, `action: SyncAction`, `rev: RevClock`.

### `enum SyncAction`
`NoChange | Pushed | Pulled | Conflict`

---

## Sync engine trait

### `trait SyncEngine: Send + Sync`

### `async fn sync_incremental(&self) -> SyncResult<Vec<SyncOutcome>>`
Sync only changed entities.

### `async fn sync_full(&self) -> SyncResult<Vec<SyncOutcome>>`
Full sync (currently delegates to `sync_incremental`).

---

## Credential sync engine

### `struct CredentialSyncEngine`
Syncs `CloudAccount` records to/from `{remote_dir}/credentials.json`.

### `fn CredentialSyncEngine::new(db: Arc<LibraryDatabase>, driver: Arc<dyn WdmmVfs>, remote_dir: impl Into<String>) -> Self`
`remote_dir`: base directory on the remote (e.g. `"/wdmm_sync"`).

Implements `SyncEngine`. Strategy: full-replace push; accounts on remote not
found locally are pulled (inserted). `credentials_encrypted` is base64-encoded
in the wire format so it survives text round-trips.

---

## Library sync engine

### `struct LibrarySyncEngine`
Syncs `LibraryTrack` records via Android-compatible shard+tombstone under `{remote_dir}/library/music/` (`index.json`, `lib-`/`seg-`/`del-*.wdmm`).

### `fn LibrarySyncEngine::new(db: Arc<LibraryDatabase>, driver: Arc<dyn WdmmVfs>, remote_dir: impl Into<String>) -> Self`

Implements `SyncEngine`. Strategy: full-replace push; remote tracks not found
locally are pulled.

---

## Playlist sync engine

### `struct PlaylistSyncEngine`
Syncs `Playlist` + `PlaylistEntry` sets to/from `{remote_dir}/playlists/{id}.json`
(one `WDMMPL01` document per playlist) plus `WDMMPD01` deletion packs. Each id
is reconciled by revision: a tombstone newer than the live document wins, a peer
edit newer than the tombstone brings the playlist back, and tombstones survive
180 days before they are garbage collected.

### `fn PlaylistSyncEngine::new(db: Arc<LibraryDatabase>, driver: Arc<dyn WdmmVfs>, remote_dir: impl Into<String>) -> Self`

Implements `SyncEngine`. Strategy:
- Pull: remote playlists not present locally → insert.
- Remote `updated_at` strictly newer than local → pull (overwrite local).
- Equal timestamps → `NoChange`.
- Local newer or no remote → push.

---

## Aggregate trigger

### `pub enum SyncMode { Incremental, Full }`

`SyncMode::parse` / `as_str` use the wire values `"incremental"` / `"full"`.

### `async fn run_sync(db, driver, remote_dir, mode: SyncMode, cover_roots: Option<CoverRoots>) -> SyncResult<serde_json::Value>`

Run credential + library + manga + playlist sync and return the contract summary.
Entry point called by `wdmm_ffi::wdmm_sync_run`.

```json
{
  "ok": true,
  "mode": "incremental",
  "conflicts": N,
  "entities": {
    "credentials": {"total": N, "pushed": N, "pulled": N, "conflicts": N},
    "library":     {"total": N, "pushed": N, "pulled": N, "conflicts": N},
    "manga":       {"total": N, "pushed": N, "pulled": N, "conflicts": N},
    "playlists":   {"total": N, "pushed": N, "pulled": N, "conflicts": N}
  }
}
```

### `async fn run_sync_all(...)` / `async fn run_sync_full(...)`

Engine-level passes kept for tests and one-mode callers; `run_sync` dispatches to
them and wraps their summaries.

---

## Backup restore — source-name binding

### `fn restore_backup_bytes(lib, dmr, data, passphrase, cover_roots) -> SyncResult<String>`

Restores a WDMMBK01 archive (Android binary sections or legacy Core JSON).
Every restored row binds to the file-source **name**:

- **Credentials**: accounts are matched by case-folded name (`account_name_key`).
  A same-name local account is updated in place and keeps its device-local id;
  a new account gets a freshly minted UUID. The backup's account id is never
  written; it is only remembered so source fields of older backups that carry it
  can be translated to the name.
- **CUE albums** are restored before tracks. `cue_id` = `cue_id_for(name, cue_path)`,
  cache group recomputed.
- **Tracks**: `account_id` = binding name, `id` = `music_id_for_remote(name, path)`.
- **CUE slices**: ids from `music_id_for_cue_slice` / `cue_id_for` /
  `music_id_for_remote` (audio path); the cue path comes from the slice's
  cue-path tag or its backup album. A slice whose cue path is unknown is skipped.
  A missing album is created. Slice cover thumbs are written under the audio path.
- **Playlists**: entry `source_name` resolved; non-CUE `music_id` recomputed;
  CUE entries take the restored slice id with the same source and virtual path.
- **Manga**: when the source changes, archive manga ids are recomputed
  (`manga_id_for_remote`); pages, progress and cover files follow. Image albums
  keep their ids.
- **Settings**: backfill roots are rewritten to `{"sourceName","path"}`.
