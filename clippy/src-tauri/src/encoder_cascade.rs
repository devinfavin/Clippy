//! Which H.264 encoder a re-encode uses: the GPU's when it works, libx264
//! when it doesn't.

use std::sync::Mutex;
use tauri::AppHandle;
use tauri_plugin_shell::ShellExt;

/// Hardware encoders ffmpeg may have been built with, best first.
const HARDWARE: [&str; 3] = ["h264_nvenc", "h264_amf", "h264_qsv"];
const SOFTWARE: &str = "libx264";

/// How many jobs in a row a hardware encoder that has worked before may
/// fail before it's left out for the rest of the session.
const PROVEN_STRIKES: u32 = 2;

/// What this session has learned about the hardware encoders.
#[derive(Default)]
struct Health {
    /// The hardware encoders in this ffmpeg build. `None` until first asked.
    built_in: Option<Vec<&'static str>>,
    /// Per encoder: has it finished a job, and how many jobs in a row has
    /// it failed that another encoder then finished.
    record: Vec<(&'static str, Record)>,
    /// The hardware encoder that last finished a job; tried first.
    preferred: Option<&'static str>,
}

#[derive(Default, Clone, Copy)]
struct Record {
    proven: bool,
    strikes: u32,
}

impl Health {
    fn record(&mut self, enc: &'static str) -> &mut Record {
        if let Some(i) = self.record.iter().position(|(e, _)| *e == enc) {
            return &mut self.record[i].1;
        }
        self.record.push((enc, Record::default()));
        &mut self.record.last_mut().unwrap().1
    }

    /// Being in the ffmpeg build says nothing about the machine (the bundled
    /// build has all three), so an encoder that has never worked is dropped
    /// on its first failure. One that has worked gets the benefit of the
    /// doubt: a busy GPU or a driver hiccup fails one job, not every job.
    fn usable(&self, enc: &str) -> bool {
        match self.record.iter().find(|(e, _)| *e == enc) {
            None => true,
            Some((_, r)) if r.proven => r.strikes < PROVEN_STRIKES,
            Some((_, r)) => r.strikes == 0,
        }
    }

    /// Encoders to try, in order: usable hardware (the last one that worked
    /// first), then software, which is always there.
    fn chain(&self) -> Vec<&'static str> {
        let built_in = self.built_in.as_deref().unwrap_or(&[]);
        let mut chain: Vec<&'static str> = Vec::new();
        if let Some(p) = self.preferred {
            if built_in.contains(&p) && self.usable(p) {
                chain.push(p);
            }
        }
        for enc in built_in {
            if !chain.contains(enc) && self.usable(enc) {
                chain.push(enc);
            }
        }
        chain.push(SOFTWARE);
        chain
    }

    /// A job finished on `winner` after `failed` were tried on it first.
    /// Only now do those failures count: the same job working elsewhere is
    /// what shows the encoder, not the job, was the problem.
    fn settle(&mut self, winner: &'static str, failed: &[&'static str]) {
        for f in failed {
            self.record(f).strikes += 1;
        }
        if winner != SOFTWARE {
            *self.record(winner) = Record {
                proven: true,
                strikes: 0,
            };
            self.preferred = Some(winner);
        }
    }
}

static HEALTH: Mutex<Health> = Mutex::new(Health {
    built_in: None,
    record: Vec::new(),
    preferred: None,
});

/// The hardware encoders in the bundled ffmpeg, asked once per session.
async fn detect_built_in(app: &AppHandle) -> Vec<&'static str> {
    let mut found: Vec<&'static str> = Vec::new();
    if let Ok(sidecar) = app.shell().sidecar("ffmpeg") {
        if let Ok(out) = sidecar.args(["-hide_banner", "-encoders"]).output().await {
            if out.status.success() {
                let s = String::from_utf8_lossy(&out.stdout);
                found.extend(HARDWARE.iter().filter(|enc| s.contains(**enc)));
            }
        }
    }
    found
}

/// A failure no other encoder would fix: the job's input or output is the
/// problem. Trying the rest of the chain only makes the user wait for the
/// same error again (a full disk fails every encoder, slowly).
fn job_is_at_fault(err: &str) -> bool {
    // Stopped on purpose: the last thing wanted is the next encoder.
    if crate::ffmpeg::is_cancelled(err) {
        return true;
    }
    [
        "No such file or directory",
        "No space left on device",
        "Permission denied",
        "Invalid data found when processing input",
        "matches no streams",
    ]
    .iter()
    .any(|p| err.contains(p))
}

/// One re-encode job's walk down the encoder chain:
///
/// ```ignore
/// let mut cascade = Cascade::start(app).await;
/// while let Some(enc) = cascade.next() {
///     match run(enc).await {
///         Ok(()) => { cascade.succeeded(app, enc); return Ok(()); }
///         Err(e) => cascade.failed(enc, e),
///     }
/// }
/// Err(cascade.into_error())
/// ```
pub(crate) struct Cascade {
    chain: Vec<&'static str>,
    at: usize,
    failed: Vec<&'static str>,
    last_err: Option<String>,
    stopped: bool,
}

impl Cascade {
    pub(crate) async fn start(app: &AppHandle) -> Cascade {
        let known = HEALTH.lock().unwrap().built_in.is_some();
        if !known {
            let found = detect_built_in(app).await;
            HEALTH.lock().unwrap().built_in.get_or_insert(found);
        }
        Cascade::over(HEALTH.lock().unwrap().chain())
    }

    fn over(chain: Vec<&'static str>) -> Cascade {
        Cascade {
            chain,
            at: 0,
            failed: Vec::new(),
            last_err: None,
            stopped: false,
        }
    }

    /// A walk over just `enc` — for a job that has already decided.
    pub(crate) fn only(enc: &'static str) -> Cascade {
        Cascade::over(vec![enc])
    }

    /// Whether the encoder `next` last returned is the end of the chain.
    pub(crate) fn on_last(&self) -> bool {
        self.at >= self.chain.len()
    }

    /// The encoder ran fine but its output won't do for this job (too big
    /// for a size target). Move on without holding it against the encoder.
    pub(crate) fn rejected(&mut self, why: String) {
        self.last_err = Some(why);
    }

    /// The next encoder to try; `None` once the job should give up.
    pub(crate) fn next(&mut self) -> Option<&'static str> {
        if self.stopped {
            return None;
        }
        let enc = self.chain.get(self.at).copied();
        self.at += 1;
        enc
    }

    pub(crate) fn succeeded(&self, app: &AppHandle, enc: &'static str) {
        let (before, after) = {
            let mut health = HEALTH.lock().unwrap();
            let before = health.chain();
            health.settle(enc, &self.failed);
            (before, health.chain())
        };
        if !self.failed.is_empty() || before != after {
            crate::diag::diag(
                app,
                format!(
                    "[encoder] {enc} finished the job (failed first: {}) · next job tries: {}",
                    if self.failed.is_empty() {
                        "none".into()
                    } else {
                        self.failed.join(", ")
                    },
                    after.join(", ")
                ),
            );
        }
    }

    pub(crate) fn failed(&mut self, enc: &'static str, err: String) {
        if job_is_at_fault(&err) {
            self.stopped = true;
        } else {
            self.failed.push(enc);
        }
        self.last_err = Some(err);
    }

    /// The last failure. If every encoder failed, software included, none
    /// of them is blamed: the job was the common factor.
    pub(crate) fn into_error(self) -> String {
        self.last_err
            .unwrap_or_else(|| "no encoders available".into())
    }
}

/// Audio bitrate (in bps) of each audio stream in a size-targeted export.
/// The export always encodes its audio at this rate, and the size budget
/// reserves it per stream — see [`target_video_bitrate_bps`].
pub(crate) const SIZED_AUDIO_BPS: u64 = 96_000;

/// Encoder args for a fixed-bitrate (CBR-ish) re-encode targeting a specific
/// video kbps, used by the Discord-size export path.
pub(crate) fn encoder_args_sized(encoder: &str, video_kbps: u64) -> Vec<String> {
    let bv = format!("{}k", video_kbps);
    let maxrate = format!("{}k", video_kbps);
    let bufsize = format!("{}k", video_kbps * 2);
    match encoder {
        "h264_nvenc" => vec![
            "-c:v".into(),
            "h264_nvenc".into(),
            "-preset".into(),
            "p4".into(),
            "-tune".into(),
            "ll".into(),
            "-rc".into(),
            "cbr".into(),
            "-b:v".into(),
            bv,
            "-maxrate".into(),
            maxrate,
            "-bufsize".into(),
            bufsize,
        ],
        "h264_amf" => vec![
            "-c:v".into(),
            "h264_amf".into(),
            "-quality".into(),
            "speed".into(),
            "-rc".into(),
            "cbr".into(),
            "-b:v".into(),
            bv,
            "-maxrate".into(),
            maxrate,
            "-bufsize".into(),
            bufsize,
        ],
        "h264_qsv" => vec![
            "-c:v".into(),
            "h264_qsv".into(),
            "-preset".into(),
            "veryfast".into(),
            "-b:v".into(),
            bv,
            "-maxrate".into(),
            maxrate,
            "-bufsize".into(),
            bufsize,
        ],
        _ => vec![
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "veryfast".into(),
            "-b:v".into(),
            bv,
            "-maxrate".into(),
            maxrate,
            "-bufsize".into(),
            bufsize,
        ],
    }
}

/// Compute the video bitrate (bps) that should hit a target size in MB for a
/// given clip duration, leaving a small safety margin and reserving
/// `audio_bps` — the total across the output's audio streams — for audio.
/// Floors at 200 kbps to avoid outputs that look like a smear.
pub(crate) fn target_video_bitrate_bps(target_mb: f64, duration_secs: f64, audio_bps: u64) -> u64 {
    if duration_secs <= 0.0 {
        return 200_000;
    }
    let safety = 0.95_f64;
    let target_bytes = target_mb * 1024.0 * 1024.0 * safety;
    let audio_bytes = (audio_bps as f64) / 8.0 * duration_secs;
    let video_bytes = (target_bytes - audio_bytes).max(25_000.0);
    let bps = (video_bytes * 8.0 / duration_secs) as u64;
    bps.max(200_000)
}

pub(crate) fn encoder_args(encoder: &str) -> Vec<&'static str> {
    match encoder {
        "h264_nvenc" => vec![
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p4",
            "-tune",
            "ll",
            "-rc",
            "vbr",
            "-cq",
            "28",
            "-b:v",
            "0",
        ],
        "h264_amf" => vec![
            "-c:v", "h264_amf", "-quality", "speed", "-rc", "cqp", "-qp_i", "28", "-qp_p", "28",
        ],
        "h264_qsv" => vec![
            "-c:v",
            "h264_qsv",
            "-preset",
            "veryfast",
            "-global_quality",
            "28",
        ],
        _ => vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", "28"],
    }
}

/// High-quality re-encode (visually lossless-ish). Used for crop+no-limit
/// exports where the user expects the cropped output to look the same as the
/// original frame. CQ/CRF ~20 is the conventional "indistinguishable from
/// source" setting at typical screen-recording bitrates.
pub(crate) fn encoder_args_high_quality(encoder: &str) -> Vec<&'static str> {
    match encoder {
        "h264_nvenc" => vec![
            "-c:v",
            "h264_nvenc",
            "-preset",
            "p5",
            "-rc",
            "vbr",
            "-cq",
            "20",
            "-b:v",
            "0",
        ],
        "h264_amf" => vec![
            "-c:v", "h264_amf", "-quality", "balanced", "-rc", "cqp", "-qp_i", "20", "-qp_p", "20",
        ],
        "h264_qsv" => vec![
            "-c:v",
            "h264_qsv",
            "-preset",
            "medium",
            "-global_quality",
            "20",
        ],
        _ => vec!["-c:v", "libx264", "-preset", "medium", "-crf", "20"],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health() -> Health {
        Health {
            built_in: Some(HARDWARE.to_vec()),
            ..Health::default()
        }
    }

    #[test]
    fn first_job_tries_hardware_then_software() {
        let h = health();
        assert_eq!(h.chain(), ["h264_nvenc", "h264_amf", "h264_qsv", "libx264"]);
        // An ffmpeg build without hardware encoders still has software.
        assert_eq!(Health::default().chain(), ["libx264"]);
    }

    #[test]
    fn hardware_that_was_never_there_is_dropped_at_once() {
        // An AMD machine: nvenc is in the build but can't open.
        let mut h = health();
        h.settle("h264_amf", &["h264_nvenc"]);
        assert_eq!(h.chain(), ["h264_amf", "h264_qsv", "libx264"]);
    }

    #[test]
    fn one_bad_job_does_not_demote_a_proven_encoder() {
        let mut h = health();
        h.settle("h264_amf", &["h264_nvenc"]);
        // amf fails once (GPU busy), qsv was never there, software finishes.
        h.settle("libx264", &["h264_amf", "h264_qsv"]);
        assert_eq!(
            h.chain(),
            ["h264_amf", "libx264"],
            "the next export still tries the GPU"
        );
        // It works again: the strike is forgotten.
        h.settle("h264_amf", &[]);
        h.settle("libx264", &["h264_amf"]);
        assert_eq!(h.chain(), ["h264_amf", "libx264"]);
        // Two jobs in a row is a pattern.
        h.settle("libx264", &["h264_amf"]);
        assert_eq!(h.chain(), ["libx264"]);
    }

    #[test]
    fn a_job_that_fails_everywhere_blames_no_encoder() {
        let mut c = Cascade::over(vec!["h264_amf", "libx264"]);
        assert_eq!(c.next(), Some("h264_amf"));
        c.failed("h264_amf", "Error while filtering".into());
        assert_eq!(c.next(), Some("libx264"));
        c.failed("libx264", "Error while filtering".into());
        assert_eq!(c.next(), None);
        // Nothing was settled: `succeeded` is the only thing that records.
        assert_eq!(c.into_error(), "Error while filtering");
    }

    #[test]
    fn a_rejected_result_moves_on_without_blaming_the_encoder() {
        let mut c = Cascade::over(vec!["h264_amf", "libx264"]);
        assert_eq!(c.next(), Some("h264_amf"));
        assert!(!c.on_last());
        c.rejected("over the size target".into());
        assert_eq!(c.next(), Some("libx264"));
        assert!(c.on_last(), "software is the last resort");
        assert!(c.failed.is_empty(), "amf did nothing wrong");
        assert!(Cascade::only("libx264").chain == ["libx264"]);
    }

    #[test]
    fn a_failure_no_encoder_can_fix_ends_the_cascade() {
        for err in [
            crate::ffmpeg::CANCELLED,
            "out.mp4: No space left on device",
            "in.mp4: No such file or directory",
            "out.mp4: Permission denied",
        ] {
            let mut c = Cascade::over(vec!["h264_amf", "libx264"]);
            assert_eq!(c.next(), Some("h264_amf"));
            c.failed("h264_amf", err.into());
            assert_eq!(c.next(), None, "{err}");
            assert!(c.failed.is_empty(), "the encoder isn't blamed: {err}");
        }
    }

    #[test]
    fn size_budget_reserves_every_audio_stream() {
        // 10 MB over 60 s: 95% of the bytes, less the audio, is the video's.
        let total_bps = (10.0 * 1024.0 * 1024.0 * 0.95 * 8.0 / 60.0) as u64;
        let one = target_video_bitrate_bps(10.0, 60.0, SIZED_AUDIO_BPS);
        let three = target_video_bitrate_bps(10.0, 60.0, 3 * SIZED_AUDIO_BPS);
        let none = target_video_bitrate_bps(10.0, 60.0, 0);
        assert!(one.abs_diff(total_bps - 96_000) < 10, "{one}");
        assert!(three.abs_diff(total_bps - 288_000) < 10, "{three}");
        assert!(none.abs_diff(total_bps) < 10, "{none}");
        // Video + audio never exceeds the budget.
        assert!(three + 3 * SIZED_AUDIO_BPS <= total_bps);
    }
}
