use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use tauri::{AppHandle, Manager};

/// Return the size of a file in bytes. Used by the post-export toast.
#[tauri::command]
pub fn file_size(path: String) -> Result<u64, String> {
    std::fs::metadata(&path)
        .map(|m| m.len())
        .map_err(|e| format!("file_size {}: {}", path, e))
}

/// Recursive byte sum for a directory tree. Returns 0 on any I/O error so a
/// missing or inaccessible subtree doesn't fail the parent measurement.
fn dir_size_recursive(dir: &std::path::Path) -> u64 {
    let mut total: u64 = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            total = total.saturating_add(dir_size_recursive(&entry.path()));
        } else if meta.is_file() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

/// Phase-4 storage cap surface — usage breakdown for the Storage settings
/// panel. Measures the *user-facing* buckets the cap policy operates on.
///   - `saved_replays_bytes`: video files in the user's save dir
///   - `cache_bytes`: proxy cache (decoded MP4s + waveforms for scrubbing)
///   - `other_bytes`: rest of %APPDATA%/Clippy — diag log, project JSONs,
///     allowlist, opened-replays index, save-dir pref, etc.
///   - `total_bytes`: sum used to drive the cap progress bar.
#[derive(Serialize, Default)]
pub struct StorageUsage {
    pub save_dir: String,
    pub saved_replays_bytes: u64,
    pub saved_replays_count: u64,
    pub cache_bytes: u64,
    pub other_bytes: u64,
    pub total_bytes: u64,
}

/// Walk the save directory and bucket video files only — exclude any sidecar
/// JSON / README the user dropped in. Returns (total bytes, file count).
fn saved_replays_stats(dir: &Path) -> (u64, u64) {
    let mut bytes: u64 = 0;
    let mut count: u64 = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return (0, 0);
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if is_video_file(&entry.file_name().to_string_lossy()) {
            bytes = bytes.saturating_add(meta.len());
            count += 1;
        }
    }
    (bytes, count)
}

pub(crate) fn is_video_file(name: &str) -> bool {
    let lower = name.to_lowercase();
    // A save or export still being written (`clip.partial.mp4`, see
    // `export::PartialOutput`): not a clip yet, and not one to list, count
    // or clean up.
    if lower
        .rsplit_once('.')
        .is_some_and(|(stem, _)| stem.ends_with(".partial"))
    {
        return false;
    }
    lower.ends_with(".mp4")
        || lower.ends_with(".mkv")
        || lower.ends_with(".mov")
        || lower.ends_with(".webm")
        || lower.ends_with(".m4v")
}

/// Single saved-replay entry as the frontend's Recent empty state expects.
/// `modified_secs` is unix-epoch seconds — the frontend formats relative
/// times (e.g. "4 min ago"). Sorted newest-first by the caller.
#[derive(Serialize)]
pub struct SavedReplay {
    pub path: String,
    pub name: String,
    pub size_bytes: u64,
    pub modified_secs: i64,
    /// Starred in the clips library: never removed by automatic cleanup.
    pub starred: bool,
    /// The game a renamed replay came from (its name no longer says).
    pub game: Option<String>,
    /// Loaded into the editor at least once (the opened index).
    pub opened: bool,
    /// Has saved edits (a project sidecar).
    pub edited: bool,
}

/// List saved replays in the user's save dir, newest-first. Bounded by
/// `limit` to keep the empty-state render cheap on large folders (the user
/// can scroll the list, but we don't need to ship every clip's metadata for
/// a 4-row preview). Returns an empty list on any I/O error so the Recent
/// view degrades to Hero rather than failing the load path.
#[tauri::command]
pub fn storage_list_replays(
    app: AppHandle,
    limit: Option<u32>,
) -> Result<Vec<SavedReplay>, String> {
    let save_dir = crate::replay::load_save_dir(&app);
    let Ok(entries) = std::fs::read_dir(&save_dir) else {
        return Ok(Vec::new());
    };
    let starred = read_index(&starred_index_path(&app)?);
    let opened = read_index(&opened_index_path(&app)?);
    let games = read_clip_games(&clip_games_path(&app)?);
    let mut out: Vec<SavedReplay> = Vec::new();
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_video_file(&name) {
            continue;
        }
        let modified_secs = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let path = entry.path();
        let key = index_key(&path);
        let path = path.to_string_lossy().into_owned();
        out.push(SavedReplay {
            starred: starred.contains(&key),
            opened: opened.contains(&key),
            edited: crate::project::project_path(&app, &path).is_ok_and(|p| p.exists()),
            game: games.get(&key).cloned(),
            path,
            name,
            size_bytes: meta.len(),
            modified_secs,
        });
    }
    out.sort_by_key(|r| std::cmp::Reverse(r.modified_secs));
    if let Some(n) = limit {
        out.truncate(n as usize);
    }
    Ok(out)
}

#[tauri::command]
pub fn storage_usage(app: AppHandle) -> Result<StorageUsage, String> {
    let app_data = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let save_dir = crate::replay::load_save_dir(&app);
    let proxies = app_data.join("proxies");

    let cache_bytes = dir_size_recursive(&proxies);
    let (saved_replays_bytes, saved_replays_count) = saved_replays_stats(&save_dir);

    // `other` = everything else in app-data (diag log, project JSONs, the
    // opened-replays index, save-dir pref). The save_dir lives outside
    // app-data by default (Videos/Clippy Replays) so its bytes are a
    // separate root, not double-counted.
    let app_data_total = dir_size_recursive(&app_data);
    let other_bytes = app_data_total.saturating_sub(cache_bytes);
    let total_bytes = saved_replays_bytes
        .saturating_add(cache_bytes)
        .saturating_add(other_bytes);

    Ok(StorageUsage {
        save_dir: save_dir.to_string_lossy().into_owned(),
        saved_replays_bytes,
        saved_replays_count,
        cache_bytes,
        other_bytes,
        total_bytes,
    })
}

/// Where the opened-replays index lives. JSON array of absolute (canonical
/// where available) paths the user has loaded into the editor at least once.
/// The pruner consults this set so the "delete unkept replays" policy spares
/// anything the user has bothered to look at.
pub(crate) fn opened_index_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("opened-replays.json"))
}

/// Clips starred in the library — same format as the opened index. The
/// pruner never removes them.
pub(crate) fn starred_index_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("starred-replays.json"))
}

/// Games of renamed replays, keyed like the indexes: renaming
/// `Clippy_Replay_World_of_Warcraft_….mp4` to `Raid kill.mp4` would
/// otherwise lose which game it belongs to.
pub(crate) fn clip_games_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("clip-games.json"))
}

pub(crate) fn read_clip_games(path: &Path) -> HashMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default()
}

pub(crate) fn write_clip_games(path: &Path, games: &HashMap<String, String>) -> Result<(), String> {
    let json = serde_json::to_string(games).map_err(|e| format!("encode clip games: {e}"))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("write clip games: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename clip games: {e}"))
}

/// The `<Game_Title>` part of a Clippy replay file name,
/// `Clippy_Replay_[<Game_Title>_]<YYYY-MM-DD_HH-MM-SS>.<ext>` (see
/// replay::finish_save): `Some("")` for a replay saved without a window
/// title, None for any other name. The whole name has to match — an export
/// named after its source (`Clippy_Replay_…_05-14-08 (2).mp4`) doesn't.
fn replay_name_title(name: &str) -> Option<&str> {
    let stem = name.rsplit_once('.').map_or(name, |(s, _)| s);
    let rest = stem.strip_prefix("Clippy_Replay_")?;
    const STAMP: usize = "2026-12-07_05-14-08".len();
    let split = rest.len().checked_sub(STAMP)?;
    if !rest.is_char_boundary(split) {
        return None;
    }
    let (head, stamp) = rest.split_at(split);
    let stamp_ok = stamp.chars().enumerate().all(|(i, c)| match i {
        4 | 7 => c == '-',
        10 => c == '_',
        13 | 16 => c == '-',
        _ => c.is_ascii_digit(),
    });
    if !stamp_ok {
        return None;
    }
    if head.is_empty() {
        return Some("");
    }
    head.strip_suffix('_')
}

/// The game in a Clippy replay file name. None for other names, or a replay
/// saved without a window title.
pub(crate) fn replay_game(name: &str) -> Option<String> {
    replay_name_title(name)
        .filter(|t| !t.is_empty())
        .map(|t| t.replace('_', " "))
}

/// Whether `name` is the name Clippy gives a replay it saves.
pub(crate) fn is_replay_name(name: &str) -> bool {
    replay_name_title(name).is_some()
}

/// Clips Clippy saved itself — same format as the opened index. Automatic
/// cleanup only ever removes these: a save folder shared with another
/// recorder, or pointed at an existing video folder, holds files that
/// aren't Clippy's to delete.
pub(crate) fn saved_index_path(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    Ok(dir.join("saved-replays.json"))
}

/// Record a replay Clippy just wrote, so cleanup still knows it's Clippy's
/// after a rename. Best-effort: a clip that keeps the name it was saved
/// under is recognised by that name anyway.
pub(crate) fn mark_saved(app: &AppHandle, path: &Path) {
    let Ok(idx_path) = saved_index_path(app) else {
        return;
    };
    let mut set = read_index(&idx_path);
    if set.insert(index_key(path)) {
        let _ = write_index(&idx_path, &set);
    }
}

/// Whether automatic cleanup may remove this file: Clippy saved it (the
/// saved index), or it's a replay renamed before that index existed (only
/// renamed replays are in the games map), or it still has a replay's name.
fn is_clippys_clip(
    name: &str,
    key: &str,
    saved: &HashSet<String>,
    renamed: &HashMap<String, String>,
) -> bool {
    saved.contains(key) || renamed.contains_key(key) || is_replay_name(name)
}

/// How a clip is keyed in the indexes: canonical path where it resolves
/// (so paths compare consistently), else the path as given.
pub(crate) fn index_key(path: &Path) -> String {
    std::fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub(crate) fn read_index(path: &Path) -> HashSet<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return HashSet::new();
    };
    let Ok(v) = serde_json::from_str::<Vec<String>>(&text) else {
        return HashSet::new();
    };
    v.into_iter().collect()
}

pub(crate) fn write_index(path: &Path, set: &HashSet<String>) -> Result<(), String> {
    let v: Vec<&String> = set.iter().collect();
    let json = serde_json::to_string(&v).map_err(|e| format!("encode opened-index: {e}"))?;
    // Write to a sibling .tmp then rename — POSIX rename is atomic and
    // Windows' MoveFileEx with default flags is close enough that a partial
    // crash mid-write can never leave the index in a torn state.
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json).map_err(|e| format!("write opened-index tmp: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename opened-index: {e}"))?;
    Ok(())
}

/// Frontend notifies the backend that the user just loaded a replay into the
/// editor. Used by the prune policy to spare "kept" clips from the
/// unkept-cleanup pass. Idempotent — repeat calls are no-ops.
#[tauri::command]
pub fn storage_mark_opened(app: AppHandle, path: String) -> Result<(), String> {
    let idx_path = opened_index_path(&app)?;
    let mut set = read_index(&idx_path);
    // Canonicalize when possible so paths compare consistently even if the
    // caller passed a relative or symlink'd form. Fall back to the raw
    // string when canonicalize fails (e.g. the file was deleted between
    // open and this call).
    let key = std::fs::canonicalize(&path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or(path);
    if set.insert(key) {
        write_index(&idx_path, &set)?;
    }
    Ok(())
}

/// Star or unstar a clip in the library.
#[tauri::command]
pub fn storage_set_starred(app: AppHandle, path: String, starred: bool) -> Result<(), String> {
    let idx_path = starred_index_path(&app)?;
    let mut set = read_index(&idx_path);
    let key = index_key(Path::new(&path));
    let changed = if starred {
        set.insert(key)
    } else {
        set.remove(&key)
    };
    if changed {
        write_index(&idx_path, &set)?;
    }
    Ok(())
}

/// A file the pruner may remove, with what its policy needs to know.
#[derive(Clone, Copy)]
struct PruneCandidate {
    size: u64,
    mtime: SystemTime,
    opened: bool,
    starred: bool,
}

/// Which candidates (by index) the cleanup policy removes:
///   1. unkept cleanup — unkept files older than `unkept_cutoff`;
///   2. cap — then unkept files oldest-first until what's left fits under
///      `cap`.
///
/// A clip the user starred or opened in the editor is kept: neither pass
/// removes it. Kept clips still count toward the cap, so when they alone
/// exceed it the folder stays over — the cap never takes a clip the user
/// has shown they care about.
fn plan_prune(
    files: &[PruneCandidate],
    cap: Option<u64>,
    unkept_cutoff: Option<SystemTime>,
) -> Vec<usize> {
    let kept = |i: usize| files[i].starred || files[i].opened;
    let mut victims: Vec<usize> = Vec::new();
    if let Some(cutoff) = unkept_cutoff {
        victims.extend((0..files.len()).filter(|&i| !kept(i) && files[i].mtime < cutoff));
    }
    if let Some(cap) = cap {
        let mut total: u64 = (0..files.len())
            .filter(|i| !victims.contains(i))
            .map(|i| files[i].size)
            .sum();
        let mut oldest_first: Vec<usize> = (0..files.len())
            .filter(|&i| !victims.contains(&i) && !kept(i))
            .collect();
        oldest_first.sort_by_key(|&i| files[i].mtime);
        for i in oldest_first {
            if total <= cap {
                break;
            }
            victims.push(i);
            total = total.saturating_sub(files[i].size);
        }
    }
    victims
}

/// Result payload for `storage_prune`. `dry_run: true` returns the list of
/// paths that *would* be removed without actually removing them, so the
/// frontend can prompt the user before a destructive cap reduction.
#[derive(Serialize, Default)]
pub struct StoragePruneResult {
    pub freed_bytes: u64,
    pub removed_count: u64,
    pub removed_paths: Vec<String>,
    /// Clips the policy picked that couldn't be moved to the Recycle Bin
    /// (open in another program, or the bin can't take them). They're left
    /// where they are.
    pub failed_count: u64,
    pub dry_run: bool,
}

/// Apply the user's cap + unkept-cleanup policy to the save directory. Off
/// unless the user turned it on: with both arguments None nothing is removed.
///   - `cap_bytes`: if Some(n), the bytes of Clippy's clips are brought ≤ n
///     by removing unkept ones oldest-first. None = no cap.
///   - `unkept_max_days`: if Some(d), unkept clips whose mtime is older than
///     d days are removed regardless of cap. None = skip unkept cleanup.
///   - `dry_run`: when true, returns what would be removed without touching
///     disk. Frontend uses this for the "this will delete N files" prompt.
///
/// Only clips Clippy saved are considered at all (`is_clippys_clip`); a
/// starred or opened one is never removed (`plan_prune`). Removal means the
/// Recycle Bin, so a clip the policy took can still be restored.
///
/// Safety: skips video files mtime'd within the last 30 seconds — those may
/// still be in flight from a replay save, which writes into this folder.
#[tauri::command]
pub fn storage_prune(
    app: AppHandle,
    cap_bytes: Option<u64>,
    unkept_max_days: Option<u64>,
    dry_run: bool,
) -> Result<StoragePruneResult, String> {
    let save_dir = crate::replay::load_save_dir(&app);
    let saved_path = saved_index_path(&app)?;
    let games_path = clip_games_path(&app)?;
    let opened = read_index(&opened_index_path(&app)?);
    let starred = read_index(&starred_index_path(&app)?);
    let saved = read_index(&saved_path);
    let renamed = read_clip_games(&games_path);
    let now = SystemTime::now();

    // Snapshot candidates. Anything that fails to stat is silently skipped —
    // the user can re-run after fixing perms.
    let mut files: Vec<(PathBuf, String, PruneCandidate)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(&save_dir) else {
        return Ok(StoragePruneResult {
            dry_run,
            ..Default::default()
        });
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_video_file(&name) {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        if now
            .duration_since(mtime)
            .map(|d| d < Duration::from_secs(30))
            .unwrap_or(false)
        {
            continue;
        }
        let path = entry.path();
        let key = index_key(&path);
        // Not Clippy's: never a candidate, and not counted toward the cap —
        // the cap budgets what Clippy saved, not what else is in the folder.
        if !is_clippys_clip(&name, &key, &saved, &renamed) {
            continue;
        }
        let raw = path.to_string_lossy().into_owned();
        files.push((
            path,
            key.clone(),
            PruneCandidate {
                size: meta.len(),
                mtime,
                opened: opened.contains(&key) || opened.contains(&raw),
                starred: starred.contains(&key),
            },
        ));
    }

    let candidates: Vec<PruneCandidate> = files.iter().map(|(_, _, c)| *c).collect();
    let unkept_cutoff = unkept_max_days
        .and_then(|days| now.checked_sub(Duration::from_secs(days.saturating_mul(86_400))));
    let victims = plan_prune(&candidates, cap_bytes, unkept_cutoff);

    let mut freed: u64 = 0;
    let mut paths: Vec<String> = Vec::with_capacity(victims.len());
    let mut gone_keys: Vec<&String> = Vec::new();
    let mut failed: u64 = 0;
    for i in victims {
        let (p, key, c) = &files[i];
        if !dry_run {
            if let Err(e) = crate::library::recycle(p) {
                failed += 1;
                crate::diag(&app, format!("[storage] cleanup skipped a clip: {e}"));
                continue;
            }
            gone_keys.push(key);
        }
        freed = freed.saturating_add(c.size);
        paths.push(p.to_string_lossy().into_owned());
    }

    if !gone_keys.is_empty() {
        // Forget the removed clips, so a later file at the same path doesn't
        // inherit their state. Best-effort — the files are already gone, so
        // an index that can't be written doesn't fail the cleanup.
        let mut saved = saved;
        let before = saved.len();
        for k in &gone_keys {
            saved.remove(*k);
        }
        if saved.len() != before {
            let _ = write_index(&saved_path, &saved);
        }
        let mut renamed = renamed;
        let before = renamed.len();
        for k in &gone_keys {
            renamed.remove(*k);
        }
        if renamed.len() != before {
            let _ = write_clip_games(&games_path, &renamed);
        }
    }
    if !dry_run && (!paths.is_empty() || failed > 0) {
        crate::diag(
            &app,
            format!(
                "[storage] cleanup moved {} clip(s) ({:.1} MB) to the Recycle Bin · {failed} skipped",
                paths.len(),
                freed as f64 / (1024.0 * 1024.0),
            ),
        );
    }

    let removed_count = paths.len() as u64;
    Ok(StoragePruneResult {
        freed_bytes: freed,
        removed_count,
        removed_paths: paths,
        failed_count: failed,
        dry_run,
    })
}

/// Auto-prune cache files that haven't been touched in `days` days. Runs on
/// app start in a background thread so a slow disk doesn't block startup.
///
/// Only cache: everything in this folder can be made again from its source.
/// A saved project that's still here (see project::migrate_legacy_projects)
/// can't, so it's never swept.
pub(crate) fn prune_old_cache(dir: &Path, days: u64) {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(std::time::Duration::from_secs(days * 24 * 60 * 60));
    let Some(cutoff) = cutoff else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if crate::project::is_project_file(&entry.file_name().to_string_lossy()) {
            continue;
        }
        // Use mtime; access-time tracking is often disabled on Windows.
        let touched = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if touched < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Open the OS file manager with the given file selected. Windows-specific:
/// uses explorer.exe with /select,. On other platforms we'd fall back to opening
/// the parent directory.
#[tauri::command]
pub fn reveal_in_folder(path: String) -> Result<(), String> {
    // Canonicalize first — both validates the path exists and resolves
    // to a real local filesystem path, so a malformed `path` containing
    // shell-meaningful chars or extra arguments can't reach the OS.
    let canonical = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;

    #[cfg(target_os = "windows")]
    {
        // Pass `/select,<path>` as ONE argv entry via Command::arg. Rust's
        // stdlib applies the correct CreateProcess quoting on Windows, so
        // we don't need raw_arg + manual quoting (which was quote-injection
        // prone if `path` contained `"`).
        let mut s = std::ffi::OsString::from("/select,");
        s.push(canonical.as_os_str());
        std::process::Command::new("explorer")
            .arg(s)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(&canonical)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        // Linux fallback: open the parent dir with xdg-open
        let parent = canonical
            .parent()
            .ok_or_else(|| "no parent directory".to_string())?;
        std::process::Command::new("xdg-open")
            .arg(parent)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_still_being_written_is_not_a_clip() {
        assert!(is_video_file("Clippy_Replay_Game_2026-12-07_05-14-08.mp4"));
        assert!(is_video_file("RAID.MKV"));
        assert!(!is_video_file(
            "Clippy_Replay_Game_2026-12-07_05-14-08.partial.mp4"
        ));
        assert!(!is_video_file("export.PARTIAL.mp4"));
        // Only the marker before the extension counts.
        assert!(is_video_file("partial.mp4"));
        assert!(is_video_file("my.partial.clip.mp4"));
        assert!(!is_video_file("notes.txt"));
    }

    fn file(size: u64, age_days: u64, opened: bool, starred: bool) -> PruneCandidate {
        PruneCandidate {
            size,
            mtime: SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000 - age_days * 86_400),
            opened,
            starred,
        }
    }
    const NOW: u64 = 1_000_000_000;
    fn days_ago(d: u64) -> Option<SystemTime> {
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(NOW - d * 86_400))
    }

    #[test]
    fn reads_the_game_from_replay_names() {
        assert_eq!(
            replay_game("Clippy_Replay_World_of_Warcraft_2026-12-07_05-14-08.mp4").as_deref(),
            Some("World of Warcraft")
        );
        assert_eq!(replay_game("Clippy_Replay_2026-12-07_05-14-08.mp4"), None);
        assert_eq!(replay_game("Raid kill.mp4"), None);
        assert_eq!(
            replay_game("Clippy_Replay_Game_2026-12-07_05-14-0x.mp4"),
            None
        );
    }

    #[test]
    fn unkept_cleanup_spares_opened_and_starred_clips() {
        let files = [
            file(10, 30, false, false), // old, never opened → removed
            file(10, 30, true, false),  // opened
            file(10, 30, false, true),  // starred
            file(10, 1, false, false),  // recent
        ];
        assert_eq!(plan_prune(&files, None, days_ago(7)), vec![0]);
    }

    #[test]
    fn cap_removes_oldest_unkept_and_counts_kept_toward_it() {
        let files = [
            file(40, 10, false, true), // oldest, starred: kept, still counts
            file(30, 9, false, false), // removed first
            file(30, 8, false, false), // removed second
            file(30, 1, false, false),
        ];
        // 130 total; cap 70 → drop 30 (→100), drop 30 (→70).
        assert_eq!(plan_prune(&files, Some(70), None), vec![1, 2]);
    }

    #[test]
    fn cap_spares_opened_clips_like_starred_ones() {
        let files = [
            file(40, 10, true, false), // oldest, opened: kept
            file(30, 9, false, false), // removed
            file(30, 1, false, false),
        ];
        assert_eq!(plan_prune(&files, Some(70), None), vec![1]);
    }

    #[test]
    fn a_cap_below_the_kept_total_removes_everything_else_and_no_more() {
        let files = [
            file(50, 5, false, true),
            file(50, 4, true, false),
            file(10, 3, false, false),
        ];
        // Kept clips alone are over the cap: the folder stays over it.
        assert_eq!(plan_prune(&files, Some(20), None), vec![2]);
    }

    #[test]
    fn the_cache_sweep_removes_stale_cache_but_never_a_saved_project() {
        let dir = std::env::temp_dir().join(format!("clippy-test-sweep-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stale = |name: &str| {
            let p = dir.join(name);
            let f = std::fs::File::create(&p).unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(40 * 86_400))
                .unwrap();
            p
        };
        let old_cache = stale("aaaa.remux.mp4");
        let old_project = stale("aaaa.project.json");
        let fresh_cache = dir.join("bbbb.remux.mp4");
        std::fs::write(&fresh_cache, b"x").unwrap();

        prune_old_cache(&dir, 30);
        assert!(!old_cache.exists());
        assert!(old_project.exists());
        assert!(fresh_cache.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_no_policy_nothing_is_removed() {
        let files = [file(10, 400, false, false), file(10, 1, false, false)];
        assert_eq!(plan_prune(&files, None, None), Vec::<usize>::new());
    }

    #[test]
    fn only_clippys_own_clips_are_cleanup_candidates() {
        let none = HashSet::new();
        let no_games = HashMap::new();
        let mine = |name: &str, key: &str, saved: &HashSet<String>, games: &HashMap<_, _>| {
            is_clippys_clip(name, key, saved, games)
        };
        // Still under the name Clippy gave it.
        assert!(mine(
            "Clippy_Replay_Deadlock_2026-12-04_19-44-51.mp4",
            "k",
            &none,
            &no_games
        ));
        assert!(mine(
            "Clippy_Replay_2026-12-04_19-44-51.mp4",
            "k",
            &none,
            &no_games
        ));
        // Another recorder's file, or an export named after its source.
        assert!(!mine("2026-12-04 19-44-51.mkv", "k", &none, &no_games));
        assert!(!mine("Raid kill.mp4", "k", &none, &no_games));
        assert!(!mine(
            "Clippy_Replay_Deadlock_2026-12-04_19-44-51 (2).mp4",
            "k",
            &none,
            &no_games
        ));
        // Renamed, but Clippy recorded saving it (or, before that index
        // existed, which game the rename hid).
        let saved: HashSet<String> = ["k".to_string()].into();
        assert!(mine("Raid kill.mp4", "k", &saved, &no_games));
        let games: HashMap<String, String> = [("k".to_string(), "Deadlock".to_string())].into();
        assert!(mine("Raid kill.mp4", "k", &none, &games));
    }
}
