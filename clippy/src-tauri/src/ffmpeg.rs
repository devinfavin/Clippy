//! Unified ffmpeg sidecar runner.
//!
//! One spawn/progress/stderr/termination loop, replacing the ~7 hand-rolled
//! copies that used to live across `export.rs` and `proxy.rs`. Callers build
//! the arg vector (unchanged from before) and supply an `on_progress`
//! callback; the runner owns the `-progress pipe:1` parsing, stderr capture,
//! and diag logging — including the full-stderr failure log that the old
//! `export.rs` copy had but never reached (a dead early-return; finding F2).

use std::sync::Mutex;

use tauri::AppHandle;
use tauri_plugin_shell::process::{CommandChild, CommandEvent};
use tauri_plugin_shell::ShellExt;

use crate::diag::diag;
use crate::helpers::{basename, trunc};

// ---- Running jobs, and stopping the ones nobody wants any more ----

/// What a sidecar run is for, which decides what stops it early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum JobKind {
    /// Part of the export in progress. The Cancel button stops it.
    Export,
    /// Background work on a source file: its proxy, extracted tracks,
    /// waveforms, keyframe table. Opening another file stops it — on a long
    /// recording these read the whole file, and used to keep doing so next
    /// to the new file's own jobs.
    Source(String),
}

/// The error of a run that was stopped on purpose. Callers pass it up
/// unchanged; nothing should retry, fall back or report it as a failure.
pub(crate) const CANCELLED: &str = "cancelled";

pub(crate) fn is_cancelled(err: &str) -> bool {
    err == CANCELLED
}

struct Job<C> {
    id: u64,
    kind: JobKind,
    /// Taken when the job is killed.
    child: Option<C>,
    killed: bool,
}

/// The sidecars running now. Generic over the process handle so the rules
/// can be tested without spawning anything.
struct Jobs<C> {
    next_id: u64,
    running: Vec<Job<C>>,
    /// Cancel was pressed; holds until the next export begins, so the steps
    /// of a multi-step export that haven't started yet don't start.
    export_cancelled: bool,
    /// The file open in the editor. `None` before the first is opened.
    active_source: Option<String>,
}

fn same_source(a: &str, b: &str) -> bool {
    let norm = |p: &str| p.replace('/', "\\").to_lowercase();
    norm(a) == norm(b)
}

impl<C> Jobs<C> {
    const fn new() -> Self {
        Jobs {
            next_id: 0,
            running: Vec::new(),
            export_cancelled: false,
            active_source: None,
        }
    }

    fn wanted(&self, kind: &JobKind) -> bool {
        match kind {
            JobKind::Export => !self.export_cancelled,
            JobKind::Source(path) => self
                .active_source
                .as_deref()
                .is_none_or(|active| same_source(active, path)),
        }
    }

    /// Register a job that has just been spawned. If it's already unwanted
    /// (cancel landed between two steps), the handle comes straight back to
    /// be killed.
    fn add(&mut self, kind: JobKind, child: C) -> (u64, Option<C>) {
        let id = self.next_id;
        self.next_id += 1;
        let wanted = self.wanted(&kind);
        let (kept, to_kill) = if wanted {
            (Some(child), None)
        } else {
            (None, Some(child))
        };
        self.running.push(Job {
            id,
            kind,
            child: kept,
            killed: !wanted,
        });
        (id, to_kill)
    }

    /// Mark every running job matching `stop` as killed and hand back the
    /// process handles for the caller to kill, outside the lock.
    fn take_where(&mut self, stop: impl Fn(&JobKind) -> bool) -> Vec<C> {
        let mut out = Vec::new();
        for job in self.running.iter_mut().filter(|j| stop(&j.kind)) {
            job.killed = true;
            out.extend(job.child.take());
        }
        out
    }

    fn cancel_export(&mut self) -> Vec<C> {
        self.export_cancelled = true;
        self.take_where(|k| *k == JobKind::Export)
    }

    fn begin_export(&mut self) {
        self.export_cancelled = false;
    }

    fn set_active_source(&mut self, path: Option<String>) -> Vec<C> {
        self.active_source = path;
        let active = self.active_source.clone();
        self.take_where(|k| match (k, &active) {
            (JobKind::Source(p), Some(a)) => !same_source(a, p),
            _ => false,
        })
    }

    fn was_killed(&self, id: u64) -> bool {
        self.running.iter().any(|j| j.id == id && j.killed)
    }

    fn finish(&mut self, id: u64) {
        self.running.retain(|j| j.id != id);
    }
}

static JOBS: Mutex<Jobs<CommandChild>> = Mutex::new(Jobs::new());

fn kill_all(children: Vec<CommandChild>) -> usize {
    let n = children.len();
    for child in children {
        let _ = child.kill();
    }
    n
}

/// A registered job. Dropping it (the run ended, however it ended) takes
/// the job off the list.
pub(crate) struct JobGuard {
    id: u64,
}

impl JobGuard {
    /// Whether the job was stopped on purpose. Its exit is then a
    /// cancellation, not a failure.
    pub(crate) fn killed(&self) -> bool {
        JOBS.lock().unwrap().was_killed(self.id)
    }
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        JOBS.lock().unwrap().finish(self.id);
    }
}

/// Put a freshly spawned sidecar on the list, so it can be stopped. Every
/// long-running spawn goes through here; hold the guard until the process
/// has exited.
pub(crate) fn track(kind: JobKind, child: CommandChild) -> JobGuard {
    let (id, to_kill) = JOBS.lock().unwrap().add(kind, child);
    if let Some(child) = to_kill {
        let _ = child.kill();
    }
    JobGuard { id }
}

/// Called as each export command starts: a Cancel from the last export no
/// longer applies.
pub(crate) fn begin_export() {
    JOBS.lock().unwrap().begin_export();
}

/// The Cancel button on the export progress strip. Stops the running ffmpeg
/// and keeps any later step of the same export from starting. The export
/// command itself returns [`CANCELLED`] and cleans up after itself.
#[tauri::command]
pub async fn export_cancel(app: AppHandle) {
    let children = JOBS.lock().unwrap().cancel_export();
    let n = kill_all(children);
    diag(
        &app,
        format!("[export] cancel requested · {n} process(es) stopped"),
    );
}

/// The renderer says which file the editor has open (`None`: none). Jobs
/// still running for any other file are stopped.
#[tauri::command]
pub async fn set_active_source(app: AppHandle, path: Option<String>) {
    let children = JOBS.lock().unwrap().set_active_source(path);
    let n = kill_all(children);
    if n > 0 {
        diag(
            &app,
            format!("[open] stopped {n} background job(s) for the previous file"),
        );
    }
}

/// Run a sidecar (`ffmpeg` or `ffprobe`) to completion with no progress
/// reporting, returning its stdout. `Err` is its stderr, or [`CANCELLED`].
/// Stdout is read in line mode: for text output only.
pub(crate) async fn run_collect(
    app: &AppHandle,
    program: &str,
    kind: JobKind,
    args: Vec<String>,
) -> Result<String, String> {
    let sidecar = app.shell().sidecar(program).map_err(|e| e.to_string())?;
    let (mut rx, child) = sidecar.args(args).spawn().map_err(|e| e.to_string())?;
    let job = track(kind, child);
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut ok = false;
    while let Some(event) = rx.recv().await {
        match event {
            CommandEvent::Stdout(b) => {
                stdout.push_str(&String::from_utf8_lossy(&b));
                stdout.push('\n');
            }
            CommandEvent::Stderr(b) => stderr.push_str(&String::from_utf8_lossy(&b)),
            CommandEvent::Terminated(payload) => {
                ok = payload.code == Some(0);
                break;
            }
            _ => {}
        }
    }
    if job.killed() {
        return Err(CANCELLED.into());
    }
    if ok {
        Ok(stdout)
    } else {
        Err(stderr)
    }
}

/// One-liner summary of an ffmpeg invocation for diag entries: output
/// basename (never the full path — privacy), codec/bitrate flags, and whether
/// a `-filter_complex` graph was used (+ its size). Used in START/OK/FAILED
/// log lines so a support report shows *what was attempted*.
pub(crate) fn summarize_ffmpeg_invocation(args: &[String]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(last) = args.last() {
        parts.push(format!("out={}", basename(last)));
    }
    let mut i = 0;
    while i + 1 < args.len() {
        match args[i].as_str() {
            "-c:v" | "-c:a" | "-b:v" | "-b:a" | "-preset" | "-crf" | "-f" | "-pix_fmt" => {
                let key = args[i].trim_start_matches('-');
                parts.push(format!("{key}={}", args[i + 1]));
                i += 2;
            }
            "-vn" => {
                parts.push("audio-only".into());
                i += 1;
            }
            "-filter_complex" => {
                parts.push(format!("filter_complex({}B)", args[i + 1].len()));
                i += 2;
            }
            _ => i += 1,
        }
    }
    if parts.is_empty() {
        "ffmpeg".into()
    } else {
        parts.join(" ")
    }
}

/// Spawn `ffmpeg` (the bundled sidecar) with `args`, driving it to completion.
///
/// * Parses `out_time_us=` lines (present only when the caller passed
///   `-progress pipe:1`) and invokes `on_progress(fraction_0_to_1,
///   elapsed_secs)` at ~150 ms cadence, then once more with `1.0` on success.
///   Sites that don't want progress pass `|_, _| {}`.
/// * Captures stderr; on a non-zero exit, logs the full stderr (per line,
///   truncated) to the diag log under `[{label}]` and returns it in the `Err`.
/// * `label` prefixes the diag lines ("export", "concat", "cut", "proxy",
///   "remux", …) so a copied log says which stage ran.
/// * `total_secs` is the expected output duration, used only for the progress
///   fraction; pass `0.0` to disable the fraction (callback still fires `1.0`
///   on success).
/// * `kind` says what can stop the run early; a stopped run returns
///   [`CANCELLED`].
pub(crate) async fn run_ffmpeg(
    app: &AppHandle,
    kind: JobKind,
    label: &str,
    args: Vec<String>,
    total_secs: f64,
    mut on_progress: impl FnMut(f64, f64) + Send,
) -> Result<(), String> {
    let summary = summarize_ffmpeg_invocation(&args);
    diag(
        app,
        format!("[{label}] START · {summary} · {total_secs:.2}s"),
    );

    let sidecar = match app.shell().sidecar("ffmpeg") {
        Ok(s) => s,
        Err(e) => {
            diag(
                app,
                format!("[{label}] FAILED · {summary} · sidecar lookup: {e}"),
            );
            return Err(e.to_string());
        }
    };
    let (mut rx, child) = match sidecar.args(args).spawn() {
        Ok(t) => t,
        Err(e) => {
            diag(app, format!("[{label}] FAILED · {summary} · spawn: {e}"));
            return Err(e.to_string());
        }
    };
    let job = track(kind, child);

    let start = std::time::Instant::now();
    let mut last_emit = std::time::Instant::now();
    let total_us = total_secs * 1_000_000.0;
    let mut latest_us: f64 = 0.0;
    let mut stderr_buf = String::new();

    while let Some(event) = rx.recv().await {
        match event {
            CommandEvent::Stdout(line_bytes) => {
                let line = String::from_utf8_lossy(&line_bytes);
                for part in line.split('\n') {
                    if let Some(rest) = part.trim().strip_prefix("out_time_us=") {
                        if let Ok(us) = rest.parse::<f64>() {
                            // Encoder pipelining can report timestamps out of
                            // order; clamp to monotonic so the % doesn't bounce.
                            if us > latest_us {
                                latest_us = us;
                            }
                        }
                    }
                }
                if last_emit.elapsed().as_millis() >= 150 {
                    let frac = if total_us > 0.0 {
                        (latest_us / total_us).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    on_progress(frac, start.elapsed().as_secs_f64());
                    last_emit = std::time::Instant::now();
                }
            }
            CommandEvent::Stderr(line_bytes) => {
                stderr_buf.push_str(&String::from_utf8_lossy(&line_bytes));
            }
            CommandEvent::Terminated(payload) => {
                let elapsed = start.elapsed().as_secs_f64();
                if job.killed() {
                    diag(
                        app,
                        format!("[{label}] CANCELLED · {summary} · after {elapsed:.2}s"),
                    );
                    return Err(CANCELLED.into());
                }
                if payload.code != Some(0) {
                    // F2: this detailed failure log now actually runs — the old
                    // export.rs copy guarded it behind an earlier `return Err`,
                    // so export failures never logged their stderr chain.
                    diag(
                        app,
                        format!(
                            "[{label}] FAILED · {summary} · exit={:?} after {elapsed:.2}s · stderr:\n{}",
                            payload.code,
                            stderr_buf
                                .lines()
                                .map(|l| format!("    {}", trunc(l, 240)))
                                .collect::<Vec<_>>()
                                .join("\n"),
                        ),
                    );
                    return Err(format!(
                        "ffmpeg exited with code {:?}: {}",
                        payload.code, stderr_buf
                    ));
                }
                if stderr_buf.trim().is_empty() {
                    diag(app, format!("[{label}] OK · {summary} · {elapsed:.2}s"));
                } else {
                    diag(
                        app,
                        format!(
                            "[{label}] OK · {summary} · {elapsed:.2}s · stderr notes:\n{}",
                            stderr_buf
                                .lines()
                                .take(8)
                                .map(|l| format!("    {}", trunc(l, 240)))
                                .collect::<Vec<_>>()
                                .join("\n"),
                        ),
                    );
                }
                on_progress(1.0, elapsed);
                break;
            }
            _ => {}
        }
    }
    if job.killed() {
        return Err(CANCELLED.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A stand-in process handle: its number.
    type TestJobs = Jobs<u32>;

    fn source(p: &str) -> JobKind {
        JobKind::Source(p.into())
    }

    #[test]
    fn cancel_stops_the_running_export_and_the_steps_still_to_come() {
        let mut jobs = TestJobs::new();
        let (cut, kill) = jobs.add(JobKind::Export, 1);
        assert!(kill.is_none());
        let (_, kill) = jobs.add(source("a.mp4"), 2);
        assert!(kill.is_none());

        assert_eq!(jobs.cancel_export(), [1], "only the export's process");
        assert!(jobs.was_killed(cut));
        jobs.finish(cut);

        // The stitched export's next cut spawns before it knows: it must
        // not run.
        let (next, kill) = jobs.add(JobKind::Export, 3);
        assert_eq!(kill, Some(3));
        assert!(jobs.was_killed(next));

        // A new export is not cancelled by the last one's Cancel.
        jobs.begin_export();
        let (fresh, kill) = jobs.add(JobKind::Export, 4);
        assert!(kill.is_none());
        assert!(!jobs.was_killed(fresh));
    }

    #[test]
    fn opening_another_file_stops_the_old_files_jobs_only() {
        let mut jobs = TestJobs::new();
        // Before any file is active, nothing is unwanted.
        assert!(jobs.wanted(&source("a.mp4")));
        assert!(jobs
            .set_active_source(Some("C:\\clips\\a.mp4".into()))
            .is_empty());
        let (wave_a, _) = jobs.add(source("C:\\clips\\a.mp4"), 1);
        let (_, _) = jobs.add(JobKind::Export, 2);

        assert_eq!(jobs.set_active_source(Some("C:\\clips\\b.mp4".into())), [1]);
        assert!(jobs.was_killed(wave_a));
        // A straggler for the old file (the per-track fallback) dies on arrival.
        let (_, kill) = jobs.add(source("C:\\clips\\a.mp4"), 3);
        assert_eq!(kill, Some(3));
        // The new file's own jobs run, however its path is spelled.
        let (_, kill) = jobs.add(source("c:/clips/B.mp4"), 4);
        assert!(kill.is_none());
        // Closing the file (no active source) stops nothing.
        assert!(jobs.set_active_source(None).is_empty());
    }

    #[test]
    fn a_finished_job_is_forgotten() {
        let mut jobs = TestJobs::new();
        let (id, _) = jobs.add(JobKind::Export, 1);
        jobs.finish(id);
        assert!(jobs.cancel_export().is_empty());
        assert!(!jobs.was_killed(id));
    }
}
