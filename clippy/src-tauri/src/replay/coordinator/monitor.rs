use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use crate::replay::capture;
use crate::replay::worker::{CaptureTarget, WorkerHandle};
use crate::replay::{ReplaySettings, ReplayStatus};

use super::{CoordEvent, Kept, SaveSnapshot, WorkerPerfRow};

/// A worker that ran at least this long was working: its end is a fresh
/// event, not another failed attempt.
const HEALTHY_RUN: std::time::Duration = std::time::Duration::from_secs(60);
/// Failed starts and short-lived workers in a row before giving up.
const MAX_FAILED_ATTEMPTS: u32 = 5;

/// When to bring the monitor worker back, and when to stop trying.
///
/// The worker ends by itself when the display changes resolution, when a
/// game takes it over, or when capture dies. That used to end the whole
/// session without a word: the buffer was simply off the next time a save
/// was wanted. A display that is really gone fails every attempt, and that
/// is what the limit is for.
#[derive(Debug, Default)]
struct Respawn {
    failed_in_a_row: u32,
}

impl Respawn {
    /// A running worker ended after `lived`. Whether to start another.
    fn worker_ended(&mut self, lived: std::time::Duration) -> bool {
        if lived >= HEALTHY_RUN {
            self.failed_in_a_row = 0;
            return true;
        }
        self.start_failed()
    }

    /// A start failed. Whether to try again.
    fn start_failed(&mut self) -> bool {
        self.failed_in_a_row += 1;
        self.failed_in_a_row < MAX_FAILED_ATTEMPTS
    }

    /// How long to wait before the next attempt: longer after each failure.
    fn delay(&self) -> std::time::Duration {
        std::time::Duration::from_secs(2 * u64::from(self.failed_in_a_row))
    }
}

/// Full-screen mode: one worker on the given HMONITOR, no focus tracking,
/// no allowlist. Captures continuously until Stop.
pub(super) fn run_monitor(
    settings: ReplaySettings,
    hmon: isize,
    cmd_rx: mpsc::Receiver<CoordEvent>,
    status: Arc<Mutex<ReplayStatus>>,
    app: tauri::AppHandle,
) {
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Duration;

    crate::diag(
        &app,
        format!(
            "[replay] coordinator (monitor) started · hmon={hmon:#x} duration={}s bitrate={}kbps",
            settings.duration_secs, settings.video_bitrate_kbps
        ),
    );

    let start_worker =
        || WorkerHandle::start(CaptureTarget::Monitor(hmon), settings.clone(), app.clone());
    let give_up = |why: String| {
        use tauri::Emitter;
        let _ = app.emit(
            "replay://spawn-failed",
            crate::replay::SpawnFailedPayload {
                id: crate::replay::unix_nanos(),
                window_title: String::new(),
                kind: "encoder_init".into(),
                msg: why,
            },
        );
        if let Ok(mut s) = status.lock() {
            *s = ReplayStatus::Idle;
        }
    };

    let mut worker = match start_worker() {
        Ok(w) => Some(w),
        Err(e) => {
            crate::diag(&app, format!("[replay] monitor worker spawn FAILED: {e}"));
            give_up(e);
            return;
        }
    };
    let mut started_at = std::time::Instant::now();
    let mut respawn = Respawn::default();
    // While there is no worker: when to try starting one.
    let mut retry_at: Option<std::time::Instant> = None;
    // What a worker that ended had buffered, saveable until the next one
    // is up (see `Kept`).
    let mut kept: Kept<SaveSnapshot> = Kept::new();

    // Friendly label for the snapshot result. Looks up the monitor in the
    // current display list; falls back to a generic label if not found.
    let label = capture::list_monitors()
        .into_iter()
        .find(|m| m.hmonitor == format!("{}", hmon))
        .map(|m| m.label)
        .unwrap_or_else(|| "Display".to_string());

    loop {
        let event = cmd_rx.recv_timeout(Duration::from_millis(250));
        match event {
            Ok(CoordEvent::Stop) => break,
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
            Ok(CoordEvent::Focus(_)) => {} // ignored in monitor mode
            Ok(CoordEvent::Snapshot(reply)) => {
                let result = match &worker {
                    Some(worker) => worker.snapshot().map(|s| SaveSnapshot {
                        packets: s.video,
                        audio_tracks: s.audio_tracks,
                        fps: worker.fps,
                        window_title: label.clone(),
                        encoder_name: worker.encoder_name.clone(),
                        width: worker.enc_width,
                        height: worker.enc_height,
                    }),
                    None => kept.get().cloned().ok_or_else(|| {
                        "display capture is restarting — try again in a moment".to_string()
                    }),
                };
                let _ = reply.send(result);
            }
            Ok(CoordEvent::PerfSnapshot(reply)) => {
                let rows = worker
                    .iter()
                    .map(|worker| WorkerPerfRow {
                        label: label.clone(),
                        encoder_name: worker.encoder_name.clone(),
                        enc_width: worker.enc_width,
                        enc_height: worker.enc_height,
                        fps: worker.fps,
                        perf: worker.perf(),
                    })
                    .collect();
                let _ = reply.send(rows);
            }
        }

        let now = std::time::Instant::now();

        // The worker ended by itself (resolution change, capture item closed,
        // a watchdog, a panic): keep what it had and bring it back.
        if worker.as_ref().is_some_and(|w| !w.is_alive()) {
            if let Some(dead) = worker.take() {
                if let Some(last) = dead.take_last_buffer() {
                    kept.keep(
                        SaveSnapshot {
                            packets: last.video,
                            audio_tracks: last.audio_tracks,
                            fps: dead.fps,
                            window_title: label.clone(),
                            encoder_name: dead.encoder_name.clone(),
                            width: dead.enc_width,
                            height: dead.enc_height,
                        },
                        now,
                    );
                }
                if respawn.worker_ended(now.duration_since(started_at)) {
                    crate::diag(
                        &app,
                        "[replay] monitor worker ended — restarting display capture",
                    );
                    retry_at = Some(now + respawn.delay());
                } else {
                    let why = format!(
                        "display capture kept ending right after it started ({MAX_FAILED_ATTEMPTS} times) — the replay buffer has stopped"
                    );
                    crate::diag(&app, format!("[replay] {why}"));
                    give_up(why);
                    break;
                }
            }
        }

        if worker.is_none() && retry_at.is_some_and(|at| now >= at) {
            match start_worker() {
                Ok(w) => {
                    crate::diag(&app, "[replay] display capture restarted");
                    worker = Some(w);
                    started_at = std::time::Instant::now();
                    retry_at = None;
                    // Capturing again: the new buffer is what a save gets.
                    kept.clear();
                }
                Err(e) if respawn.start_failed() => {
                    crate::diag(
                        &app,
                        format!("[replay] display capture restart failed ({e}) — trying again"),
                    );
                    retry_at = Some(std::time::Instant::now() + respawn.delay());
                }
                Err(e) => {
                    let why = format!(
                        "display capture could not be restarted ({e}) — the replay buffer has stopped"
                    );
                    crate::diag(&app, format!("[replay] {why}"));
                    give_up(why);
                    break;
                }
            }
        }
        kept.expire(std::time::Instant::now());

        if let Ok(mut s) = status.lock() {
            *s = worker
                .as_ref()
                .map(|w| w.status())
                .unwrap_or(ReplayStatus::Idle);
        }
    }

    if let Some(worker) = worker {
        let _ = worker.stop();
    }
    if let Ok(mut s) = status.lock() {
        *s = ReplayStatus::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_worker_that_had_been_running_is_always_brought_back() {
        let mut r = Respawn::default();
        for _ in 0..50 {
            assert!(r.worker_ended(Duration::from_secs(3600)));
            assert_eq!(r.delay(), Duration::ZERO);
        }
    }

    #[test]
    fn a_display_that_is_gone_stops_the_attempts() {
        let mut r = Respawn::default();
        // The worker ends, then every start fails.
        assert!(r.worker_ended(Duration::from_secs(600)));
        let tries = (0..10).take_while(|_| r.start_failed()).count();
        assert_eq!(tries as u32, MAX_FAILED_ATTEMPTS - 1);
    }

    #[test]
    fn workers_that_die_at_once_count_as_failures_and_wait_longer_each_time() {
        let mut r = Respawn::default();
        assert!(r.worker_ended(Duration::from_secs(2)));
        assert_eq!(r.delay(), Duration::from_secs(2));
        assert!(r.worker_ended(Duration::from_secs(2)));
        assert_eq!(r.delay(), Duration::from_secs(4));
        // A good run in between clears the count.
        assert!(r.worker_ended(Duration::from_secs(120)));
        assert_eq!(r.delay(), Duration::ZERO);
    }
}
