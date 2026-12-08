//! Multi-window replay coordinator.
//!
//! Owns the focus monitor and a worker per HWND that has ever been focused
//! since `start()`. On every foreground change the previous worker is paused
//! (keeps its packet buffer) and the new window's worker is started or
//! resumed. Save snapshots the worker for the currently-focused HWND.

mod monitor;
mod per_window;

use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;

use super::buffer::VideoPacket;
use super::focus::{FocusEvent, FocusMonitor};
use super::games::GameAllowlist;
use super::threads::{join_within, offer, Joined, COORDINATOR_STOP_LIMIT};
use super::worker::{AudioTrackSnapshot, WorkerPerf};
use super::{ReplaySettings, ReplayStatus};
use tauri::Manager;

use self::monitor::run_monitor;
use self::per_window::run_per_window;

/// Read the verbose-diag toggle. Coordinator + worker call this before
/// embedding a non-game window title in a diag entry so a copy-pasted
/// support log never carries sensitive browser tabs / document names.
pub(super) fn diag_verbose(app: &tauri::AppHandle) -> bool {
    app.try_state::<crate::DiagVerbose>()
        .map(|s| s.enabled())
        .unwrap_or(false)
}

/// Render a focus-event window title for the diag log. Game titles are
/// always shown (the user explicitly added the exe to the allowlist).
/// Non-game titles are redacted unless verbose-diag mode is on.
pub(super) fn diag_focus_title(app: &tauri::AppHandle, is_game: bool, title: &str) -> String {
    if is_game || diag_verbose(app) {
        format!("\"{title}\"")
    } else {
        "<non-game window>".to_string()
    }
}

/// Top-level capture strategy. Per-window uses the focus monitor + allowlist;
/// monitor mode bypasses both and captures one display continuously.
#[derive(Clone, Copy)]
pub enum CaptureMode {
    PerWindow,
    Monitor(isize), // HMONITOR
}

/// How long a game that closed or crashed stays saveable.
pub(super) const KEEP_ENDED_BUFFER: std::time::Duration = std::time::Duration::from_secs(600);

/// The last buffer of a save target whose worker ended by itself: the game
/// was closed, it crashed, or a watchdog gave up on the capture. Kept so the
/// save hotkey still has those last moments, until a new capture becomes the
/// save target or [`KEEP_ENDED_BUFFER`] has passed. It is the buffer's own
/// memory living on a little longer, not a copy.
pub(super) struct Kept<T> {
    slot: Option<(T, std::time::Instant)>,
}

impl<T> Kept<T> {
    pub(super) fn new() -> Self {
        Self { slot: None }
    }

    pub(super) fn keep(&mut self, value: T, now: std::time::Instant) {
        self.slot = Some((value, now));
    }

    pub(super) fn get(&self) -> Option<&T> {
        self.slot.as_ref().map(|(value, _)| value)
    }

    /// Let go of it. True if there was one.
    pub(super) fn clear(&mut self) -> bool {
        self.slot.take().is_some()
    }

    /// Let go of it once it is too old. True if that just happened.
    pub(super) fn expire(&mut self, now: std::time::Instant) -> bool {
        let old = self
            .slot
            .as_ref()
            .is_some_and(|(_, since)| now.duration_since(*since) >= KEEP_ENDED_BUFFER);
        old && self.clear()
    }
}

#[derive(Clone)]
pub struct SaveSnapshot {
    pub packets: Vec<VideoPacket>,
    pub audio_tracks: Vec<AudioTrackSnapshot>,
    pub fps: u32,
    pub window_title: String,
    /// Friendly name of the encoder MFT the worker is using (e.g.
    /// "NVIDIA H.264 Encoder MFT", "AMDh264Encoder"). Consumed by the save
    /// pipeline to decide whether the AMD-specific SPS-rewrite pre-pass is
    /// needed. Empty when MF didn't expose a friendly name — the save then
    /// runs the pre-pass defensively.
    pub encoder_name: String,
    /// Encoded frame size — the save's MP4 sample entry needs it.
    pub width: u32,
    pub height: u32,
}

/// Per-worker perf snapshot exported via `Coordinator::perf_snapshot`.
/// Captured for `get_diagnostics`'s Performance section.
#[derive(Debug, Clone)]
pub struct WorkerPerfRow {
    pub label: String,
    pub encoder_name: String,
    pub enc_width: u32,
    pub enc_height: u32,
    pub fps: u32,
    pub perf: WorkerPerf,
}

pub(super) enum CoordEvent {
    Focus(FocusEvent),
    Snapshot(SyncSender<Result<SaveSnapshot, String>>),
    PerfSnapshot(SyncSender<Vec<WorkerPerfRow>>),
    Stop,
}

pub struct Coordinator {
    cmd_tx: SyncSender<CoordEvent>,
    join_handle: Option<thread::JoinHandle<()>>,
    status: Arc<Mutex<ReplayStatus>>,
}

impl Coordinator {
    pub fn start(
        settings: ReplaySettings,
        mode: CaptureMode,
        allowlist: Arc<Mutex<GameAllowlist>>,
        app: tauri::AppHandle,
    ) -> Result<Self, String> {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<CoordEvent>(64);
        let status = Arc::new(Mutex::new(ReplayStatus::Idle));
        let status_thread = Arc::clone(&status);

        // Extra clones for the panic guards so a coordinator-thread panic
        // still produces a diag entry and resets exported status.
        let status_panic = Arc::clone(&status);
        let app_panic = app.clone();

        let join_handle = match mode {
            CaptureMode::PerWindow => {
                // Focus monitor + per-game workers + allowlist filtering.
                let (focus_monitor, focus_rx) = FocusMonitor::start()?;
                {
                    let cmd_tx_focus = cmd_tx.clone();
                    thread::Builder::new()
                        .name("clippy-focus-relay".into())
                        .spawn(move || {
                            while let Ok(ev) = focus_rx.recv() {
                                if cmd_tx_focus.send(CoordEvent::Focus(ev)).is_err() {
                                    break;
                                }
                            }
                        })
                        .map_err(|e| format!("spawn focus relay: {e}"))?;
                }
                let app_thread = app.clone();
                thread::Builder::new()
                    .name("clippy-coordinator-perwindow".into())
                    .spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            run_per_window(
                                settings,
                                cmd_rx,
                                status_thread,
                                allowlist,
                                focus_monitor,
                                app_thread,
                            );
                        }));
                        if let Err(payload) = result {
                            let msg = panic_payload_to_string(&payload);
                            crate::diag(
                                &app_panic,
                                format!("[replay] coordinator (per-window) PANIC: {msg}"),
                            );
                            if let Ok(mut s) = status_panic.lock() {
                                *s = ReplayStatus::Idle;
                            }
                        }
                    })
                    .map_err(|e| format!("spawn coordinator: {e}"))?
            }
            CaptureMode::Monitor(hmon) => {
                // Single worker on the chosen monitor. No focus monitor,
                // no allowlist — deliberate "record everything on this
                // display" choice.
                let app_thread = app.clone();
                thread::Builder::new()
                    .name("clippy-coordinator-monitor".into())
                    .spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            run_monitor(settings, hmon, cmd_rx, status_thread, app_thread);
                        }));
                        if let Err(payload) = result {
                            let msg = panic_payload_to_string(&payload);
                            crate::diag(
                                &app_panic,
                                format!("[replay] coordinator (monitor) PANIC: {msg}"),
                            );
                            if let Ok(mut s) = status_panic.lock() {
                                *s = ReplayStatus::Idle;
                            }
                        }
                    })
                    .map_err(|e| format!("spawn coordinator: {e}"))?
            }
        };

        Ok(Coordinator {
            cmd_tx,
            join_handle: Some(join_handle),
            status,
        })
    }

    /// Bounded like `perf_snapshot`, but with a budget sized for the real
    /// work: the coordinator clones the ring buffer (potentially multi-GB)
    /// before replying. A stuck-but-alive coordinator must fail the save
    /// with an error instead of hanging the caller forever.
    pub fn snapshot(&self) -> Result<SaveSnapshot, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        offer(&self.cmd_tx, CoordEvent::Snapshot(tx))
            .map_err(|why| format!("the capture coordinator is {why}"))?;
        match rx.recv_timeout(std::time::Duration::from_secs(30)) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(
                "snapshot timed out after 30s — the capture coordinator is not \
                 responding (restart the replay buffer to recover)"
                    .to_string(),
            ),
            Err(e) => Err(format!("snapshot reply: {e}")),
        }
    }

    /// Synchronously collect perf rows for every running worker. Empty Vec
    /// when nothing is being captured. Times out after a brief wait so a
    /// stalled coordinator doesn't hang `get_diagnostics`.
    pub fn perf_snapshot(&self) -> Vec<WorkerPerfRow> {
        let (tx, rx) = mpsc::sync_channel(1);
        if offer(&self.cmd_tx, CoordEvent::PerfSnapshot(tx)).is_err() {
            return Vec::new();
        }
        rx.recv_timeout(std::time::Duration::from_millis(250))
            .unwrap_or_default()
    }

    /// Tell the coordinator a window is in front, as if focus had just moved
    /// to it. Focus changes arrive by themselves; this is for a window that
    /// only now counts as a game (it was just added to the list while in
    /// front) and would otherwise wait for the user to tab away and back.
    pub fn refocus(&self, event: FocusEvent) {
        let _ = offer(&self.cmd_tx, CoordEvent::Focus(event));
    }

    pub fn status(&self) -> ReplayStatus {
        match self.status.lock() {
            Ok(g) => g.clone(),
            Err(e) => e.into_inner().clone(),
        }
    }

    /// True while the coordinator thread is still running. Goes false on
    /// clean stop or panic. `replay_start` checks this before refusing with
    /// "already running" so a dead-but-not-cleared slot can recover.
    pub fn is_alive(&self) -> bool {
        self.join_handle
            .as_ref()
            .map(|h| !h.is_finished())
            .unwrap_or(false)
    }

    /// Stop the coordinator and its workers. Called from `replay_stop` on
    /// the main thread, so the wait is bounded: a coordinator still held up
    /// by a stuck worker finishes its teardown on its own.
    pub fn stop(mut self) -> Result<(), String> {
        match self.stop_thread() {
            Joined::Panicked => Err("coordinator panicked".to_string()),
            _ => Ok(()),
        }
    }

    fn stop_thread(&mut self) -> Joined {
        let _ = offer(&self.cmd_tx, CoordEvent::Stop);
        match self.join_handle.take() {
            Some(h) => join_within(h, COORDINATOR_STOP_LIMIT, "replay coordinator"),
            None => Joined::Clean,
        }
    }
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        self.stop_thread();
    }
}

/// Best-effort string extraction from a panic payload.
fn panic_payload_to_string(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn an_ended_buffer_is_kept_for_ten_minutes() {
        let t0 = Instant::now();
        let mut kept = Kept::new();
        assert!(kept.get().is_none());
        kept.keep("last fight", t0);
        assert!(!kept.expire(t0 + Duration::from_secs(599)));
        assert_eq!(kept.get(), Some(&"last fight"));
        assert!(kept.expire(t0 + Duration::from_secs(600)));
        assert!(kept.get().is_none());
        // Nothing left to expire a second time.
        assert!(!kept.expire(t0 + Duration::from_secs(700)));
    }

    #[test]
    fn a_new_save_target_replaces_it() {
        let mut kept = Kept::new();
        assert!(!kept.clear());
        kept.keep(1, Instant::now());
        assert!(kept.clear());
        assert!(kept.get().is_none());
    }

    #[test]
    fn a_later_ended_buffer_takes_its_place_and_its_own_clock() {
        let t0 = Instant::now();
        let mut kept = Kept::new();
        kept.keep("first", t0);
        kept.keep("second", t0 + Duration::from_secs(500));
        assert!(!kept.expire(t0 + Duration::from_secs(700)));
        assert_eq!(kept.get(), Some(&"second"));
    }
}
