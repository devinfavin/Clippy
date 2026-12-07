//! Running-process lookup for per-app channels: which processes to capture
//! for a set of assigned executables.
//!
//! Process loopback captures a whole process *tree*, so each app needs one
//! capture at its root — Discord, Chrome and Spotify render audio from child
//! processes of a main one. A root is a process running an assigned exe
//! whose parent isn't running that same exe.

use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcInfo {
    pub pid: u32,
    pub parent: u32,
    /// Executable file name, lowercased ("discord.exe").
    pub exe: String,
}

/// `(pid, exe)` of every process-tree root running one of `exes`
/// (lowercased file names).
pub fn tree_roots(procs: &[ProcInfo], exes: &HashSet<String>) -> Vec<(u32, String)> {
    let exe_of: HashMap<u32, &str> = procs.iter().map(|p| (p.pid, p.exe.as_str())).collect();
    procs
        .iter()
        .filter(|p| exes.contains(&p.exe))
        .filter(|p| exe_of.get(&p.parent).copied() != Some(p.exe.as_str()))
        .map(|p| (p.pid, p.exe.clone()))
        .collect()
}

/// Every running process (Toolhelp snapshot — no per-process handles, so
/// no elevation issues).
#[cfg(windows)]
pub fn list_processes() -> Vec<ProcInfo> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut out = Vec::new();
    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snap, &mut entry).is_ok();
        while ok {
            let end = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            out.push(ProcInfo {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                exe: String::from_utf16_lossy(&entry.szExeFile[..end]).to_lowercase(),
            });
            ok = Process32NextW(snap, &mut entry).is_ok();
        }
        let _ = CloseHandle(snap);
    }
    out
}

#[cfg(not(windows))]
pub fn list_processes() -> Vec<ProcInfo> {
    Vec::new()
}

/// Whether `pid` is `ancestor` or runs under it. Bounded walk: PIDs get
/// reused, so a stale parent link can form a cycle.
pub fn descends_from(pid: u32, ancestor: u32, parent_of: &HashMap<u32, u32>) -> bool {
    let mut cur = pid;
    for _ in 0..64 {
        if cur == ancestor {
            return true;
        }
        match parent_of.get(&cur) {
            Some(&p) if p != 0 && p != cur => cur = p,
            _ => return false,
        }
    }
    false
}

/// `roots` minus any whose process tree overlaps `pid`'s, which a capture
/// of `pid` already covers: a root inside the game's tree, or a launcher
/// the game runs under (its tree would record the game a second time).
pub fn outside_tree_of(
    roots: Vec<(u32, String)>,
    pid: u32,
    parent_of: &HashMap<u32, u32>,
) -> Vec<(u32, String)> {
    roots
        .into_iter()
        .filter(|(r, _)| !descends_from(pid, *r, parent_of) && !descends_from(*r, pid, parent_of))
        .collect()
}

/// An app with an audio session on some output device — a candidate for
/// routing to a channel.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AudioApp {
    /// Executable file name, lowercased.
    pub exe: String,
    /// Playing right now, rather than just holding a session open.
    pub active: bool,
    /// The executable's own display name ("World of Warcraft" for wow.exe),
    /// when its version resource has one.
    pub name: Option<String>,
}

/// Apps with an audio session on any active output device, sorted by exe —
/// what Windows' volume mixer lists. Clippy's own tree (the editor's
/// WebView2 preview) is left out so it can't be routed into a recording.
#[cfg(windows)]
pub fn audio_apps() -> Vec<AudioApp> {
    use windows::core::Interface;
    use windows::Win32::Media::Audio::{
        eRender, AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2,
        IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    let procs = list_processes();
    let parent_of: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.parent)).collect();
    let exe_of: HashMap<u32, String> = procs.into_iter().map(|p| (p.pid, p.exe)).collect();
    let own = std::process::id();
    let mut apps: HashMap<String, bool> = HashMap::new();
    let mut pid_of: HashMap<String, u32> = HashMap::new();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let Ok(enumerator) =
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return Vec::new();
        };
        let Ok(devices) = enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else {
            return Vec::new();
        };
        for i in 0..devices.GetCount().unwrap_or(0) {
            let Ok(device) = devices.Item(i) else {
                continue;
            };
            let Ok(mgr) = device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(sessions) = mgr.GetSessionEnumerator() else {
                continue;
            };
            for j in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(ctl) = sessions.GetSession(j) else {
                    continue;
                };
                let Ok(pid) = ctl
                    .cast::<IAudioSessionControl2>()
                    .and_then(|c| c.GetProcessId())
                else {
                    continue;
                };
                // pid 0 is the system-sounds session; audiodg.exe is Windows'
                // audio engine, not an app anyone would route.
                let Some(exe) = exe_of
                    .get(&pid)
                    .filter(|e| pid != 0 && e.as_str() != "audiodg.exe")
                    .filter(|_| !descends_from(pid, own, &parent_of))
                else {
                    continue;
                };
                let active = ctl.GetState().is_ok_and(|s| s == AudioSessionStateActive);
                *apps.entry(exe.clone()).or_default() |= active;
                pid_of.entry(exe.clone()).or_insert(pid);
            }
        }
    }
    let mut out: Vec<AudioApp> = apps
        .into_iter()
        .map(|(exe, active)| {
            let name = pid_of.get(&exe).and_then(|&pid| display_name(pid));
            AudioApp { exe, active, name }
        })
        .collect();
    out.sort_by(|a, b| a.exe.cmp(&b.exe));
    out
}

#[cfg(not(windows))]
pub fn audio_apps() -> Vec<AudioApp> {
    Vec::new()
}

/// A process's display name from its executable's version resource:
/// FileDescription, else ProductName. Cached per executable path — the
/// Settings list asks every few seconds.
#[cfg(windows)]
fn display_name(pid: u32) -> Option<String> {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<Vec<u16>, Option<String>>>> = OnceLock::new();
    let path = image_path(pid)?;
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache.lock().ok()?.get(&path) {
        return hit.clone();
    }
    let name = version_string(&path);
    if let Ok(mut c) = cache.lock() {
        c.insert(path, name.clone());
    }
    name
}

/// Full path of a process's executable, NUL-terminated UTF-16.
#[cfg(windows)]
fn image_path(pid: u32) -> Option<Vec<u16>> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let r =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        r.ok()?;
        buf.truncate(len as usize);
        buf.push(0);
        Some(buf)
    }
}

#[cfg(windows)]
fn version_string(path: &[u16]) -> Option<String> {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    };
    unsafe {
        let file = PCWSTR(path.as_ptr());
        let size = GetFileVersionInfoSizeW(file, None);
        if size == 0 {
            return None;
        }
        let mut block = vec![0u8; size as usize];
        GetFileVersionInfoW(file, 0, size, block.as_mut_ptr().cast()).ok()?;
        let query = |sub: &str| -> Option<&[u16]> {
            let sub: Vec<u16> = sub.encode_utf16().chain([0]).collect();
            let mut ptr = std::ptr::null_mut();
            let mut len = 0u32;
            VerQueryValueW(
                block.as_ptr().cast(),
                PCWSTR(sub.as_ptr()),
                &mut ptr,
                &mut len,
            )
            .as_bool()
            .then(|| std::slice::from_raw_parts(ptr as *const u16, len as usize))
        };
        // Language/code-page pairs the resource carries, then US English.
        let mut langs: Vec<[u16; 2]> = Vec::new();
        if let Some(raw) = query("\\VarFileInfo\\Translation") {
            // `len` here counts bytes, so the u16 view is twice too long.
            let pairs = &raw[..raw.len() / 2];
            langs.extend_from_slice(pairs.as_chunks::<2>().0);
        }
        langs.push([0x0409, 0x04B0]);
        for key in ["FileDescription", "ProductName"] {
            for [lang, cp] in &langs {
                let Some(raw) = query(&format!("\\StringFileInfo\\{lang:04x}{cp:04x}\\{key}"))
                else {
                    continue;
                };
                let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
                let s = String::from_utf16_lossy(&raw[..end]).trim().to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(pid: u32, parent: u32, exe: &str) -> ProcInfo {
        ProcInfo {
            pid,
            parent,
            exe: exe.into(),
        }
    }

    #[test]
    fn roots_skip_children_of_the_same_app() {
        let procs = [
            p(1, 0, "explorer.exe"),
            p(10, 1, "discord.exe"),  // root
            p(11, 10, "discord.exe"), // renderer
            p(12, 10, "discord.exe"), // audio utility
            p(20, 1, "chrome.exe"),   // not assigned
            p(30, 1, "spotify.exe"),  // root
            p(31, 30, "spotify.exe"),
        ];
        let exes: HashSet<String> = ["discord.exe", "spotify.exe"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let mut roots = tree_roots(&procs, &exes);
        roots.sort();
        assert_eq!(
            roots,
            vec![(10, "discord.exe".into()), (30, "spotify.exe".into())]
        );
    }

    #[test]
    fn descends_from_walks_parents_and_survives_cycles() {
        let parent_of: HashMap<u32, u32> = [(2, 1), (3, 2), (4, 1), (7, 8), (8, 7)].into();
        assert!(descends_from(3, 1, &parent_of));
        assert!(descends_from(1, 1, &parent_of));
        assert!(!descends_from(4, 2, &parent_of));
        assert!(!descends_from(7, 1, &parent_of)); // reused-PID cycle
    }

    #[test]
    fn roots_overlapping_the_game_tree_are_dropped() {
        // battle.net (40) launched wow (50), which runs a helper (51);
        // discord (60) is unrelated.
        let parent_of: HashMap<u32, u32> = [(40, 1), (50, 40), (51, 50), (60, 1)].into();
        let roots = vec![
            (40, "battle.net.exe".to_string()),
            (51, "helper.exe".to_string()),
            (60, "discord.exe".to_string()),
        ];
        assert_eq!(
            outside_tree_of(roots, 50, &parent_of),
            vec![(60, "discord.exe".to_string())]
        );
    }

    #[cfg(windows)]
    #[test]
    fn reads_a_display_name_from_the_version_resource() {
        // Localised on non-English Windows, so only check one is found.
        let path: Vec<u16> = r"C:\Windows\explorer.exe"
            .encode_utf16()
            .chain([0])
            .collect();
        let name = version_string(&path);
        assert!(name.as_deref().is_some_and(|n| !n.is_empty()), "{name:?}");
    }

    #[cfg(windows)]
    #[test]
    fn names_this_process_or_says_it_cant() {
        // The test binary has no version resource: None, not a panic.
        let _ = display_name(std::process::id());
    }

    #[test]
    fn two_separate_instances_are_two_roots() {
        let procs = [p(5, 1, "vlc.exe"), p(6, 1, "vlc.exe")];
        let exes: HashSet<String> = ["vlc.exe".to_string()].into();
        assert_eq!(tree_roots(&procs, &exes).len(), 2);
    }
}
