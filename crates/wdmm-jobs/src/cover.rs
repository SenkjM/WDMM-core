//! `CoverRefresh`: fill in cover thumbnails the library already knows about.
//!
//! `retag_cloud` re-reads tags (and writes a thumbnail when the file happens to
//! carry one) but never records "this file has no cover", so rows without art
//! stay at `cover_state = 0` and would be re-read forever. This job is the
//! missing half: it probes exactly the rows whose state is still unknown (`0`)
//! or whose cached thumbnail vanished (`2` without the file), stores a thumbnail
//! when art is found, and records `cover_state = 1` when the source
//! authoritatively has none. A failed read leaves the state alone so the row is
//! picked up by a later run.
//!
//! Candidates come from the library itself: the Dart side enqueues one task per
//! account. Without a payload the task covers its whole source (the settings
//! action); with a payload sidecar (`[{"path"}]`, multi-select 「恢复封面」) it
//! covers only those files and re-probes them whatever their state. A task runs
//! with its account's driver, so rows from other accounts are out of scope; an
//! empty or `*` source keeps the "every row" behaviour.
//!
//! CUE slices share their backing audio file: the file is probed once, its
//! thumb is written under the **audio** path (what the library and player look
//! up), and every slice of that file gets the resulting state.

use std::collections::{BTreeMap, HashSet};

use async_trait::async_trait;
use serde::Deserialize;

use wdmm_queue::model::TaskKind;
use wdmm_queue::policy::FailureCategory;

use crate::ingest::probe_cover;
use crate::thumbs::{self, COVER_THUMB_SIZE};
use crate::{Job, JobCtx, JobOutcome};

pub struct CoverRefreshJob;

#[async_trait]
impl Job for CoverRefreshJob {
    fn kind(&self) -> TaskKind {
        TaskKind::CoverRefresh
    }

    async fn run(&self, ctx: JobCtx) -> JobOutcome {
        run(&ctx).await
    }
}

/// Whether a row is worth probing.
///
/// `1` = authoritatively "no cover" (skip), `0` = never determined, `2` = the
/// row claims art but the cached thumbnail is gone.
fn needs_probe(cover_state: i64, thumb_exists: bool) -> bool {
    match cover_state {
        0 => true,
        2 => !thumb_exists,
        _ => false,
    }
}

/// A library row whose cover state follows one probed file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CoverRow {
    Track(String),
    CueSlice(String),
}

/// One remote file to probe and the rows that show its cover.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    source: String,
    remote_path: String,
    rows: Vec<CoverRow>,
}

/// One entry of the selected-items payload.
#[derive(Debug, Deserialize)]
struct SelectedEntry {
    path: String,
}

fn load_selected(ctx: &JobCtx) -> Result<Option<HashSet<String>>, String> {
    let Some(raw) = ctx
        .task
        .payload_path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
    else {
        return Ok(None);
    };
    let path = crate::retag::payload_file(ctx, raw);
    let bytes = std::fs::read(&path)
        .map_err(|error| format!("err.cover.payload|{}: {error}", path.display()))?;
    let entries: Vec<SelectedEntry> = serde_json::from_slice(&bytes)
        .map_err(|error| format!("err.cover.payloadJson|{}: {error}", path.display()))?;
    Ok(Some(
        entries
            .into_iter()
            .map(|entry| thumbs::normalize_remote_path(&entry.path))
            .collect(),
    ))
}

/// Pick the files to probe.
///
/// `source` = `None` means every source. `selected` = `Some` restricts the run to
/// those (audio) paths and probes them regardless of state; `thumb_exists`
/// answers whether a thumb for `(source, path)` is on disk.
fn plan(
    tracks: &[wdmm_core::models::LibraryTrack],
    slices: &[wdmm_storage::CueSlice],
    source: Option<&str>,
    selected: Option<&HashSet<String>>,
    thumb_exists: &dyn Fn(&str, &str) -> bool,
) -> Vec<Candidate> {
    let in_scope = |row_source: &str, path: &str| {
        source.is_none_or(|only| row_source == only)
            && selected.is_none_or(|set| set.contains(&thumbs::normalize_remote_path(path)))
    };
    let mut out = Vec::new();
    for track in tracks {
        if !in_scope(&track.account_id, &track.remote_path) {
            continue;
        }
        if selected.is_none()
            && !needs_probe(
                track.cover_state,
                thumb_exists(&track.account_id, &track.remote_path),
            )
        {
            continue;
        }
        out.push(Candidate {
            source: track.account_id.clone(),
            remote_path: track.remote_path.clone(),
            rows: vec![CoverRow::Track(track.id.clone())],
        });
    }

    let mut by_audio: BTreeMap<(String, String), Vec<&wdmm_storage::CueSlice>> = BTreeMap::new();
    for slice in slices {
        let audio = slice
            .audio_remote_path
            .clone()
            .filter(|path| !path.is_empty())
            .unwrap_or_else(|| slice.remote_path.clone());
        by_audio
            .entry((slice.source_name.clone(), audio))
            .or_default()
            .push(slice);
    }
    for ((slice_source, audio), group) in by_audio {
        if !in_scope(&slice_source, &audio) {
            continue;
        }
        let exists = thumb_exists(&slice_source, &audio);
        if selected.is_none() && !group.iter().any(|s| needs_probe(s.cover_state, exists)) {
            continue;
        }
        out.push(Candidate {
            source: slice_source,
            remote_path: audio,
            rows: group
                .iter()
                .map(|s| CoverRow::CueSlice(s.music_id.clone()))
                .collect(),
        });
    }
    out
}

async fn run(ctx: &JobCtx) -> JobOutcome {
    let storage_failed = |error: String| JobOutcome::Failed {
        error,
        category: FailureCategory::State,
    };
    let tracks = match ctx.db.list_tracks() {
        Ok(tracks) => tracks,
        Err(error) => return storage_failed(format!("err.storage.tracks|{error}")),
    };
    let slices = match ctx.db.list_cue_slices() {
        Ok(slices) => slices,
        Err(error) => return storage_failed(format!("err.storage.cue|{error}")),
    };
    let selected = match load_selected(ctx) {
        Ok(selected) => selected,
        Err(error) => {
            return JobOutcome::Failed {
                error,
                category: FailureCategory::Other,
            }
        }
    };

    // A task only has the driver of its own account. Library rows carry the
    // account's display name, which is what Dart queues as the source name;
    // `*`/empty marks a global task that never had a driver.
    let only_source = ctx.task.source_name.trim();
    let source = (!only_source.is_empty() && only_source != "*").then_some(only_source);
    let cover_dir = ctx.paths.cover_dir.clone();
    let candidates = plan(
        &tracks,
        &slices,
        source,
        selected.as_ref(),
        &|row_source, path| thumbs::thumb_path(&cover_dir, row_source, path).exists(),
    );

    let total = u32::try_from(candidates.len()).unwrap_or(u32::MAX);
    ctx.progress.units(0, Some(total));
    ctx.progress
        .note(&format!("cover refresh: {total} candidate(s)"));

    let mut failed: Vec<serde_json::Value> = Vec::new();
    let mut first_error: Option<(String, FailureCategory)> = None;
    let mut done = 0_u32;

    for candidate in &candidates {
        if ctx.cancelled() {
            return JobOutcome::Cancelled;
        }
        if let Err(error) = refresh_one(ctx, candidate).await {
            ctx.progress.note(&format!(
                "cover refresh failed: {}: {error}",
                candidate.remote_path
            ));
            if first_error.is_none() {
                first_error = Some((error.clone(), FailureCategory::Other));
            }
            failed.push(serde_json::json!({ "path": candidate.remote_path, "error": error }));
        }
        done = done.saturating_add(1);
        ctx.progress.units(done, Some(total));
    }

    let failed_count = u32::try_from(failed.len()).unwrap_or(u32::MAX);
    let ok = total.saturating_sub(failed_count);
    if failed.is_empty() {
        JobOutcome::Completed
    } else if ok == 0 {
        let (error, category) =
            first_error.unwrap_or_else(|| ("err.cover.failed".to_string(), FailureCategory::Other));
        JobOutcome::Failed { error, category }
    } else {
        JobOutcome::Partial {
            result: serde_json::json!({ "ok": ok, "failed": failed }),
        }
    }
}

async fn refresh_one(ctx: &JobCtx, candidate: &Candidate) -> Result<(), String> {
    let path = &candidate.remote_path;
    let item = ctx
        .vfs
        .get(path)
        .await
        .map_err(|error| format!("err.cloud.get|{path}: {error}"))?;
    let cover = probe_cover(ctx, path, item.size).await?;
    let state = match cover {
        Some(bytes) => {
            let thumb = thumbs::thumb_path(&ctx.paths.cover_dir, &candidate.source, path);
            thumbs::write_thumb_at(&bytes, &thumb, COVER_THUMB_SIZE)
                .map_err(|error| format!("err.cover.thumb|{path}: {error}"))?;
            2
        }
        None => 1,
    };
    for row in &candidate.rows {
        match row {
            CoverRow::Track(id) => ctx.db.set_track_cover_state(id, state),
            CoverRow::CueSlice(music_id) => ctx.db.set_cue_slice_cover_state(music_id, state),
        }
        .map_err(|error| format!("err.storage.cover|{path}: {error}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_missing_thumb_states_need_a_probe() {
        assert!(needs_probe(0, false));
        assert!(needs_probe(0, true));
        assert!(needs_probe(2, false));
        assert!(!needs_probe(2, true));
        assert!(!needs_probe(1, false));
        assert!(!needs_probe(1, true));
    }

    fn track(
        id: &str,
        source: &str,
        path: &str,
        cover_state: i64,
    ) -> wdmm_core::models::LibraryTrack {
        wdmm_core::models::LibraryTrack {
            id: id.into(),
            title: id.into(),
            artist: None,
            remote_path: path.into(),
            account_id: source.into(),
            size: 0,
            modified: None,
            album_id: None,
            artist_id: None,
            duration_ms: 0,
            genre: None,
            track_number: None,
            disc_number: None,
            year: None,
            mime_type: None,
            album: None,
            album_artist: None,
            rev: 0,
            cover_state,
        }
    }

    fn slice(
        id: &str,
        source: &str,
        audio: &str,
        number: u32,
        cover_state: i64,
    ) -> wdmm_storage::CueSlice {
        wdmm_storage::CueSlice {
            music_id: id.into(),
            source_name: source.into(),
            remote_path: thumbs::cue_virtual_remote_path(audio, number),
            audio_remote_path: Some(audio.into()),
            cover_state,
            ..Default::default()
        }
    }

    fn paths(plan: &[Candidate]) -> Vec<(&str, usize)> {
        plan.iter()
            .map(|c| (c.remote_path.as_str(), c.rows.len()))
            .collect()
    }

    #[test]
    fn whole_source_run_probes_unknown_rows_and_groups_cue_slices_by_audio() {
        let tracks = vec![
            track("a", "NAS", "/m/a.flac", 0),
            track("b", "NAS", "/m/b.flac", 1),
            track("c", "Other", "/m/c.flac", 0),
        ];
        let slices = vec![
            slice("s1", "NAS", "/m/album.flac", 1, 0),
            slice("s2", "NAS", "/m/album.flac", 2, 2),
        ];
        let planned = plan(&tracks, &slices, Some("NAS"), None, &|_, _| false);
        assert_eq!(
            paths(&planned),
            vec![("/m/a.flac", 1), ("/m/album.flac", 2)]
        );
        assert_eq!(
            planned[1].rows,
            vec![
                CoverRow::CueSlice("s1".into()),
                CoverRow::CueSlice("s2".into())
            ]
        );
    }

    #[test]
    fn selected_run_covers_only_the_selection_whatever_its_state() {
        let tracks = vec![
            track("a", "NAS", "/m/a.flac", 0),
            track("b", "NAS", "/m/b.flac", 1),
        ];
        let slices = vec![slice("s1", "NAS", "/m/album.flac", 1, 2)];
        let selected: HashSet<String> = ["/m/b.flac".to_string(), "/m/album.flac".to_string()]
            .into_iter()
            .collect();
        let planned = plan(&tracks, &slices, Some("NAS"), Some(&selected), &|_, _| true);
        assert_eq!(
            paths(&planned),
            vec![("/m/b.flac", 1), ("/m/album.flac", 1)]
        );
    }

    #[test]
    fn present_cue_cover_with_its_audio_thumb_is_left_alone() {
        let slices = vec![slice("s1", "NAS", "/m/album.flac", 1, 2)];
        let planned = plan(&[], &slices, None, None, &|source, path| {
            source == "NAS" && path == "/m/album.flac"
        });
        assert!(planned.is_empty());
    }
}
