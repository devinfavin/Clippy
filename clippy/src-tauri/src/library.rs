//! Clips library backend: a thumbnail and the length of each saved replay,
//! and the file actions behind the library's cards (rename, move to the
//! Recycle Bin). Every path must be a video directly in the replay save
//! folder — the renderer can't point these at arbitrary files.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tokio::sync::Semaphore;

use crate::storage::{
    clip_games_path, index_key, is_replay_name, opened_index_path, read_clip_games, read_index,
    replay_game, saved_index_path, starred_index_path, write_clip_games, write_index,
};

/// CREATE_NO_WINDOW: ffmpeg/ffprobe are console programs; without this each
/// run would flash a console window.
const NO_WINDOW: u32 = 0x0800_0000;

/// At most this many clips are thumbnailed at once, however many cards
/// scroll into view.
fn thumb_slots() -> &'static Semaphore {
    static SLOTS: OnceLock<Semaphore> = OnceLock::new();
    SLOTS.get_or_init(|| Semaphore::new(2))
}

#[derive(Serialize, Clone, Default)]
pub struct ClipMeta {
    pub duration_secs: Option<f64>,
    /// Media-server URL of a 480 px-wide frame, when one could be made.
    pub thumb_url: Option<String>,
    /// Audio track names in stream order ("" for an unnamed track).
    pub audio_tracks: Vec<String>,
}

/// What's kept on disk next to the thumbnail. An entry from an older
/// version (no audio tracks, a 320 px thumbnail) is made again.
#[derive(Serialize, Deserialize, Default)]
struct CachedMeta {
    #[serde(default)]
    v: u32,
    duration_secs: Option<f64>,
    #[serde(default)]
    audio_tracks: Vec<String>,
}
const META_VERSION: u32 = 2;

/// Check that `path` is a video directly in the replay save folder.
fn check_clip(app: &AppHandle, path: &str) -> Result<(), String> {
    let canonical = std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}"))?;
    let dir = std::fs::canonicalize(crate::replay::load_save_dir(app))
        .map_err(|e| format!("replay folder: {e}"))?;
    let name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    if canonical.parent() != Some(dir.as_path())
        || !name.as_deref().is_some_and(crate::storage::is_video_file)
    {
        return Err("not a clip in the replay folder".into());
    }
    Ok(())
}

/// Thumbnail, length and audio track names for a clip, made once and cached
/// next to the proxy cache (keyed like it, so an edited file gets a fresh one).
#[tauri::command]
pub async fn library_clip_meta(
    app: AppHandle,
    server: State<'_, crate::media_server::ServerInfo>,
    path: String,
) -> Result<ClipMeta, String> {
    check_clip(&app, &path)?;
    let key = crate::proxy::proxy_cache_key(&path)?;
    let dir = crate::proxy::proxy_dir(&app)?.join("thumbs");
    std::fs::create_dir_all(&dir).map_err(|e| format!("thumbs dir: {e}"))?;
    let thumb = dir.join(format!("{}.jpg", &key[..32]));
    let info = dir.join(format!("{}.json", &key[..32]));

    let cached = || -> Option<CachedMeta> {
        let m: CachedMeta = serde_json::from_str(&std::fs::read_to_string(&info).ok()?).ok()?;
        (m.v == META_VERSION).then_some(m)
    };
    let mut meta = cached();
    if meta.is_none() || !thumb.exists() {
        let _slot = thumb_slots().acquire().await.map_err(|e| e.to_string())?;
        // Another request may have made it while this one waited.
        meta = cached();
        if meta.is_none() {
            let (duration_secs, audio_tracks) = probe_clip(Path::new(&path)).await;
            let fresh = CachedMeta {
                v: META_VERSION,
                duration_secs,
                audio_tracks,
            };
            if let Ok(json) = serde_json::to_string(&fresh) {
                let _ = std::fs::write(&info, json);
            }
            meta = Some(fresh);
        }
        // Checked apart from the cached length, so a frame that couldn't be
        // made once (the file still busy, say) is tried again, not never.
        if !thumb.exists() {
            // Replays end on the moment that was saved, so take a frame
            // three-quarters in rather than the usual first-third.
            let at = meta
                .as_ref()
                .and_then(|m| m.duration_secs)
                .map_or(1.0, |d| d * 0.75);
            make_thumb(Path::new(&path), at, &thumb).await;
        }
    }
    let meta = meta.unwrap_or_default();
    let thumb_url = if thumb.exists() {
        crate::media_server::register_file_url(app, server, thumb.to_string_lossy().into_owned())
            .await
            .ok()
    } else {
        None
    };
    Ok(ClipMeta {
        duration_secs: meta.duration_secs,
        thumb_url,
        audio_tracks: meta.audio_tracks,
    })
}

/// Length and audio track names, from one ffprobe run.
async fn probe_clip(src: &Path) -> (Option<f64>, Vec<String>) {
    let Ok(ffprobe) = crate::replay::save::ffprobe_path() else {
        return (None, Vec::new());
    };
    let Ok(out) = tokio::process::Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_entries",
            "format=duration:stream=codec_type:stream_tags=title,name",
        ])
        .arg(src)
        .creation_flags(NO_WINDOW)
        .output()
        .await
    else {
        return (None, Vec::new());
    };
    parse_probe(&out.stdout)
}

fn parse_probe(json: &[u8]) -> (Option<f64>, Vec<String>) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(json) else {
        return (None, Vec::new());
    };
    let duration = v
        .pointer("/format/duration")
        .and_then(|d| d.as_str())
        .and_then(|d| d.parse().ok());
    let tracks = v
        .get("streams")
        .and_then(|s| s.as_array())
        .into_iter()
        .flatten()
        .filter(|s| s.get("codec_type").and_then(|t| t.as_str()) == Some("audio"))
        .map(|s| {
            // MP4 saves carry the name under `name` (see probe.rs).
            let tags = s.get("tags");
            tags.and_then(|t| t.get("title").or_else(|| t.get("name")))
                .and_then(|t| t.as_str())
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    (duration, tracks)
}

async fn make_thumb(src: &Path, at_secs: f64, out: &Path) {
    let Ok(ffmpeg) = crate::replay::save::ffmpeg_path() else {
        return;
    };
    let _ = tokio::process::Command::new(ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-ss",
            &format!("{at_secs:.2}"),
            "-i",
        ])
        .arg(src)
        .args(["-frames:v", "1", "-vf", "scale=480:-2", "-q:v", "5", "-y"])
        .arg(out)
        .creation_flags(NO_WINDOW)
        .output()
        .await;
}

/// A file name the user typed, checked for Windows' rules.
fn valid_stem(name: &str) -> Result<&str, String> {
    let stem = name.trim();
    if stem.is_empty() {
        return Err("The name can't be empty.".into());
    }
    if stem.len() > 200 {
        return Err("That name is too long.".into());
    }
    if let Some(c) = stem
        .chars()
        .find(|c| r#"<>:"/\|?*"#.contains(*c) || c.is_control())
    {
        return Err(format!("A file name can't contain {c:?}."));
    }
    if stem.ends_with('.') {
        return Err("A file name can't end with a dot.".into());
    }
    Ok(stem)
}

/// Rename a clip, keeping its extension, saved edits, star and "opened"
/// state. Returns the new path.
#[tauri::command]
pub fn library_rename(app: AppHandle, path: String, name: String) -> Result<String, String> {
    check_clip(&app, &path)?;
    let stem = valid_stem(&name)?;
    let src = PathBuf::from(&path);
    let ext = src
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dst = src.with_file_name(if ext.is_empty() {
        stem.to_string()
    } else {
        format!("{stem}.{ext}")
    });
    if dst == src {
        return Ok(path);
    }
    if dst.exists() {
        return Err("A clip with that name already exists.".into());
    }
    // Saved edits are keyed by path; find them before the path changes.
    let old_project = crate::project::project_path(&app, &path).ok();
    let old_key = index_key(&src);
    std::fs::rename(&src, &dst).map_err(|e| format!("Couldn't rename: {e}"))?;
    let dst_str = dst.to_string_lossy().into_owned();
    if let (Some(old), Ok(new)) = (old_project, crate::project::project_path(&app, &dst_str)) {
        if old.exists() {
            let _ = std::fs::rename(old, new);
        }
    }
    let new_key = index_key(&dst);
    for idx in [opened_index_path(&app), starred_index_path(&app)]
        .into_iter()
        .flatten()
    {
        let mut set = read_index(&idx);
        if set.remove(&old_key) {
            set.insert(new_key.clone());
            let _ = write_index(&idx, &set);
        }
    }
    // A replay stays Clippy's under its new name (cleanup goes by this once
    // the name no longer says so).
    if let Ok(idx) = saved_index_path(&app) {
        let mut set = read_index(&idx);
        let was_saved = set.remove(&old_key);
        let named_like_one = src
            .file_name()
            .is_some_and(|n| is_replay_name(&n.to_string_lossy()));
        if was_saved || named_like_one {
            set.insert(new_key.clone());
            let _ = write_index(&idx, &set);
        }
    }
    // Keep it in its game's group: remember the game its old name carried
    // (or an earlier rename recorded), unless the new name says it again.
    if let Ok(games_path) = clip_games_path(&app) {
        let mut games = read_clip_games(&games_path);
        let name_of = |p: &Path| {
            p.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let game = games
            .remove(&old_key)
            .or_else(|| replay_game(&name_of(&src)));
        if let Some(g) = game.filter(|_| replay_game(&name_of(&dst)).is_none()) {
            games.insert(new_key, g);
        }
        let _ = write_clip_games(&games_path, &games);
    }
    Ok(dst_str)
}

/// Move a clip to the Recycle Bin (so a mistaken delete can be undone from
/// Windows), dropping it from the opened and starred indexes.
#[tauri::command]
pub fn library_trash(app: AppHandle, path: String) -> Result<(), String> {
    check_clip(&app, &path)?;
    let key = index_key(Path::new(&path));
    recycle(Path::new(&path))?;
    for idx in [
        opened_index_path(&app),
        starred_index_path(&app),
        saved_index_path(&app),
    ]
    .into_iter()
    .flatten()
    {
        let mut set = read_index(&idx);
        if set.remove(&key) {
            let _ = write_index(&idx, &set);
        }
    }
    if let Ok(games_path) = clip_games_path(&app) {
        let mut games = read_clip_games(&games_path);
        if games.remove(&key).is_some() {
            let _ = write_clip_games(&games_path, &games);
        }
    }
    Ok(())
}

/// Move a file to the Recycle Bin. Also what automatic cleanup uses
/// (storage::storage_prune), so a clip it took can be restored.
///
/// FOF_WANTNUKEWARNING: when the bin can't take the file (it's over the
/// bin's quota, or the volume has none) the shell would otherwise delete it
/// for good and report success. With the flag Windows asks first; "No"
/// comes back as an aborted operation and the file stays.
#[cfg(windows)]
pub(crate) fn recycle(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOF_WANTNUKEWARNING, FO_DELETE, SHFILEOPSTRUCTW,
    };
    // A double-NUL-terminated list of plain (not \\?\-prefixed) paths.
    let from: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO.0
            | FOF_NOCONFIRMATION.0
            | FOF_SILENT.0
            | FOF_NOERRORUI.0
            | FOF_WANTNUKEWARNING.0) as u16,
        ..Default::default()
    };
    let r = unsafe { SHFileOperationW(&mut op) };
    if r != 0 || op.fAnyOperationsAborted.as_bool() {
        return Err(format!(
            "Couldn't move it to the Recycle Bin (error {r}) — is it open in another program?"
        ));
    }
    Ok(())
}

#[cfg(not(windows))]
pub(crate) fn recycle(path: &Path) -> Result<(), String> {
    std::fs::remove_file(path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::{parse_probe, valid_stem};

    /// Output of the bundled ffprobe for a two-track MP4 save.
    #[test]
    fn reads_length_and_track_names() {
        let json = br#"{"programs":[],"stream_groups":[],"streams":[
            {"codec_type":"video","tags":{}},
            {"codec_type":"audio","tags":{"name":"Game"}},
            {"codec_type":"audio","tags":{"title":"Sonar Chat"}},
            {"codec_type":"audio"}],
            "format":{"duration":"3.000000"}}"#;
        let (d, tracks) = parse_probe(json);
        assert_eq!(d, Some(3.0));
        assert_eq!(tracks, ["Game", "Sonar Chat", ""]);
        assert_eq!(parse_probe(b"not json"), (None, Vec::new()));
    }

    /// Puts a small temp file in the Recycle Bin, so it's ignored by default:
    /// `cargo test --lib recycles -- --ignored`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn recycles_a_file() {
        let p = std::env::temp_dir().join("clippy-recycle-test.mp4");
        std::fs::write(&p, b"x").unwrap();
        super::recycle(&p).unwrap();
        assert!(!p.exists());
    }

    #[test]
    fn names_follow_windows_rules() {
        assert_eq!(valid_stem("  Raid kill  "), Ok("Raid kill"));
        assert!(valid_stem("").is_err());
        assert!(valid_stem("a/b").is_err());
        assert!(valid_stem("what?").is_err());
        assert!(valid_stem("trailing.").is_err());
    }
}
