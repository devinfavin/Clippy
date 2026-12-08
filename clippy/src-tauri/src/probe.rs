use serde::{Deserialize, Serialize};
use tauri::AppHandle;
use tauri_plugin_shell::process::CommandEvent;
use tauri_plugin_shell::ShellExt;

use crate::diag::diag;
use crate::helpers::basename;
use crate::proxy::{proxy_cache_key, proxy_dir};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AudioTrack {
    /// Stream index *within the audio streams only* (0 = first audio track).
    /// This is what ffmpeg's `0:a:N` selector wants, NOT the absolute stream
    /// index, which differs across containers.
    index: usize,
    codec: String,
    channels: u32,
    /// Channel layout string from ffprobe (e.g. "stereo", "5.1"). Optional —
    /// some containers don't report it.
    layout: Option<String>,
    /// Title from stream metadata. SteelSeries Sonar / OBS often set this to
    /// "Game" / "Mic" / "Discord" etc; we surface it verbatim. None → fall
    /// back to "Track N+1" in the UI.
    title: Option<String>,
    language: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct VideoInfo {
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_codec: String,
    /// First audio codec (kept for back-compat). Use `audio_tracks` for the
    /// full list when handling multi-track sources.
    pub audio_codec: Option<String>,
    pub audio_tracks: Vec<AudioTrack>,
    pub container: String,
    pub bit_rate_bps: Option<u64>,
}

fn parse_rate(s: &str) -> f64 {
    let parts: Vec<&str> = s.split('/').collect();
    if parts.len() == 2 {
        let num: f64 = parts[0].parse().unwrap_or(0.0);
        let den: f64 = parts[1].parse().unwrap_or(1.0);
        if den == 0.0 {
            0.0
        } else {
            num / den
        }
    } else {
        s.parse().unwrap_or(0.0)
    }
}

async fn probe_video_inner(app: &AppHandle, path: &str) -> Result<VideoInfo, String> {
    let t0 = std::time::Instant::now();
    let output = app
        .shell()
        .sidecar("ffprobe")
        .map_err(|e| e.to_string())?
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
            path,
        ])
        .output()
        .await
        .map_err(|e| e.to_string())?;

    if !output.status.success() {
        return Err(format!(
            "ffprobe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| e.to_string())?;

    let format = json.get("format").ok_or("no format section")?;
    let duration_secs: f64 = format
        .get("duration")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.0);
    let container = format
        .get("format_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let bit_rate_bps = format
        .get("bit_rate")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<u64>().ok());

    let streams = json
        .get("streams")
        .and_then(|v| v.as_array())
        .ok_or("no streams")?;

    let video_stream = streams
        .iter()
        .find(|s| s.get("codec_type").and_then(|v| v.as_str()) == Some("video"))
        .ok_or("no video stream")?;

    // Walk every audio stream and build the per-track list. Index here is
    // a-stream-relative (0..N), matching ffmpeg's `0:a:N` selector.
    let mut audio_tracks: Vec<AudioTrack> = Vec::new();
    for s in streams.iter() {
        if s.get("codec_type").and_then(|v| v.as_str()) != Some("audio") {
            continue;
        }
        let idx = audio_tracks.len();
        let codec = s
            .get("codec_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let channels = s.get("channels").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let layout = s
            .get("channel_layout")
            .and_then(|v| v.as_str())
            .map(String::from);
        let tags = s.get("tags");
        // Read `title` first (MKV, NUT, other containers — standard key),
        // fall back to `name` (ffmpeg's MP4 mov muxer routes per-stream
        // -metadata title=X into the track's `udta` atom under the key
        // `name`, which is what ffprobe surfaces for MP4 saves coming
        // out of Clippy's replay pipeline).
        let title = tags
            .and_then(|t| t.get("title").or_else(|| t.get("name")))
            .and_then(|v| v.as_str())
            .map(String::from);
        let language = tags
            .and_then(|t| t.get("language"))
            .and_then(|v| v.as_str())
            .map(String::from);
        audio_tracks.push(AudioTrack {
            index: idx,
            codec,
            channels,
            layout,
            title,
            language,
        });
    }

    let width = video_stream
        .get("width")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let height = video_stream
        .get("height")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as u32;
    let video_codec = video_stream
        .get("codec_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let r_frame_rate = video_stream
        .get("r_frame_rate")
        .and_then(|v| v.as_str())
        .unwrap_or("0/1");
    let fps = parse_rate(r_frame_rate);
    let audio_codec = audio_tracks.first().map(|t| t.codec.clone());
    let info = VideoInfo {
        duration_secs,
        width,
        height,
        fps,
        video_codec: video_codec.clone(),
        audio_codec: audio_codec.clone(),
        audio_tracks: audio_tracks.clone(),
        container: container.clone(),
        bit_rate_bps,
    };
    diag(
        app,
        format!(
            "probe: {} → {}/{}, {}×{} @ {:.2}fps, {} audio track(s), {:.1}s ({}ms)",
            basename(path),
            video_codec,
            audio_codec.as_deref().unwrap_or("none"),
            width,
            height,
            fps,
            audio_tracks.len(),
            duration_secs,
            t0.elapsed().as_millis(),
        ),
    );
    Ok(info)
}

#[tauri::command]
pub async fn probe_video(app: AppHandle, path: String) -> Result<VideoInfo, String> {
    probe_video_inner(&app, &path).await
}

const WAVEFORM_BINS: usize = 4000;

/// List the timestamps (in seconds) of every video keyframe in the source.
/// Cached per source-fingerprint as a binary f32 blob; second-open is free.
/// Frontend uses these to draw faint tick marks on the timeline so the user
/// can see where stream-copy cuts will actually snap.
#[tauri::command]
pub async fn probe_keyframes(app: AppHandle, path: String) -> Result<Vec<f32>, String> {
    let t0 = std::time::Instant::now();
    let key = proxy_cache_key(&path)?;
    let cache_path = proxy_dir(&app)?.join(format!("{}.kf.f32", &key[..32]));
    if cache_path.exists() {
        if let Ok(bytes) = std::fs::read(&cache_path) {
            if bytes.len() % 4 == 0 {
                let mut out = Vec::with_capacity(bytes.len() / 4);
                for i in (0..bytes.len()).step_by(4) {
                    let arr: [u8; 4] = bytes[i..i + 4]
                        .try_into()
                        .map_err(|_| "bad cache slice".to_string())?;
                    out.push(f32::from_le_bytes(arr));
                }
                diag(
                    &app,
                    format!(
                        "[keyframes] HIT · {} ({} kf, {}ms)",
                        basename(&path),
                        out.len(),
                        t0.elapsed().as_millis()
                    ),
                );
                return Ok(out);
            }
        }
    }

    // ffprobe: walk video packets, keep only those with the keyframe flag
    // (`pict_type=I`). Stream as CSV for compactness.
    // Reads the whole file: stopped if another file is opened meanwhile.
    let args = [
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-skip_frame",
        "nokey",
        "-show_entries",
        "frame=pts_time",
        "-of",
        "csv=print_section=0",
        &path,
    ];
    let stdout = crate::ffmpeg::run_collect(
        &app,
        "ffprobe",
        crate::ffmpeg::JobKind::Source(path.clone()),
        args.iter().map(|a| a.to_string()).collect(),
    )
    .await
    .map_err(|e| {
        if crate::ffmpeg::is_cancelled(&e) {
            e
        } else {
            format!("ffprobe (keyframes) failed: {e}")
        }
    })?;
    let mut keyframes: Vec<f32> = Vec::new();
    for line in stdout.lines() {
        let s = line.trim();
        if s.is_empty() || s == "N/A" {
            continue;
        }
        if let Ok(v) = s.parse::<f32>() {
            keyframes.push(v);
        }
    }

    // Cache as raw little-endian f32s.
    let mut buf = Vec::with_capacity(keyframes.len() * 4);
    for &v in &keyframes {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    let _ = std::fs::write(&cache_path, &buf);

    diag(
        &app,
        format!(
            "[keyframes] MISS · {} ({} kf, {}ms)",
            basename(&path),
            keyframes.len(),
            t0.elapsed().as_millis()
        ),
    );
    Ok(keyframes)
}

/// Read the cached keyframe table (built by `probe_keyframes`) and return the
/// largest keyframe time that is <= `target_secs`. Returns `None` if no cache
/// exists yet or no keyframe precedes the target.
///
/// Used by the export pipeline's stream-copy paths to align in-points with
/// packet boundaries. Without this, ffmpeg input-seek snaps video to the
/// nearest prior keyframe but writes audio starting at the exact requested
/// time, producing audible A/V desync proportional to the keyframe interval
/// (~0.5–1s with OBS-default 1s keyframes).
pub(crate) fn snap_to_prior_keyframe(
    app: &AppHandle,
    src_path: &str,
    target_secs: f64,
) -> Option<f64> {
    let key = proxy_cache_key(src_path).ok()?;
    let cache_path = proxy_dir(app).ok()?.join(format!("{}.kf.f32", &key[..32]));
    let bytes = std::fs::read(&cache_path).ok()?;
    if bytes.is_empty() || bytes.len() % 4 != 0 {
        return None;
    }
    let target_f32 = target_secs as f32;
    let mut best: Option<f32> = None;
    for i in (0..bytes.len()).step_by(4) {
        let arr: [u8; 4] = bytes[i..i + 4].try_into().ok()?;
        let v = f32::from_le_bytes(arr);
        if v <= target_f32 && best.is_none_or(|b| v > b) {
            best = Some(v);
        }
    }
    best.map(|v| v as f64)
}

/// Sample rate the waveform is measured at. Peaks don't need more.
const WAVEFORM_RATE: u32 = 8000;

/// One track's waveform: `WAVEFORM_BINS` values in [0, 1], each the largest
/// sample magnitude over its slice of the timeline.
#[derive(Serialize, Clone, Debug)]
pub struct TrackWaveform {
    track_index: u32,
    bins: Vec<f32>,
}

/// Turns interleaved s16le PCM, as it streams in, into peaks per bin for
/// each channel, without holding the PCM: an hour of one 8 kHz channel is
/// 57 MB.
struct Peaks {
    channels: usize,
    /// Bins per frame: `WAVEFORM_BINS` over the frames a full-length track has.
    scale: f64,
    bins: Vec<Vec<f32>>,
    /// The start of a frame whose rest hasn't arrived yet.
    pending: Vec<u8>,
    frames_seen: u64,
}

impl Peaks {
    fn new(channels: usize, duration_secs: f64) -> Self {
        let total_frames = (duration_secs * WAVEFORM_RATE as f64).max(1.0);
        Self {
            channels,
            scale: WAVEFORM_BINS as f64 / total_frames,
            bins: vec![vec![0.0; WAVEFORM_BINS]; channels],
            pending: Vec::new(),
            frames_seen: 0,
        }
    }

    /// Bytes as they arrive. A chunk can end anywhere, mid-sample included.
    fn push(&mut self, mut bytes: &[u8]) {
        let frame_len = self.channels * 2;
        if !self.pending.is_empty() {
            let need = frame_len - self.pending.len();
            let take = need.min(bytes.len());
            self.pending.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
            if self.pending.len() < frame_len {
                return;
            }
            let frame = std::mem::take(&mut self.pending);
            self.frame(&frame);
        }
        let mut frames = bytes.chunks_exact(frame_len);
        for frame in &mut frames {
            self.frame(frame);
        }
        self.pending.extend_from_slice(frames.remainder());
    }

    fn frame(&mut self, frame: &[u8]) {
        // Audio running past the container's duration lands in the last bin.
        let bin = ((self.frames_seen as f64 * self.scale) as usize).min(WAVEFORM_BINS - 1);
        for (ch, &sample) in frame.as_chunks::<2>().0.iter().enumerate() {
            let amp = i16::from_le_bytes(sample).unsigned_abs() as f32 / 32768.0;
            let slot = &mut self.bins[ch][bin];
            if amp > *slot {
                *slot = amp;
            }
        }
        self.frames_seen += 1;
    }

    fn seconds(&self) -> f64 {
        self.frames_seen as f64 / WAVEFORM_RATE as f64
    }
}

/// ffmpeg arguments that decode `tracks` in one read of the file and write
/// them to stdout as s16le PCM, one channel per track in the order given.
///
/// One pass, however many tracks: each track used to get its own ffmpeg,
/// and each of those read the whole file, alongside the track extraction
/// and the keyframe probe doing the same.
///
/// Every track is padded with silence and the output cut at the file's
/// duration: merging otherwise stops at the shortest track, and a track
/// that ends early would truncate all the others.
fn waveform_args(path: &str, tracks: &[u32], duration_secs: f64) -> Vec<String> {
    let mut graph = String::new();
    for (ch, track) in tracks.iter().enumerate() {
        graph.push_str(&format!(
            "[0:a:{track}]aresample={WAVEFORM_RATE},\
             aformat=sample_fmts=s16:channel_layouts=mono,apad[w{ch}];"
        ));
    }
    for ch in 0..tracks.len() {
        graph.push_str(&format!("[w{ch}]"));
    }
    graph.push_str(&format!("amerge=inputs={}[out]", tracks.len()));
    [
        "-y",
        "-hide_banner",
        "-loglevel",
        "error",
        "-i",
        path,
        "-filter_complex",
        &graph,
        "-map",
        "[out]",
        "-vn",
        "-t",
        &format!("{duration_secs:.3}"),
        "-f",
        "s16le",
        "-",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}

/// Decode `tracks` and return each one's bins, in the order given.
async fn decode_peaks(
    app: &AppHandle,
    path: &str,
    tracks: &[u32],
    duration_secs: f64,
) -> Result<(Vec<Vec<f32>>, f64), String> {
    // `set_raw_out` is essential: the shell plugin's default line mode splits
    // stdout at every 0x0A/0x0D byte, which in binary PCM means ~128-byte
    // chunks pushed one at a time through a capacity-1 channel — close to a
    // million handoffs for a 2h track.
    let sidecar = app.shell().sidecar("ffmpeg").map_err(|e| e.to_string())?;
    let (mut rx, child) = sidecar
        .set_raw_out(true)
        .args(waveform_args(path, tracks, duration_secs))
        .spawn()
        .map_err(|e| e.to_string())?;
    // A full decode of the tracks: stopped if another file is opened.
    let job = crate::ffmpeg::track(crate::ffmpeg::JobKind::Source(path.to_string()), child);

    let mut peaks = Peaks::new(tracks.len(), duration_secs);
    let mut stderr_buf = String::new();
    while let Some(event) = rx.recv().await {
        match event {
            CommandEvent::Stdout(bytes) => peaks.push(&bytes),
            CommandEvent::Stderr(bytes) => {
                stderr_buf.push_str(&String::from_utf8_lossy(&bytes));
            }
            CommandEvent::Terminated(payload) => {
                if job.killed() {
                    return Err(crate::ffmpeg::CANCELLED.into());
                }
                if payload.code != Some(0) {
                    return Err(format!(
                        "waveform extract failed (code {:?}): {}",
                        payload.code, stderr_buf
                    ));
                }
                break;
            }
            _ => {}
        }
    }
    if job.killed() {
        // Half a waveform must not be cached as the whole one.
        return Err(crate::ffmpeg::CANCELLED.into());
    }
    let seconds = peaks.seconds();
    Ok((peaks.bins, seconds))
}

fn read_waveform_cache(path: &std::path::Path) -> Option<Vec<f32>> {
    let bytes = std::fs::read(path).ok()?;
    (bytes.len() == WAVEFORM_BINS * 4).then(|| {
        bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&b| f32::from_le_bytes(b))
            .collect()
    })
}

fn write_waveform_cache(path: &std::path::Path, bins: &[f32]) {
    let buf: Vec<u8> = bins.iter().flat_map(|v| v.to_le_bytes()).collect();
    let _ = std::fs::write(path, buf);
}

/// The peak-amplitude waveform of every audio track, for the timeline.
/// Cached per (source, track) on disk, so reopening the file is instant;
/// the tracks not cached yet are all decoded in a single pass.
#[tauri::command]
pub async fn extract_waveforms(
    app: AppHandle,
    path: String,
    info: VideoInfo,
) -> Result<Vec<TrackWaveform>, String> {
    let t0 = std::time::Instant::now();
    if info.audio_tracks.is_empty() {
        // Nothing to draw, which the timeline shows as a flat first track.
        return Ok(vec![TrackWaveform {
            track_index: 0,
            bins: vec![0.0; WAVEFORM_BINS],
        }]);
    }
    let key = proxy_cache_key(&path)?;
    let dir = proxy_dir(&app)?;
    let cache_path = |track: u32| dir.join(format!("{}.wave-{}.f32", &key[..32], track));

    let mut out: Vec<TrackWaveform> = Vec::new();
    let mut missing: Vec<u32> = Vec::new();
    for track in info.audio_tracks.iter().map(|t| t.index as u32) {
        match read_waveform_cache(&cache_path(track)) {
            Some(bins) => out.push(TrackWaveform {
                track_index: track,
                bins,
            }),
            None => missing.push(track),
        }
    }
    if missing.is_empty() {
        diag(
            &app,
            format!(
                "[waveform] HIT · {} {} tracks ({}ms)",
                basename(&path),
                out.len(),
                t0.elapsed().as_millis()
            ),
        );
        return Ok(out);
    }
    if info.duration_secs <= 0.0 {
        out.extend(missing.iter().map(|&track| TrackWaveform {
            track_index: track,
            bins: vec![0.0; WAVEFORM_BINS],
        }));
        out.sort_by_key(|w| w.track_index);
        return Ok(out);
    }

    let hit = out.len();
    let mut done = |track: u32, bins: Vec<f32>| {
        write_waveform_cache(&cache_path(track), &bins);
        out.push(TrackWaveform {
            track_index: track,
            bins,
        });
    };
    match decode_peaks(&app, &path, &missing, info.duration_secs).await {
        Ok((all, seconds)) => {
            for (&track, bins) in missing.iter().zip(all) {
                done(track, bins);
            }
            diag(
                &app,
                format!(
                    "[waveform] MISS · {} {} hit / {} decoded in one pass ({}ms, {:.1}s of audio)",
                    basename(&path),
                    hit,
                    missing.len(),
                    t0.elapsed().as_millis(),
                    seconds
                ),
            );
        }
        Err(e) if crate::ffmpeg::is_cancelled(&e) || missing.len() == 1 => return Err(e),
        Err(e) => {
            // One track that won't decode fails the whole pass. Take them
            // one at a time, in turn, so the others still get a waveform.
            diag(
                &app,
                format!(
                    "[waveform] one-pass FAILED · {} — falling back per-track. {}",
                    basename(&path),
                    crate::helpers::trunc(&e, 200)
                ),
            );
            for &track in &missing {
                match decode_peaks(&app, &path, &[track], info.duration_secs).await {
                    Ok((mut one, _)) => done(track, one.remove(0)),
                    Err(e) if crate::ffmpeg::is_cancelled(&e) => return Err(e),
                    Err(e) => diag(
                        &app,
                        format!(
                            "[waveform] track={} FAILED · {} {}",
                            track,
                            basename(&path),
                            crate::helpers::trunc(&e, 200)
                        ),
                    ),
                }
            }
        }
    }
    out.sort_by_key(|w| w.track_index);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn peaks_keep_each_track_in_its_own_channel() {
        // Two tracks, one second long: the first loud at the start, the
        // second loud at the end.
        let frames = WAVEFORM_RATE as usize;
        let mut samples = Vec::with_capacity(frames * 2);
        for i in 0..frames {
            samples.push(if i < frames / 2 { 16384 } else { 0 });
            samples.push(if i < frames / 2 { 0 } else { -32768 });
        }
        let mut peaks = Peaks::new(2, 1.0);
        peaks.push(&pcm(&samples));
        assert_eq!(peaks.seconds(), 1.0);
        let (a, b) = (&peaks.bins[0], &peaks.bins[1]);
        assert_eq!(a[0], 0.5);
        assert_eq!(a[WAVEFORM_BINS - 1], 0.0);
        assert_eq!(b[0], 0.0);
        assert_eq!(b[WAVEFORM_BINS - 1], 1.0);
    }

    #[test]
    fn peaks_do_not_depend_on_where_the_chunks_split() {
        let samples: Vec<i16> = (0..9000).map(|i| ((i * 37) % 2000 - 1000) as i16).collect();
        let bytes = pcm(&samples);
        let mut whole = Peaks::new(3, 0.25);
        whole.push(&bytes);
        // 7 bytes at a time: every chunk ends mid-sample or mid-frame.
        let mut pieces = Peaks::new(3, 0.25);
        for chunk in bytes.chunks(7) {
            pieces.push(chunk);
        }
        // One byte at a time, too.
        let mut bytewise = Peaks::new(3, 0.25);
        for b in &bytes {
            bytewise.push(std::slice::from_ref(b));
        }
        assert_eq!(whole.frames_seen, 3000);
        assert_eq!(pieces.frames_seen, 3000);
        assert_eq!(pieces.bins, whole.bins);
        assert_eq!(bytewise.bins, whole.bins);
    }

    #[test]
    fn audio_past_the_duration_lands_in_the_last_bin() {
        let mut peaks = Peaks::new(1, 0.5);
        peaks.push(&pcm(&vec![100; WAVEFORM_RATE as usize]));
        assert!(peaks.bins[0][WAVEFORM_BINS - 1] > 0.0);
    }

    #[test]
    fn all_tracks_are_read_in_one_pass() {
        let args = waveform_args("in.mkv", &[0, 2, 3], 61.5);
        assert_eq!(args.iter().filter(|a| *a == "-i").count(), 1);
        let graph = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        for track in [0, 2, 3] {
            assert!(graph.contains(&format!("[0:a:{track}]")), "{graph}");
        }
        assert!(!graph.contains("[0:a:1]"));
        // Channels follow the order asked for, not the track numbers.
        assert!(
            graph.ends_with("[w0][w1][w2]amerge=inputs=3[out]"),
            "{graph}"
        );
        // A short track is padded, and the padding is bounded.
        assert_eq!(graph.matches("apad").count(), 3);
        let t = args.iter().position(|a| a == "-t").unwrap();
        assert_eq!(args[t + 1], "61.500");
    }

    #[test]
    fn a_cached_waveform_reads_back_as_written() {
        let dir = std::env::temp_dir().join(format!("clippy-wave-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.wave-0.f32");
        let bins: Vec<f32> = (0..WAVEFORM_BINS)
            .map(|i| i as f32 / WAVEFORM_BINS as f32)
            .collect();
        write_waveform_cache(&path, &bins);
        assert_eq!(read_waveform_cache(&path), Some(bins));
        // A file of the wrong size is not a waveform.
        std::fs::write(&path, [0u8; 12]).unwrap();
        assert_eq!(read_waveform_cache(&path), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
