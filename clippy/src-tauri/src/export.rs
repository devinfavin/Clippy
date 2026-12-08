use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Emitter};

use crate::diag::diag;
use crate::encoder_cascade::{
    encoder_args_high_quality, encoder_args_sized, target_video_bitrate_bps, Cascade,
    SIZED_AUDIO_BPS,
};
use crate::helpers::{basename, escape_concat_path, trunc};

/// Source-pixel crop rectangle. Frontend supplies these in source coordinates;
/// backend just feeds them to the ffmpeg `crop` filter.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Crop {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

impl Crop {
    fn to_filter(self) -> String {
        format!("crop={}:{}:{}:{}", self.w, self.h, self.x, self.y)
    }
}

/// Per-region export descriptor for the concat commands. Each region carries
/// its own optional crop + speed + audio mix, applied in stage 1 (cut).
/// Normalize is a per-export setting handled at the concat level.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct RegionExport {
    in_secs: f64,
    out_secs: f64,
    crop: Option<Crop>,
    speed: Option<f64>,
    /// Per-region audio mix override (track gains). When None, the function-
    /// level track_mix is used as the fallback for this region.
    #[serde(default)]
    mix: Option<Vec<TrackGain>>,
}

impl RegionExport {
    /// Effective duration after speed change. Used for progress + size math.
    fn effective_duration(&self) -> f64 {
        let raw = (self.out_secs - self.in_secs).max(0.0);
        let s = self.speed.unwrap_or(1.0);
        if s <= 0.0 {
            raw
        } else {
            raw / s
        }
    }
}

/// `atempo` only supports 0.5..2.0 per filter instance. Chain multiple to
/// reach the requested speed (0.25 → 0.5,0.5; 4.0 → 2.0,2.0).
fn atempo_chain(speed: f64) -> String {
    if (speed - 1.0).abs() < 1e-6 {
        return "atempo=1.0".to_string();
    }
    let mut s = speed.max(0.0001);
    let mut parts: Vec<String> = Vec::new();
    while s < 0.5 {
        parts.push("atempo=0.5".to_string());
        s *= 2.0;
    }
    while s > 2.0 {
        parts.push("atempo=2.0".to_string());
        s /= 2.0;
    }
    parts.push(format!("atempo={:.4}", s));
    parts.join(",")
}

/// Per-track gain in the user's audio mix. `volume` is a linear multiplier:
/// 0.0 = muted, 1.0 = source level, 2.0 = +6 dB. Exports drop tracks whose
/// effective volume rounds to zero, so muting a track is free.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub struct TrackGain {
    index: u32,
    volume: f64,
}

/// Build the `-vf` chain (crop + speed). Returns "" when there's nothing to do.
fn build_video_filter(crop: Option<Crop>, speed: Option<f64>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(c) = crop {
        parts.push(c.to_filter());
    }
    if let Some(s) = speed {
        if (s - 1.0).abs() > 1e-6 && s > 0.0 {
            parts.push(format!("setpts={:.6}*PTS", 1.0 / s));
        }
    }
    parts.join(",")
}

/// Build the audio post-mix filter chain (currently only speed atempo).
/// Applied AFTER track mixing, so the user's volume sliders drive the input.
fn build_audio_post_mix_filters(speed: Option<f64>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(s) = speed {
        if (s - 1.0).abs() > 1e-6 && s > 0.0 {
            parts.push(atempo_chain(s));
        }
    }
    parts.join(",")
}

/// Result of planning the audio half of an ffmpeg invocation. Carries the
/// filter graph (if any), the `-map` arguments to emit (one per output audio
/// stream), and the codec-selection hints the caller needs to finish the
/// command line.
#[derive(Debug, Clone, PartialEq)]
struct AudioMux {
    /// Filter graph for `-filter_complex`, or `None` for direct stream mapping.
    filter_complex: Option<String>,
    /// `-map` arguments. One per output audio stream. `[aN]` labels reference
    /// `filter_complex` outputs; `0:a:N?` / `0:a?` reference source streams.
    /// Empty when the source has no audio: the output gets none either.
    maps: Vec<String>,
    /// `true` → caller emits `-c:a aac -b:a {bitrate}` (and a per-channel-pair
    /// bitrate scale if it wants). `false` → caller emits `-c:a copy`.
    needs_encode: bool,
    /// `true` → caller appends `-ac 2 -ar 48000` to force stereo 48 kHz on the
    /// output. Only set when folding the source down to a single stream;
    /// preserved-multi-track exports leave source layout/rate intact so
    /// downstream NLEs see the original channel mapping.
    downmix_to_stereo: bool,
}

impl AudioMux {
    /// The same plan with stream-copied audio encoded instead. A plan that
    /// already encodes, or has no audio, is returned as it is.
    ///
    /// For exports that can't take the source's audio as-is: a size target
    /// (source bitrate is whatever the recorder used) and stitched segments
    /// that must match each other. A single mapped track is also folded to
    /// stereo 48 kHz, like every other encoded single stream; `0:a?` (every
    /// track, kept separate) keeps each track's own layout.
    fn encoded(mut self) -> AudioMux {
        if self.needs_encode || self.maps.is_empty() {
            return self;
        }
        self.needs_encode = true;
        self.downmix_to_stereo = !self.maps_every_track();
        self
    }

    /// `0:a?` — the preserve passthrough, one output stream per source track.
    fn maps_every_track(&self) -> bool {
        self.maps.len() == 1 && self.maps[0] == "0:a?"
    }

    /// How many audio streams the output will carry.
    fn stream_count(&self, total_tracks: usize) -> usize {
        if self.maps_every_track() {
            total_tracks
        } else {
            self.maps.len()
        }
    }
}

/// Plan the audio side of an export.
///
/// The governing rule: a **non-default mix always folds to one stereo
/// stream**. Any non-unity volume or muted track routes through the downmix
/// path regardless of the `preserve_multi_track` toggle — preserve only
/// governs default-mix exports.
///
/// - **Downmix (default).** All active source tracks are folded with `amix`
///   into a single AAC stream, then forced to stereo 48 kHz at mux. This is
///   what plays everywhere (Windows Photos, Discord upload, web embeds).
///   When the source already has just one track at unity, the fast path
///   returns a direct `0:a:0?` map with no graph.
///
/// - **Preserve (default mix only).** Every source track lands as its own
///   output stream so downstream NLEs can re-mix. With no post-mix filters
///   this collapses to a pure `-map 0:a? -c:a copy` stream-copy of every
///   source audio stream — zero re-encode, full fidelity, source channel
///   layout preserved. A speed change re-encodes per stream with atempo
///   applied in the graph; tracks still stay separate.
///
/// - **Every track muted.** The output still carries one stereo track, of
///   silence. It's the first source track at zero gain, so it's exactly as
///   long as the cut and follows the same speed change. (It used to be an
///   `anullsrc`, which never ends, and neither did the export.)
///
/// - **No audio in the source** (`total_tracks == 0`). No audio in the
///   output: there is nothing to map, and nothing to time silence against.
///
/// `post_mix_filters` is a comma-joined filter chain (e.g. `"atempo=2.0"`)
/// produced by [`build_audio_post_mix_filters`]; pass `""` when there's
/// nothing to apply after the mix stage.
///
/// `total_tracks` validates indices coming from the frontend.
fn build_audio_filter_complex(
    track_mix: &[TrackGain],
    total_tracks: usize,
    post_mix_filters: &str,
    preserve_multi_track: bool,
) -> AudioMux {
    if total_tracks == 0 {
        return AudioMux {
            filter_complex: None,
            maps: Vec::new(),
            needs_encode: false,
            downmix_to_stereo: false,
        };
    }
    let is_default_mix = track_mix.is_empty()
        || (track_mix.len() == total_tracks
            && track_mix.iter().all(|t| (t.volume - 1.0).abs() < 1e-6));

    // Build the active track list. For a default mix with multiple source
    // tracks, all are active at unity; the explicit mix controls the rest.
    let active: Vec<(usize, f64)> = if is_default_mix {
        (0..total_tracks).map(|i| (i, 1.0)).collect()
    } else {
        track_mix
            .iter()
            .filter(|t| t.volume > 0.001 && (t.index as usize) < total_tracks)
            .map(|t| (t.index as usize, t.volume))
            .collect()
    };

    // Preserve only governs default-mix exports; a non-default mix falls
    // through to the downmix fold below no matter what the toggle says.
    if preserve_multi_track && is_default_mix {
        // True passthrough: every source track stream-copies, no filter graph.
        // `0:a?` maps every audio stream from input 0 (the `?` makes it
        // tolerant of source files with no audio).
        if post_mix_filters.is_empty() {
            return AudioMux {
                filter_complex: None,
                maps: vec!["0:a?".into()],
                needs_encode: false,
                downmix_to_stereo: false,
            };
        }
        // Per-track post filters: every track (all at unity — the mix is
        // default) runs the chain (atempo speed) into its own labeled output.
        // No amix — tracks stay separate streams.
        let mut parts: Vec<String> = Vec::with_capacity(total_tracks);
        let mut maps: Vec<String> = Vec::with_capacity(total_tracks);
        for idx in 0..total_tracks {
            let label = format!("a{}", idx);
            parts.push(format!("[0:a:{}]{}[{}]", idx, post_mix_filters, label));
            maps.push(format!("[{}]", label));
        }
        return AudioMux {
            filter_complex: Some(parts.join(";")),
            maps,
            needs_encode: true,
            downmix_to_stereo: false,
        };
    }

    // === Downmix path (default). Fold everything to one stereo AAC stream. ===

    // Single-stream source with nothing to process → stream-copy. We trust
    // the source format here; multi-track sources go through the amix branch
    // below where we DO force a downmix because 7.1 @ 96 kHz from virtual
    // mixers is the case Windows Photos rejects.
    if is_default_mix && post_mix_filters.is_empty() && total_tracks <= 1 {
        return AudioMux {
            filter_complex: None,
            maps: vec!["0:a:0?".into()],
            needs_encode: false,
            downmix_to_stereo: false,
        };
    }

    let mix_output = if post_mix_filters.is_empty() {
        "[aout]"
    } else {
        "[m]"
    };
    let mut parts: Vec<String> = Vec::new();

    let mix_tag: String = if active.is_empty() {
        // All tracks muted — a silent track, so the output still has audio.
        // Track 0 at zero gain rather than a generated source: it ends when
        // the cut does.
        parts.push(format!("[0:a:0]volume=0{}", mix_output));
        mix_output.to_string()
    } else if active.len() == 1 {
        let (idx, vol) = active[0];
        if (vol - 1.0).abs() < 1e-6 {
            // Unity gain, single active stream. If there's no post-mix work,
            // short-circuit to a direct stream map (returning Some("") +
            // "[aout]" here used to crash ffmpeg with "No filters specified
            // in the graph description" — the [aout] label was never defined).
            if post_mix_filters.is_empty() {
                return AudioMux {
                    filter_complex: None,
                    maps: vec![format!("0:a:{}?", idx)],
                    needs_encode: false,
                    downmix_to_stereo: false,
                };
            }
            format!("[0:a:{}]", idx)
        } else {
            parts.push(format!("[0:a:{}]volume={:.4}{}", idx, vol, mix_output));
            mix_output.to_string()
        }
    } else {
        let mut tags = Vec::new();
        for (idx, vol) in &active {
            let tag = format!("a{}", idx);
            parts.push(format!("[0:a:{}]volume={:.4}[{}]", idx, vol, tag));
            tags.push(format!("[{}]", tag));
        }
        parts.push(format!(
            "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0{}",
            tags.join(""),
            active.len(),
            mix_output
        ));
        mix_output.to_string()
    };

    if !post_mix_filters.is_empty() {
        parts.push(format!("{}{}[aout]", mix_tag, post_mix_filters));
    }

    AudioMux {
        filter_complex: Some(parts.join(";")),
        maps: vec!["[aout]".into()],
        needs_encode: true,
        downmix_to_stereo: true,
    }
}

/// Emit the trailing audio args (codec, bitrate, downmix) consistently for a
/// planned `AudioMux`. Bitrate is per stream when preserving multi-track.
fn push_audio_output_args(args: &mut Vec<String>, mux: &AudioMux, bitrate_kbps: u32) {
    if mux.maps.is_empty() {
        args.push("-an".into());
    } else if mux.needs_encode {
        args.push("-c:a".into());
        args.push("aac".into());
        args.push("-b:a".into());
        args.push(format!("{}k", bitrate_kbps));
        if mux.downmix_to_stereo {
            // Source clips can carry 7.1 @ 96 kHz tracks from virtual mixers
            // (Sonar, Voicemeeter); when amix folds those in, the AAC encoder
            // defaults to the union layout — 7.1 @ 96 kHz @ 160k AAC ≈
            // 20 kbps/channel, which is both objectively bad and gets
            // rejected by Windows Photos (its Media Foundation pipeline plays
            // AAC LC stereo / mono / 5.1 only). Downmix to plain stereo so
            // the export plays in Photos and the bitrate is actually spent
            // on the two channels that matter. ffmpeg inserts the standard
            // ITU downmix coefficients for the 7.1 → stereo conversion.
            args.push("-ac".into());
            args.push("2".into());
            args.push("-ar".into());
            args.push("48000".into());
        }
    } else {
        args.push("-c:a".into());
        args.push("copy".into());
    }
}

/// Push one `-map <m>` arg per audio output stream.
fn push_audio_maps(args: &mut Vec<String>, mux: &AudioMux) {
    for m in &mux.maps {
        args.push("-map".into());
        args.push(m.clone());
    }
}

/// Returns true if any filter in the export forces a video re-encode. Only
/// crop (geometry) and speed (timestamps) qualify; audio mix changes touch
/// only the audio stream.
fn forces_video_reencode(crop: Option<Crop>, speed: Option<f64>) -> bool {
    if crop.is_some() {
        return true;
    }
    if let Some(s) = speed {
        if (s - 1.0).abs() > 1e-6 {
            return true;
        }
    }
    false
}

#[derive(Serialize, Clone, Debug)]
struct ExportProgress {
    progress: f64,
    elapsed_secs: f64,
}

/// What every export command does first: this export is not the one the
/// last Cancel was for, and it must not write over the clip it reads.
fn begin_export(src_path: &str, output_path: &str) -> Result<(), String> {
    crate::ffmpeg::begin_export();
    if same_file(Path::new(src_path), Path::new(output_path)) {
        return Err(
            "That's the clip being exported. Pick a different name or folder for the export."
                .into(),
        );
    }
    Ok(())
}

/// Whether two paths name one file. The destination usually doesn't exist
/// yet, so when it can't be resolved the comparison falls back to resolved
/// folder + file name (Windows: case-insensitive).
fn same_file(a: &Path, b: &Path) -> bool {
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return a == b;
    }
    let split = |p: &Path| {
        let dir = p.parent().and_then(|d| std::fs::canonicalize(d).ok())?;
        let name = p.file_name()?.to_string_lossy().to_lowercase();
        Some((dir, name))
    };
    match (split(a), split(b)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// An export's output while ffmpeg is writing it: `clip.partial.mp4` beside
/// the destination, renamed onto it only when the run succeeds. A failed or
/// cancelled export leaves nothing behind, and a file already at the
/// destination survives until there is something to replace it with.
pub(crate) struct PartialOutput {
    dest: PathBuf,
    partial: PathBuf,
    committed: bool,
}

impl PartialOutput {
    pub(crate) fn new(dest: &str) -> PartialOutput {
        let dest = PathBuf::from(dest);
        // The extension stays last: it's how ffmpeg picks the container.
        let name = match (dest.file_stem(), dest.extension()) {
            (Some(stem), Some(ext)) => format!(
                "{}.partial.{}",
                stem.to_string_lossy(),
                ext.to_string_lossy()
            ),
            _ => format!(
                "{}.partial",
                dest.file_name().unwrap_or_default().to_string_lossy()
            ),
        };
        PartialOutput {
            partial: dest.with_file_name(name),
            dest,
            committed: false,
        }
    }

    pub(crate) fn path(&self) -> String {
        self.partial.to_string_lossy().into_owned()
    }

    pub(crate) fn commit(mut self) -> Result<(), String> {
        std::fs::rename(&self.partial, &self.dest)
            .map_err(|e| format!("Couldn't write {}: {e}", self.dest.display()))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for PartialOutput {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.partial);
        }
    }
}

/// A multi-step export's intermediate files (cut segments, concat lists):
/// removed when the export ends, however it ends.
#[derive(Default)]
struct TempFiles(Vec<PathBuf>);

impl TempFiles {
    /// Register `path` before the step that writes it runs, so a step that
    /// dies halfway is cleaned up too.
    fn add(&mut self, path: PathBuf) -> String {
        let s = path.to_string_lossy().into_owned();
        self.0.push(path);
        s
    }
}

impl Drop for TempFiles {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// Run the ffmpeg step that writes an export's output — the last of
/// `args` — reporting `ExportProgress` on `event_name`. The output is
/// written as a [`PartialOutput`]. The spawn/progress/stderr loop (and the
/// full-stderr failure log, finding F2) live in the shared runner.
async fn run_ffmpeg_with_progress(
    app: &AppHandle,
    args: Vec<String>,
    duration_secs: f64,
    event_name: &str,
) -> Result<(), String> {
    run_sized_with_progress(app, args, duration_secs, event_name, None).await
}

/// [`run_ffmpeg_with_progress`] for a size-targeted export: with `max_bytes`,
/// an output bigger than that is discarded and the run fails with
/// [`OVER_TARGET`].
async fn run_sized_with_progress(
    app: &AppHandle,
    args: Vec<String>,
    duration_secs: f64,
    event_name: &str,
    max_bytes: Option<u64>,
) -> Result<(), String> {
    let app_emit = app.clone();
    let event_name = event_name.to_string();
    run_to_output(
        app,
        "export",
        args,
        duration_secs,
        max_bytes,
        move |progress, elapsed| {
            let _ = app_emit.emit(
                &event_name,
                ExportProgress {
                    progress,
                    elapsed_secs: elapsed,
                },
            );
        },
    )
    .await
}

/// The error of a size-targeted run whose output came out over the target.
/// The bitrate asked for is only a request: on busy footage the GPU
/// encoders overshoot it (h264_amf gave 10.8 Mbps for 2.6 on a 1080p60
/// fractal zoom; libx264 held 2.6). So the size is checked, and an
/// oversized result is redone with the next encoder — software, in the
/// end, which does hold the rate.
const OVER_TARGET: &str = "over the size target";

fn is_over_target(err: &str) -> bool {
    err.starts_with(OVER_TARGET)
}

/// The byte ceiling of a size target.
fn target_bytes(target_size_mb: f64) -> u64 {
    (target_size_mb * 1024.0 * 1024.0) as u64
}

async fn run_to_output(
    app: &AppHandle,
    label: &str,
    mut args: Vec<String>,
    duration_secs: f64,
    max_bytes: Option<u64>,
    on_progress: impl FnMut(f64, f64) + Send,
) -> Result<(), String> {
    let Some(dest) = args.pop() else {
        return Err("no output path".into());
    };
    let out = PartialOutput::new(&dest);
    args.push(out.path());
    crate::ffmpeg::run_ffmpeg(
        app,
        crate::ffmpeg::JobKind::Export,
        label,
        args,
        duration_secs,
        on_progress,
    )
    .await?;
    if let Some(max) = max_bytes {
        let size = std::fs::metadata(&out.partial)
            .map(|m| m.len())
            .unwrap_or(0);
        if size > max {
            diag(
                app,
                format!(
                    "[{label}] {OVER_TARGET} · {:.2} MB against {:.2} MB",
                    size as f64 / 1_048_576.0,
                    max as f64 / 1_048_576.0
                ),
            );
            return Err(format!("{OVER_TARGET}: {size} bytes, limit {max}"));
        }
    }
    out.commit()
}

/// A region's cut failed: say which, unless the export was cancelled.
fn cut_error(region_number: usize, e: String) -> String {
    if crate::ffmpeg::is_cancelled(&e) {
        e
    } else {
        format!("region {region_number} cut failed: {e}")
    }
}

/// Re-encode a single region from src_path to fit within target_size_mb.
/// Cascades through the available hardware encoders and falls back to libx264.
#[tauri::command]
pub async fn export_clip_sized(
    app: AppHandle,
    src_path: String,
    in_secs: f64,
    out_secs: f64,
    output_path: String,
    target_size_mb: f64,
    crop: Option<Crop>,
    speed: Option<f64>,
    preserve_multi_track: Option<bool>,
    track_mix: Option<Vec<TrackGain>>,
    total_audio_tracks: Option<u32>,
) -> Result<(), String> {
    begin_export(&src_path, &output_path)?;
    let duration = (out_secs - in_secs).max(0.0);
    diag(
        &app,
        format!(
            "[export] export_clip_sized invoked · src={} in={:.3} out={:.3} dur={:.3} \
             target_mb={} crop={:?} speed={:?} preserve={:?} tracks_total={:?} mix_entries={}",
            basename(&src_path),
            in_secs,
            out_secs,
            duration,
            target_size_mb,
            crop.is_some(),
            speed,
            preserve_multi_track,
            total_audio_tracks,
            track_mix.as_ref().map(|v| v.len()).unwrap_or(0),
        ),
    );
    if duration < 0.05 {
        diag(
            &app,
            "[export] export_clip_sized REJECTED · selection too short",
        );
        return Err("selection too short".into());
    }
    let preserve_multi_track = preserve_multi_track.unwrap_or(false);
    let mix = track_mix.unwrap_or_default();
    let total_tracks = total_audio_tracks.unwrap_or(1) as usize;
    // Effective output duration drives the bitrate calc — a 4× speed clip is a
    // quarter as long, so the same byte budget gives 4× the per-second bitrate.
    let effective_dur = duration / speed.unwrap_or(1.0).max(0.0001);
    let vf = build_video_filter(crop, speed);
    let post_filters = build_audio_post_mix_filters(speed);
    // Audio is always encoded at the budgeted rate: stream-copied source
    // audio (often 160-320k, times every preserved track) is what used to
    // push these exports past the target.
    let mux = build_audio_filter_complex(&mix, total_tracks, &post_filters, preserve_multi_track)
        .encoded();
    let audio_bps = SIZED_AUDIO_BPS * mux.stream_count(total_tracks) as u64;
    let video_bps = target_video_bitrate_bps(target_size_mb, effective_dur, audio_bps);
    let video_kbps = video_bps / 1000;

    let mut cascade = Cascade::start(&app).await;
    while let Some(enc) = cascade.next() {
        let mut args: Vec<String> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            "-ss".into(),
            format!("{:.6}", in_secs),
            "-to".into(),
            format!("{:.6}", out_secs),
            "-i".into(),
            src_path.clone(),
            "-map".into(),
            "0:v:0?".into(),
        ];
        push_audio_maps(&mut args, &mux);
        if !vf.is_empty() {
            args.push("-vf".into());
            args.push(vf.clone());
        }
        if let Some(fc) = &mux.filter_complex {
            args.push("-filter_complex".into());
            args.push(fc.clone());
        }
        args.extend(encoder_args_sized(enc, video_kbps));
        push_audio_output_args(&mut args, &mux, (SIZED_AUDIO_BPS / 1000) as u32);
        args.extend([
            "-movflags".into(),
            "+faststart".into(),
            "-map_chapters".into(),
            "-1".into(),
            output_path.clone(),
        ]);
        // The last encoder's result is kept whatever its size: there is
        // nothing left to redo it with.
        let max_bytes = (!cascade.on_last()).then(|| target_bytes(target_size_mb));
        match run_sized_with_progress(&app, args, effective_dur, "export:progress", max_bytes).await
        {
            Ok(()) => {
                cascade.succeeded(&app, enc);
                return Ok(());
            }
            Err(e) if is_over_target(&e) => {
                diag(
                    &app,
                    format!(
                        "[export] {enc} overshot the size target — redoing with the next encoder"
                    ),
                );
                cascade.rejected(e);
            }
            Err(e) => {
                eprintln!("[clippy] sized export {} failed: {}", enc, e);
                cascade.failed(enc, e);
            }
        }
    }
    Err(cascade.into_error())
}

/// Stitch N regions into one file that fits within target_size_mb. Same
/// two stages as [`export_concat`], with every region re-encoded at the
/// bitrate the size allows.
///
/// This used to be one pass over the source through the concat demuxer's
/// `inpoint`/`outpoint`, which on H.264 starts each region at the keyframe
/// before its in-point: two 1 s regions came out 2.6 s long. Cutting each
/// region on its own is frame-accurate, and lets regions differ in speed
/// and audio mix.
#[tauri::command]
pub async fn export_concat_sized(
    app: AppHandle,
    src_path: String,
    regions: Vec<RegionExport>,
    output_path: String,
    target_size_mb: f64,
    preserve_multi_track: Option<bool>,
    track_mix: Option<Vec<TrackGain>>,
    total_audio_tracks: Option<u32>,
) -> Result<(), String> {
    begin_export(&src_path, &output_path)?;
    diag(
        &app,
        format!(
            "[export] export_concat_sized invoked · src={} regions={} target_mb={} \
             preserve={:?} tracks_total={:?} top_level_mix_entries={}",
            basename(&src_path),
            regions.len(),
            target_size_mb,
            preserve_multi_track,
            total_audio_tracks,
            track_mix.as_ref().map(|v| v.len()).unwrap_or(0),
        ),
    );
    let mix = track_mix.unwrap_or_default();
    let total_tracks = total_audio_tracks.unwrap_or(1) as usize;
    let preserve_multi_track = stitched_preserve(
        &regions,
        &mix,
        total_tracks,
        preserve_multi_track.unwrap_or(false),
    );
    let total_duration: f64 = regions.iter().map(|r| r.effective_duration()).sum();
    // Every region's audio is encoded at the budgeted rate; with tracks
    // preserved that is one stream per source track.
    let audio_streams = match total_tracks {
        0 => 0,
        n if preserve_multi_track => n,
        _ => 1,
    };
    let video_bps = target_video_bitrate_bps(
        target_size_mb,
        total_duration,
        SIZED_AUDIO_BPS * audio_streams as u64,
    );
    let mut plan = CutPlan {
        src_path: &src_path,
        track_mix: &mix,
        total_audio_tracks: total_tracks,
        preserve_multi_track,
        uniform: Uniform {
            video_reencode: true,
            audio_encode: true,
        },
        quality: Quality::Sized {
            video_kbps: video_bps / 1000,
        },
        encoder: None,
    };
    // First with whatever encoder the cascade picks; if that comes out over
    // the target (see OVER_TARGET), once more in software, which holds the
    // rate — and whose result is kept whatever its size.
    let max_bytes = Some(target_bytes(target_size_mb));
    match stitch(&app, &plan, &regions, &output_path, max_bytes).await {
        Err(e) if is_over_target(&e) => {
            diag(
                &app,
                "[export] stitched export overshot the size target — redoing in software",
            );
            plan.encoder = Some("libx264");
            stitch(&app, &plan, &regions, &output_path, None).await
        }
        other => other,
    }
}

/// What every segment of a stitched export must do because some segment has
/// to. Stage 2 joins the segments with `-c copy`, into one video track and
/// one track per audio stream — so they all have to come out of the same
/// encoder with the same settings. A stream-copied segment next to an
/// encoded one (H.264 High from OBS, then Main from the GPU encoder; mono
/// source audio, then the stereo an encode folds to) makes a file whose
/// track header describes only its first segment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Uniform {
    /// Some region has a crop or speed change: re-encode every region's video.
    video_reencode: bool,
    /// Some region's audio is mixed, sped up or folded: encode every region's.
    audio_encode: bool,
}

impl Uniform {
    fn for_regions(
        regions: &[RegionExport],
        track_mix: &[TrackGain],
        total_audio_tracks: usize,
        preserve_multi_track: bool,
    ) -> Uniform {
        Uniform {
            video_reencode: regions
                .iter()
                .any(|r| forces_video_reencode(r.crop, r.speed)),
            audio_encode: regions.iter().any(|r| {
                build_audio_filter_complex(
                    r.mix.as_deref().unwrap_or(track_mix),
                    total_audio_tracks,
                    &build_audio_post_mix_filters(r.speed),
                    preserve_multi_track,
                )
                .needs_encode
            }),
        }
    }
}

/// How a stitched export's segments are encoded, where they are encoded.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Quality {
    /// Visually lossless; the size is whatever it comes to.
    High,
    /// A fixed video bitrate, worked out from a size target.
    Sized { video_kbps: u64 },
}

impl Quality {
    fn video_args(self, encoder: &str) -> Vec<String> {
        match self {
            Quality::High => encoder_args_high_quality(encoder)
                .into_iter()
                .map(String::from)
                .collect(),
            Quality::Sized { video_kbps } => encoder_args_sized(encoder, video_kbps),
        }
    }

    fn audio_kbps(self) -> u32 {
        match self {
            Quality::High => 192,
            Quality::Sized { .. } => (SIZED_AUDIO_BPS / 1000) as u32,
        }
    }
}

/// What the cuts of one stitched export have in common.
struct CutPlan<'a> {
    src_path: &'a str,
    /// The export-wide mix, under any region's own.
    track_mix: &'a [TrackGain],
    total_audio_tracks: usize,
    preserve_multi_track: bool,
    uniform: Uniform,
    quality: Quality,
    /// Encode with this encoder only, instead of walking the cascade.
    encoder: Option<&'static str>,
}

/// Cut a single region (with its own crop + speed + audio mix) into
/// `out_path`, reporting how far through the region it is (0..1).
/// `plan.uniform` is what the export's other regions force on this one.
/// Three paths from fastest to slowest:
///   * pure stream-copy (no filters at all; preserves whatever audio streams
///     the source had — fixed in this rewrite to use `-map` for every mux
///     output stream instead of the legacy hardcoded `0:a:0?` which silently
///     dropped tracks past the first)
///   * audio-only re-encode (track mix or downmix, video stream-copies)
///   * full re-encode (crop/speed + maybe audio mix)
async fn cut_segment(
    app: &AppHandle,
    plan: &CutPlan<'_>,
    region: &RegionExport,
    out_path: &str,
    on_progress: &mut (dyn FnMut(f64) + Send),
) -> Result<(), String> {
    let src_path = plan.src_path;
    let uniform = plan.uniform;
    let segment_secs = region.effective_duration();
    let post_filters = build_audio_post_mix_filters(region.speed);
    // Per-region mix override wins; fall back to the export-wide mix.
    let active_mix: &[TrackGain] = region.mix.as_deref().unwrap_or(plan.track_mix);
    let mux = build_audio_filter_complex(
        active_mix,
        plan.total_audio_tracks,
        &post_filters,
        plan.preserve_multi_track,
    );
    let mux = if uniform.audio_encode {
        mux.encoded()
    } else {
        mux
    };
    let needs_video_reencode =
        uniform.video_reencode || forces_video_reencode(region.crop, region.speed);
    let needs_audio_reencode = mux.needs_encode;

    if needs_video_reencode {
        let vf = build_video_filter(region.crop, region.speed);
        if let Some(ref fc) = mux.filter_complex {
            diag(
                app,
                format!(
                    "export: full re-encode — vf=[{}] fc=[{}]",
                    trunc(&vf, 80),
                    trunc(fc, 120)
                ),
            );
        } else {
            diag(
                app,
                format!("export: full re-encode — vf=[{}]", trunc(&vf, 80)),
            );
        }
        let mut cascade = match plan.encoder {
            Some(enc) => Cascade::only(enc),
            None => Cascade::start(app).await,
        };
        while let Some(enc) = cascade.next() {
            let mut args: Vec<String> = vec![
                "-y".into(),
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-progress".into(),
                "pipe:1".into(),
                "-nostats".into(),
                "-ss".into(),
                format!("{:.6}", region.in_secs),
                "-to".into(),
                format!("{:.6}", region.out_secs),
                "-i".into(),
                src_path.into(),
                "-map".into(),
                "0:v:0?".into(),
            ];
            push_audio_maps(&mut args, &mux);
            if !vf.is_empty() {
                args.push("-vf".into());
                args.push(vf.clone());
            }
            if let Some(fc) = &mux.filter_complex {
                args.push("-filter_complex".into());
                args.push(fc.clone());
            }
            args.extend(plan.quality.video_args(enc));
            push_audio_output_args(&mut args, &mux, plan.quality.audio_kbps());
            args.extend(["-map_chapters".into(), "-1".into(), out_path.into()]);
            let t0 = std::time::Instant::now();
            match crate::ffmpeg::run_ffmpeg(
                app,
                crate::ffmpeg::JobKind::Export,
                "cut",
                args,
                segment_secs,
                |frac, _| on_progress(frac),
            )
            .await
            {
                Ok(()) => {
                    diag(
                        app,
                        format!(
                            "export: cut OK via {} in {:.1}s",
                            enc,
                            t0.elapsed().as_secs_f64()
                        ),
                    );
                    cascade.succeeded(app, enc);
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("[clippy] crop/speed cut {} failed: {}", enc, e);
                    let _ = std::fs::remove_file(out_path);
                    cascade.failed(enc, e);
                }
            }
        }
        return Err(cascade.into_error());
    }

    if needs_audio_reencode {
        // Track mix or downmix triggered an audio re-encode — video stream-
        // copies, audio gets the filter_complex treatment.
        if let Some(ref fc) = mux.filter_complex {
            diag(
                app,
                format!("export: audio re-encode — fc=[{}]", trunc(fc, 160)),
            );
        }
        // Snap to a prior keyframe so input-seek + `-c:v copy` keeps audio
        // aligned with the keyframe-snapped video packets.
        let video_in = crate::probe::snap_to_prior_keyframe(app, src_path, region.in_secs)
            .unwrap_or(region.in_secs);
        let mut args: Vec<String> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            "-ss".into(),
            format!("{:.6}", video_in),
            "-to".into(),
            format!("{:.6}", region.out_secs),
            "-i".into(),
            src_path.into(),
            "-map".into(),
            "0:v:0?".into(),
        ];
        push_audio_maps(&mut args, &mux);
        args.extend(["-c:v".into(), "copy".into()]);
        if let Some(fc) = &mux.filter_complex {
            args.push("-filter_complex".into());
            args.push(fc.clone());
        }
        push_audio_output_args(&mut args, &mux, plan.quality.audio_kbps());
        args.extend([
            "-avoid_negative_ts".into(),
            "make_zero".into(),
            "-map_chapters".into(),
            "-1".into(),
            out_path.into(),
        ]);
        let t0 = std::time::Instant::now();
        crate::ffmpeg::run_ffmpeg(
            app,
            crate::ffmpeg::JobKind::Export,
            "cut",
            args,
            segment_secs,
            |frac, _| on_progress(frac),
        )
        .await?;
        diag(
            app,
            format!(
                "export: cut audio re-encode OK in {:.1}s",
                t0.elapsed().as_secs_f64()
            ),
        );
        return Ok(());
    }

    diag(app, "export: stream-copy (no crop/speed/mix change)");

    // Snap to a prior keyframe so video + audio start at the same packet
    // boundary; without this, input-seek snaps video to the keyframe before
    // `in_secs` but audio starts at the exact request time → A/V desync.
    let snapped_in = crate::probe::snap_to_prior_keyframe(app, src_path, region.in_secs)
        .unwrap_or(region.in_secs);
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-ss".into(),
        format!("{:.6}", snapped_in),
        "-to".into(),
        format!("{:.6}", region.out_secs),
        "-i".into(),
        src_path.into(),
        "-map".into(),
        "0:v:0?".into(),
    ];
    push_audio_maps(&mut args, &mux);
    args.extend([
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-map_chapters".into(),
        "-1".into(),
        out_path.into(),
    ]);
    crate::ffmpeg::run_ffmpeg(
        app,
        crate::ffmpeg::JobKind::Export,
        "cut",
        args,
        segment_secs,
        |frac, _| on_progress(frac),
    )
    .await
}

/// Whether a stitched export keeps the source's tracks apart. Any region
/// whose effective mix (its override, else the export-wide mix) is
/// non-default folds to one stream by rule — and then every region must
/// fold with it, or stage 2 would join segments with different stream
/// counts.
fn stitched_preserve(
    regions: &[RegionExport],
    track_mix: &[TrackGain],
    total_tracks: usize,
    preserve_multi_track: bool,
) -> bool {
    // Same default-mix gate build_audio_filter_complex applies.
    let mix_is_default = |m: &[TrackGain]| -> bool {
        m.is_empty() || m.len() == total_tracks && m.iter().all(|t| (t.volume - 1.0).abs() < 1e-6)
    };
    preserve_multi_track
        && regions
            .iter()
            .all(|r| mix_is_default(r.mix.as_deref().unwrap_or(track_mix)))
}

/// Concatenate N regions from the same source into a single output file.
///
/// Two stages: cut each region into a clean intermediate MP4 first, then
/// concat the intermediates with `-c copy`. Earlier versions fed
/// `inpoint`/`outpoint` of the same source straight into the concat demuxer,
/// which left mid-GOP frags at boundaries and caused frozen video while
/// audio continued. When no region needs encoding the cuts are stream
/// copies, and boundaries snap to source keyframes (~1 s with OBS
/// keyframe=1).
#[tauri::command]
pub async fn export_concat(
    app: AppHandle,
    src_path: String,
    regions: Vec<RegionExport>,
    output_path: String,
    preserve_multi_track: Option<bool>,
    track_mix: Option<Vec<TrackGain>>,
    total_audio_tracks: Option<u32>,
) -> Result<(), String> {
    begin_export(&src_path, &output_path)?;
    diag(
        &app,
        format!(
            "[export] export_concat invoked · src={} regions={} preserve={:?} \
             tracks_total={:?} top_level_mix_entries={}",
            basename(&src_path),
            regions.len(),
            preserve_multi_track,
            total_audio_tracks,
            track_mix.as_ref().map(|v| v.len()).unwrap_or(0),
        ),
    );
    let mix = track_mix.unwrap_or_default();
    let total_tracks = total_audio_tracks.unwrap_or(1) as usize;
    let preserve_multi_track = stitched_preserve(
        &regions,
        &mix,
        total_tracks,
        preserve_multi_track.unwrap_or(false),
    );
    let plan = CutPlan {
        src_path: &src_path,
        track_mix: &mix,
        total_audio_tracks: total_tracks,
        preserve_multi_track,
        // One region that must encode makes them all encode — see `Uniform`.
        uniform: Uniform::for_regions(&regions, &mix, total_tracks, preserve_multi_track),
        quality: Quality::High,
        encoder: None,
    };
    stitch(&app, &plan, &regions, &output_path, None).await
}

/// Why `regions` can't be stitched into one video, if they can't.
fn stitch_refusal(regions: &[RegionExport]) -> Option<String> {
    let first = regions.first()?;
    // One video track has one frame size.
    if let Some(i) = regions.iter().position(|r| r.crop != first.crop) {
        return Some(format!(
            "stitched export needs the same crop in every region (region {} differs)",
            i + 1
        ));
    }
    None
}

/// The two stages of a stitched video export: cut every region per `plan`,
/// then join the cuts into `output_path`. With `max_bytes`, a result bigger
/// than that is discarded and the error is [`OVER_TARGET`].
async fn stitch(
    app: &AppHandle,
    plan: &CutPlan<'_>,
    regions: &[RegionExport],
    output_path: &str,
    max_bytes: Option<u64>,
) -> Result<(), String> {
    if regions.is_empty() {
        diag(app, "[export] stitch REJECTED · no regions");
        return Err("no regions to concat".into());
    }
    // Sum of post-speed durations — what the final output will actually be.
    let total_duration: f64 = regions.iter().map(|r| r.effective_duration()).sum();
    if total_duration < 0.05 {
        diag(app, "[export] stitch REJECTED · total duration too short");
        return Err("total duration is too short to export".into());
    }
    if let Some(why) = stitch_refusal(regions) {
        diag(app, format!("[export] stitch REJECTED · {why}"));
        return Err(why);
    }
    // Stage 1 dominates wall-clock when the regions are encoded.
    let stage1_share = if plan.uniform.video_reencode || plan.uniform.audio_encode {
        0.85
    } else {
        0.4
    };

    let temp_dir = std::env::temp_dir().join("clippy");
    std::fs::create_dir_all(&temp_dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut temps = TempFiles::default();

    // Stage 1: cut each region into its own clean MP4 intermediate, with its
    // own speed and audio mix applied.
    let start = std::time::Instant::now();
    let mut temp_segments: Vec<String> = Vec::with_capacity(regions.len());
    let mut produced_secs: f64 = 0.0;
    for (idx, region) in regions.iter().enumerate() {
        let seg_str = temps.add(temp_dir.join(format!("seg-{}-{}.mp4", stamp, idx)));
        let region_secs = region.effective_duration();
        let app_emit = app.clone();
        let mut on_progress = move |frac: f64| {
            let done = produced_secs + frac.clamp(0.0, 1.0) * region_secs;
            let _ = app_emit.emit(
                "export:progress",
                ExportProgress {
                    progress: (done / total_duration * stage1_share).clamp(0.0, stage1_share),
                    elapsed_secs: start.elapsed().as_secs_f64(),
                },
            );
        };
        if let Err(e) = cut_segment(app, plan, region, &seg_str, &mut on_progress).await {
            return Err(cut_error(idx + 1, e));
        }
        temp_segments.push(seg_str);
        produced_secs += region_secs;
    }

    // Stage 2: concat the intermediates with stream copy. `uniform` made
    // them all copies of the source or all encoded alike, so the demuxer
    // just glues them.
    let list_str = temps.add(temp_dir.join(format!("concat-{}.txt", stamp)));
    let mut content = String::new();
    for seg in &temp_segments {
        let escaped = escape_concat_path(seg)?;
        content.push_str(&format!("file '{}'\n", escaped));
    }
    std::fs::write(&list_str, &content).map_err(|e| e.to_string())?;

    // Stage 2 always stream-copies. The intermediates produced by stage 1
    // already carry the right audio shape (single downmixed stream for the
    // default export or any non-default mix, N preserved streams when
    // `preserve_multi_track` is on with a default mix), so we just map
    // everything through. Using `0:a?` (all audio streams,
    // optional) instead of `0:a:0?` is what makes preserve work end-to-end —
    // the old hardcoded first-stream map was the silent track-loss bug.
    let concat_args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_str.clone(),
        "-map".into(),
        "0:v:0?".into(),
        "-map".into(),
        "0:a?".into(),
        "-c".into(),
        "copy".into(),
        "-movflags".into(),
        "+faststart".into(),
        "-map_chapters".into(),
        "-1".into(),
        output_path.into(),
    ];
    let app_emit = app.clone();
    run_to_output(
        app,
        "concat",
        concat_args,
        total_duration,
        max_bytes,
        move |frac, elapsed| {
            let progress = (stage1_share + frac * (1.0 - stage1_share)).min(1.0);
            let _ = app_emit.emit(
                "export:progress",
                ExportProgress {
                    progress,
                    elapsed_secs: elapsed,
                },
            );
        },
    )
    .await?;
    diag(
        app,
        format!("stitch: done in {:.1}s", start.elapsed().as_secs_f64()),
    );
    Ok(())
}

#[tauri::command]
pub async fn export_clip(
    app: AppHandle,
    src_path: String,
    in_secs: f64,
    out_secs: f64,
    output_path: String,
    crop: Option<Crop>,
    speed: Option<f64>,
    preserve_multi_track: Option<bool>,
    track_mix: Option<Vec<TrackGain>>,
    total_audio_tracks: Option<u32>,
) -> Result<(), String> {
    begin_export(&src_path, &output_path)?;
    let duration = (out_secs - in_secs).max(0.0);
    diag(
        &app,
        format!(
            "[export] export_clip invoked · src={} in={:.3} out={:.3} dur={:.3} \
             crop={:?} speed={:?} preserve={:?} tracks_total={:?} mix_entries={}",
            basename(&src_path),
            in_secs,
            out_secs,
            duration,
            crop.is_some(),
            speed,
            preserve_multi_track,
            total_audio_tracks,
            track_mix.as_ref().map(|v| v.len()).unwrap_or(0),
        ),
    );
    if duration < 0.05 {
        diag(&app, "[export] export_clip REJECTED · selection too short");
        return Err("selection too short".into());
    }
    let preserve_multi_track = preserve_multi_track.unwrap_or(false);
    let mix = track_mix.unwrap_or_default();
    let total_tracks = total_audio_tracks.unwrap_or(1) as usize;
    let post_filters = build_audio_post_mix_filters(speed);
    let mux = build_audio_filter_complex(&mix, total_tracks, &post_filters, preserve_multi_track);
    let needs_audio_reencode = mux.needs_encode;

    // Three paths, fastest to slowest:
    //   * pure stream-copy (no mix, no crop/speed; or preserve + identity mix)
    //   * audio re-encode only (track mix or downmix but no video filter)
    //   * full re-encode (crop/speed + maybe audio mix)
    if forces_video_reencode(crop, speed) {
        let vf = build_video_filter(crop, speed);
        let effective_dur = duration / speed.unwrap_or(1.0).max(0.0001);
        let mut cascade = Cascade::start(&app).await;
        while let Some(enc) = cascade.next() {
            let mut args: Vec<String> = vec![
                "-y".into(),
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
                "-progress".into(),
                "pipe:1".into(),
                "-nostats".into(),
                "-ss".into(),
                format!("{:.6}", in_secs),
                "-to".into(),
                format!("{:.6}", out_secs),
                "-i".into(),
                src_path.clone(),
                "-map".into(),
                "0:v:0?".into(),
            ];
            push_audio_maps(&mut args, &mux);
            if !vf.is_empty() {
                args.push("-vf".into());
                args.push(vf.clone());
            }
            if let Some(fc) = &mux.filter_complex {
                args.push("-filter_complex".into());
                args.push(fc.clone());
            }
            args.extend(encoder_args_high_quality(enc).into_iter().map(String::from));
            push_audio_output_args(&mut args, &mux, 192);
            args.extend([
                "-movflags".into(),
                "+faststart".into(),
                "-map_chapters".into(),
                "-1".into(),
                output_path.clone(),
            ]);
            match run_ffmpeg_with_progress(&app, args, effective_dur, "export:progress").await {
                Ok(()) => {
                    cascade.succeeded(&app, enc);
                    return Ok(());
                }
                Err(e) => {
                    eprintln!("[clippy] crop/speed export {} failed: {}", enc, e);
                    cascade.failed(enc, e);
                }
            }
        }
        return Err(cascade.into_error());
    }

    if needs_audio_reencode {
        // Video stream-copy, audio runs through filter_complex (track mix or
        // downmix). Cheap — only the audio track is touched.
        // Snap in-point to a prior keyframe so input-seek + `-c:v copy` keeps
        // audio and video aligned. Falls back to the raw user value if no
        // keyframe cache exists yet (ffmpeg will still snap, but audio drifts).
        let video_in =
            crate::probe::snap_to_prior_keyframe(&app, &src_path, in_secs).unwrap_or(in_secs);
        let mut args: Vec<String> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-progress".into(),
            "pipe:1".into(),
            "-nostats".into(),
            "-ss".into(),
            format!("{:.6}", video_in),
            "-to".into(),
            format!("{:.6}", out_secs),
            "-i".into(),
            src_path.clone(),
            "-map".into(),
            "0:v:0?".into(),
        ];
        push_audio_maps(&mut args, &mux);
        args.extend(["-c:v".into(), "copy".into()]);
        if let Some(fc) = &mux.filter_complex {
            args.push("-filter_complex".into());
            args.push(fc.clone());
        }
        push_audio_output_args(&mut args, &mux, 192);
        args.extend([
            "-avoid_negative_ts".into(),
            "make_zero".into(),
            "-movflags".into(),
            "+faststart".into(),
            "-map_chapters".into(),
            "-1".into(),
            output_path.clone(),
        ]);
        return run_ffmpeg_with_progress(&app, args, duration, "export:progress").await;
    }

    // Pure stream-copy: video and audio both copy.
    // Snap in-point to a prior keyframe so ffmpeg's input-seek matches the
    // packet boundary for video AND audio — otherwise input-seek snaps video
    // to the prior keyframe but audio starts at the exact request time,
    // producing A/V desync of up to one GOP (~0.5–1s with OBS keyframes).
    let snapped_in =
        crate::probe::snap_to_prior_keyframe(&app, &src_path, in_secs).unwrap_or(in_secs);
    let args = stream_copy_args(&src_path, snapped_in, out_secs, &mux, &output_path);
    run_ffmpeg_with_progress(&app, args, duration, "export:progress").await
}

/// Args for `export_clip`'s no-re-encode path. Audio follows the planned
/// maps, same as every other path: this used to be `-map 0`, which carried
/// every source track through — so soloing one track (the others muted)
/// exported all of them, muted ones included.
fn stream_copy_args(
    src_path: &str,
    in_secs: f64,
    out_secs: f64,
    mux: &AudioMux,
    output_path: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-ss".into(),
        format!("{:.6}", in_secs),
        "-to".into(),
        format!("{:.6}", out_secs),
        "-i".into(),
        src_path.into(),
        "-map".into(),
        "0:v:0?".into(),
    ];
    push_audio_maps(&mut args, mux);
    args.extend([
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-map_chapters".into(),
        "-1".into(),
        output_path.into(),
    ]);
    args
}

/// MP3 audio bitrate used for all audio-only exports. 192k is the conventional
/// "small but sounds fine for music + voice" sweet spot.
const MP3_BITRATE: &str = "192k";
const NO_AUDIO_FOR_MP3: &str = "this clip has no audio to export";

/// Export the audio of a single [in,out] slice as MP3. Always re-encodes via
/// libmp3lame (source audio is almost always AAC, not MP3). Crops are ignored
/// — there's no video stream in the output. Speed is honored via atempo.
#[tauri::command]
pub async fn export_clip_audio(
    app: AppHandle,
    src_path: String,
    in_secs: f64,
    out_secs: f64,
    output_path: String,
    speed: Option<f64>,
    // MP3 is a single-stream format; the toggle is accepted for IPC uniformity
    // but ignored here — we always fold to one stream via the downmix path.
    preserve_multi_track: Option<bool>,
    track_mix: Option<Vec<TrackGain>>,
    total_audio_tracks: Option<u32>,
) -> Result<(), String> {
    begin_export(&src_path, &output_path)?;
    let _ = preserve_multi_track;
    let duration = (out_secs - in_secs).max(0.0);
    diag(
        &app,
        format!(
            "[export] export_clip_audio invoked · src={} in={:.3} out={:.3} dur={:.3} \
             speed={:?} tracks_total={:?} mix_entries={}",
            basename(&src_path),
            in_secs,
            out_secs,
            duration,
            speed,
            total_audio_tracks,
            track_mix.as_ref().map(|v| v.len()).unwrap_or(0),
        ),
    );
    if duration < 0.05 {
        diag(
            &app,
            "[export] export_clip_audio REJECTED · selection too short",
        );
        return Err("selection too short".into());
    }
    let mix = track_mix.unwrap_or_default();
    let total_tracks = total_audio_tracks.unwrap_or(1) as usize;
    let effective_dur = duration / speed.unwrap_or(1.0).max(0.0001);
    let post_filters = build_audio_post_mix_filters(speed);
    let mux = build_audio_filter_complex(&mix, total_tracks, &post_filters, false);
    if mux.maps.is_empty() {
        diag(&app, "[export] export_clip_audio REJECTED · no audio");
        return Err(NO_AUDIO_FOR_MP3.into());
    }

    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-ss".into(),
        format!("{:.6}", in_secs),
        "-to".into(),
        format!("{:.6}", out_secs),
        "-i".into(),
        src_path,
        "-vn".into(),
    ];
    push_audio_maps(&mut args, &mux);
    if let Some(fc) = mux.filter_complex {
        args.push("-filter_complex".into());
        args.push(fc);
    }
    args.extend([
        "-c:a".into(),
        "libmp3lame".into(),
        "-b:a".into(),
        MP3_BITRATE.into(),
        "-map_chapters".into(),
        "-1".into(),
        output_path,
    ]);
    run_ffmpeg_with_progress(&app, args, effective_dur, "export:progress").await
}

/// Export N regions concatenated as a single MP3. Two stages, like the
/// video stitch: each region's audio is cut to PCM with its own mix and
/// speed, then the cuts are joined and encoded once by libmp3lame.
///
/// (It used to be one pass through the concat demuxer's `inpoint`/
/// `outpoint`. On a file with video those seek to the keyframe before the
/// in-point, audio included: two 1 s regions came out 3.2 s long.)
#[tauri::command]
pub async fn export_concat_audio(
    app: AppHandle,
    src_path: String,
    regions: Vec<RegionExport>,
    output_path: String,
    // MP3 is a single-stream format; the toggle is accepted for IPC uniformity
    // but ignored here — we always fold to one stream via the downmix path.
    preserve_multi_track: Option<bool>,
    track_mix: Option<Vec<TrackGain>>,
    total_audio_tracks: Option<u32>,
) -> Result<(), String> {
    begin_export(&src_path, &output_path)?;
    let _ = preserve_multi_track;
    diag(
        &app,
        format!(
            "[export] export_concat_audio invoked · src={} regions={} \
             tracks_total={:?} top_level_mix_entries={}",
            basename(&src_path),
            regions.len(),
            total_audio_tracks,
            track_mix.as_ref().map(|v| v.len()).unwrap_or(0),
        ),
    );
    if regions.is_empty() {
        diag(&app, "[export] export_concat_audio REJECTED · no regions");
        return Err("no regions to concat".into());
    }
    let mix = track_mix.unwrap_or_default();
    let total_tracks = total_audio_tracks.unwrap_or(1) as usize;
    if total_tracks == 0 {
        diag(&app, "[export] export_concat_audio REJECTED · no audio");
        return Err(NO_AUDIO_FOR_MP3.into());
    }
    let total_duration: f64 = regions.iter().map(|r| r.effective_duration()).sum();
    if total_duration < 0.05 {
        diag(
            &app,
            "[export] export_concat_audio REJECTED · total duration too short",
        );
        return Err("total duration too short".into());
    }

    let temp_dir = std::env::temp_dir().join("clippy");
    std::fs::create_dir_all(&temp_dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut temps = TempFiles::default();

    // Stage 1: each region's audio, mixed and sped up, as PCM. Decoding and
    // filtering is quick; it gets half the progress bar.
    const STAGE1_SHARE: f64 = 0.5;
    let start = std::time::Instant::now();
    let mut segments: Vec<String> = Vec::with_capacity(regions.len());
    let mut produced_secs: f64 = 0.0;
    for (idx, region) in regions.iter().enumerate() {
        // Matroska rather than WAV: no 4 GB ceiling on a long stitch.
        let seg = temps.add(temp_dir.join(format!("seg-mp3-{}-{}.mka", stamp, idx)));
        let region_secs = region.effective_duration();
        let args = audio_cut_args(&src_path, region, &mix, total_tracks, &seg);
        let app_emit = app.clone();
        let cut = crate::ffmpeg::run_ffmpeg(
            &app,
            crate::ffmpeg::JobKind::Export,
            "cut",
            args,
            region_secs,
            move |frac, _| {
                let done = produced_secs + frac.clamp(0.0, 1.0) * region_secs;
                let _ = app_emit.emit(
                    "export:progress",
                    ExportProgress {
                        progress: (done / total_duration * STAGE1_SHARE).clamp(0.0, STAGE1_SHARE),
                        elapsed_secs: start.elapsed().as_secs_f64(),
                    },
                );
            },
        )
        .await;
        if let Err(e) = cut {
            return Err(cut_error(idx + 1, e));
        }
        segments.push(seg);
        produced_secs += region_secs;
    }

    // Stage 2: join the cuts and encode the MP3.
    let list_str = temps.add(temp_dir.join(format!("concat-mp3-{}.txt", stamp)));
    let mut content = String::new();
    for seg in &segments {
        content.push_str(&format!("file '{}'\n", escape_concat_path(seg)?));
    }
    std::fs::write(&list_str, &content).map_err(|e| e.to_string())?;

    let args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_str,
        "-vn".into(),
        "-c:a".into(),
        "libmp3lame".into(),
        "-b:a".into(),
        MP3_BITRATE.into(),
        "-map_chapters".into(),
        "-1".into(),
        output_path,
    ];
    let app_emit = app.clone();
    run_to_output(
        &app,
        "export",
        args,
        total_duration,
        None,
        move |frac, elapsed| {
            let _ = app_emit.emit(
                "export:progress",
                ExportProgress {
                    progress: (STAGE1_SHARE + frac * (1.0 - STAGE1_SHARE)).min(1.0),
                    elapsed_secs: elapsed,
                },
            );
        },
    )
    .await
}

/// Args cutting one region's audio — its mix and speed applied — to stereo
/// 48 kHz PCM at `out_path`, for the MP3 stitch to join.
fn audio_cut_args(
    src_path: &str,
    region: &RegionExport,
    track_mix: &[TrackGain],
    total_tracks: usize,
    out_path: &str,
) -> Vec<String> {
    let mux = build_audio_filter_complex(
        region.mix.as_deref().unwrap_or(track_mix),
        total_tracks,
        &build_audio_post_mix_filters(region.speed),
        false,
    );
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-ss".into(),
        format!("{:.6}", region.in_secs),
        "-to".into(),
        format!("{:.6}", region.out_secs),
        "-i".into(),
        src_path.into(),
        "-vn".into(),
    ];
    push_audio_maps(&mut args, &mux);
    if let Some(fc) = mux.filter_complex {
        args.push("-filter_complex".into());
        args.push(fc);
    }
    // Every cut in the same format, whatever its plan, so they join cleanly.
    args.extend([
        "-c:a".into(),
        "pcm_s16le".into(),
        "-ac".into(),
        "2".into(),
        "-ar".into(),
        "48000".into(),
        "-map_chapters".into(),
        "-1".into(),
        out_path.into(),
    ]);
    args
}

// ---- GIF + PNG export ----

/// GIF target framerate. 15 fps is the conventional reaction-clip cadence —
/// smooth enough to look intentional, small enough to keep file sizes sane.
const GIF_FPS: u32 = 15;
/// Default GIF width if the caller doesn't specify (≈ 720p widescreen height).
const GIF_DEFAULT_WIDTH: u32 = 1280;

/// Build the `-vf` filter for a GIF export. Combines optional crop + speed +
/// the standard fps/scale/palettegen pipeline. The scale filter caps to
/// `min(target, iw)` so requesting Source / over-resolution never upscales.
fn gif_filter_chain(crop: Option<Crop>, speed: Option<f64>, target_width: u32) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(c) = crop {
        parts.push(c.to_filter());
    }
    if let Some(s) = speed {
        if (s - 1.0).abs() > 1e-6 && s > 0.0 {
            parts.push(format!("setpts={:.6}*PTS", 1.0 / s));
        }
    }
    parts.push(format!("fps={}", GIF_FPS));
    parts.push(format!("scale='min({},iw)':-2:flags=lanczos", target_width));
    let pre = parts.join(",");
    format!("{},split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=5", pre)
}

/// Single-region GIF export. Crop + speed honored; no audio. `target_width`
/// caps the long edge — `min(target_width, iw)` so over-spec never upscales.
#[tauri::command]
pub async fn export_clip_gif(
    app: AppHandle,
    src_path: String,
    in_secs: f64,
    out_secs: f64,
    output_path: String,
    crop: Option<Crop>,
    speed: Option<f64>,
    target_width: Option<u32>,
) -> Result<(), String> {
    begin_export(&src_path, &output_path)?;
    let duration = (out_secs - in_secs).max(0.0);
    if duration < 0.05 {
        return Err("selection too short".into());
    }
    let effective_dur = duration / speed.unwrap_or(1.0).max(0.0001);
    let filter = gif_filter_chain(crop, speed, target_width.unwrap_or(GIF_DEFAULT_WIDTH));
    let args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-ss".into(),
        format!("{:.6}", in_secs),
        "-to".into(),
        format!("{:.6}", out_secs),
        "-i".into(),
        src_path,
        "-an".into(),
        "-filter_complex".into(),
        filter,
        "-loop".into(),
        "0".into(),
        output_path,
    ];
    run_ffmpeg_with_progress(&app, args, effective_dur, "export:progress").await
}

/// Stitched GIF: concat regions then apply the GIF pipeline. Two-stage like
/// the video concat — stage 1 cuts each region (with per-region crop+speed
/// pre-applied), stage 2 concatenates and runs through palettegen.
#[tauri::command]
pub async fn export_concat_gif(
    app: AppHandle,
    src_path: String,
    regions: Vec<RegionExport>,
    output_path: String,
    target_width: Option<u32>,
) -> Result<(), String> {
    begin_export(&src_path, &output_path)?;
    if regions.is_empty() {
        return Err("no regions to concat".into());
    }
    let total_duration: f64 = regions.iter().map(|r| r.effective_duration()).sum();
    if total_duration < 0.05 {
        return Err("total duration too short".into());
    }

    let temp_dir = std::env::temp_dir().join("clippy");
    std::fs::create_dir_all(&temp_dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    // Stage 1: cut each region (per-region filters baked in). No audio, so
    // only the video has to match across segments.
    let plan = CutPlan {
        src_path: &src_path,
        // A GIF has no audio: zero tracks keeps it out of the segments too.
        track_mix: &[],
        total_audio_tracks: 0,
        preserve_multi_track: false,
        uniform: Uniform {
            video_reencode: regions
                .iter()
                .any(|r| forces_video_reencode(r.crop, r.speed)),
            audio_encode: false,
        },
        quality: Quality::High,
        encoder: None,
    };
    let start = std::time::Instant::now();
    let mut temps = TempFiles::default();
    let mut temp_segments: Vec<String> = Vec::with_capacity(regions.len());
    let mut produced_secs: f64 = 0.0;
    for (idx, region) in regions.iter().enumerate() {
        let seg_str = temps.add(temp_dir.join(format!("seg-gif-{}-{}.mp4", stamp, idx)));
        let region_secs = region.effective_duration();
        let app_emit = app.clone();
        let mut on_progress = move |frac: f64| {
            let done = produced_secs + frac.clamp(0.0, 1.0) * region_secs;
            let _ = app_emit.emit(
                "export:progress",
                ExportProgress {
                    progress: (done / total_duration * 0.7).clamp(0.0, 0.7),
                    elapsed_secs: start.elapsed().as_secs_f64(),
                },
            );
        };
        if let Err(e) = cut_segment(&app, &plan, region, &seg_str, &mut on_progress).await {
            return Err(cut_error(idx + 1, e));
        }
        temp_segments.push(seg_str);
        produced_secs += region_secs;
    }

    // Stage 2: build a concat list, run through palette pipeline.
    let list_str = temps.add(temp_dir.join(format!("concat-gif-{}.txt", stamp)));
    let mut content = String::new();
    for seg in &temp_segments {
        let escaped = escape_concat_path(seg)?;
        content.push_str(&format!("file '{}'\n", escaped));
    }
    std::fs::write(&list_str, &content).map_err(|e| e.to_string())?;
    // Stage 2 filter: only fps + scale + palette (per-region crop/speed already
    // applied in stage 1).
    let target = target_width.unwrap_or(GIF_DEFAULT_WIDTH);
    let filter = format!(
        "fps={},scale='min({},iw)':-2:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=5",
        GIF_FPS, target
    );
    let args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_str,
        "-an".into(),
        "-filter_complex".into(),
        filter,
        "-loop".into(),
        "0".into(),
        output_path,
    ];
    run_ffmpeg_with_progress(&app, args, total_duration, "export:progress").await
}

/// Where a quick export goes: the export folder, a path per suggested file
/// name. A name already there is numbered ("name (2).mp4") rather than
/// overwritten — the earlier file may already be pasted somewhere.
#[tauri::command]
pub fn quick_export_targets(app: AppHandle, names: Vec<String>) -> Result<Vec<String>, String> {
    let dir = export_dir(&app).path;
    std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't create {}: {e}", dir.display()))?;
    Ok(unique_targets(&dir, &names, |p| p.exists()))
}

/// The export folder: where quick exports go and the export dialog opens.
#[derive(Serialize)]
pub struct ExportDir {
    path: PathBuf,
    /// No folder picked: `Exports` in the replay folder, following it.
    is_default: bool,
}

fn export_dir_pref_file(app: &AppHandle) -> Result<PathBuf, String> {
    use tauri::Manager;
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("app data dir: {e}"))?;
    Ok(dir.join("export_dir.txt"))
}

fn export_dir(app: &AppHandle) -> ExportDir {
    let picked = export_dir_pref_file(app)
        .and_then(|f| std::fs::read_to_string(f).map_err(|e| e.to_string()))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    if picked.is_empty() {
        ExportDir {
            path: crate::replay::load_save_dir(app).join("Exports"),
            is_default: true,
        }
    } else {
        ExportDir {
            path: PathBuf::from(picked),
            is_default: false,
        }
    }
}

#[tauri::command]
pub fn export_get_dir(app: AppHandle) -> ExportDir {
    export_dir(&app)
}

/// Pick the export folder (Settings → Storage). Not the replay folder
/// itself: exports there would be listed, and cleaned up, as replays.
#[tauri::command]
pub fn export_set_dir(app: AppHandle, path: String) -> Result<ExportDir, String> {
    let p = PathBuf::from(path.trim());
    if p.as_os_str().is_empty() {
        return Err("The folder can't be empty.".into());
    }
    std::fs::create_dir_all(&p).map_err(|e| format!("Couldn't create {}: {e}", p.display()))?;
    let same = |a: &Path, b: &Path| match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    };
    if same(&p, &crate::replay::load_save_dir(&app)) {
        return Err(
            "That's the replay folder — exports there would be listed and cleaned up as replays. Pick another folder (one inside it is fine)."
                .into(),
        );
    }
    let pref = export_dir_pref_file(&app)?;
    if let Some(parent) = pref.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&pref, p.to_string_lossy().as_bytes())
        .map_err(|e| format!("Couldn't save the setting: {e}"))?;
    crate::diag(&app, format!("[export] export dir set to {}", p.display()));
    Ok(export_dir(&app))
}

/// Show the export folder in Explorer, made first if nothing's been
/// exported yet.
#[tauri::command]
pub fn export_open_dir(app: AppHandle) -> Result<(), String> {
    let dir = export_dir(&app).path;
    std::fs::create_dir_all(&dir).map_err(|e| format!("Couldn't create {}: {e}", dir.display()))?;
    crate::storage::reveal_in_folder(dir.to_string_lossy().into_owned())
}

/// Back to `Exports` in the replay folder.
#[tauri::command]
pub fn export_reset_dir(app: AppHandle) -> Result<ExportDir, String> {
    if let Ok(pref) = export_dir_pref_file(&app) {
        let _ = std::fs::remove_file(pref);
    }
    Ok(export_dir(&app))
}

fn unique_targets(dir: &Path, names: &[String], exists: impl Fn(&Path) -> bool) -> Vec<String> {
    let mut taken: Vec<PathBuf> = Vec::new();
    names
        .iter()
        .map(|name| {
            // The renderer names the file, not the folder.
            let name = Path::new(name)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "clip".into());
            let path = free_path(dir, &name, &exists, &taken);
            taken.push(path.clone());
            path.to_string_lossy().into_owned()
        })
        .collect()
}

/// `dir\name`, or `dir\stem (2).ext`, `(3)`… — the first that neither
/// exists nor is in `taken`.
fn free_path(dir: &Path, name: &str, exists: impl Fn(&Path) -> bool, taken: &[PathBuf]) -> PathBuf {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    let mut path = dir.join(name);
    let mut n = 2;
    while exists(&path) || taken.contains(&path) {
        path = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    path
}

/// Where the clips of a multi-clip export go when the user picked a name in
/// the save dialog: `name_1.ext`, `name_2.ext`… beside it.
///
/// The dialog asked about one file — the one it returned. Every other name
/// is ours, so one that's already there is numbered around rather than
/// overwritten (these used to be written straight over whatever a previous
/// export had left under the same names).
#[tauri::command]
pub fn numbered_export_targets(first_dest: String, count: usize) -> Vec<String> {
    numbered_targets(Path::new(&first_dest), count, |p| p.exists())
}

fn numbered_targets(
    first_dest: &Path,
    count: usize,
    exists: impl Fn(&Path) -> bool,
) -> Vec<String> {
    let dir = first_dest.parent().unwrap_or(Path::new(""));
    let stem = first_dest
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "clip".into());
    let ext = first_dest
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    // "clip_1" in the dialog means "clip", numbered: don't make "clip_1_1".
    let base = match stem.rsplit_once('_') {
        Some((b, n)) if !b.is_empty() && !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()) => {
            b.to_string()
        }
        _ => stem,
    };
    let confirmed = first_dest.to_string_lossy().to_lowercase();
    let mut taken: Vec<PathBuf> = Vec::new();
    (1..=count)
        .map(|i| {
            let name = format!("{base}_{i}{ext}");
            let wanted = dir.join(&name);
            // The one name the user was asked about, and said yes to.
            let path = if wanted.to_string_lossy().to_lowercase() == confirmed {
                wanted
            } else {
                free_path(dir, &name, &exists, &taken)
            };
            taken.push(path.clone());
            path.to_string_lossy().into_owned()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_export_names_never_overwrite() {
        let dir = Path::new(r"C:\Clips\Exports");
        let on_disk = [dir.join("a.mp4"), dir.join("a (2).mp4")];
        let names = ["a.mp4", "b.gif", r"..\..\evil.mp4", "", "noext"].map(String::from);
        let got = unique_targets(dir, &names, |p| on_disk.iter().any(|d| d == p));
        let want = ["a (3).mp4", "b.gif", "evil.mp4", "clip", "noext"]
            .map(|n| dir.join(n).to_string_lossy().into_owned());
        assert_eq!(got, want);
        // Two of the same name in one export get different files.
        let twice = unique_targets(dir, &["c.mp4".into(), "c.mp4".into()], |_| false);
        assert_eq!(twice[1], dir.join("c (2).mp4").to_string_lossy());
    }

    #[test]
    fn multi_clip_names_only_overwrite_the_file_the_dialog_asked_about() {
        let dir = Path::new(r"C:\Clips\Exports");
        let p = |n: &str| dir.join(n).to_string_lossy().into_owned();
        // A previous export of the same clip left three files.
        let on_disk = [
            dir.join("game_clip_1.mp4"),
            dir.join("game_clip_2.mp4"),
            dir.join("game_clip_3.mp4"),
        ];
        let exists = |q: &Path| on_disk.iter().any(|d| d == q);

        // The dialog offered game_clip_1.mp4 and the user accepted replacing
        // it. _2 and _3 were never asked about.
        let got = numbered_targets(&dir.join("game_clip_1.mp4"), 3, exists);
        assert_eq!(
            got,
            [
                p("game_clip_1.mp4"),
                p("game_clip_2 (2).mp4"),
                p("game_clip_3 (2).mp4")
            ]
        );

        // A name of the user's own: nothing was confirmed, numbering starts
        // from it, and nothing on disk is touched.
        let got = numbered_targets(&dir.join("highlights.mp4"), 2, exists);
        assert_eq!(got, [p("highlights_1.mp4"), p("highlights_2.mp4")]);
        let got = numbered_targets(&dir.join("game_clip.mp4"), 2, exists);
        assert_eq!(got, [p("game_clip_1 (2).mp4"), p("game_clip_2 (2).mp4")]);
    }

    // ---------- build_audio_filter_complex coverage ----------
    //
    // Lock in every branch — the bug fixed 2026-05-11 was a missing
    // short-circuit for "single active track at unity gain with no
    // post-mix filters" that produced `Some("")` + `[aout]` and ffmpeg
    // rejected the empty graph with code -22. These tests pin the
    // contract per-branch so a future refactor can't silently regress.

    fn gain(index: u32, volume: f64) -> TrackGain {
        TrackGain { index, volume }
    }

    // ----- Downmix mode (default; preserve_multi_track = false) -----

    #[test]
    fn fc_single_source_default_mix_takes_fast_path() {
        // Default mix, single source, no post-filters → direct map, no graph,
        // stream-copy (no re-encode). Matches the historical fast path that
        // `export_clip`'s `-c copy` branch consumed.
        let mux = build_audio_filter_complex(&[], 1, "", false);
        assert!(
            mux.filter_complex.is_none(),
            "single-track default mix should not build a graph"
        );
        assert_eq!(mux.maps, vec!["0:a:0?"]);
        assert!(!mux.needs_encode, "single-track no-mix should stream-copy");
        assert!(!mux.downmix_to_stereo);
    }

    #[test]
    fn fc_multi_source_default_mix_builds_amix() {
        // 3 tracks, no explicit mix entries → amix all of them at unity AND
        // force the standard stereo / 48 kHz output that keeps Windows Photos
        // happy.
        let mux = build_audio_filter_complex(&[], 3, "", false);
        let fc = mux.filter_complex.expect("multi-track default needs amix");
        assert!(fc.contains("amix=inputs=3"), "graph: {fc}");
        assert_eq!(mux.maps, vec!["[aout]"]);
        assert!(mux.needs_encode);
        assert!(mux.downmix_to_stereo);
    }

    #[test]
    fn fc_single_active_unity_no_post_filters_short_circuits() {
        // The regression: user has 1 track at unity + 0 post filters → must
        // return None + direct stream map (Some("") + "[aout]" used to crash
        // ffmpeg with code -22).
        let mix = vec![gain(0, 1.0)];
        let mux = build_audio_filter_complex(&mix, 1, "", false);
        assert!(
            mux.filter_complex.is_none(),
            "single unity-gain active track + no post-filters must NOT build a graph",
        );
        assert_eq!(mux.maps, vec!["0:a:0?"]);
        assert!(!mux.needs_encode);
    }

    #[test]
    fn fc_single_active_unity_with_post_filters_builds_graph() {
        // Same active set but WITH post-mix filters (atempo) → graph routes
        // the lone stream through them.
        let mix = vec![gain(0, 1.0)];
        let mux = build_audio_filter_complex(&mix, 1, "atempo=2.0000", false);
        let fc = mux.filter_complex.expect("post-filters force a graph");
        assert!(fc.contains("[0:a:0]"), "graph: {fc}");
        assert!(fc.contains("atempo"), "graph: {fc}");
        assert_eq!(mux.maps, vec!["[aout]"]);
        assert!(mux.needs_encode);
    }

    #[test]
    fn fc_all_muted_is_a_silent_track_that_ends() {
        // Volumes all 0 → one silent stereo track. It must come from a
        // source track (bounded by the cut), never from a generator like
        // anullsrc, which has no end — that export never finished.
        let mix = vec![gain(0, 0.0), gain(1, 0.0)];
        let mux = build_audio_filter_complex(&mix, 2, "", false);
        assert_eq!(mux.filter_complex.as_deref(), Some("[0:a:0]volume=0[aout]"));
        assert_eq!(mux.maps, vec!["[aout]"]);
        assert!(mux.needs_encode);
        assert!(mux.downmix_to_stereo);
    }

    #[test]
    fn fc_all_muted_with_speed_keeps_the_silence_in_step() {
        let mix = vec![gain(0, 0.0)];
        let mux = build_audio_filter_complex(&mix, 1, "atempo=2.0000", false);
        assert_eq!(
            mux.filter_complex.as_deref(),
            Some("[0:a:0]volume=0[m];[m]atempo=2.0000[aout]")
        );
    }

    #[test]
    fn fc_no_source_audio_means_no_output_audio() {
        // Nothing to map and nothing to time silence against — with or
        // without a speed change, preserve or not.
        for (post, preserve) in [
            ("", false),
            ("atempo=2.0000", false),
            ("atempo=2.0000", true),
        ] {
            let mux = build_audio_filter_complex(&[], 0, post, preserve);
            assert!(mux.filter_complex.is_none(), "post={post:?}");
            assert!(mux.maps.is_empty(), "post={post:?}");
            let mut args: Vec<String> = Vec::new();
            push_audio_output_args(&mut args, &mux, 192);
            assert_eq!(args, ["-an"]);
        }
    }

    #[test]
    fn fc_single_track_non_unity_emits_volume_filter() {
        let mix = vec![gain(0, 0.5)];
        let mux = build_audio_filter_complex(&mix, 1, "", false);
        let fc = mux
            .filter_complex
            .expect("non-unity volume requires a graph");
        assert!(fc.contains("volume=0.5000"), "graph: {fc}");
        assert_eq!(mux.maps, vec!["[aout]"]);
    }

    #[test]
    fn fc_multi_track_explicit_mix_amixes_active() {
        let mix = vec![gain(0, 1.0), gain(1, 0.5), gain(2, 0.0)];
        let mux = build_audio_filter_complex(&mix, 3, "", false);
        let fc = mux.filter_complex.expect("multi-track mix needs a graph");
        // track 2 was muted → only tracks 0 + 1 should be in the amix.
        assert!(fc.contains("amix=inputs=2"), "graph: {fc}");
        assert_eq!(mux.maps, vec!["[aout]"]);
        assert!(mux.downmix_to_stereo);
    }

    // ----- Preserve mode (preserve_multi_track = true; default mix only) -----

    #[test]
    fn fc_preserve_default_mix_pure_streamcopy() {
        // The headline win: identity mix on a 3-track source under preserve
        // collapses to a single `-map 0:a?` and `-c:a copy`. No filter graph,
        // no re-encode, full fidelity, source channel layouts intact.
        let mux = build_audio_filter_complex(&[], 3, "", true);
        assert!(
            mux.filter_complex.is_none(),
            "preserve + identity mix must stream-copy"
        );
        assert_eq!(mux.maps, vec!["0:a?"]);
        assert!(!mux.needs_encode, "preserve identity must NOT re-encode");
        assert!(!mux.downmix_to_stereo);
    }

    #[test]
    fn fc_preserve_with_mix_collapses_to_downmix() {
        // The governing rule: a non-default mix always folds to ONE stereo
        // stream — the preserve toggle is ignored. Track 2 muted, track 1
        // attenuated → both survivors feed one amix, mapped as [aout].
        let mix = vec![gain(0, 1.0), gain(1, 0.5), gain(2, 0.0)];
        let mux = build_audio_filter_complex(&mix, 3, "", true);
        let fc = mux.filter_complex.expect("non-identity mix needs a graph");
        assert!(fc.contains("amix=inputs=2"), "graph: {fc}");
        assert!(fc.contains("[0:a:0]volume=1.0000[a0]"), "graph: {fc}");
        assert!(fc.contains("[0:a:1]volume=0.5000[a1]"), "graph: {fc}");
        assert_eq!(mux.maps, vec!["[aout]"], "must fold to a single stream");
        assert!(mux.needs_encode);
        assert!(mux.downmix_to_stereo, "collapsed mix must force stereo");
    }

    #[test]
    fn fc_preserve_with_speed_applies_atempo_per_track() {
        // Post-mix filter (atempo for speed change) must apply to every
        // track, not just one fold-down stream. Default mix, so no volume
        // stage — the chain is the bare post filter per track.
        let mux = build_audio_filter_complex(&[], 2, "atempo=2.0000", true);
        let fc = mux.filter_complex.expect("post-filters force a graph");
        assert!(fc.contains("[0:a:0]atempo=2.0000[a0]"), "graph: {fc}");
        assert!(fc.contains("[0:a:1]atempo=2.0000[a1]"), "graph: {fc}");
        assert_eq!(mux.maps, vec!["[a0]", "[a1]"]);
        assert!(mux.needs_encode);
        assert!(!mux.downmix_to_stereo, "preserve must NOT force stereo");
    }

    #[test]
    fn fc_preserve_all_muted_still_emits_one_stream() {
        // Edge case: user muted every track. All-muted is a non-default mix,
        // so it routes through the downmix path, which emits a silent track —
        // the muxer still gets ONE audio stream rather than none.
        let mix = vec![gain(0, 0.0), gain(1, 0.0)];
        let mux = build_audio_filter_complex(&mix, 2, "", true);
        assert_eq!(mux.filter_complex.as_deref(), Some("[0:a:0]volume=0[aout]"));
        assert_eq!(mux.maps, vec!["[aout]"]);
        assert!(mux.needs_encode);
        assert!(mux.downmix_to_stereo);
    }

    // ----- Property tests -----

    #[test]
    fn fc_returned_graph_is_never_empty_when_some() {
        // Property: if the function returns Some(graph), the graph string
        // must be non-empty. (The bug was Some("") sneaking through.)
        let cases: Vec<(Vec<TrackGain>, usize, &str, bool)> = vec![
            (vec![], 1, "", false),
            (vec![], 3, "", false),
            (vec![gain(0, 1.0)], 1, "", false),
            (vec![gain(0, 1.0)], 1, "atempo=2.0000", false),
            (vec![gain(0, 0.5)], 1, "", false),
            (vec![gain(0, 0.0)], 1, "", false),
            (vec![gain(0, 1.0), gain(1, 1.0)], 2, "", false),
            (
                vec![gain(0, 1.0), gain(1, 0.5), gain(2, 0.0)],
                3,
                "atempo=2.0000",
                false,
            ),
            // Preserve mode coverage
            (vec![], 1, "", true),
            (vec![], 3, "", true),
            (vec![gain(0, 0.5), gain(1, 1.0)], 2, "", true),
            (vec![gain(0, 0.0), gain(1, 0.0)], 2, "", true),
            (vec![], 2, "atempo=2.0000", true),
        ];
        for (mix, total, post, preserve) in cases {
            let mux = build_audio_filter_complex(&mix, total, post, preserve);
            if let Some(g) = &mux.filter_complex {
                assert!(
                    !g.is_empty(),
                    "build_audio_filter_complex returned Some(\"\") for \
                     mix={mix:?} total={total} post={post:?} preserve={preserve}"
                );
            }
            assert!(
                !mux.maps.is_empty(),
                "a source with audio must map some for \
                 mix={mix:?} total={total} post={post:?} preserve={preserve}"
            );
            if let Some(g) = &mux.filter_complex {
                assert!(!g.contains("anullsrc"), "unbounded source in graph: {g}");
            }
        }
    }

    // ----- size-targeted and stitched plans: no stream-copied audio -----

    #[test]
    fn encoded_turns_a_single_copied_track_into_stereo_aac() {
        let mux = build_audio_filter_complex(&[], 1, "", false).encoded();
        assert_eq!(mux.maps, vec!["0:a:0?"]);
        assert!(mux.needs_encode && mux.downmix_to_stereo);
        assert_eq!(mux.stream_count(1), 1);
        let mut args: Vec<String> = Vec::new();
        push_audio_output_args(&mut args, &mux, 96);
        assert_eq!(args.join(" "), "-c:a aac -b:a 96k -ac 2 -ar 48000");
    }

    #[test]
    fn encoded_preserve_keeps_tracks_apart_and_counts_them() {
        let mux = build_audio_filter_complex(&[], 3, "", true).encoded();
        assert_eq!(mux.maps, vec!["0:a?"]);
        assert!(mux.needs_encode);
        assert!(!mux.downmix_to_stereo, "preserved tracks keep their layout");
        // One map argument, three output streams: the budget must see three.
        assert_eq!(mux.stream_count(3), 3);
    }

    #[test]
    fn encoded_leaves_other_plans_alone() {
        for mux in [
            build_audio_filter_complex(&[], 3, "", false),
            build_audio_filter_complex(&[], 2, "atempo=2.0000", true),
            build_audio_filter_complex(&[], 0, "", false),
        ] {
            assert_eq!(mux.clone().encoded(), mux);
        }
        assert_eq!(
            build_audio_filter_complex(&[], 0, "", false).stream_count(0),
            0
        );
        assert_eq!(
            build_audio_filter_complex(&[], 2, "atempo=2.0000", true).stream_count(2),
            2
        );
    }

    // ----- output files -----

    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("clippy-export-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn partial_output_keeps_the_extension_last() {
        let out = PartialOutput::new(r"C:\Clips\Exports\my.clip.mp4");
        assert_eq!(
            out.partial,
            Path::new(r"C:\Clips\Exports\my.clip.partial.mp4")
        );
        let out = PartialOutput::new(r"C:\Clips\noext");
        assert_eq!(out.partial, Path::new(r"C:\Clips\noext.partial"));
    }

    #[test]
    fn a_failed_export_leaves_nothing_and_keeps_what_was_there() {
        let dir = scratch_dir("failed");
        let dest = dir.join("clip.mp4");
        std::fs::write(&dest, b"last week's export").unwrap();
        {
            let out = PartialOutput::new(&dest.to_string_lossy());
            std::fs::write(out.path(), b"half an exp").unwrap();
            // ffmpeg failed or was cancelled: `out` drops uncommitted.
        }
        assert_eq!(std::fs::read(&dest).unwrap(), b"last week's export");
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(left.len(), 1, "no partial left behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_finished_export_replaces_the_destination() {
        let dir = scratch_dir("finished");
        let dest = dir.join("clip.mp4");
        std::fs::write(&dest, b"old").unwrap();
        let out = PartialOutput::new(&dest.to_string_lossy());
        std::fs::write(out.path(), b"new").unwrap();
        out.commit().unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"new");
        assert!(!dir.join("clip.partial.mp4").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn temp_files_go_when_the_export_ends() {
        let dir = scratch_dir("temps");
        let seg = dir.join("seg-0.mp4");
        {
            let mut temps = TempFiles::default();
            let s = temps.add(seg.clone());
            std::fs::write(&s, b"x").unwrap();
            // A step that never wrote its file is fine too.
            temps.add(dir.join("seg-1.mp4"));
        }
        assert!(!seg.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn exporting_over_the_source_is_refused() {
        let dir = scratch_dir("same");
        let src = dir.join("Replay.mp4");
        std::fs::write(&src, b"x").unwrap();
        let s = |p: &Path| p.to_string_lossy().into_owned();
        assert!(same_file(&src, &src));
        // Windows names are case-insensitive.
        assert!(same_file(&src, &dir.join("replay.MP4")));
        assert!(begin_export(&s(&src), &s(&dir.join("replay.mp4"))).is_err());
        // A new name beside it, or the same name elsewhere, is a real export.
        assert!(!same_file(&src, &dir.join("Replay_clip.mp4")));
        assert!(begin_export(&s(&src), &s(&dir.join("Replay_clip.mp4"))).is_ok());
        let sub = dir.join("Exports");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(!same_file(&src, &sub.join("Replay.mp4")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_cancelled_cut_is_not_reported_as_a_failed_region() {
        assert_eq!(cut_error(2, crate::ffmpeg::CANCELLED.into()), "cancelled");
        assert_eq!(cut_error(2, "boom".into()), "region 2 cut failed: boom");
    }

    // ----- stitched exports: what may differ between regions -----

    #[test]
    fn stitch_refuses_only_differing_crops() {
        let crop = Crop {
            x: 0,
            y: 0,
            w: 640,
            h: 360,
        };
        let mut cropped = region(None, None);
        cropped.crop = Some(crop);
        let why = stitch_refusal(&[region(None, None), cropped.clone()]).unwrap();
        assert!(why.contains("region 2"), "{why}");
        assert!(stitch_refusal(&[cropped.clone(), cropped]).is_none());
        // Speed and mix are per region: each is cut on its own.
        let varied = [
            region(Some(2.0), None),
            region(None, Some(vec![gain(0, 0.5)])),
        ];
        assert!(stitch_refusal(&varied).is_none());
    }

    #[test]
    fn stitch_preserves_tracks_only_while_every_region_is_unmixed() {
        let plain = [region(None, None), region(Some(2.0), None)];
        assert!(stitched_preserve(&plain, &[], 3, true));
        assert!(!stitched_preserve(&plain, &[], 3, false));
        // One mixed region folds to one stream, so they all must.
        let mixed = [region(None, None), region(None, Some(vec![gain(0, 0.5)]))];
        assert!(!stitched_preserve(&mixed, &[], 3, true));
        // A non-default export-wide mix under an unset region counts too.
        assert!(!stitched_preserve(&plain, &[gain(1, 0.0)], 3, true));
    }

    #[test]
    fn sized_cuts_use_the_budgeted_bitrates() {
        let q = Quality::Sized { video_kbps: 1500 };
        let v = q.video_args("libx264").join(" ");
        assert!(v.contains("-b:v 1500k"), "{v}");
        assert_eq!(q.audio_kbps(), 96);
        let v = Quality::High.video_args("libx264").join(" ");
        assert!(v.contains("-crf 20"), "{v}");
        assert_eq!(Quality::High.audio_kbps(), 192);
    }

    #[test]
    fn an_oversized_result_is_told_apart_from_a_failure() {
        assert_eq!(target_bytes(10.0), 10 * 1024 * 1024);
        assert!(is_over_target(&format!(
            "{OVER_TARGET}: 11000000 bytes, limit 10485760"
        )));
        assert!(!is_over_target("ffmpeg exited with code Some(1): boom"));
        assert!(!is_over_target(crate::ffmpeg::CANCELLED));
    }

    #[test]
    fn mp3_cuts_are_all_the_same_pcm_whatever_the_region_does() {
        let cut = |r: &RegionExport| audio_cut_args("in.mp4", r, &[], 2, "seg.mka").join(" ");
        // Seeks on the input, so the cut starts at the in-point itself.
        let plain = cut(&region(None, None));
        assert!(
            plain.starts_with("-y -hide_banner -loglevel error -progress pipe:1 -nostats -ss 0.000000 -to 5.000000 -i in.mp4 -vn"),
            "{plain}"
        );
        let fast_quiet = cut(&region(Some(2.0), Some(vec![gain(0, 0.5), gain(1, 0.0)])));
        assert!(fast_quiet.contains("volume=0.5000"), "{fast_quiet}");
        assert!(fast_quiet.contains("atempo=2.0000"), "{fast_quiet}");
        for args in [plain, fast_quiet] {
            assert!(
                args.ends_with("-c:a pcm_s16le -ac 2 -ar 48000 -map_chapters -1 seg.mka"),
                "{args}"
            );
        }
    }

    // ----- stitched exports: segments must match -----

    fn region(speed: Option<f64>, mix: Option<Vec<TrackGain>>) -> RegionExport {
        RegionExport {
            in_secs: 0.0,
            out_secs: 5.0,
            crop: None,
            speed,
            mix,
        }
    }

    #[test]
    fn stitch_all_plain_regions_stream_copy() {
        let regions = [region(None, None), region(Some(1.0), None)];
        assert_eq!(
            Uniform::for_regions(&regions, &[], 1, false),
            Uniform::default()
        );
        assert_eq!(
            Uniform::for_regions(&regions, &[], 3, true),
            Uniform::default()
        );
    }

    #[test]
    fn stitch_one_sped_up_region_makes_every_region_encode() {
        let regions = [region(None, None), region(Some(2.0), None)];
        let u = Uniform::for_regions(&regions, &[], 1, false);
        assert!(u.video_reencode && u.audio_encode);
    }

    #[test]
    fn stitch_one_mixed_region_makes_every_region_encode_audio() {
        // Region 2 turns the only track down: its audio is encoded (stereo,
        // 48 kHz). Region 1 must not stream-copy the source's beside it.
        let regions = [region(None, None), region(None, Some(vec![gain(0, 0.5)]))];
        let u = Uniform::for_regions(&regions, &[], 1, false);
        assert!(!u.video_reencode);
        assert!(u.audio_encode);
    }

    #[test]
    fn stitch_multi_track_downmix_always_encodes_audio() {
        let regions = [region(None, None), region(None, None)];
        let u = Uniform::for_regions(&regions, &[], 3, false);
        assert_eq!(
            u,
            Uniform {
                video_reencode: false,
                audio_encode: true
            }
        );
    }

    // ----- stream-copy path -----

    #[test]
    fn stream_copy_exports_only_the_soloed_track() {
        // Track 1 at unity, tracks 0 and 2 muted: no re-encode needed, and
        // only track 1 may reach the output.
        let mix = vec![gain(0, 0.0), gain(1, 1.0), gain(2, 0.0)];
        let mux = build_audio_filter_complex(&mix, 3, "", false);
        assert!(!mux.needs_encode);
        let args = stream_copy_args("in.mp4", 1.0, 2.0, &mux, "out.mp4");
        let maps: Vec<&str> = args
            .iter()
            .zip(args.iter().skip(1))
            .filter(|(flag, _)| *flag == "-map")
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(maps, ["0:v:0?", "0:a:1?"]);
    }

    #[test]
    fn stream_copy_preserve_keeps_every_track() {
        let mux = build_audio_filter_complex(&[], 3, "", true);
        let args = stream_copy_args("in.mp4", 1.0, 2.0, &mux, "out.mp4");
        let joined = args.join(" ");
        assert!(joined.contains("-map 0:v:0? -map 0:a? -c copy"), "{joined}");
    }

    // ----- push_audio_output_args coverage -----

    #[test]
    fn output_args_encode_with_downmix() {
        let mux = build_audio_filter_complex(&[], 3, "", false);
        let mut args: Vec<String> = Vec::new();
        push_audio_output_args(&mut args, &mux, 192);
        let joined = args.join(" ");
        assert!(joined.contains("-c:a aac"), "args: {joined}");
        assert!(joined.contains("-b:a 192k"), "args: {joined}");
        assert!(joined.contains("-ac 2"), "args: {joined}");
        assert!(joined.contains("-ar 48000"), "args: {joined}");
    }

    #[test]
    fn output_args_streamcopy_emits_only_copy() {
        let mux = build_audio_filter_complex(&[], 3, "", true);
        let mut args: Vec<String> = Vec::new();
        push_audio_output_args(&mut args, &mux, 192);
        let joined = args.join(" ");
        assert!(joined.contains("-c:a copy"), "args: {joined}");
        assert!(!joined.contains("aac"), "should not encode: {joined}");
        assert!(!joined.contains("-ac"), "should not downmix: {joined}");
        assert!(!joined.contains("-ar"), "should not resample: {joined}");
    }

    #[test]
    fn output_args_preserve_per_track_encode_no_downmix() {
        // The surviving per-track-encode case: preserve + default mix with a
        // speed filter re-encodes each track but must not force stereo/48k.
        let mux = build_audio_filter_complex(&[], 2, "atempo=2.0000", true);
        let mut args: Vec<String> = Vec::new();
        push_audio_output_args(&mut args, &mux, 192);
        let joined = args.join(" ");
        assert!(joined.contains("-c:a aac"), "args: {joined}");
        assert!(joined.contains("-b:a 192k"), "args: {joined}");
        assert!(
            !joined.contains("-ac 2"),
            "preserve must not force stereo: {joined}"
        );
        assert!(
            !joined.contains("-ar 48000"),
            "preserve must not resample: {joined}"
        );
    }

    #[test]
    fn push_maps_emits_one_arg_per_stream() {
        // Preserve + default mix + speed keeps tracks separate — the only
        // remaining multi-map shape now that a non-default mix collapses.
        let mux = build_audio_filter_complex(&[], 3, "atempo=2.0000", true);
        let mut args: Vec<String> = Vec::new();
        push_audio_maps(&mut args, &mux);
        // 3 tracks → 3 (-map, label) pairs = 6 args
        assert_eq!(args.len(), 6);
        assert_eq!(args[0], "-map");
        assert_eq!(args[1], "[a0]");
        assert_eq!(args[2], "-map");
        assert_eq!(args[3], "[a1]");
        assert_eq!(args[4], "-map");
        assert_eq!(args[5], "[a2]");
    }
}
