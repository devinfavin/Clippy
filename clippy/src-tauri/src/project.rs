use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager};

use crate::proxy::proxy_cache_key;

// ---- Project state persistence ----
//
// Each source video gets a sidecar JSON in `<app data>/projects/`, named by
// the same SHA-256(path+mtime+size) fingerprint as its proxy/waveform. Stores
// the regions array verbatim; that's the only thing that meaningfully
// survives across sessions (everything else is either app-global or
// transient).
//
// Sidecars are the user's work, not cache: nothing prunes this folder. They
// used to sit in the proxy cache dir, where the 30-day cache sweep deleted
// them like any other stale file — hence the migration below.

const PROJECT_SUFFIX: &str = ".project.json";

fn projects_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("projects");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// Where sidecars lived before they had their own folder.
fn legacy_dir(app: &AppHandle) -> Option<PathBuf> {
    Some(app.path().app_data_dir().ok()?.join("proxies"))
}

pub(crate) fn is_project_file(name: &str) -> bool {
    name.ends_with(PROJECT_SUFFIX)
}

pub(crate) fn project_path(app: &AppHandle, src_path: &str) -> Result<PathBuf, String> {
    let key = proxy_cache_key(src_path)?;
    let name = format!("{}{PROJECT_SUFFIX}", &key[..32]);
    let path = projects_dir(app)?.join(&name);
    // A sidecar the startup sweep hasn't reached yet (or couldn't move).
    if !path.exists() {
        if let Some(legacy) = legacy_dir(app).map(|d| d.join(&name)) {
            if legacy.exists() {
                let _ = std::fs::rename(&legacy, &path);
            }
        }
    }
    Ok(path)
}

/// Move every sidecar still in the cache dir into the projects folder.
/// Returns how many moved. One already saved under the new location wins —
/// it's the newer of the two — and the stale cache copy is dropped.
pub(crate) fn migrate_legacy_projects(cache_dir: &Path, projects_dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(cache_dir) else {
        return 0;
    };
    let mut moved = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !is_project_file(&name.to_string_lossy()) {
            continue;
        }
        let dst = projects_dir.join(&name);
        if dst.exists() {
            let _ = std::fs::remove_file(entry.path());
        } else if std::fs::create_dir_all(projects_dir).is_ok()
            && std::fs::rename(entry.path(), &dst).is_ok()
        {
            moved += 1;
        }
    }
    moved
}

/// Startup half of the migration: sweep the cache dir once, in the
/// background. `project_path` covers a sidecar asked for before this runs.
pub(crate) fn migrate_legacy_projects_for(app: &AppHandle) {
    let (Some(cache), Ok(projects)) = (legacy_dir(app), projects_dir(app)) else {
        return;
    };
    let moved = migrate_legacy_projects(&cache, &projects);
    if moved > 0 {
        crate::diag(
            app,
            format!("[startup] moved {moved} saved project(s) out of the cache folder"),
        );
    }
}

/// Cap on project sidecar size. The state we save is regions + track mix +
/// colors + names — for any realistic session this is well under 50 KB.
/// Hard cap at 1 MB so a tampered or corrupt sidecar can't OOM the renderer
/// when we round-trip it back through IPC. (serde_json's default recursion
/// limit of 128 already prevents a deep-nesting stack-blow on its own.)
const PROJECT_FILE_MAX_BYTES: u64 = 1_000_000;

#[tauri::command]
pub fn load_project(app: AppHandle, src_path: String) -> Result<Option<serde_json::Value>, String> {
    let path = project_path(&app, &src_path)?;
    if !path.exists() {
        return Ok(None);
    }
    let meta = match std::fs::metadata(&path) {
        Ok(m) => m,
        Err(_) => return Ok(None),
    };
    if meta.len() > PROJECT_FILE_MAX_BYTES {
        return Err(format!(
            "project file unreasonably large ({} bytes); refusing to load",
            meta.len()
        ));
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(_) => return Ok(None),
    };
    let v: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    Ok(Some(v))
}

#[tauri::command]
pub fn save_project(
    app: AppHandle,
    src_path: String,
    state: serde_json::Value,
) -> Result<(), String> {
    let path = project_path(&app, &src_path)?;
    let bytes = serde_json::to_vec_pretty(&state).map_err(|e| e.to_string())?;
    // Atomic write: serialize to a sibling tempfile, then rename over the
    // target. std::fs::rename on Windows resolves to MoveFileExW with
    // REPLACE_EXISTING + WRITE_THROUGH, and on POSIX rename is atomic — either
    // way, a crash mid-write leaves the previous sidecar intact rather than
    // truncating it. Without this, a power loss between truncating `path`
    // and finishing the write loses every region, color, mix override, and
    // track name for that source on next load.
    let tmp_path: PathBuf = {
        let mut s = path.clone().into_os_string();
        s.push(".tmp");
        s.into()
    };
    std::fs::write(&tmp_path, &bytes).map_err(|e| format!("write {}: {e}", tmp_path.display()))?;
    if let Err(e) = std::fs::rename(&tmp_path, &path) {
        // Best-effort: drop the tempfile so the next save isn't blocked by
        // a stale `<...>.json.tmp` lying around. The next save will retry.
        let _ = std::fs::remove_file(&tmp_path);
        return Err(format!("rename to {}: {e}", path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh, empty scratch dir under the system temp dir.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clippy-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sidecars_move_out_of_the_cache_and_cache_files_stay() {
        let root = scratch("project-migrate");
        let cache = root.join("proxies");
        let projects = root.join("projects");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("aaaa.project.json"), b"{\"regions\":[1]}").unwrap();
        std::fs::write(cache.join("bbbb.project.json"), b"{\"regions\":[2]}").unwrap();
        std::fs::write(cache.join("aaaa.remux.mp4"), b"cache").unwrap();

        assert_eq!(migrate_legacy_projects(&cache, &projects), 2);
        assert_eq!(
            std::fs::read(projects.join("aaaa.project.json")).unwrap(),
            b"{\"regions\":[1]}"
        );
        assert!(projects.join("bbbb.project.json").exists());
        assert!(!cache.join("aaaa.project.json").exists());
        assert!(cache.join("aaaa.remux.mp4").exists());
        // Nothing left to do the second time.
        assert_eq!(migrate_legacy_projects(&cache, &projects), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_sidecar_already_in_the_projects_folder_wins() {
        let root = scratch("project-migrate-conflict");
        let cache = root.join("proxies");
        let projects = root.join("projects");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::create_dir_all(&projects).unwrap();
        std::fs::write(cache.join("aaaa.project.json"), b"old").unwrap();
        std::fs::write(projects.join("aaaa.project.json"), b"new").unwrap();

        assert_eq!(migrate_legacy_projects(&cache, &projects), 0);
        assert_eq!(
            std::fs::read(projects.join("aaaa.project.json")).unwrap(),
            b"new"
        );
        assert!(!cache.join("aaaa.project.json").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
