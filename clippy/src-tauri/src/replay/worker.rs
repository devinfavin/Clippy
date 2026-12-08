//! Replay buffer worker thread.
//!
//! Owns the D3D11 device, WGC session, video processor, and async H.264
//! encoder for one capture target. Runs on its own OS thread because COM
//! interface pointers (IMFTransform, ID3D11*, etc.) are not Send-safe to move
//! across async runtime threads. Communicates with the rest of the app via
//! a channel; a snapshot of the encoded packet buffer is requested for save.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use super::audio::{AudioFormat, AudioPacket};
use super::buffer::VideoPacket;
use super::threads;
use super::{ReplaySettings, ReplayStatus};

/// Errors from the capture loop's per-frame calls, gathered for the next
/// rollup. These used to be dropped where they happened: a frame that
/// wouldn't convert or an encoder refusing input showed up only as a lower
/// number in the perf line, with nothing to say why. Logging each one would
/// flood the log at up to a frame's rate, so each kind is counted and its
/// first message kept.
#[derive(Debug, Default)]
struct ErrorTally {
    kinds: Vec<(&'static str, u32, String)>,
}

impl ErrorTally {
    fn note(&mut self, kind: &'static str, err: impl std::fmt::Display) {
        match self.kinds.iter_mut().find(|(k, _, _)| *k == kind) {
            Some((_, count, _)) => *count = count.saturating_add(1),
            None => self.kinds.push((kind, 1, err.to_string())),
        }
    }

    /// One line for everything noted since the last call, or `None`.
    fn take_summary(&mut self) -> Option<String> {
        if self.kinds.is_empty() {
            return None;
        }
        let parts: Vec<String> = std::mem::take(&mut self.kinds)
            .into_iter()
            .map(|(kind, count, first)| format!("{kind} ×{count} (first: {first})"))
            .collect();
        Some(parts.join(" · "))
    }
}

/// Rollup windows with no new frame before the watchdog acts (~60 s).
const QUIET_WINDOWS_BEFORE_ACTING: u32 = 2;

/// What the no-new-frames watchdog decides at a rollup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureVerdict {
    Fine,
    /// The encoder stopped asking for input, so capture was never polled.
    EncoderStalled,
    /// No new frame for a while, encoder healthy: open a new capture
    /// session, which always delivers one frame if capture works at all.
    RestartCapture,
    /// A new session delivered nothing either.
    CaptureDead,
}

/// Tells a picture that isn't changing from a capture that has died.
///
/// WGC sends a frame only when the picture changes, so a paused game, a
/// loading screen or an idle desktop is a long run of no frames at all. The
/// watchdog used to take 60 s of that for dead capture and end the worker,
/// and the game's whole buffer with it (in monitor mode, the session). Now
/// it restarts the capture session in place, keeping the encoder and the
/// buffer, and only gives up if the new session stays silent too.
#[derive(Debug, Default)]
struct CaptureWatch {
    quiet_windows: u32,
    /// Restarted, and no frame seen since.
    restarted: bool,
}

impl CaptureWatch {
    /// Called once per rollup with that window's counts.
    fn rollup(&mut self, captured: u32, need_input: u32) -> CaptureVerdict {
        if captured > 0 {
            *self = Self::default();
            return CaptureVerdict::Fine;
        }
        self.quiet_windows = self.quiet_windows.saturating_add(1);
        if self.quiet_windows < QUIET_WINDOWS_BEFORE_ACTING {
            return CaptureVerdict::Fine;
        }
        if need_input == 0 {
            return CaptureVerdict::EncoderStalled;
        }
        if self.restarted {
            return CaptureVerdict::CaptureDead;
        }
        // One more quiet window after the restart is enough to call it.
        self.restarted = true;
        self.quiet_windows = QUIET_WINDOWS_BEFORE_ACTING - 1;
        CaptureVerdict::RestartCapture
    }
}

/// What `Snapshot` returns: the video buffer plus zero or more audio tracks.
pub struct WorkerSnapshot {
    pub video: Vec<VideoPacket>,
    /// One entry per audio device captured by this worker. Each carries its
    /// own raw PCM packets and the format needed to interpret the bytes.
    pub audio_tracks: Vec<AudioTrackSnapshot>,
}

#[derive(Clone)]
pub struct AudioTrackSnapshot {
    pub format: AudioFormat,
    pub packets: Vec<AudioPacket>,
    /// Friendly name for the saved MP4's track title metadata, captured at
    /// worker spawn time. May be stale if the user renamed the device since
    /// spawn — the save flow consults `ReplayState::audio_names` by
    /// `device_id` first, falling back to this only when no entry exists.
    pub name: String,
    /// WASAPI render-endpoint id (e.g. `{0.0.0.00000000}.{...}`). Used at
    /// save time to look up the current friendly name. Empty for the
    /// process-loopback "Game audio" stream and the fallback "Default
    /// output" stream — those keep their spawn-time labels.
    pub device_id: String,
}

/// What this worker is capturing. Same encode pipeline downstream regardless.
#[derive(Clone, Copy, Debug)]
pub enum CaptureTarget {
    /// Per-window mode — `isize` is the HWND.
    Window(isize),
    /// Full-screen mode — `isize` is the HMONITOR.
    Monitor(isize),
}

pub enum WorkerCmd {
    /// Capture a snapshot of the current packet buffers (video + audio).
    Snapshot(mpsc::SyncSender<Result<WorkerSnapshot, String>>),
    /// Exit the worker loop.
    Stop,
}

/// Snapshot of the most-recent ~30s rollup published by a worker. Used by
/// the "Performance" section of `get_diagnostics` so the user copying the log
/// after a problem sees what the worker was actually doing.
#[derive(Debug, Clone, Default)]
pub struct WorkerPerf {
    /// Wall-clock seconds the most recent window covered (≈ 30s, smaller
    /// for the first window after init).
    pub window_secs: f32,
    /// Frames the WGC frame pool yielded during the window.
    pub captured_frames: u32,
    /// Frames actually submitted to the encoder (≤ captured + held-from-prev
    /// when WGC was idle and we resubmitted the previous NV12).
    pub submitted_frames: u32,
    /// Times we held the previous NV12 (no fresh capture this pacing tick).
    pub duplicated_frames: u32,
    /// Encoder output packets and total bytes.
    pub encoded_packets: u32,
    pub encoded_bytes: u64,
    /// Wall-clock UTC epoch (seconds) when this rollup was published.
    pub published_epoch: u64,
    /// Process working-set RAM in MB at the moment this rollup was published.
    /// Process-wide (not per-worker), so every worker's snapshot reports the
    /// same number — denormalized so the get_diagnostics row can show it
    /// without coordinating across the workers map.
    pub rss_mb: u64,
}

pub struct WorkerHandle {
    cmd_tx: mpsc::SyncSender<WorkerCmd>,
    join_handle: Option<thread::JoinHandle<()>>,
    /// What the worker had buffered when it ended by itself (window closed,
    /// game crashed, a watchdog). Empty while it runs and after a Stop.
    last_buffer: Arc<Mutex<Option<WorkerSnapshot>>>,
    status: Arc<Mutex<ReplayStatus>>,
    /// Latest 30s rollup. Updated by the worker thread; read by the
    /// coordinator (for `get_diagnostics`) and never mutated externally.
    perf: Arc<Mutex<WorkerPerf>>,
    /// Width/height the worker is encoding at (16-aligned). For UI / save mux.
    pub enc_width: u32,
    pub enc_height: u32,
    pub fps: u32,
    /// Friendly name of the activated encoder MFT (e.g. "NVIDIA H.264
    /// Encoder MFT"). Empty when MF didn't expose one.
    pub encoder_name: String,
}

impl WorkerHandle {
    /// Spawn a worker on the given capture target (window or monitor).
    /// Blocks briefly while the worker initializes its capture+encode pipeline;
    /// returns once it's running or has errored out.
    pub fn start(
        target: CaptureTarget,
        settings: ReplaySettings,
        app: tauri::AppHandle,
    ) -> Result<Self, String> {
        let (cmd_tx, cmd_rx) = mpsc::sync_channel::<WorkerCmd>(8);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(u32, u32, u32, String), String>>(1);
        let status = Arc::new(Mutex::new(ReplayStatus::Idle));
        let status_thread = Arc::clone(&status);
        let perf = Arc::new(Mutex::new(WorkerPerf::default()));
        let perf_thread = Arc::clone(&perf);
        let last_buffer = Arc::new(Mutex::new(None));
        let last_buffer_thread = Arc::clone(&last_buffer);
        // Extra clones held for the panic handler so we can still publish
        // diagnostics + reset status if `run_worker` unwinds.
        let status_panic = Arc::clone(&status);
        let app_panic = app.clone();
        let app_init = app.clone();
        // `target` moves into the worker thread; keep a description for the
        // init-timeout diag line.
        let target_diag = format!("{target:?}");

        let join_handle = thread::Builder::new()
            .name("clippy-replay-worker".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_worker(
                        target,
                        settings,
                        cmd_rx,
                        status_thread,
                        perf_thread,
                        last_buffer_thread,
                        init_tx,
                        app,
                    );
                }));
                if let Err(payload) = result {
                    let msg = panic_payload_to_string(&payload);
                    crate::diag(
                        &app_panic,
                        format!("[replay] worker PANIC for {target:?}: {msg}"),
                    );
                    if let Ok(mut s) = status_panic.lock() {
                        *s = ReplayStatus::Idle;
                    }
                }
            })
            .map_err(|e| format!("spawn worker: {e}"))?;

        // Wait for the worker to report its init outcome. Bounded: MFT
        // activation can hang inside a driver (observed with stale NVIDIA
        // installs), and an unbounded recv here would stall the coordinator
        // thread — the caller must get an error, not a zombie. On timeout the
        // worker thread is abandoned; if it ever finishes init, its send fails
        // on the dropped receiver and it exits through the normal error path.
        const INIT_TIMEOUT: Duration = Duration::from_secs(10);
        let (enc_width, enc_height, fps, encoder_name) = match init_rx.recv_timeout(INIT_TIMEOUT) {
            Ok(outcome) => outcome.map_err(|e| format!("worker init: {e}"))?,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                crate::diag(
                    &app_init,
                    format!(
                        "[replay] worker init TIMEOUT for {target_diag} after {}s — \
                         capture/encoder activation hung (driver stall?); abandoning worker",
                        INIT_TIMEOUT.as_secs()
                    ),
                );
                return Err(format!(
                    "worker init timed out after {}s — the capture or encoder \
                     pipeline never came up (a GPU driver stall can cause this; \
                     try restarting the replay buffer)",
                    INIT_TIMEOUT.as_secs()
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err("worker died during init".to_string());
            }
        };

        Ok(WorkerHandle {
            cmd_tx,
            join_handle: Some(join_handle),
            last_buffer,
            status,
            perf,
            enc_width,
            enc_height,
            fps,
            encoder_name,
        })
    }

    /// Snapshot of the most-recent perf rollup. Cheap clone; safe to call
    /// from any thread.
    pub fn perf(&self) -> WorkerPerf {
        match self.perf.lock() {
            Ok(g) => g.clone(),
            Err(e) => e.into_inner().clone(),
        }
    }

    /// Synchronously request a snapshot of the current packet buffers
    /// (video + every audio track this worker is capturing).
    pub fn snapshot(&self) -> Result<WorkerSnapshot, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        threads::offer(&self.cmd_tx, WorkerCmd::Snapshot(reply_tx))
            .map_err(|why| format!("the capture worker is {why}"))?;
        // Bounded: a worker stuck in a driver call never answers, and the
        // save must fail with an error instead of waiting on it forever.
        threads::reply_within(&reply_rx, threads::WORKER_REPLY_LIMIT, "the capture worker")?
    }

    /// The buffer a worker that ended by itself left behind, once. The game
    /// closing or crashing is exactly when the last minute is wanted, and
    /// the buffer used to go with the worker.
    pub fn take_last_buffer(&self) -> Option<WorkerSnapshot> {
        match self.last_buffer.lock() {
            Ok(mut g) => g.take(),
            Err(e) => e.into_inner().take(),
        }
    }

    pub fn status(&self) -> ReplayStatus {
        match self.status.lock() {
            Ok(g) => g.clone(),
            Err(e) => e.into_inner().clone(),
        }
    }

    /// True while the worker thread is still running. Goes false once the
    /// thread exits — clean stop, init failure, or panic. The coordinator
    /// uses this to evict zombie entries from its workers map.
    pub fn is_alive(&self) -> bool {
        self.join_handle
            .as_ref()
            .map(|h| !h.is_finished())
            .unwrap_or(false)
    }

    /// Consume the handle and stop the worker. Waits a bounded time: a
    /// worker stuck in its encoder is left behind (see [`threads`]), and
    /// ends by itself if it comes back, its command channel being closed.
    pub fn stop(mut self) -> Result<(), String> {
        match self.stop_thread() {
            threads::Joined::Panicked => Err("worker thread panicked".to_string()),
            _ => Ok(()),
        }
    }

    fn stop_thread(&mut self) -> threads::Joined {
        let _ = threads::offer(&self.cmd_tx, WorkerCmd::Stop);
        match self.join_handle.take() {
            Some(h) => threads::join_within(h, threads::WORKER_STOP_LIMIT, "replay worker"),
            None => threads::Joined::Clean,
        }
    }
}

impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.stop_thread();
    }
}

/// Current process working-set in MB via Win32 `GetProcessMemoryInfo`. Used
/// in the perf rollup so the diag log shows process-wide RSS alongside the
/// per-worker ringbuffer size — lets us tell "leak inside the buffer" apart
/// from "leak outside the buffer" without external tools. Returns 0 on any
/// failure (the rollup line just shows `rss=0MB` then; non-fatal).
#[cfg(windows)]
fn current_rss_mb() -> u64 {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
        let cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, cb).is_ok() {
            (counters.WorkingSetSize as u64) / (1024 * 1024)
        } else {
            0
        }
    }
}

#[cfg(not(windows))]
fn current_rss_mb() -> u64 {
    0
}

/// Best-effort string extraction from a panic payload (works for both
/// `panic!("foo")` and `panic!(some_string)` forms).
fn panic_payload_to_string(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_string()
    }
}

/// Drop oldest packets to keep the buffer at approximately `duration_pts` of
/// footage, preserving decode validity (the buffer always starts on a keyframe).
///
/// `max_bytes` is a hard secondary cap: if the buffer's total byte size grows
/// past it (e.g. encoder stopped emitting keyframes, GOP setter silently
/// failed on the underlying MFT), drop oldest packets unconditionally until
/// back under cap. The buffer becomes momentarily undecodable until the next
/// keyframe arrives — acceptable: without this, a misbehaving encoder will
/// grow the buffer until the process OOMs the machine. `0` disables the cap.
fn trim_buffer(buffer: &mut VecDeque<VideoPacket>, duration_pts: i64, max_bytes: usize) {
    if buffer.is_empty() {
        return;
    }
    let latest = match buffer.back() {
        Some(p) => p.pts,
        None => return,
    };
    let cutoff = latest - duration_pts;
    // Find the first keyframe whose pts >= cutoff. Drop everything before it.
    let mut drop_before = 0usize;
    for (i, p) in buffer.iter().enumerate() {
        if p.is_keyframe && p.pts >= cutoff {
            drop_before = i;
            break;
        }
    }
    if drop_before > 0 {
        buffer.drain(0..drop_before);
    }

    if max_bytes > 0 {
        let mut total: usize = buffer.iter().map(|p| p.data.len()).sum();
        while total > max_bytes && buffer.len() > 1 {
            if let Some(front) = buffer.pop_front() {
                total = total.saturating_sub(front.data.len());
            } else {
                break;
            }
        }
    }
}

/// Wall-clock frame pacing. Time since the shared epoch is cut into fixed
/// `frame_duration_pts` slots; returns the slot to submit a frame in, or
/// `None` while the current slot is already filled (`slot < next_slot`).
/// Absolute slots mean a late poll costs nothing: the next frame still lands
/// in the next slot instead of pushing every later deadline back.
fn pacing_slot(elapsed_100ns: i64, frame_duration_pts: i64, next_slot: i64) -> Option<i64> {
    let slot = elapsed_100ns / frame_duration_pts;
    (slot >= next_slot).then_some(slot)
}

/// Every audio track a clip of this worker carries, as of now: the game's
/// own, the worker's devices, then the session's device tracks and app
/// channels rebased onto the worker's clock (`epoch`). Each is asked in
/// turn and waits on its capture thread; one that doesn't answer is left
/// out and logged.
#[cfg(windows)]
fn gather_audio_tracks(
    game_mix: Option<&Arc<super::channels::ChannelCapture>>,
    audio_handles: &[(super::audio::AudioCaptureHandle, String, String)],
    app: &tauri::AppHandle,
    epoch: Instant,
) -> Vec<AudioTrackSnapshot> {
    use tauri::Manager;
    let mut audio_tracks: Vec<AudioTrackSnapshot> = Vec::new();
    // Game first: the first track is the default one.
    if let Some(mix) = game_mix {
        match mix.snapshot(epoch) {
            Ok(packets) if !packets.is_empty() => {
                audio_tracks.push(AudioTrackSnapshot {
                    format: mix.format().clone(),
                    packets,
                    name: mix.name().to_string(),
                    device_id: String::new(),
                });
            }
            Ok(_) => {}
            Err(e) => crate::diag(app, format!("[replay] game track left out: {e}")),
        }
    }
    for (handle, name, device_id) in audio_handles.iter() {
        match handle.snapshot() {
            Ok(packets) => audio_tracks.push(AudioTrackSnapshot {
                format: handle.format().clone(),
                packets,
                name: name.clone(),
                device_id: device_id.clone(),
            }),
            Err(e) => crate::diag(app, format!("[replay] track \"{name}\" left out: {e}")),
        }
    }
    // The session's device tracks, on this worker's
    // clock — the same for every game's clips.
    let devices = app
        .try_state::<super::ReplayState>()
        .and_then(|rs| {
            rs.devices
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|d| d.tracks()))
        })
        .unwrap_or_default();
    for d in devices {
        match d.snapshot(epoch) {
            Ok(packets) => audio_tracks.push(AudioTrackSnapshot {
                format: d.format().clone(),
                packets,
                name: d.name.clone(),
                device_id: d.device_id.clone(),
            }),
            Err(e) => crate::diag(
                app,
                format!("[replay] device \"{}\" left out: {e}", d.device_id),
            ),
        }
    }
    // App channels are session-wide; rebase them onto
    // this worker's clock. Silent ones come back empty.
    let channels = app
        .try_state::<super::ReplayState>()
        .and_then(|rs| {
            rs.channels
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.captures()))
        })
        .unwrap_or_default();
    for ch in channels {
        match ch.snapshot(epoch) {
            Ok(packets) if !packets.is_empty() => {
                audio_tracks.push(AudioTrackSnapshot {
                    format: ch.format().clone(),
                    packets,
                    name: ch.name().to_string(),
                    device_id: String::new(),
                });
            }
            Ok(_) => {}
            Err(e) => crate::diag(
                app,
                format!("[replay] channel \"{}\" left out: {e}", ch.name()),
            ),
        }
    }
    audio_tracks
}

#[cfg(windows)]
fn run_worker(
    target: CaptureTarget,
    settings: ReplaySettings,
    cmd_rx: mpsc::Receiver<WorkerCmd>,
    status: Arc<Mutex<ReplayStatus>>,
    perf: Arc<Mutex<WorkerPerf>>,
    last_buffer: Arc<Mutex<Option<WorkerSnapshot>>>,
    init_tx: mpsc::SyncSender<Result<(u32, u32, u32, String), String>>,
    app: tauri::AppHandle,
) {
    use super::capture::windows_impl::*;
    use super::encoder::windows_impl::*;
    use super::vproc::windows_impl::VideoProcessor;
    use windows::core::Interface;
    use windows::Foundation::TypedEventHandler;
    use windows::Graphics::Capture::GraphicsCaptureItem;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::HMONITOR;
    use windows::Win32::Media::MediaFoundation::{
        IMFMediaEventGenerator, METransformHaveOutput, METransformNeedInput,
        MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MFT_MESSAGE_COMMAND_DRAIN,
        MFT_MESSAGE_NOTIFY_END_OF_STREAM, MF_EVENT_FLAG_NO_WAIT, MF_E_NO_EVENTS_AVAILABLE,
    };

    let fps: u32 = settings.fps.clamp(15, 240);
    let frame_duration_pts: i64 = 10_000_000 / fps as i64;
    let duration_pts: i64 = settings.duration_secs as i64 * 10_000_000;
    // Secondary byte cap for trim_buffer: 2× the configured bitrate-duration
    // budget. The primary trim is keyframe-aligned; if the encoder stops
    // emitting keyframes (GOP setter ignored, AMF reset, etc.) the primary
    // trim refuses to drop anything and the buffer would otherwise grow
    // unbounded. 2× absorbs keyframe burstiness while keeping the worst-case
    // RAM footprint bounded.
    let max_buffer_bytes: usize = {
        let bytes_per_sec = (settings.video_bitrate_kbps as u64).saturating_mul(1000) / 8;
        let raw = bytes_per_sec
            .saturating_mul(settings.duration_secs as u64)
            .saturating_mul(2);
        raw.try_into().unwrap_or(usize::MAX)
    };

    // Scheduling priority (see replay::priority). MMCSS keeps the pacing
    // loop's 2 ms wakeups on time when the game saturates the CPU; held for
    // the life of this thread. Best-effort — log and carry on.
    let _mmcss = match super::priority::MmcssGuard::enter("Capture") {
        Ok(g) => Some(g),
        Err(e) => {
            crate::diag(
                &app,
                format!("[replay] worker {target:?}: {e} (normal priority)"),
            );
            None
        }
    };

    // Initialize the full GPU pipeline. If any step fails, send the error
    // back through init_tx and exit.
    let init = (|| -> Result<_, String> {
        let bundle = create_d3d11_device().map_err(|e| format!("D3D11: {e}"))?;
        // GPU scheduling priority is process-wide; the first worker sets it.
        if let (result, true) = super::priority::raise_gpu_priority() {
            crate::diag(
                &app,
                match result {
                    Ok(()) => "[replay] GPU scheduling priority raised to HIGH".to_string(),
                    Err(e) => format!("[replay] {e} (GPU priority unchanged)"),
                },
            );
        }
        let item = match target {
            CaptureTarget::Window(h) => capture_item_for_hwnd(HWND(h as *mut _))
                .map_err(|e| format!("WGC item (window): {e}"))?,
            CaptureTarget::Monitor(h) => capture_item_for_monitor(HMONITOR(h as *mut _))
                .map_err(|e| format!("WGC item (monitor): {e}"))?,
        };
        let size = item.Size().map_err(|e| format!("item size: {e}"))?;
        let (src_w, src_h) = (size.Width as u32, size.Height as u32);

        // Resolve the encoder output dimensions from the user's resolution
        // setting. All paths end up 16-aligned for H.264 macroblock layout.
        let (target_w, target_h) = match settings.resolution_mode {
            super::ResolutionMode::Source => (src_w, src_h),
            super::ResolutionMode::Half => ((src_w / 2).max(16), (src_h / 2).max(16)),
            super::ResolutionMode::Custom { width, height } => (width.max(16), height.max(16)),
        };
        let enc_w = (target_w + 15) & !15u32;
        let enc_h = (target_h + 15) & !15u32;

        let session = open_capture_session_for(&item, &bundle.device)
            .map_err(|e| format!("WGC session: {e}"))?;
        let vp = VideoProcessor::new(
            &bundle.device,
            &bundle.context,
            src_w,
            src_h,
            enc_w,
            enc_h,
            fps,
        )
        .map_err(|e| format!("video processor: {e}"))?;

        mf_startup().map_err(|e| format!("MFStartup: {e}"))?;
        // Out-of-process probe, cached per driver: HW encoder slots that
        // stall, and how far the usable one overshoots its bitrate target.
        // First worker of the process may wait ~1–2 s for it.
        let probe = super::encoder_probe::probe_result(&app);
        let request_kbps = super::encoder_probe::compensated_kbps(
            settings.video_bitrate_kbps,
            probe.bitrate_ratio,
        );
        if request_kbps != settings.video_bitrate_kbps {
            crate::diag(
                &app,
                format!(
                    "[replay] encoder overshoots its bitrate ×{:.2} (calibrated) — requesting {request_kbps}kbps to land at {}kbps",
                    probe.bitrate_ratio.unwrap_or(1.0),
                    settings.video_bitrate_kbps
                ),
            );
        }
        let (encoder, device_manager, encoder_name, rate_report) = create_h264_encoder_hw_async(
            &bundle.device,
            enc_w,
            enc_h,
            request_kbps,
            fps,
            1,
            settings.encoder_preference,
            settings.keyframe_interval_secs,
            &probe.stalled,
        )
        .map_err(|e| format!("HW encoder: {e}"))?;
        let event_gen: IMFMediaEventGenerator = encoder
            .cast()
            .map_err(|e| format!("event generator cast: {e}"))?;

        Ok((
            bundle,
            session,
            vp,
            encoder,
            device_manager,
            event_gen,
            enc_w,
            enc_h,
            src_w,
            src_h,
            item,
            encoder_name,
            rate_report,
        ))
    })();

    let (
        bundle,
        mut session,
        vp,
        encoder,
        _device_manager,
        event_gen,
        enc_w,
        enc_h,
        pool_src_w,
        pool_src_h,
        item,
        encoder_name,
        rate_report,
    ) = match init {
        Ok(t) => t,
        Err(e) => {
            crate::diag(
                &app,
                format!("[replay] worker init FAILED for {target:?}: {e}"),
            );
            let _ = init_tx.send(Err(e));
            return;
        }
    };

    let title = item
        .DisplayName()
        .ok()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let encoder_label = if encoder_name.is_empty() {
        "<unnamed encoder>".to_string()
    } else {
        encoder_name.clone()
    };
    crate::diag(
        &app,
        format!(
            "[replay] worker started — {target:?} \"{title}\" enc={enc_w}x{enc_h}@{fps} br={}kbps gop={:?}s pref={:?} encoder=\"{encoder_label}\"",
            settings.video_bitrate_kbps,
            settings.keyframe_interval_secs,
            settings.encoder_preference,
        ),
    );
    // Surface the rate-control outcome so a "bitrate looks 2× wrong" or "GOP
    // wasn't applied" is one line away in the diag log. Each label carries
    // how far the property got: `icodecapi` = the encoder accepted it;
    // `attr` = only written to the attribute store, unconfirmed (the notes
    // carry ICodecAPI's refusal). `DEFAULT` means it was never sent and the
    // encoder is on its own.
    let cbr_label = match rate_report.cbr_source {
        Some(src) => format!("CBR({src})"),
        None => "DEFAULT".to_string(),
    };
    // What was sent, which calibration may have lowered from the setting:
    // printing the setting here made a 21.8 Mbps request read as 50.
    let bitrate_label = match rate_report.bitrate_source {
        Some(src) if rate_report.requested_kbps == settings.video_bitrate_kbps => {
            format!("{}kbps({src})", rate_report.requested_kbps)
        }
        Some(src) => format!(
            "{}kbps({src}, for {}kbps)",
            rate_report.requested_kbps, settings.video_bitrate_kbps
        ),
        None => "DEFAULT".to_string(),
    };
    let gop_label = match (rate_report.applied_gop_frames, rate_report.gop_source) {
        (Some(f), Some(src)) => format!("{f}f({src})"),
        _ => "DEFAULT".to_string(),
    };
    let low_latency_label = if rate_report.low_latency_set {
        "on"
    } else {
        "off"
    };
    crate::diag(
        &app,
        format!(
            "[replay] encoder rate-control · mode={cbr_label} · target={bitrate_label} · gop={gop_label} · low-latency={low_latency_label}{notes}",
            notes = if rate_report.notes.is_empty() {
                String::new()
            } else {
                format!(" · notes: {}", rate_report.notes.trim_end_matches("; "))
            },
        ),
    );
    let _ = init_tx.send(Ok((enc_w, enc_h, fps, encoder_name.clone())));

    // Subscribe to GraphicsCaptureItem.Closed so we exit promptly when the
    // captured window/monitor goes away (game closed, monitor disconnected).
    // Without this the worker would keep ticking against a dead surface
    // forever and the coordinator would never know to evict it.
    let item_closed = Arc::new(AtomicBool::new(false));
    let _closed_token = {
        let flag = Arc::clone(&item_closed);
        let app_for_handler = app.clone();
        let target_for_handler = target;
        let handler = TypedEventHandler::<GraphicsCaptureItem, windows::core::IInspectable>::new(
            move |_sender, _args| {
                flag.store(true, Ordering::SeqCst);
                crate::diag(
                    &app_for_handler,
                    format!(
                        "[replay] capture item closed for {target_for_handler:?} — worker exiting"
                    ),
                );
                Ok(())
            },
        );
        item.Closed(&handler).ok()
    };

    // Shared epoch for video and audio PTS — both threads timestamp packets
    // relative to this so saved files have aligned A/V tracks.
    let epoch = Instant::now();

    // Build the audio capture set:
    //   1. (Phase 3.3) When in PerWindow mode and process loopback is enabled,
    //      try to capture only the game's process audio. On Win10 / activation
    //      failure this just yields no handle and we fall back to system audio.
    //   2. (Phase 3.2) Add one capture handle per user-selected output device.
    //   3. If we ended up with zero handles, fall back to the default render
    //      endpoint so the save still has audio.
    // (handle, spawn-time name, device_id) — name is the snapshot of the
    // user's friendly label at worker spawn, device_id is the WASAPI
    // endpoint id (empty for synthetic streams like process loopback).
    // Save-time name resolution prefers ReplayState::audio_names by
    // device_id, falling back to the spawn-time name when no map entry.
    let mut audio_handles: Vec<(super::audio::AudioCaptureHandle, String, String)> = Vec::new();

    // The Game track: the game's own process tree (per-window mode) mixed
    // with the apps routed to the Game channel (see `channels`). Monitor
    // mode has no single game, so every running tracked game stands in.
    let game_pid = match target {
        CaptureTarget::Window(hwnd_val) if settings.use_process_loopback => {
            let pid = unsafe {
                use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
                let mut p: u32 = 0;
                GetWindowThreadProcessId(HWND(hwnd_val as *mut _), Some(&mut p));
                p
            };
            (pid != 0).then_some(pid)
        }
        _ => None,
    };
    let game_label = if title.trim().is_empty() {
        "Game audio".to_string()
    } else {
        format!("{title} (game audio)")
    };
    let (routed_to_game, tracked_games) = {
        use tauri::Manager;
        match app.try_state::<super::ReplayState>() {
            Some(rs) => (
                rs.app_channels
                    .lock()
                    .map(|g| super::game_exes(&g))
                    .unwrap_or_default(),
                match target {
                    CaptureTarget::Monitor(_) => rs
                        .allowlist
                        .lock()
                        .map(|g| g.exe_names())
                        .unwrap_or_default(),
                    CaptureTarget::Window(_) => Vec::new(),
                },
            ),
            None => (Vec::new(), Vec::new()),
        }
    };
    let mut game_mix: Option<Arc<super::channels::ChannelCapture>> = None;
    if game_pid.is_some() || !routed_to_game.is_empty() || !tracked_games.is_empty() {
        match super::channels::ChannelCapture::start_game(
            game_label.clone(),
            game_pid,
            tracked_games,
            routed_to_game.clone(),
            settings.duration_secs,
            Some(app.clone()),
        ) {
            Ok(mix) => {
                let mix = Arc::new(mix);
                use tauri::Manager;
                if let Some(rs) = app.try_state::<super::ReplayState>() {
                    if let Ok(mut g) = rs.game_mixes.lock() {
                        g.push(Arc::downgrade(&mix));
                    }
                }
                crate::diag(
                    &app,
                    format!(
                        "[replay] audio[game]: \"{}\" · game pid {} + {} app(s) routed to Game",
                        super::save::truncate_for_metadata(&game_label, 64),
                        game_pid.map_or("none".to_string(), |p| p.to_string()),
                        routed_to_game.len()
                    ),
                );
                game_mix = Some(mix);
            }
            Err(e) => {
                crate::diag(&app, format!("[replay] audio: game mix init FAILED: {e}"));
                // Record the game on its own, as before the Game channel.
                if let Some(pid) = game_pid {
                    match super::audio::AudioCaptureHandle::start_for_process(
                        pid,
                        epoch,
                        settings.duration_secs,
                        Some(app.clone()),
                    ) {
                        // No device id for the process-loopback stream — it's
                        // synthesised from the game PID, not a WASAPI endpoint.
                        Ok(h) => audio_handles.push((h, game_label.clone(), String::new())),
                        Err(e) => crate::diag(
                            &app,
                            format!(
                                "[replay] audio: process-loopback init FAILED for pid {pid}: {e}"
                            ),
                        ),
                    }
                }
            }
        }
    }
    // Whether the game itself is being recorded (by the mix or on its own).
    let game_recorded = game_pid.is_some() && (game_mix.is_some() || !audio_handles.is_empty());

    // Output devices and mics are the session's, shared by every worker
    // (see `devices`). Waited on briefly so a worker spawned as the buffer
    // starts knows whether any opened before choosing a fallback.
    let shared_device_tracks = {
        use tauri::Manager;
        let set = app
            .try_state::<super::ReplayState>()
            .and_then(|rs| rs.devices.lock().ok().and_then(|g| g.clone()));
        set.map_or(0, |d| {
            d.wait_ready(Duration::from_secs(3));
            d.tracks().len()
        })
    };

    if audio_handles.is_empty() && shared_device_tracks == 0 && !game_recorded {
        match super::audio::AudioCaptureHandle::start(
            None,
            epoch,
            settings.duration_secs,
            Some(app.clone()),
        ) {
            Ok(h) => {
                // Same — fallback default-output stream has no specific id.
                audio_handles.push((h, "Default output".to_string(), String::new()));
            }
            Err(e) => crate::diag(
                &app,
                format!("[replay] audio: fallback default-output init FAILED: {e} (saved clips will have no audio)"),
            ),
        }
    }

    crate::diag(
        &app,
        format!(
            "[replay] audio: {} track(s) initialised + {} shared device track(s) (process_loopback_requested={})",
            audio_handles.len() + game_mix.is_some() as usize,
            shared_device_tracks,
            settings.use_process_loopback
        ),
    );
    // Per-track negotiated format. Surfaces sample-rate / channel-count /
    // bit-depth from WASAPI's mix format so a "saved clip sounds wrong" diag
    // includes the actual capture format without needing a repro. Logged here
    // (rather than inside the audio thread) so the message keeps the worker's
    // hwnd/title context that diag entries from this thread normally have.
    for (i, (h, name, device_id)) in audio_handles.iter().enumerate() {
        let f = h.format();
        let id_label = if device_id.is_empty() {
            "process-loopback/default".to_string()
        } else {
            device_id.clone()
        };
        let safe_name = if name.is_empty() {
            "(no name)".to_string()
        } else {
            super::save::truncate_for_metadata(name, 64)
        };
        crate::diag(
            &app,
            format!(
                "[replay] audio[{i}]: \"{safe_name}\" ({id_label}) · {sr}Hz · {ch}ch · {bps}-bit{kind}",
                sr = f.sample_rate,
                ch = f.channels,
                bps = f.bits_per_sample,
                kind = if f.is_float { " float" } else { " int" },
            ),
        );
    }

    // Wrap in Arc so snapshot threads can read the handles while the worker
    // continues encoding. AudioCaptureHandle::snapshot takes &self so shared
    // access is safe; the audio threads stay alive as long as any clone is.
    let audio_handles = Arc::new(audio_handles);

    // Buffer state.
    let mut buffer: VecDeque<VideoPacket> = VecDeque::with_capacity(4096);
    let mut have_pending_input = false;
    // Latest SPS/PPS from the encoder, repeated onto keyframes that arrive
    // without them so any trimmed buffer still starts decodable.
    let mut parameter_sets: Option<Vec<u8>> = None;
    // Forces IDRs when the encoder ignores the configured GOP (see
    // KeyframeEnforcer). Auto keyframe interval enforces 2 s.
    let mut keyframes = super::buffer::KeyframeEnforcer::new(
        settings.keyframe_interval_secs.unwrap_or(2).max(1) as i64 * 10_000_000,
    );
    let mut logged_forced_keyframe = false;

    // Pacing state. Wall-clock time since `epoch` is divided into fixed
    // `frame_duration_pts` slots; at most one frame is submitted per slot,
    // stamped with that slot's PTS. This decouples saved-video timing from
    // WGC's content-driven capture rate so:
    //  - 30fps games don't play back at 2x speed
    //  - Static periods (loading screens, paused menus) don't compress
    //  - Unlocked-fps games don't oversaturate the encoder
    // Slots are absolute, so poll-loop jitter can't accumulate into a lower
    // frame rate (the old "interval since last submit" scheme overshot every
    // interval by up to one poll tick and ran at ~56fps instead of 60).
    let mut next_slot: i64 = 0;
    let mut nv12_ready = false;

    // Encoder fires NeedInput before any input has been submitted. Pump events
    // once up front so the first real frame can be submitted immediately.
    let nowait = MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(MF_EVENT_FLAG_NO_WAIT.0);

    // Rolling perf counters. Reset every ~30s; published to `perf` mutex on
    // each rollup so `get_diagnostics` can read the latest snapshot without
    // touching the worker thread.
    const ROLLUP_INTERVAL: Duration = Duration::from_secs(30);
    let mut roll_start = Instant::now();
    let mut c_captured: u32 = 0;
    let mut c_submitted: u32 = 0;
    let mut c_duplicated: u32 = 0;
    let mut c_packets: u32 = 0;
    // NeedInput events this window. Capture only runs when the encoder asks
    // for input, so zero captures with zero requests means a stalled MFT,
    // not a WGC problem.
    let mut c_need_input: u32 = 0;
    let mut c_bytes: u64 = 0;
    // Liveness watchdogs. WGC silently fails for some games when they switch
    // to fullscreen-exclusive or get minimized in ways the `Closed` event
    // doesn't fire for; the encoder happily keeps spinning at 60fps with
    // duplicated NV12 frames. Two things are watched over consecutive 30s
    // rollup windows: (a) WGC producing zero new frames, which is also what
    // an unchanging picture looks like (see `CaptureWatch`), and (b) the
    // encoder producing zero packets despite frames being submitted, which
    // ends the worker after the second bad window (~60s) so the coordinator
    // can reap it.
    let mut capture_watch = CaptureWatch::default();
    let mut errors = ErrorTally::default();
    let mut consecutive_zero_pkts_windows: u32 = 0;
    const DEAD_CAPTURE_BAIL_AFTER_WINDOWS: u32 = 2;

    // Content-size watchdog. WGC frame pools are fixed-size — we created ours
    // from `item.Size()` at spawn (= pool_src_w × pool_src_h). When a game's
    // window resizes (windowed → fullscreen, native res change, monitor swap)
    // WGC keeps delivering frames at the pool size, cropping the new larger
    // content to the old smaller surface. Symptom: a 2560×1440 game records
    // as a 1936×1120 video showing only the top-left of the play area.
    //
    // Each captured frame's `ContentSize()` reports the true source size. We
    // count consecutive frames where it diverges from the pool size by more
    // than NOISE_PIXELS (DPI rounding + 1-frame transition jitter) and bail
    // once the streak hits MISMATCH_BAIL_FRAMES. The coordinator then
    // respawns the worker, which re-reads `item.Size()` and builds a fresh
    // pool/vp/encoder at the new resolution.
    let mut content_mismatch_streak: u32 = 0;
    const CONTENT_MISMATCH_NOISE_PIXELS: i32 = 16;
    const CONTENT_MISMATCH_BAIL_FRAMES: u32 = 8;

    // Told to stop (Stop, or the handle dropped), as opposed to ending by
    // itself: only the latter leaves its buffer behind.
    let mut told_to_stop = false;
    'main: loop {
        // 0. If the captured item went away (window closed, monitor unplugged),
        // exit the main loop. Coordinator's per-tick liveness sweep will then
        // remove this worker from its workers map.
        if item_closed.load(Ordering::Relaxed) {
            break 'main;
        }

        // Periodic perf rollup. Publishes a snapshot for `get_diagnostics`
        // and emits a one-line diag entry so the user can spot frame drops
        // / encoder starvation in the live log.
        let now_inst = Instant::now();
        if now_inst.duration_since(roll_start) >= ROLLUP_INTERVAL {
            let elapsed = now_inst.duration_since(roll_start).as_secs_f32().max(0.001);
            let bytes_per_sec = (c_bytes as f32 / elapsed) as u64;
            let cap_fps = c_captured as f32 / elapsed;
            let sub_fps = c_submitted as f32 / elapsed;
            let rss_mb = current_rss_mb();
            let snap = WorkerPerf {
                window_secs: elapsed,
                captured_frames: c_captured,
                submitted_frames: c_submitted,
                duplicated_frames: c_duplicated,
                encoded_packets: c_packets,
                encoded_bytes: c_bytes,
                published_epoch: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0),
                rss_mb,
            };
            if let Ok(mut p) = perf.lock() {
                *p = snap;
            }
            // Buffer size in MB so RAM growth is visible live. The video
            // buffer is the dominant resident cost (audio buffers are
            // ~2 orders of magnitude smaller); summing here is cheap (just
            // walks the VecDeque counting Arc<[u8]> sizes). Process RSS is
            // included alongside so a leak outside either ringbuffer (most
            // likely WGC frame-pool retention or audio-thread allocator
            // churn) shows up directly in the log slope.
            let buf_bytes: u64 = buffer.iter().map(|p| p.data.len() as u64).sum();
            crate::diag(
                &app,
                format!(
                    "[replay] perf {target:?} {elapsed:.1}s — cap={c_captured} ({cap_fps:.1}fps) sub={c_submitted} ({sub_fps:.1}fps) dup={c_duplicated} pkts={c_packets} {}KB/s · buf={:.1}MB · rss={rss_mb}MB",
                    bytes_per_sec / 1024,
                    buf_bytes as f64 / (1024.0 * 1024.0),
                ),
            );

            if let Some(summary) = errors.take_summary() {
                crate::diag(
                    &app,
                    format!("[replay] worker {target:?} errors in that window — {summary}"),
                );
            }

            // Encoder-output watchdog: frames went in and nothing came out.
            if c_submitted > 0 && c_packets == 0 {
                consecutive_zero_pkts_windows = consecutive_zero_pkts_windows.saturating_add(1);
            } else {
                consecutive_zero_pkts_windows = 0;
            }
            // No-new-frames watchdog (see `CaptureWatch`).
            match capture_watch.rollup(c_captured, c_need_input) {
                CaptureVerdict::Fine => {}
                CaptureVerdict::EncoderStalled => {
                    crate::diag(
                        &app,
                        format!(
                            "[replay] worker {target:?} bailing — the encoder stopped requesting input (MFT stalled — `clippy-self-test` encode_pipeline reproduces this); capture was never asked for frames. Coordinator will respawn on next focus event."
                        ),
                    );
                    break 'main;
                }
                CaptureVerdict::RestartCapture => {
                    let quiet_secs = QUIET_WINDOWS_BEFORE_ACTING * ROLLUP_INTERVAL.as_secs() as u32;
                    match session.restart(&item, &bundle.device) {
                        Ok(())
                            if session.item_size.Width as u32 == pool_src_w
                                && session.item_size.Height as u32 == pool_src_h =>
                        {
                            crate::diag(
                                &app,
                                format!(
                                    "[replay] worker {target:?}: no new frames for {quiet_secs}s (a still picture, or capture stalled) — capture session restarted, buffer kept"
                                ),
                            );
                        }
                        Ok(()) => {
                            crate::diag(
                                &app,
                                format!(
                                    "[replay] worker {target:?} bailing — after {quiet_secs}s without frames the source is {}x{}, not {pool_src_w}x{pool_src_h}. Coordinator will respawn at the new size.",
                                    session.item_size.Width, session.item_size.Height
                                ),
                            );
                            break 'main;
                        }
                        Err(e) => {
                            crate::diag(
                                &app,
                                format!(
                                    "[replay] worker {target:?} bailing — no new frames for {quiet_secs}s and the capture session could not be reopened ({e})."
                                ),
                            );
                            break 'main;
                        }
                    }
                }
                CaptureVerdict::CaptureDead => {
                    crate::diag(
                        &app,
                        format!(
                            "[replay] worker {target:?} bailing — a new capture session delivered no frame either (window minimized, or a state WGC.Closed didn't fire for). Coordinator will respawn on next focus event."
                        ),
                    );
                    break 'main;
                }
            }
            if consecutive_zero_pkts_windows >= DEAD_CAPTURE_BAIL_AFTER_WINDOWS {
                crate::diag(
                    &app,
                    format!(
                        "[replay] worker {target:?} bailing — encoder accepted frames but produced zero output packets for {}s (MFT likely hung). Coordinator will respawn on next focus event.",
                        DEAD_CAPTURE_BAIL_AFTER_WINDOWS * (ROLLUP_INTERVAL.as_secs() as u32)
                    ),
                );
                break 'main;
            }

            roll_start = now_inst;
            c_captured = 0;
            c_submitted = 0;
            c_duplicated = 0;
            c_packets = 0;
            c_bytes = 0;
            c_need_input = 0;
        }

        // 1. Drain control commands first so Stop/Save/Pause/Resume are responsive.
        loop {
            match cmd_rx.try_recv() {
                Ok(WorkerCmd::Stop) => {
                    told_to_stop = true;
                    break 'main;
                }
                Ok(WorkerCmd::Snapshot(reply)) => {
                    // Clone the video buffer on this thread (cheap — VideoPacket
                    // wraps Arc<[u8]>, so .cloned() is just refcount bumps), then
                    // hand off to a short-lived thread to do the slower audio
                    // round-trips (each handle.snapshot() blocks on its audio
                    // thread). Worker keeps pumping encoder events meanwhile so
                    // CFR pacing isn't disturbed.
                    let video: Vec<VideoPacket> = buffer.iter().cloned().collect();
                    let handles_for_thread = Arc::clone(&audio_handles);
                    let game_for_thread = game_mix.clone();
                    let app_for_snap = app.clone();
                    let _ = thread::Builder::new()
                        .name("clippy-replay-snapshot".into())
                        .spawn(move || {
                            let audio_tracks = gather_audio_tracks(
                                game_for_thread.as_ref(),
                                &handles_for_thread,
                                &app_for_snap,
                                epoch,
                            );
                            let _ = reply.send(Ok(WorkerSnapshot {
                                video,
                                audio_tracks,
                            }));
                        });
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    told_to_stop = true;
                    break 'main;
                }
            }
        }

        // 2. Pump MFT events non-blocking until queue is empty.
        loop {
            let event = match unsafe { event_gen.GetEvent(nowait) } {
                Ok(e) => e,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(e) => {
                    // Unexpected: retried next tick.
                    errors.note("encoder events", e);
                    break;
                }
            };
            let etype = unsafe { event.GetType() }.unwrap_or(0);
            if etype == METransformNeedInput.0 as u32 {
                have_pending_input = true;
                c_need_input = c_need_input.saturating_add(1);
            } else if etype == METransformHaveOutput.0 as u32 {
                match process_output_async(&encoder) {
                    Ok(Some((data, pts, is_keyframe))) => {
                        keyframes.on_output(pts, is_keyframe);
                        let data = super::buffer::ensure_parameter_sets(
                            data,
                            is_keyframe,
                            &mut parameter_sets,
                        );
                        c_packets = c_packets.saturating_add(1);
                        c_bytes = c_bytes.saturating_add(data.len() as u64);
                        buffer.push_back(VideoPacket {
                            data: data.into(),
                            pts,
                            is_keyframe,
                        });
                        trim_buffer(&mut buffer, duration_pts, max_buffer_bytes);
                    }
                    Ok(None) => {}
                    Err(e) => errors.note("encoder output", e),
                }
            }
        }

        // 3. Pacing-driven submission.
        //
        // We feed the encoder one frame per wall-clock slot. If WGC has a
        // fresh BGRA frame, we convert it (overwriting the video processor's
        // NV12 texture). If not — static window, capped-fps game, etc. — we
        // just resubmit the previous NV12, which keeps PTS contiguous and
        // saved-video playback smooth at FPS. A slot the encoder never asks
        // input for (genuine back-pressure) is skipped, leaving an honest
        // PTS gap rather than a burst of catch-up frames.
        //
        // The worker captures continuously; focus changes don't pause it
        // (the saved video reflects real-time game state including AFK
        // moments). Coordinator just decides which buffer the user's save
        // hotkey targets.
        if have_pending_input {
            let now = Instant::now();
            // Wall-clock PTS aligned to the shared epoch keeps audio and
            // video in sync regardless of scheduling jitter.
            let elapsed_100ns = (now - epoch).as_nanos() as i64 / 100;
            if let Some(slot) = pacing_slot(elapsed_100ns, frame_duration_pts, next_slot) {
                let mut got_fresh_this_tick = false;
                if let Ok(frame) = session.frame_pool.TryGetNextFrame() {
                    c_captured = c_captured.saturating_add(1);

                    // Content-size watchdog (see declaration above for rationale).
                    // Check before texture extraction so we don't waste a copy on
                    // frames we're about to discard via bail.
                    if let Ok(cs) = frame.ContentSize() {
                        let dw = (cs.Width - pool_src_w as i32).abs();
                        let dh = (cs.Height - pool_src_h as i32).abs();
                        if dw > CONTENT_MISMATCH_NOISE_PIXELS || dh > CONTENT_MISMATCH_NOISE_PIXELS
                        {
                            content_mismatch_streak = content_mismatch_streak.saturating_add(1);
                            if content_mismatch_streak >= CONTENT_MISMATCH_BAIL_FRAMES {
                                crate::diag(
                                    &app,
                                    format!(
                                        "[replay] worker {target:?} bailing — WGC content size changed from {pool_src_w}x{pool_src_h} to {}x{} (window resize / fullscreen switch). Coordinator will respawn at the new size.",
                                        cs.Width, cs.Height
                                    ),
                                );
                                break 'main;
                            }
                        } else {
                            content_mismatch_streak = 0;
                        }
                    }

                    match extract_texture_from_frame(&frame) {
                        Ok(bgra) => match vp.convert(&bgra) {
                            Ok(_) => {
                                nv12_ready = true;
                                got_fresh_this_tick = true;
                            }
                            Err(e) => errors.note("colour conversion", e),
                        },
                        Err(e) => errors.note("frame texture", e),
                    }

                    // WGC frames hold a slot in the frame_pool (size 2). The
                    // pool only recycles the underlying texture when each
                    // frame is explicitly Closed; relying on COM Release-on-
                    // drop is documented as not sufficient. Without this,
                    // long sessions back-pressure the pool and silently drop
                    // frames.
                    let _ = frame.Close();
                }

                if nv12_ready {
                    // `slot >= next_slot` makes PTS strictly monotonic.
                    let pts = slot * frame_duration_pts;
                    if keyframes.should_force(pts) {
                        let forced = force_keyframe(&encoder);
                        if !logged_forced_keyframe {
                            logged_forced_keyframe = true;
                            crate::diag(
                                &app,
                                match forced {
                                    Ok(path) => format!(
                                        "[replay] worker {target:?}: encoder is ignoring the keyframe interval — forcing keyframes (via {path})"
                                    ),
                                    Err(e) => format!(
                                        "[replay] worker {target:?}: encoder is ignoring the keyframe interval and refused a forced keyframe ({e}) — saves may fail once the buffer fills"
                                    ),
                                },
                            );
                        }
                    }
                    match submit_nv12_texture(&encoder, vp.nv12_texture(), pts, frame_duration_pts)
                    {
                        Ok(_) => {
                            c_submitted = c_submitted.saturating_add(1);
                            if !got_fresh_this_tick {
                                c_duplicated = c_duplicated.saturating_add(1);
                            }
                            next_slot = slot + 1;
                            have_pending_input = false;
                        }
                        Err(e) => errors.note("encoder input", e),
                    }
                }
            }
        }

        // 4. Publish status (cheap, every iteration).
        {
            let buffered_pts = match (buffer.front(), buffer.back()) {
                (Some(f), Some(b)) => (b.pts - f.pts).max(0),
                _ => 0,
            };
            let buffered_secs = (buffered_pts / 10_000_000) as u32;
            if let Ok(mut s) = status.lock() {
                *s = ReplayStatus::Active {
                    window_title: title.clone(),
                    buffered_secs,
                };
            }
        }

        // 5. Brief sleep to keep this loop from pegging a core. If no input
        // is pending and no frame arrived, we're effectively idle here.
        thread::sleep(Duration::from_millis(2));
    }

    // Shutdown — drain whatever the encoder still has buffered so a save
    // immediately after stop sees a complete tail.
    unsafe {
        let _ = encoder.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
        let _ = encoder.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
    }
    //
    // Polled against a deadline, never a blocking wait: a worker that bailed
    // because its encoder stalled is draining that same encoder, and a
    // blocking GetEvent here never returned. The thread then never exited,
    // so the coordinator never replaced it and Stop hung on its join.
    const DRAIN_LIMIT: Duration = Duration::from_millis(500);
    let drain_deadline = Instant::now() + DRAIN_LIMIT;
    for _ in 0..512 {
        let event = match unsafe { event_gen.GetEvent(nowait) } {
            Ok(e) => e,
            Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                if Instant::now() >= drain_deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            Err(_) => break,
        };
        let etype = unsafe { event.GetType() }.unwrap_or(0);
        if etype == METransformHaveOutput.0 as u32 {
            if let Ok(Some((data, pts, is_keyframe))) = process_output_async(&encoder) {
                buffer.push_back(VideoPacket {
                    data: data.into(),
                    pts,
                    is_keyframe,
                });
            }
        } else {
            // Drain-complete or something else — stop draining.
            break;
        }
    }

    // Ended by itself: leave the buffer for the coordinator, which keeps a
    // closed or crashed game saveable for a while. Gathered here, while the
    // audio threads are still up.
    if !told_to_stop && !buffer.is_empty() {
        let snapshot = WorkerSnapshot {
            video: buffer.iter().cloned().collect(),
            audio_tracks: gather_audio_tracks(game_mix.as_ref(), &audio_handles, &app, epoch),
        };
        match last_buffer.lock() {
            Ok(mut g) => *g = Some(snapshot),
            Err(e) => *e.into_inner() = Some(snapshot),
        }
    }

    session.session.Close().ok();
    mf_shutdown();

    if let Ok(mut s) = status.lock() {
        *s = ReplayStatus::Idle;
    }

    // Keep bundle / vp / encoder / device_manager bound until here so their
    // Drop order is determined explicitly: capture → vproc → encoder → device.
    drop(vp);
    drop(encoder);
    drop(bundle);
}

#[cfg(not(windows))]
fn run_worker(
    _target: CaptureTarget,
    _settings: ReplaySettings,
    _cmd_rx: mpsc::Receiver<WorkerCmd>,
    _status: Arc<Mutex<ReplayStatus>>,
    _perf: Arc<Mutex<WorkerPerf>>,
    _last_buffer: Arc<Mutex<Option<WorkerSnapshot>>>,
    init_tx: mpsc::SyncSender<Result<(u32, u32, u32, String), String>>,
    _app: tauri::AppHandle,
) {
    let _ = init_tx.send(Err("replay buffer is Windows-only".into()));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vp(pts: i64, is_keyframe: bool) -> VideoPacket {
        VideoPacket {
            data: Arc::from(Vec::<u8>::new().into_boxed_slice()),
            pts,
            is_keyframe,
        }
    }

    fn vp_sized(pts: i64, is_keyframe: bool, bytes: usize) -> VideoPacket {
        VideoPacket {
            data: Arc::from(vec![0u8; bytes].into_boxed_slice()),
            pts,
            is_keyframe,
        }
    }

    fn buf<I: IntoIterator<Item = (i64, bool)>>(it: I) -> VecDeque<VideoPacket> {
        it.into_iter().map(|(p, k)| vp(p, k)).collect()
    }

    /// Drive `pacing_slot` the way the worker loop does: poll every 2 ms plus
    /// up to ~1.3 ms of scheduling overshoot, submit whenever it says so.
    fn simulate_pacing(fps: i64, secs: i64) -> Vec<i64> {
        let dur = 10_000_000 / fps;
        let end = secs * 10_000_000;
        let mut t: i64 = 0;
        let mut next_slot = 0;
        let mut rng: u32 = 0x9E37_79B9;
        let mut pts = Vec::new();
        while t < end {
            if let Some(slot) = pacing_slot(t, dur, next_slot) {
                pts.push(slot * dur);
                next_slot = slot + 1;
            }
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            t += 20_000 + (rng % 13_000) as i64; // 2.0–3.3 ms in 100 ns units
        }
        pts
    }

    /// Feed the watchdog `windows` rollups of an encoder that keeps asking
    /// for input, with `captured(n)` new frames in window `n`.
    fn watch(windows: u32, captured: impl Fn(u32) -> u32) -> Vec<CaptureVerdict> {
        let mut w = CaptureWatch::default();
        (0..windows).map(|n| w.rollup(captured(n), 1800)).collect()
    }

    #[test]
    fn dropped_errors_are_counted_per_kind_with_the_first_message() {
        let mut tally = ErrorTally::default();
        assert_eq!(tally.take_summary(), None);
        tally.note("encoder input", "0x80004005");
        tally.note("colour conversion", "device removed");
        for _ in 0..41 {
            tally.note("encoder input", "a later, different message");
        }
        assert_eq!(
            tally.take_summary().as_deref(),
            Some("encoder input ×42 (first: 0x80004005) · colour conversion ×1 (first: device removed)")
        );
        // Each window starts clean.
        assert_eq!(tally.take_summary(), None);
    }

    #[test]
    fn a_still_picture_never_ends_the_worker() {
        use CaptureVerdict::*;
        // Nothing moves for ten minutes. Each restart brings the one frame
        // a new session always delivers, in the window after it.
        let mut w = CaptureWatch::default();
        let mut frame_due = false;
        let mut restarts = 0;
        for _ in 0..20 {
            let verdict = w.rollup(u32::from(frame_due), 1800);
            frame_due = verdict == RestartCapture;
            restarts += u32::from(frame_due);
            assert!(matches!(verdict, Fine | RestartCapture), "{verdict:?}");
        }
        assert!(restarts >= 2);
    }

    #[test]
    fn dead_capture_ends_the_worker_once_a_restart_stays_silent() {
        use CaptureVerdict::*;
        assert_eq!(watch(3, |_| 0), vec![Fine, RestartCapture, CaptureDead]);
    }

    #[test]
    fn frames_arriving_clear_the_watchdog() {
        use CaptureVerdict::*;
        // One quiet window (an alt-tab away) is nothing.
        assert_eq!(watch(4, |n| u32::from(n % 2 == 1)), vec![Fine; 4]);
        // A restart that worked starts the count over.
        assert_eq!(
            watch(6, |n| u32::from(n == 2)),
            vec![
                Fine,
                RestartCapture,
                Fine,
                Fine,
                RestartCapture,
                CaptureDead
            ]
        );
    }

    #[test]
    fn a_stalled_encoder_is_not_mistaken_for_a_still_picture() {
        let mut w = CaptureWatch::default();
        assert_eq!(w.rollup(0, 0), CaptureVerdict::Fine);
        assert_eq!(w.rollup(0, 0), CaptureVerdict::EncoderStalled);
    }

    #[test]
    fn pacing_holds_target_fps_under_poll_jitter() {
        // Regression: the old "interval since last submit" scheme drifted to
        // ~56fps at a 60fps target because every interval absorbed the poll
        // overshoot. Absolute slots must land one frame per slot.
        for fps in [30, 60, 144] {
            let pts = simulate_pacing(fps, 10);
            let expected = fps * 10;
            assert!(
                (pts.len() as i64 - expected).abs() <= 1,
                "fps={fps}: {} frames in 10s, expected {expected}",
                pts.len()
            );
        }
    }

    #[test]
    fn pacing_pts_contiguous_and_grid_aligned() {
        let dur = 10_000_000 / 60;
        let pts = simulate_pacing(60, 5);
        for w in pts.windows(2) {
            assert_eq!(w[1] - w[0], dur, "gap or duplicate slot at {w:?}");
        }
        assert!(pts.iter().all(|p| p % dur == 0));
    }

    #[test]
    fn pacing_skips_missed_slots_without_bursting() {
        // Encoder back-pressure: nothing submitted for 5 slots. The next
        // submit takes the CURRENT slot (honest gap), never the missed ones.
        let dur = 166_666;
        assert_eq!(pacing_slot(7 * dur + 10, dur, 2), Some(7));
        // Same slot again → wait.
        assert_eq!(pacing_slot(7 * dur + 50_000, dur, 8), None);
    }

    #[test]
    fn trim_buffer_noop_on_empty() {
        let mut b = VecDeque::<VideoPacket>::new();
        trim_buffer(&mut b, 30, 0);
        assert!(b.is_empty());
    }

    #[test]
    fn trim_buffer_drops_to_first_keyframe_inside_window() {
        // PTS step 10, keyframes every 30. Latest=100, duration_pts=30, cutoff=70.
        // First keyframe with pts >= 70 is at pts=90 (index 9). Drop indices 0..9.
        let mut b = buf([
            (10, true),
            (20, false),
            (30, false),
            (40, true),
            (50, false),
            (60, false),
            (70, true),
            (80, false),
            (90, true),
            (100, false),
        ]);
        trim_buffer(&mut b, 30, 0);
        let kept: Vec<(i64, bool)> = b.iter().map(|p| (p.pts, p.is_keyframe)).collect();
        // Trim anchors to the first keyframe >= cutoff (pts=70).
        assert_eq!(
            kept,
            vec![(70, true), (80, false), (90, true), (100, false)]
        );
        // Invariant: first kept packet is a keyframe so the buffer is decodable.
        assert!(kept[0].1);
    }

    #[test]
    fn trim_buffer_keeps_decodable_invariant_after_trim() {
        // Same shape, smaller window — first keyframe >= cutoff is at pts=90.
        let mut b = buf([(10, true), (40, true), (70, true), (90, true), (100, false)]);
        trim_buffer(&mut b, 15, 0); // cutoff = 100 - 15 = 85
        assert!(b.front().unwrap().is_keyframe);
        assert!(b.front().unwrap().pts >= 85);
    }

    #[test]
    fn trim_buffer_does_not_drop_when_no_keyframe_in_window_and_cap_disabled() {
        // With the byte cap disabled (max_bytes=0), the keyframe-aligned primary
        // trim preserves the buffer rather than orphaning a non-keyframe head.
        let mut b = buf([(10, true), (20, false), (30, false), (100, false)]);
        let before: Vec<i64> = b.iter().map(|p| p.pts).collect();
        trim_buffer(&mut b, 30, 0); // cutoff = 70, no keyframe >= 70
        let after: Vec<i64> = b.iter().map(|p| p.pts).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn trim_buffer_noop_when_first_packet_already_satisfies() {
        // Front is the keyframe >= cutoff → drop_before stays 0 → no drain.
        let mut b = buf([(70, true), (80, false), (90, true), (100, false)]);
        let before: Vec<i64> = b.iter().map(|p| p.pts).collect();
        trim_buffer(&mut b, 30, 0); // cutoff = 70
        let after: Vec<i64> = b.iter().map(|p| p.pts).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn trim_buffer_byte_cap_drops_oldest_when_primary_refuses() {
        // No keyframe inside the duration window → primary trim does nothing.
        // 4 packets × 100 bytes = 400 total; cap=200 must shrink to ≤ 200.
        let mut b: VecDeque<VideoPacket> = [(10i64, true), (20, false), (30, false), (100, false)]
            .into_iter()
            .map(|(p, k)| vp_sized(p, k, 100))
            .collect();
        trim_buffer(&mut b, 30, 200);
        let total: usize = b.iter().map(|p| p.data.len()).sum();
        assert!(total <= 200, "buffer exceeded byte cap: total={}", total);
        // At least the latest packet survives.
        assert!(!b.is_empty());
        assert_eq!(b.back().unwrap().pts, 100);
    }

    #[test]
    fn trim_buffer_byte_cap_preserves_at_least_one_packet() {
        // Cap smaller than any single packet — must not empty the buffer.
        let mut b: VecDeque<VideoPacket> = [(10i64, true), (20, false)]
            .into_iter()
            .map(|(p, k)| vp_sized(p, k, 100))
            .collect();
        trim_buffer(&mut b, 30, 50);
        assert_eq!(b.len(), 1);
        assert_eq!(b.back().unwrap().pts, 20);
    }
}
