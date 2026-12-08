//! Save pipeline: snapshot encoded packets → raw .h264 + raw PCM tracks →
//! FFmpeg mux to MP4 with one audio stream per captured device.

use std::path::{Path, PathBuf};

use super::audio::AudioCodec;
use super::buffer::VideoPacket;
use super::worker::AudioTrackSnapshot;

/// Stream H.264 packets to disk in PTS order. Uses a buffered writer rather
/// than concatenating into one giant `Vec<u8>` first — for a 5-min @100 Mbps
/// buffer that single allocation alone was ~3.75 GB held alongside the
/// already-resident Arc-shared packet buffers.
pub async fn write_h264_raw(packets: &[VideoPacket], path: &Path) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let file = tokio::fs::File::create(path).await?;
    // 256 KB buffer — large enough to amortize syscall cost across many
    // small NALU packets, small enough to stay out of the way of other RAM.
    let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    for p in packets {
        writer.write_all(&p.data).await?;
    }
    writer.flush().await
}

/// Stream PCM bytes for one audio track to disk: `pad_bytes` of silence,
/// then the track minus its first `skip_bytes` (alignment — see
/// `audio_alignment`). Same rationale as `write_h264_raw` — avoid the
/// whole-track Vec allocation.
async fn write_pcm_raw(
    track: &AudioTrackSnapshot,
    skip_bytes: u64,
    pad_bytes: u64,
    path: &Path,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let file = tokio::fs::File::create(path).await?;
    let mut writer = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    // Zero bytes are silence for every format WASAPI hands us (IEEE float
    // and signed integer PCM).
    let zeros = [0u8; 64 * 1024];
    let mut pad = pad_bytes as usize;
    while pad > 0 {
        let n = pad.min(zeros.len());
        writer.write_all(&zeros[..n]).await?;
        pad -= n;
    }
    let mut skip = skip_bytes as usize;
    for p in &track.packets {
        if skip >= p.data.len() {
            skip -= p.data.len();
            continue;
        }
        writer.write_all(&p.data[skip..]).await?;
        skip = 0;
    }
    writer.flush().await
}

/// How to line one audio track up with the video's first frame at `video_t0`
/// (both 100 ns PTS): `(bytes to drop from the front, bytes of silence to
/// prepend)` — whole sample frames either way.
///
/// The video starts at its first keyframe and each audio track wherever its
/// own ring happened to begin, so their first PTS differ — by 434 ms in one
/// field log. Raw PCM used to be muxed at t = 0 alongside the video, putting
/// audio that much early. Audio that starts first is trimmed; audio that
/// starts later is padded with silence, so every PCM input begins exactly at
/// the first frame. (Padding rather than ffmpeg's `-itsoffset`, which the
/// bundled build ignored for these raw PCM inputs — caught by the
/// self-test's `save_path` step.)
fn audio_alignment(
    audio_t0: i64,
    sample_rate: u32,
    bytes_per_frame: u64,
    total_bytes: u64,
    video_t0: i64,
) -> (u64, u64) {
    let frames = |gap: i64| (gap as f64 * sample_rate as f64 / 10_000_000.0).round() as u64;
    let lead = video_t0 - audio_t0;
    if lead > 0 {
        ((frames(lead) * bytes_per_frame).min(total_bytes), 0)
    } else {
        (0, frames(-lead) * bytes_per_frame)
    }
}

/// Resolve a sidecar binary (ffmpeg / ffprobe / etc.) across the layouts we
/// ship from:
///   - **Production (NSIS install)**: Tauri's bundler strips the target-triple
///     suffix on install, so the file sits next to the exe as plain
///     `<name>.exe`. This is the path used by friend installs from a release.
///   - **Production (raw `cargo tauri build` output)**: same dir as the exe,
///     also as `<name>.exe`.
///   - **`tauri dev`**: exe lives in `target/debug/`, sidecars stay in
///     `src-tauri/binaries/` with the full target-triple suffix preserved.
///
/// Resolution order: prod plain → prod suffixed (rare) → dev suffixed.
/// First miss falls through; only the final option is returned without an
/// `exists()` check so the spawn error surfaces with the path it tried.
fn sidecar_path(name: &str) -> Result<PathBuf, String> {
    let exe_dir = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .ok_or("no exe parent dir")?
        .to_path_buf();
    // Installed layout (NSIS strips the target-triple suffix).
    let prod_plain = exe_dir.join(format!("{name}.exe"));
    if prod_plain.exists() {
        return Ok(prod_plain);
    }
    // Defensive: some bundlers leave the suffix intact next to the exe.
    let prod_suffixed = exe_dir.join(format!("{name}-x86_64-pc-windows-msvc.exe"));
    if prod_suffixed.exists() {
        return Ok(prod_suffixed);
    }
    // `tauri dev` — exe is at target/debug/, sidecar at src-tauri/binaries/.
    let dev = exe_dir
        .join("..")
        .join("..")
        .join("binaries")
        .join(format!("{name}-x86_64-pc-windows-msvc.exe"));
    Ok(dev)
}

pub fn ffmpeg_path() -> Result<PathBuf, String> {
    sidecar_path("ffmpeg")
}

pub fn ffprobe_path() -> Result<PathBuf, String> {
    sidecar_path("ffprobe")
}

/// FFmpeg `-f` value for raw PCM in the given format.
fn pcm_demuxer_flag(format: &super::audio::AudioFormat) -> &'static str {
    if format.is_float {
        // Most WASAPI mix formats are 32-bit IEEE float.
        "f32le"
    } else {
        match format.bits_per_sample {
            16 => "s16le",
            24 => "s24le",
            32 => "s32le",
            _ => "s16le",
        }
    }
}

/// Defense-in-depth sanitization for user-supplied strings that flow into
/// either ffmpeg metadata args or diag log entries. Strips all control
/// characters (newlines, NUL, ESC, DEL, C1 controls) and caps the result at
/// `max` Unicode scalar values. Truncation is on char boundary (never
/// splits a multi-byte codepoint).
///
/// Why this exists: `track.name` originates from the frontend's audio
/// device-rename input, the WGC `DisplayName` of a game window, or our own
/// `"Game audio"` / `"Default output"` fallbacks. Any of those can in
/// principle contain control characters or be arbitrarily long. Without
/// truncation a 5000-char game window title would land verbatim in the
/// MP4 metadata title field, and a `\n`-bearing rename would leak a
/// newline into the diag log (corrupting the line-per-entry contract).
pub(super) fn truncate_for_metadata(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max * 4));
    let mut count = 0usize;
    for c in s.chars() {
        if count >= max {
            break;
        }
        if c.is_control() {
            continue;
        }
        out.push(c);
        count += 1;
    }
    out
}

/// Whether the SPS-rewrite pre-pass is needed for this encoder.
///
/// AMD's H.264 MFT writes a SPS VUI timing block that ffmpeg's H.264 parser
/// reads as half-rate (e.g. 30fps for a 60fps capture), which would double
/// the saved-clip duration. NVENC, QSV, and the software encoder write
/// correct SPS and don't need the rewrite — running it on them is ~7-10s of
/// wasted ffmpeg time per minute of clip (CBS has to parse every NAL header
/// to find the SPS).
///
/// Match is case-insensitive substring on common identifiers Microsoft +
/// vendors use in `MFT_FRIENDLY_NAME`. Empty string (encoder MFT didn't
/// expose a name) falls through to `true` so we don't ship a broken clip
/// when we can't tell — the cost is observable in the save log and the
/// post-save ffprobe (task 3.2) will warn-log if our guess was wrong.
pub(crate) fn needs_bsf_pass(encoder_name: &str) -> bool {
    if encoder_name.is_empty() {
        return true;
    }
    let lower = encoder_name.to_lowercase();
    lower.contains("amd") || lower.contains("amf")
}

/// Per-step timings for one `write_and_mux` invocation. Returned to the
/// caller so it can emit a diag breakdown like
/// `save · h264 130ms · pcm 22ms · bsf 800ms · ffmpeg 410ms · total 1342ms` —
/// pinpointing where a slow save spent its time.
pub struct SaveTimings {
    /// "in-process" (video + live-encoded AAC written straight to the
    /// output, no ffmpeg) or "ffmpeg" (fallback: a PCM track, or video the
    /// MP4 writer rejected).
    pub muxer: &'static str,
    pub h264_write_ms: u64,
    pub pcm_write_ms: u64,
    pub bsf_pass_ms: u64,
    pub ffmpeg_mux_ms: u64,
    pub probe_ms: u64,
    pub total_ms: u64,
    pub h264_bytes: u64,
    pub pcm_bytes: u64,
    /// Post-save ffprobe verification. `Some((probed_fps, duration_secs))`
    /// when the probe succeeded; `None` when ffprobe failed or didn't parse
    /// (probe is observability-only and never fails the save). Caller
    /// compares probed_fps against `effective_fps` (NOT the configured `fps`)
    /// and warn-logs on a >0.5fps mismatch.
    pub probed: Option<(f64, f64)>,
    /// Framerate the video was muxed at — computed from the actual encoded
    /// PTS span, not the worker's configured `fps`. When the encoder
    /// back-pressures below the configured rate (AMD's H.264 MFT under
    /// concurrent load is the observed case), the buffer ends up with N
    /// packets over a wall-clock span > N/fps, so muxing at the configured
    /// rate produces a video shorter than the wall-clock window it covers.
    /// Audio (captured at native sample rate) ends up longer than the
    /// video — visible to the user as waveform/video drift across the clip.
    /// Muxing at `effective_fps` instead keeps video duration == audio
    /// duration == wall-clock duration.
    pub effective_fps: f64,
    /// Video duration written to the timestamped MP4 (first frame to end of
    /// last), when that path ran; `None` on the raw H.264 fallback. The
    /// post-save check compares the probed duration against it — frame rate
    /// isn't meaningful there, since skipped slots make it variable.
    pub video_secs: Option<f64>,
}

/// Probe the muxed output and parse its first video stream's frame rate +
/// duration. Returns `None` on any failure (ffprobe missing, non-zero exit,
/// unparseable output). Quick — usually <100ms.
async fn probe_saved_clip(mp4: &Path) -> Option<(f64, f64)> {
    let probe = ffprobe_path().ok()?;
    let result = {
        let mut cmd = tokio::process::Command::new(&probe);
        cmd.args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=r_frame_rate,duration",
            "-of",
            "csv=p=0",
            mp4.to_string_lossy().as_ref(),
        ]);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);
        cmd.output().await.ok()?
    };
    if !result.status.success() {
        return None;
    }
    // Expected output format: "60/1,60.000000\n"
    let s = String::from_utf8_lossy(&result.stdout);
    let line = s.lines().next()?.trim();
    let mut parts = line.split(',');
    let rate = parts.next()?;
    let duration: f64 = parts.next()?.parse().ok()?;
    let mut rate_parts = rate.split('/');
    let num: f64 = rate_parts.next()?.parse().ok()?;
    let den: f64 = rate_parts.next()?.parse().ok()?;
    if den == 0.0 {
        return None;
    }
    Some((num / den, duration))
}

/// Write the snapshot to disk and mux into a single MP4 with video + N audio
/// tracks. Video is stream-copied; audio is encoded to AAC at 192kbps each.
///
/// `progress` is an optional `(AppHandle, save_id)` pair — when present, the
/// pipeline emits `replay://save-progress` events at each stage boundary so
/// the in-game overlay can reflect "writing → bsf → muxing → finalizing".
/// Pure-Rust call sites (`clippy-self-test`'s `save_path` step, test
/// harnesses) pass `None` and skip the events.
///
/// The clip is written as `name.partial.mp4` beside `out_mp4` and renamed
/// onto it only once it is whole. A save that fails part-way (a full disk,
/// most likely) leaves nothing: it used to leave a truncated file under
/// the clip's real name, which looked like any other clip.
#[allow(clippy::too_many_arguments)]
pub async fn write_and_mux(
    packets: &[VideoPacket],
    audio_tracks: &[AudioTrackSnapshot],
    fps: u32,
    encoder_name: &str,
    width: u32,
    height: u32,
    out_mp4: &Path,
    progress: Option<(&tauri::AppHandle, u64)>,
) -> Result<SaveTimings, String> {
    // Dropped without `commit` on any error below, which removes the file.
    let partial = crate::export::PartialOutput::new(&out_mp4.to_string_lossy());
    let timings = write_and_mux_to(
        packets,
        audio_tracks,
        fps,
        encoder_name,
        width,
        height,
        Path::new(&partial.path()),
        progress,
    )
    .await?;
    partial.commit()?;
    Ok(timings)
}

#[allow(clippy::too_many_arguments)]
async fn write_and_mux_to(
    packets: &[VideoPacket],
    audio_tracks: &[AudioTrackSnapshot],
    fps: u32,
    encoder_name: &str,
    width: u32,
    height: u32,
    out_mp4: &Path,
    progress: Option<(&tauri::AppHandle, u64)>,
) -> Result<SaveTimings, String> {
    use tauri::Emitter;
    let emit_stage = |stage: &str| {
        if let Some((app, save_id)) = progress {
            #[derive(serde::Serialize, Clone)]
            #[serde(rename_all = "camelCase")]
            struct P<'a> {
                id: u64,
                stage: &'a str,
            }
            let _ = app.emit("replay://save-progress", P { id: save_id, stage });
        }
    };
    use std::time::Instant;
    let total_start = Instant::now();
    if packets.is_empty() {
        return Err("buffer is empty".into());
    }

    // PTS-span diag for A/V sync diagnosis. Emits one line per stream
    // (video + each audio track) reporting first/last PTS and the implied
    // duration. PTS units are 100-ns; durations reported in seconds for
    // human readability. A user-reported "first 1s of audio missing" or
    // "audio drifts later than video" translates directly into a span
    // mismatch here — if `audio_dur` < `video_dur`, the audio will run out
    // before the video does in the muxed clip, and the shorter stream's
    // alignment with t=0 is what determines whether the gap is at the
    // start or the end (raw PCM and raw H.264 both ride at MP4 t=0).
    if let Some((app, _)) = progress {
        let to_secs = |pts: i64| (pts as f64) / 10_000_000.0;
        if packets.len() >= 2 {
            let v_first = packets.first().map(|p| p.pts).unwrap_or(0);
            let v_last = packets.last().map(|p| p.pts).unwrap_or(0);
            crate::diag(
                app,
                format!(
                    "[replay] save · video: {} pkts · pts [{:.3}s, {:.3}s] · span {:.3}s",
                    packets.len(),
                    to_secs(v_first),
                    to_secs(v_last),
                    to_secs(v_last - v_first),
                ),
            );
        }
        for (i, track) in audio_tracks.iter().enumerate() {
            if track.packets.len() >= 2 {
                let a_first = track.packets.first().map(|p| p.pts).unwrap_or(0);
                let a_last = track.packets.last().map(|p| p.pts).unwrap_or(0);
                let byte_dur = track_content_secs(track);
                crate::diag(
                    app,
                    format!(
                        "[replay] save · audio[{i}] \"{name}\": {pkts} pkts · pts [{first:.3}s, {last:.3}s] · pts-span {span:.3}s · byte-dur {bytes_dur:.3}s",
                        name = track.name,
                        pkts = track.packets.len(),
                        first = to_secs(a_first),
                        last = to_secs(a_last),
                        span = to_secs(a_last - a_first),
                        bytes_dur = byte_dur,
                    ),
                );
            } else if track.packets.is_empty() {
                crate::diag(
                    app,
                    format!(
                        "[replay] save · audio[{i}] \"{name}\": 0 pkts (track will be omitted)",
                        name = track.name
                    ),
                );
            }
        }
    }

    // Preferred: everything in-process — video with its real timestamps
    // plus the live-encoded AAC tracks, written straight to the output in
    // one sequential pass (moov first). No ffmpeg, no temp files, no audio
    // encode. Needs every captured track to be AAC; a PCM track (an endpoint
    // that refused conversion) or video the writer rejects (B-frames) takes
    // the ffmpeg path below.
    let all_aac = audio_tracks
        .iter()
        .all(|t| t.packets.is_empty() || matches!(t.format.codec, AudioCodec::Aac { .. }));
    if all_aac {
        emit_stage("muxing");
        match mux_in_process(packets, audio_tracks, width, height, out_mp4).await {
            Ok(m) => {
                if let Some((app, _)) = progress {
                    if m.skipped_leading > 0 {
                        crate::diag(
                            app,
                            format!(
                                "[replay] save · dropped {} leading packet(s) before the first keyframe",
                                m.skipped_leading
                            ),
                        );
                    }
                    for (i, captured, silent) in &m.aligned {
                        crate::diag(
                            app,
                            format!(
                                "[replay] save · audio[{i}] aligned to first video frame: {captured} AAC frames + {silent} silent"
                            ),
                        );
                    }
                }
                emit_stage("finalizing");
                let probe_start = Instant::now();
                let probed = probe_saved_clip(out_mp4).await;
                return Ok(SaveTimings {
                    muxer: "in-process",
                    h264_write_ms: m.mux_ms,
                    pcm_write_ms: 0,
                    bsf_pass_ms: 0,
                    ffmpeg_mux_ms: 0,
                    probe_ms: probe_start.elapsed().as_millis() as u64,
                    total_ms: total_start.elapsed().as_millis() as u64,
                    h264_bytes: packets.iter().map(|p| p.data.len() as u64).sum(),
                    pcm_bytes: m.audio_bytes,
                    probed,
                    effective_fps: effective_fps(packets, fps),
                    video_secs: Some(m.video_secs),
                });
            }
            // The disk or the folder refused the write. ffmpeg would be
            // writing to the same place: say so now.
            Err(e) if super::mp4::is_write_failure(&e) => {
                return Err(format!(
                    "couldn't write the clip — is the drive full or the folder read-only? ({e})"
                ));
            }
            Err(e) => {
                if let Some((app, _)) = progress {
                    crate::diag(
                        app,
                        format!("[replay] save · in-process mux unavailable ({e}) — using ffmpeg"),
                    );
                }
            }
        }
    }

    // Staging directory for `.h264` / `.fixed.h264` / `.aN.pcm` intermediates.
    // Kept under the OS temp dir (rather than next to the output MP4) so a
    // save to a slow/network/external drive doesn't pay double the IO — only
    // the final mux output lands at the user's save location. Per-save
    // subdir suffixed with wall-clock nanos so two saves in the same second
    // (e.g. hotkey mash) don't share temp files and clobber each other on
    // cleanup.
    let stem = out_mp4
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clippy-save");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let save_dir = std::env::temp_dir()
        .join("clippy-save")
        .join(format!("{stem}-{nanos}"));
    std::fs::create_dir_all(&save_dir)
        .map_err(|e| format!("create save temp dir {}: {e}", save_dir.display()))?;

    // Stage video. Preferred: an MP4 carrying every sample's real timestamp
    // (see `mp4`), so ffmpeg stream-copies it with no frame-rate guesswork or
    // SPS rewrite, and audio is aligned to the true first frame. Fallback —
    // the encoder emitted B-frames, or no usable keyframe — is the original
    // raw Annex B path.
    let h264_bytes: u64 = packets.iter().map(|p| p.data.len() as u64).sum();
    let video_start = Instant::now();
    let video_mp4_path = save_dir.join("video.mp4");
    let timestamped = {
        let owned: Vec<VideoPacket> = packets.to_vec();
        let path = video_mp4_path.clone();
        tokio::task::spawn_blocking(move || {
            super::mp4::write_video_mp4(&owned, width, height, &path)
        })
        .await
        .map_err(|e| format!("video mp4 task: {e}"))?
    };
    match (&timestamped, progress) {
        (Ok(v), Some((app, _))) if v.skipped_leading > 0 => crate::diag(
            app,
            format!(
                "[replay] save · dropped {} leading packet(s) before the first keyframe",
                v.skipped_leading
            ),
        ),
        (Err(e), Some((app, _))) => crate::diag(
            app,
            format!("[replay] save · timestamped MP4 unavailable ({e}) — using raw H.264 path"),
        ),
        _ => {}
    }
    let video_t0 = timestamped.as_ref().ok().map(|v| v.first_pts);
    let h264_write_ms;
    let mut bsf_pass_ms = 0;
    let mut args: Vec<String> = vec!["-y".into()];
    if video_t0.is_some() {
        h264_write_ms = video_start.elapsed().as_millis() as u64;
        args.push("-i".into());
        args.push(video_mp4_path.to_string_lossy().into_owned());
    } else {
        let (write_ms, bsf_ms) = stage_raw_h264(
            packets,
            fps,
            encoder_name,
            &save_dir,
            &emit_stage,
            &mut args,
        )
        .await?;
        h264_write_ms = write_ms;
        bsf_pass_ms = bsf_ms;
    }

    // Stage each audio track, aligned to the video's first frame when its
    // timestamp is known: AAC tracks (live-encoded) as ADTS for a stream
    // copy, PCM tracks (an endpoint that refused conversion) as raw PCM for
    // ffmpeg to encode.
    let pcm_start = Instant::now();
    let mut pcm_bytes: u64 = 0;
    let mut audio_inputs: Vec<(PathBuf, &AudioTrackSnapshot)> = Vec::new();
    for (i, track) in audio_tracks.iter().enumerate() {
        if track.packets.is_empty() {
            continue;
        }
        if let AudioCodec::Aac { silent_frame } = &track.format.codec {
            let path = save_dir.join(format!("a{i}.aac"));
            match stage_aac_track(track, silent_frame, video_t0, &path).await {
                Ok(Some((bytes, captured, silent))) => {
                    if let Some((app, _)) = progress {
                        crate::diag(
                            app,
                            format!(
                                "[replay] save · audio[{i}] aligned to first video frame: {captured} AAC frames + {silent} silent"
                            ),
                        );
                    }
                    pcm_bytes += bytes;
                    args.extend([
                        "-f".into(),
                        "aac".into(),
                        "-i".into(),
                        path.to_string_lossy().into_owned(),
                    ]);
                    audio_inputs.push((path, track));
                }
                Ok(None) => {} // nothing overlaps the video
                Err(e) => {
                    if let Some((app, _)) = progress {
                        crate::diag(
                            app,
                            format!("[replay] save · audio track {i} AAC write FAILED: {e} (track will be omitted)"),
                        );
                    }
                }
            }
            continue;
        }
        let total: u64 = track.packets.iter().map(|p| p.data.len() as u64).sum();
        let bytes_per_frame =
            (track.format.channels as u64) * (track.format.bits_per_sample as u64) / 8;
        let (skip, pad) = match video_t0 {
            Some(v0) => audio_alignment(
                track.packets[0].pts,
                track.format.sample_rate,
                bytes_per_frame.max(1),
                total,
                v0,
            ),
            None => (0, 0),
        };
        if let (Some(_), Some((app, _))) = (video_t0, progress) {
            let per_sec = bytes_per_frame * track.format.sample_rate as u64;
            let ms = |bytes: u64| (bytes * 1000).checked_div(per_sec).unwrap_or(0);
            crate::diag(
                app,
                format!(
                    "[replay] save · audio[{i}] aligned to first video frame: trimmed {}ms, padded {}ms",
                    ms(skip),
                    ms(pad)
                ),
            );
        }
        if skip >= total {
            continue; // nothing overlaps the video
        }
        let path = save_dir.join(format!("a{i}.pcm"));
        if let Err(e) = write_pcm_raw(track, skip, pad, &path).await {
            // Skip this track but keep going — better to save without audio
            // than to fail the whole save. Route through diag so "I picked
            // 4 devices but only got 3 in the MP4" has a trace.
            if let Some((app, _)) = progress {
                crate::diag(
                    app,
                    format!("[replay] save · audio track {i} PCM write FAILED: {e} (track will be omitted)"),
                );
            }
            continue;
        }
        pcm_bytes += total - skip + pad;
        push_pcm_input(&mut args, track, &path);
        audio_inputs.push((path, track));
    }
    let pcm_write_ms = pcm_start.elapsed().as_millis() as u64;

    // Frame rate the buffer actually ran at, for the save diag and the
    // post-save probe comparison (the legacy path also muxes at it).
    let effective_fps = effective_fps(packets, fps);

    let ffmpeg = ffmpeg_path()?;
    args.push("-c:v".into());
    args.push("copy".into());
    args.push("-map".into());
    args.push("0:v".into());
    push_audio_outputs(&mut args, &audio_inputs);
    args.push(out_mp4.to_string_lossy().into_owned());

    emit_stage("muxing");
    let mut cmd = tokio::process::Command::new(&ffmpeg);
    cmd.args(&args);
    // Suppress the flash-of-console-window when ffmpeg launches mid-game.
    // CREATE_NO_WINDOW (0x08000000) keeps the child process attached to no
    // console, which is what we want for a background mux during gameplay.
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let ffmpeg_start = Instant::now();
    let result = cmd.output().await;
    let ffmpeg_mux_ms = ffmpeg_start.elapsed().as_millis() as u64;

    // Best-effort cleanup regardless of mux outcome — single recursive remove
    // because every intermediate (.h264, .fixed.h264, .aN.pcm) lives in the
    // per-save subdir we created up top.
    let _ = tokio::fs::remove_dir_all(&save_dir).await;

    let out = result.map_err(|e| format!("ffmpeg spawn ({ffmpeg:?}): {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ffmpeg mux failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }

    emit_stage("finalizing");
    // Post-save ffprobe verification. Never blocks; returns None if probe
    // failed for any reason. Caller does the expected-vs-actual comparison.
    let probe_start = Instant::now();
    let probed = probe_saved_clip(out_mp4).await;
    let probe_ms = probe_start.elapsed().as_millis() as u64;

    Ok(SaveTimings {
        muxer: "ffmpeg",
        h264_write_ms,
        pcm_write_ms,
        bsf_pass_ms,
        ffmpeg_mux_ms,
        probe_ms,
        total_ms: total_start.elapsed().as_millis() as u64,
        h264_bytes,
        pcm_bytes,
        probed,
        effective_fps,
        video_secs: timestamped
            .as_ref()
            .ok()
            .map(|v| (v.end_pts - v.first_pts) as f64 / 10_000_000.0),
    })
}

/// Legacy video staging: raw Annex B H.264 (plus, for AMD, the SPS-rewrite
/// pre-pass), with the raw demuxer forced to the buffer's effective frame
/// rate. Only used when the timestamped MP4 can't be written. Pushes the
/// video input args; returns `(write ms, bsf ms)`.
async fn stage_raw_h264(
    packets: &[VideoPacket],
    fps: u32,
    encoder_name: &str,
    save_dir: &Path,
    emit_stage: &(dyn Fn(&str) + Sync),
    args: &mut Vec<String>,
) -> Result<(u64, u64), String> {
    use std::time::Instant;
    let h264_path = save_dir.join("raw.h264");
    let h264_start = Instant::now();
    if let Err(e) = write_h264_raw(packets, &h264_path).await {
        let _ = tokio::fs::remove_dir_all(save_dir).await;
        return Err(format!("write h264: {e}"));
    }
    let h264_write_ms = h264_start.elapsed().as_millis() as u64;

    let ffmpeg = ffmpeg_path()?;
    // AMD's H.264 MFT writes SPS VUI timing that ffmpeg's parser reads as
    // half rate (e.g. 30fps for 60fps), doubling the clip duration; rewrite
    // the SPS in a pre-pass before the main mux reads it. An output bsf
    // can't fix it — it runs after packets already carry the wrong PTS.
    let needs_bsf = needs_bsf_pass(encoder_name);
    let bsf_start = Instant::now();
    let mux_input_path: PathBuf = if needs_bsf {
        emit_stage("bsf");
        let h264_fixed_path = save_dir.join("fixed.h264");
        let bsf_result = {
            let mut cmd = tokio::process::Command::new(&ffmpeg);
            cmd.args([
                "-y",
                "-i",
                h264_path.to_string_lossy().as_ref(),
                "-c",
                "copy",
                "-bsf:v",
                &format!(
                    "h264_metadata=tick_rate={}:fixed_frame_rate_flag=1",
                    fps * 2
                ),
                "-f",
                "h264",
                h264_fixed_path.to_string_lossy().as_ref(),
            ]);
            #[cfg(windows)]
            cmd.creation_flags(0x08000000);
            cmd.output().await
        };
        match &bsf_result {
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(save_dir).await;
                return Err(format!("ffmpeg sps-rewrite spawn ({ffmpeg:?}): {e}"));
            }
            Ok(out) if !out.status.success() => {
                let _ = tokio::fs::remove_dir_all(save_dir).await;
                return Err(format!(
                    "ffmpeg sps-rewrite failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            _ => {}
        }
        h264_fixed_path
    } else {
        h264_path
    };
    let bsf_pass_ms = bsf_start.elapsed().as_millis() as u64;

    // Raw H.264 has no timestamps: `-r` (input option) makes the demuxer
    // generate them at the buffer's effective rate, overriding the
    // bsf-declared SPS rate; `-framerate` covers streams with no VUI timing.
    let rate = format!("{:.4}", effective_fps(packets, fps));
    args.extend([
        "-r".into(),
        rate.clone(),
        "-framerate".into(),
        rate,
        "-f".into(),
        "h264".into(),
        "-i".into(),
        mux_input_path.to_string_lossy().into_owned(),
    ]);
    Ok((h264_write_ms, bsf_pass_ms))
}

/// Frames per second the buffer actually ran at: packet count over the PTS
/// span (below the configured rate when the encoder skipped slots). Falls
/// back to `fps` for spans too short to measure.
fn effective_fps(packets: &[VideoPacket], fps: u32) -> f64 {
    if packets.len() >= 2 {
        let first_pts = packets.first().map(|p| p.pts).unwrap_or(0);
        let last_pts = packets.last().map(|p| p.pts).unwrap_or(0);
        let span_secs = ((last_pts - first_pts) as f64 / 10_000_000.0).max(0.0);
        if span_secs >= 0.5 {
            return (packets.len() as f64 / span_secs).max(1.0);
        }
    }
    fps as f64
}

/// What `mux_in_process` did, for the save diag.
struct InProcessMux {
    mux_ms: u64,
    audio_bytes: u64,
    video_secs: f64,
    skipped_leading: usize,
    /// `(track index, captured frames, silent frames)` per written track.
    aligned: Vec<(usize, usize, usize)>,
}

/// Write video + every AAC track straight to `out_mp4` (see `mp4`), each
/// audio track laid onto the timeline of the video's first keyframe by
/// `aac::align_frames`. Runs on a blocking thread — it writes the whole clip.
async fn mux_in_process(
    packets: &[VideoPacket],
    audio_tracks: &[AudioTrackSnapshot],
    width: u32,
    height: u32,
    out_mp4: &Path,
) -> Result<InProcessMux, String> {
    let packets = packets.to_vec();
    let audio_tracks = audio_tracks.to_vec();
    let out = out_mp4.to_path_buf();
    tokio::task::spawn_blocking(move || {
        use super::aac::{align_frames, frame_duration, FrameRef};
        use super::mp4::{write_mp4, AudioTrackInput};
        let start = std::time::Instant::now();
        let v0 = packets
            .iter()
            .find(|p| p.is_keyframe)
            .map(|p| p.pts)
            .ok_or("no keyframe in buffer")?;
        let mut inputs = Vec::new();
        let mut aligned = Vec::new();
        let mut audio_bytes = 0u64;
        for (i, t) in audio_tracks.iter().enumerate() {
            let AudioCodec::Aac { silent_frame } = &t.format.codec else {
                continue;
            };
            if t.packets.is_empty() {
                continue;
            }
            let pts: Vec<i64> = t.packets.iter().map(|p| p.pts).collect();
            let refs = align_frames(&pts, v0, frame_duration(t.format.sample_rate));
            if refs.is_empty() {
                continue;
            }
            let silent = refs.iter().filter(|r| **r == FrameRef::Silent).count();
            let frames: Vec<&[u8]> = refs
                .iter()
                .map(|r| match r {
                    FrameRef::Captured(k) => &*t.packets[*k].data,
                    FrameRef::Silent => &**silent_frame,
                })
                .collect();
            audio_bytes += frames.iter().map(|f| f.len() as u64).sum::<u64>();
            aligned.push((i, refs.len() - silent, silent));
            inputs.push(AudioTrackInput {
                name: &t.name,
                sample_rate: t.format.sample_rate,
                channels: t.format.channels,
                frames,
            });
        }
        let v = write_mp4(&packets, width, height, &inputs, &out)?;
        Ok(InProcessMux {
            mux_ms: start.elapsed().as_millis() as u64,
            audio_bytes,
            video_secs: (v.end_pts - v.first_pts) as f64 / 10_000_000.0,
            skipped_leading: v.skipped_leading,
            aligned,
        })
    })
    .await
    .map_err(|e| format!("mux task: {e}"))?
}

/// Write one live-encoded AAC track as ADTS, laid onto a gapless timeline
/// from the video's first frame (`aac::align_frames`: trimmed to it, padded
/// with silent frames when it starts later, internal gaps filled). Without a
/// video timestamp (raw H.264 fallback) the track keeps its own start, with
/// gaps still filled. Returns `(bytes, captured frames, silent frames)`, or
/// `None` when nothing overlaps the video.
async fn stage_aac_track(
    track: &AudioTrackSnapshot,
    silent_frame: &[u8],
    video_t0: Option<i64>,
    path: &Path,
) -> std::io::Result<Option<(u64, usize, usize)>> {
    use super::aac::{adts_header, align_frames, frame_duration, FrameRef};
    use tokio::io::AsyncWriteExt;
    let (rate, ch) = (track.format.sample_rate, track.format.channels);
    let pts: Vec<i64> = track.packets.iter().map(|p| p.pts).collect();
    let refs = align_frames(&pts, video_t0.unwrap_or(pts[0]), frame_duration(rate));
    if refs.is_empty() {
        return Ok(None);
    }
    let file = tokio::fs::File::create(path).await?;
    let mut w = tokio::io::BufWriter::with_capacity(256 * 1024, file);
    let (mut bytes, mut captured, mut silent) = (0u64, 0usize, 0usize);
    for r in refs {
        let frame: &[u8] = match r {
            FrameRef::Captured(i) => {
                captured += 1;
                &track.packets[i].data
            }
            FrameRef::Silent => {
                silent += 1;
                silent_frame
            }
        };
        let header = adts_header(rate, ch, frame.len()).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "AAC frame too large for ADTS",
            )
        })?;
        w.write_all(&header).await?;
        w.write_all(frame).await?;
        bytes += (header.len() + frame.len()) as u64;
    }
    w.flush().await?;
    Ok(Some((bytes, captured, silent)))
}

/// Seconds of audio a track's packets hold.
fn track_content_secs(track: &AudioTrackSnapshot) -> f64 {
    let f = &track.format;
    match f.codec {
        AudioCodec::Aac { .. } => {
            track.packets.len() as f64 * super::aac::FRAME_SAMPLES as f64 / f.sample_rate as f64
        }
        AudioCodec::Pcm => {
            let bytes: usize = track.packets.iter().map(|p| p.data.len()).sum();
            let per_sec = f.channels as u64 * f.bits_per_sample as u64 / 8 * f.sample_rate as u64;
            if per_sec > 0 {
                bytes as f64 / per_sec as f64
            } else {
                0.0
            }
        }
    }
}

/// ffmpeg input args for one raw PCM track.
fn push_pcm_input(args: &mut Vec<String>, track: &AudioTrackSnapshot, path: &Path) {
    args.push("-f".into());
    args.push(pcm_demuxer_flag(&track.format).into());
    args.push("-ar".into());
    args.push(track.format.sample_rate.to_string());
    args.push("-ac".into());
    args.push(track.format.channels.to_string());
    // Tell ffmpeg the channel layout for surround inputs. Without this, the
    // AAC encoder writes a bitstream ffmpeg's own decoder later flags as
    // "incorrectly encoded 7.1 channel layout" (it defaulted to 7.1(wide)
    // but the source was standard 7.1 = FL FR FC LFE BL BR SL SR).
    let layout: Option<&str> = match track.format.channels {
        1 => Some("mono"),
        2 => Some("stereo"),
        6 => Some("5.1"),
        8 => Some("7.1"),
        _ => None,
    };
    if let Some(l) = layout {
        args.push("-channel_layout".into());
        args.push(l.into());
    }
    args.push("-i".into());
    args.push(path.to_string_lossy().into_owned());
}

/// ffmpeg output args mapping each staged PCM input (input index i + 1) to
/// an AAC stream with a channel-scaled bitrate and its track name.
fn push_audio_outputs(args: &mut Vec<String>, inputs: &[(PathBuf, &AudioTrackSnapshot)]) {
    if inputs.is_empty() {
        return;
    }
    for (i, (_, track)) in inputs.iter().enumerate() {
        args.push("-map".into());
        args.push(format!("{}:a", i + 1));
        if let AudioCodec::Aac { .. } = track.format.codec {
            // Encoded live in the capture thread — copy as-is.
            args.push(format!("-c:a:{i}"));
            args.push("copy".into());
        } else {
            // max(192k, 96k per channel): 192k for stereo, scaling up for
            // the surround formats an unconverted endpoint can deliver — a
            // flat 192k is audibly starved at 8 channels.
            let bitrate_kbps = std::cmp::max(192_u32, 96_u32 * track.format.channels as u32);
            args.push(format!("-c:a:{i}"));
            args.push("aac".into());
            args.push(format!("-b:a:{i}"));
            args.push(format!("{}k", bitrate_kbps));
        }
        // Friendly name as stream metadata so the editor's mixer shows it
        // instead of "Track 1 / Track 2". Sanitized — it comes from the
        // rename UI and WGC DisplayName.
        let safe_name = truncate_for_metadata(&track.name, 128);
        if !safe_name.is_empty() {
            args.push(format!("-metadata:s:a:{i}"));
            args.push(format!("title={safe_name}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---------- needs_bsf_pass coverage ----------
    //
    // The gate decides whether the save pipeline pays ~7-10s of ffmpeg
    // pre-pass per minute of clip. Wrong "false" → AMD-style clips ship
    // with broken duration. Wrong "true" → 40s of wasted work on every
    // save. Both regressions are invisible at the unit-test level without
    // these.

    #[test]
    fn bsf_required_for_amd_friendly_name() {
        // Observed encoder names from our dev machine; AMD MFT writes the
        // half-rate SPS that the pre-pass fixes.
        assert!(needs_bsf_pass("AMDh264Encoder"));
        assert!(needs_bsf_pass("AMD H.264 Encoder MFT"));
        assert!(needs_bsf_pass("AMF H.264 Encoder"));
        assert!(needs_bsf_pass("amd h264 hardware encoder"));
    }

    #[test]
    fn bsf_skipped_for_nvidia_intel_software() {
        // These vendors write spec-conformant SPS — skipping saves the
        // CBS parse pass.
        assert!(!needs_bsf_pass("NVIDIA H.264 Encoder MFT"));
        assert!(!needs_bsf_pass("Intel® Quick Sync Video H.264 Encoder MFT"));
        assert!(!needs_bsf_pass("Intel Hardware H.264 Encoder MFT"));
        assert!(!needs_bsf_pass("Microsoft H264 Video Encoder MFT"));
    }

    #[test]
    fn bsf_defaults_to_running_when_name_unknown() {
        // Empty string = MF didn't expose a friendly name. Run the pass
        // defensively so a clip from an unknown vendor isn't shipped with
        // broken timing.
        assert!(needs_bsf_pass(""));
    }

    #[test]
    fn bsf_match_is_case_insensitive() {
        assert!(needs_bsf_pass("amd"));
        assert!(needs_bsf_pass("AMD"));
        assert!(needs_bsf_pass("AmD"));
        assert!(needs_bsf_pass("amf"));
        assert!(needs_bsf_pass("AMF"));
    }

    // ---------- truncate_for_metadata coverage ----------

    #[test]
    fn truncate_caps_at_max_chars() {
        assert_eq!(truncate_for_metadata("abcdefghij", 5), "abcde");
        assert_eq!(truncate_for_metadata("abcdefghij", 10), "abcdefghij");
        assert_eq!(truncate_for_metadata("abcdefghij", 100), "abcdefghij");
    }

    #[test]
    fn truncate_strips_control_chars() {
        // Newlines, CR, NUL, tabs, ESC — all dropped without occupying a slot
        // in the char budget.
        let dirty = "good\nname\rwith\tcontrol\x00chars";
        assert_eq!(
            truncate_for_metadata(dirty, 128),
            "goodnamewithcontrolchars"
        );
        // C1 controls (0x80-0x9F) also stripped.
        assert_eq!(truncate_for_metadata("hi\u{0085}there", 128), "hithere");
    }

    #[test]
    fn truncate_strips_dont_count_against_budget() {
        // If we have 10 letters interleaved with newlines, max=5 should
        // still return 5 letters (not stop early because of the strips).
        assert_eq!(truncate_for_metadata("a\nb\nc\nd\ne\nf\ng", 5), "abcde");
    }

    #[test]
    fn truncate_preserves_unicode_on_char_boundary() {
        // Multi-byte codepoints count as one char each. Cap at 3 chars on
        // a 9-byte 3-emoji string returns all three.
        let emojis = "🎮🎯🎲";
        assert_eq!(truncate_for_metadata(emojis, 3), "🎮🎯🎲");
        assert_eq!(truncate_for_metadata(emojis, 2), "🎮🎯");
        // Mixed: ASCII + multi-byte. Cap at 4 chars.
        assert_eq!(truncate_for_metadata("abc🎮def", 4), "abc🎮");
    }

    #[test]
    fn truncate_handles_empty_input() {
        assert_eq!(truncate_for_metadata("", 128), "");
    }

    #[test]
    fn truncate_handles_zero_max() {
        assert_eq!(truncate_for_metadata("anything", 0), "");
    }

    #[test]
    fn truncate_preserves_normal_punctuation_and_space() {
        // " ", "-", quotes, punctuation are all NOT control chars — kept.
        let s = "Stream A - \"Game Audio\" #1!";
        assert_eq!(truncate_for_metadata(s, 128), s);
    }

    // ---------- audio_alignment ----------

    const SEC: i64 = 10_000_000;

    #[test]
    fn audio_starting_early_is_trimmed_to_the_frame() {
        // 434 ms early at 48 kHz stereo f32 (8 bytes/frame).
        let (skip, pad) = audio_alignment(0, 48_000, 8, 10_000_000, SEC * 434 / 1000);
        assert_eq!(skip, 20_832 * 8);
        assert_eq!(pad, 0);
    }

    #[test]
    fn audio_starting_late_is_padded_with_silence() {
        let (skip, pad) = audio_alignment(SEC / 4, 48_000, 8, 10_000_000, 0);
        assert_eq!(skip, 0);
        assert_eq!(pad, 12_000 * 8);
    }

    #[test]
    fn trim_never_exceeds_the_track() {
        let (skip, _) = audio_alignment(0, 48_000, 8, 1_000, SEC);
        assert_eq!(skip, 1_000);
    }
}
