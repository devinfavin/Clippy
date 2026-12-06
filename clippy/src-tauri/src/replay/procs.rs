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
                // pid 0 is the system-sounds session.
                let Some(exe) = exe_of
                    .get(&pid)
                    .filter(|_| pid != 0 && !descends_from(pid, own, &parent_of))
                else {
                    continue;
                };
                let active = ctl.GetState().is_ok_and(|s| s == AudioSessionStateActive);
                *apps.entry(exe.clone()).or_default() |= active;
            }
        }
    }
    let mut out: Vec<AudioApp> = apps
        .into_iter()
        .map(|(exe, active)| AudioApp { exe, active })
        .collect();
    out.sort_by(|a, b| a.exe.cmp(&b.exe));
    out
}

#[cfg(not(windows))]
pub fn audio_apps() -> Vec<AudioApp> {
    Vec::new()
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

    #[test]
    fn two_separate_instances_are_two_roots() {
        let procs = [p(5, 1, "vlc.exe"), p(6, 1, "vlc.exe")];
        let exes: HashSet<String> = ["vlc.exe".to_string()].into();
        assert_eq!(tree_roots(&procs, &exes).len(), 2);
    }
}
