//! The session's device tracks: one capture per output device (loopback)
//! and input device picked in Settings, shared by every game's worker the
//! way the app channels are (see `channels`).
//!
//! Each worker used to open its own at spawn. A device missing at that
//! moment, or one whose stream died later, then stayed missing from that
//! game's clips while a game whose worker came after had it — two games
//! saved side by side got different audio. Shared, every clip of a session
//! gets the same device tracks, and each device is captured and encoded
//! once however many games run. A stream that dies is reopened inside its
//! capture thread (see `audio`); a device missing at start is picked up
//! here once it connects.

use std::collections::HashSet;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::audio::{self, AudioCaptureHandle, AudioFormat, AudioPacket, DeviceResolution};
use super::ReplaySettings;

/// How often a selected device that isn't recording yet is looked for.
const RESCAN: Duration = Duration::from_secs(5);

/// A selected device and the stream recording it.
pub struct DeviceTrack {
    handle: AudioCaptureHandle,
    epoch: Instant,
    /// The Settings label ("" for none); the save prefers the live name map.
    pub name: String,
    /// The endpoint ID it was opened under.
    pub device_id: String,
    /// Position in Settings — outputs, then inputs — so tracks keep that
    /// order however late each one started.
    slot: usize,
}

impl DeviceTrack {
    pub fn format(&self) -> &AudioFormat {
        self.handle.format()
    }

    /// The device's ring with PTS rebased onto `epoch` (the asking
    /// worker's clock).
    pub fn snapshot(&self, epoch: Instant) -> Result<Vec<AudioPacket>, String> {
        let mut packets = self.handle.snapshot()?;
        let shift = super::channels::rebase_100ns(self.epoch, epoch);
        for p in &mut packets {
            p.pts += shift;
        }
        Ok(packets)
    }
}

/// The device tracks of a replay session.
pub struct DeviceSet {
    tracks: Arc<Mutex<Vec<Arc<DeviceTrack>>>>,
    /// True once the first pass over the selection is done.
    ready: Arc<(Mutex<bool>, Condvar)>,
    stop_tx: Option<mpsc::Sender<()>>,
    join: Option<thread::JoinHandle<()>>,
}

impl DeviceSet {
    /// Start capturing the devices in `settings`. Returns at once; the
    /// devices open on the set's own thread (see `wait_ready`).
    pub fn start(settings: &ReplaySettings, app: Option<tauri::AppHandle>) -> Self {
        let tracks = Arc::new(Mutex::new(Vec::new()));
        let ready = Arc::new((Mutex::new(false), Condvar::new()));
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let join = {
            let (settings, tracks, ready) = (settings.clone(), tracks.clone(), ready.clone());
            thread::Builder::new()
                .name("clippy-replay-devices".into())
                .spawn(move || run(settings, tracks, ready, stop_rx, app))
                .ok()
        };
        if join.is_none() {
            // No thread, no devices; don't keep workers waiting for it.
            *ready.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        }
        Self {
            tracks,
            ready,
            stop_tx: Some(stop_tx),
            join,
        }
    }

    /// Wait (at most `timeout`) for the first pass over the selection, so a
    /// worker spawned as the buffer starts sees the devices that opened.
    pub fn wait_ready(&self, timeout: Duration) {
        let (lock, cv) = &*self.ready;
        let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = cv.wait_timeout_while(guard, timeout, |done| !*done);
    }

    /// The tracks in Settings order, for a save to read without holding
    /// the set's lock.
    pub fn tracks(&self) -> Vec<Arc<DeviceTrack>> {
        self.tracks
            .lock()
            .map(|t| t.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }
}

impl Drop for DeviceSet {
    fn drop(&mut self) {
        drop(self.stop_tx.take());
        if let Some(j) = self.join.take() {
            super::threads::join_within(j, super::threads::STOP_LIMIT, "device track thread");
        }
    }
}

fn run(
    settings: ReplaySettings,
    tracks: Arc<Mutex<Vec<Arc<DeviceTrack>>>>,
    ready: Arc<(Mutex<bool>, Condvar)>,
    stop_rx: mpsc::Receiver<()>,
    app: Option<tauri::AppHandle>,
) {
    let epoch = Instant::now();
    // Slots whose absence or failure has been logged: once each, not every pass.
    let mut reported: HashSet<usize> = HashSet::new();
    let mut first = true;
    loop {
        let all_running = pass(&settings, epoch, &tracks, &app, &mut reported);
        if first {
            first = false;
            let (lock, cv) = &*ready;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = true;
            cv.notify_all();
        }
        let wait = if all_running {
            // Nothing left to look for: lost streams reopen themselves.
            stop_rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        } else {
            stop_rx.recv_timeout(RESCAN)
        };
        if !matches!(wait, Err(RecvTimeoutError::Timeout)) {
            break;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Output,
    Input,
}

impl Kind {
    fn noun(self) -> &'static str {
        match self {
            Kind::Output => "device",
            Kind::Input => "input device",
        }
    }
}

/// A selected device a pass should open.
#[derive(Debug, PartialEq, Eq)]
struct Start {
    slot: usize,
    /// Index into the kind's saved lists.
    index: usize,
    id: String,
    /// The saved ID it replaces, when found again under a new one.
    remapped_from: Option<String>,
}

/// What a pass does with one kind's resolved selection. Slots already
/// recording are left alone.
#[derive(Debug, Default)]
struct Plan {
    start: Vec<Start>,
    /// Not connected: `(slot, index, id)`.
    missing: Vec<(usize, usize, String)>,
    /// The same device as another selection: `(slot, index, id, of)`.
    duplicate: Vec<(usize, usize, String, String)>,
}

fn plan(resolutions: &[DeviceResolution], base: usize, running: &HashSet<usize>) -> Plan {
    let Plan {
        mut start,
        mut missing,
        mut duplicate,
    } = Plan::default();
    for res in resolutions {
        match res {
            DeviceResolution::Present { index, id } if !running.contains(&(base + index)) => start
                .push(Start {
                    slot: base + index,
                    index: *index,
                    id: id.clone(),
                    remapped_from: None,
                }),
            DeviceResolution::Remapped { index, from, to }
                if !running.contains(&(base + index)) =>
            {
                start.push(Start {
                    slot: base + index,
                    index: *index,
                    id: to.clone(),
                    remapped_from: Some(from.clone()),
                })
            }
            DeviceResolution::Duplicate { index, id, of } => {
                duplicate.push((base + index, *index, id.clone(), of.clone()))
            }
            DeviceResolution::Missing { index, id } if !running.contains(&(base + index)) => {
                missing.push((base + index, *index, id.clone()))
            }
            _ => {}
        }
    }
    Plan {
        start,
        missing,
        duplicate,
    }
}

/// Open whichever selected devices aren't recording yet. True when every
/// selection is recording (or deliberately skipped).
fn pass(
    settings: &ReplaySettings,
    epoch: Instant,
    tracks: &Mutex<Vec<Arc<DeviceTrack>>>,
    app: &Option<tauri::AppHandle>,
    reported: &mut HashSet<usize>,
) -> bool {
    let n_out = settings.audio_device_ids.len();
    let total = n_out + settings.audio_input_device_ids.len();
    let running: HashSet<usize> = tracks
        .lock()
        .map(|t| t.iter().map(|d| d.slot).collect())
        .unwrap_or_default();
    if (0..total).all(|s| running.contains(&s)) {
        return true;
    }
    let mut done = true;
    for (kind, base) in [(Kind::Output, 0), (Kind::Input, n_out)] {
        let (ids, names, os_names, present) = match kind {
            Kind::Output => (
                &settings.audio_device_ids,
                &settings.audio_device_names,
                &settings.audio_device_os_names,
                audio::enumerate_render_devices(),
            ),
            Kind::Input => (
                &settings.audio_input_device_ids,
                &settings.audio_input_device_names,
                &settings.audio_input_device_os_names,
                audio::enumerate_capture_devices(),
            ),
        };
        if ids.is_empty() {
            continue;
        }
        let label = |index: usize, id: &str| match names.get(index).filter(|n| !n.is_empty()) {
            Some(n) => format!("\"{n}\" ({id})"),
            None => format!("{} {id}", kind.noun()),
        };
        let resolutions = audio::resolve_saved_devices(ids, os_names, &present);
        let Plan {
            start: starts,
            missing,
            duplicate: duplicates,
        } = plan(&resolutions, base, &running);

        for (slot, index, id, of) in duplicates {
            if reported.insert(slot) {
                diag(
                    app,
                    format!(
                        "[replay] audio: {} is the same device as {of}, already captured — skipping",
                        label(index, &id)
                    ),
                );
            }
        }
        for (slot, index, id) in missing {
            done = false;
            if reported.insert(slot) {
                diag(
                    app,
                    format!(
                        "[replay] audio: {} is not connected — it'll be recorded once it is (remove it in Settings → Replay if it's gone for good)",
                        label(index, &id)
                    ),
                );
            }
        }
        for s in starts {
            let opened = match kind {
                Kind::Output => AudioCaptureHandle::start(
                    Some(s.id.clone()),
                    epoch,
                    settings.duration_secs,
                    app.clone(),
                ),
                Kind::Input => AudioCaptureHandle::start_input(
                    Some(s.id.clone()),
                    epoch,
                    settings.duration_secs,
                    app.clone(),
                ),
            };
            match opened {
                Ok(handle) => {
                    let f = handle.format();
                    diag(
                        app,
                        format!(
                            "[replay] audio[{}]: {}{}{} · {}Hz · {}ch · {}-bit{}",
                            s.slot,
                            label(s.index, &s.id),
                            s.remapped_from
                                .as_ref()
                                .map(|from| format!(" (back under a new device ID; was {from})"))
                                .unwrap_or_default(),
                            if reported.remove(&s.slot) {
                                " — connected, recording now"
                            } else {
                                ""
                            },
                            f.sample_rate,
                            f.channels,
                            f.bits_per_sample,
                            if f.is_float { " float" } else { " int" },
                        ),
                    );
                    let track = Arc::new(DeviceTrack {
                        handle,
                        epoch,
                        name: names.get(s.index).cloned().unwrap_or_default(),
                        device_id: s.id,
                        slot: s.slot,
                    });
                    let mut t = tracks.lock().unwrap_or_else(|e| e.into_inner());
                    let at = t.partition_point(|d| d.slot < track.slot);
                    t.insert(at, track);
                }
                Err(e) => {
                    done = false;
                    if reported.insert(s.slot) {
                        diag(
                            app,
                            format!(
                                "[replay] audio: init FAILED for {}: {e} — retrying every {}s",
                                label(s.index, &s.id),
                                RESCAN.as_secs()
                            ),
                        );
                    }
                }
            }
        }
    }
    done
}

fn diag(app: &Option<tauri::AppHandle>, msg: String) {
    if let Some(a) = app {
        crate::diag(a, msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_what_to_open() {
        let res = vec![
            DeviceResolution::Present {
                index: 0,
                id: "a".into(),
            },
            DeviceResolution::Remapped {
                index: 1,
                from: "old".into(),
                to: "b".into(),
            },
            DeviceResolution::Duplicate {
                index: 2,
                id: "c".into(),
                of: "b".into(),
            },
            DeviceResolution::Missing {
                index: 3,
                id: "d".into(),
            },
        ];
        let Plan {
            start,
            missing,
            duplicate: dup,
        } = plan(&res, 10, &HashSet::new());
        assert_eq!(
            start,
            [
                Start {
                    slot: 10,
                    index: 0,
                    id: "a".into(),
                    remapped_from: None
                },
                Start {
                    slot: 11,
                    index: 1,
                    id: "b".into(),
                    remapped_from: Some("old".into())
                },
            ]
        );
        assert_eq!(missing, [(13, 3, "d".to_string())]);
        assert_eq!(dup, [(12, 2, "c".to_string(), "b".to_string())]);
    }

    /// A recording slot is left alone — even one whose device has since
    /// gone missing, since its stream reopens itself.
    #[test]
    fn leaves_recording_slots_alone() {
        let res = vec![
            DeviceResolution::Present {
                index: 0,
                id: "a".into(),
            },
            DeviceResolution::Missing {
                index: 1,
                id: "b".into(),
            },
        ];
        let running: HashSet<usize> = [0, 1].into();
        let Plan { start, missing, .. } = plan(&res, 0, &running);
        assert!(start.is_empty() && missing.is_empty());
    }
}
