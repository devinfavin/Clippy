use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager, State};

use crate::diag::diag;
use crate::encoder_cascade::{encoder_args, Cascade};
use crate::helpers::trunc;
use crate::media_server::{allowlist_trust, ServerInfo};
use crate::probe::VideoInfo;

#[derive(Serialize, Clone, Debug)]
pub(crate) struct ProxyProgress {
    progress: f64,
    elapsed_secs: f64,
    eta_secs: Option<f64>,
}

#[derive(Serialize, Clone, Debug)]
pub struct ProxyResult {
    play_path: String,
    cached: bool,
    strategy: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Strategy {
    /// The player can take the file as it is.
    Direct,
    /// Rewrap into MP4. The video is always copied; `audio` says what
    /// happens to the first audio track.
    Remux { audio: RemuxAudio },
    /// The video itself can't be played: re-encode it. Takes as long as the
    /// file is, so it is only for video the player has no decoder for.
    Encode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemuxAudio {
    Copy,
    /// The player can't decode this audio. FLAC, because it is the one
    /// codec the player takes that costs next to nothing to produce: an
    /// hour of audio encodes in 2 to 4 seconds, against about 45 for AAC.
    Flac,
}

/// Audio codecs the webview decodes inside an MP4. Checked by playing one
/// file of each in the WebView2 engine (158): these four decode; AC-3 plays
/// as a silent video.
fn audio_plays_in_mp4(codec: &str) -> bool {
    matches!(codec, "aac" | "mp3" | "opus" | "flac")
}

pub(crate) fn classify_strategy(info: &VideoInfo) -> Strategy {
    if !matches!(info.video_codec.as_str(), "h264" | "hevc") {
        return Strategy::Encode;
    }
    // Audio the player can't decode is no reason to re-encode the video,
    // which is what used to happen to every H.264 file with PCM, AC-3 or
    // Opus sound: minutes of encoding, and a 1280-wide preview.
    let audio_ok = info.audio_codec.as_deref().is_none_or(audio_plays_in_mp4);
    let lower = info.container.to_lowercase();
    let mp4_native = lower
        .split(',')
        .any(|x| matches!(x.trim(), "mp4" | "mov" | "m4v" | "3gp" | "3g2"));
    match (mp4_native, audio_ok) {
        (true, true) => Strategy::Direct,
        (_, true) => Strategy::Remux {
            audio: RemuxAudio::Copy,
        },
        (_, false) => Strategy::Remux {
            audio: RemuxAudio::Flac,
        },
    }
}

pub(crate) fn proxy_cache_key(src_path: &str) -> Result<String, String> {
    let metadata = std::fs::metadata(src_path).map_err(|e| e.to_string())?;
    let mtime = metadata.modified().map_err(|e| e.to_string())?;
    let mtime_secs = mtime
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_secs();
    let size = metadata.len();
    let mut hasher = Sha256::new();
    hasher.update(src_path.as_bytes());
    hasher.update(mtime_secs.to_le_bytes());
    hasher.update(size.to_le_bytes());
    Ok(format!("{:x}", hasher.finalize()))
}

pub(crate) fn proxy_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("proxies");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

async fn run_proxy_pass(
    app: &AppHandle,
    src_path: &str,
    out_path: &str,
    encoder: &str,
    duration_secs: f64,
    start: std::time::Instant,
    event_name: &str,
) -> Result<(), String> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-i".into(),
        src_path.into(),
        "-vf".into(),
        "scale='min(1280,iw)':-2".into(),
    ];
    args.extend(encoder_args(encoder).into_iter().map(String::from));
    args.extend([
        "-g".into(),
        "15".into(),
        "-keyint_min".into(),
        "15".into(),
        "-sc_threshold".into(),
        "0".into(),
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        "96k".into(),
        "-movflags".into(),
        "+faststart".into(),
        out_path.into(),
    ]);

    let app_emit = app.clone();
    let ev = event_name.to_string();
    crate::ffmpeg::run_ffmpeg(
        app,
        crate::ffmpeg::JobKind::Source(src_path.to_string()),
        "proxy",
        args,
        duration_secs,
        move |progress, _elapsed| {
            let elapsed = start.elapsed().as_secs_f64();
            let eta = if progress > 0.01 {
                Some((elapsed / progress) - elapsed)
            } else {
                None
            };
            let _ = app_emit.emit(
                &ev,
                ProxyProgress {
                    progress,
                    elapsed_secs: elapsed,
                    eta_secs: eta,
                },
            );
        },
    )
    .await
}

/// ffmpeg arguments for a remux of `src_path` into the MP4 at `out_path`.
fn remux_args(src_path: &str, out_path: &str, audio: RemuxAudio) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        "-i".into(),
        src_path.into(),
        "-map".into(),
        "0:v:0?".into(),
        "-map".into(),
        "0:a:0?".into(),
        "-c".into(),
        "copy".into(),
    ];
    if audio == RemuxAudio::Flac {
        // Stereo 16-bit: this is the preview's sound only (exports read the
        // original), and it keeps a 24-bit or surround source from costing
        // several times the space.
        args.extend(
            ["-c:a", "flac", "-sample_fmt", "s16", "-ac", "2"]
                .into_iter()
                .map(String::from),
        );
    }
    args.extend(["-map_chapters".into(), "-1".into(), out_path.into()]);
    args
}

async fn run_remux_pass(
    app: &AppHandle,
    src_path: &str,
    out_path: &str,
    audio: RemuxAudio,
    duration_secs: f64,
    start: std::time::Instant,
) -> Result<(), String> {
    let args = remux_args(src_path, out_path, audio);
    let app_emit = app.clone();
    crate::ffmpeg::run_ffmpeg(
        app,
        crate::ffmpeg::JobKind::Source(src_path.to_string()),
        "remux",
        args,
        duration_secs,
        move |progress, _elapsed| {
            let elapsed = start.elapsed().as_secs_f64();
            let eta = if progress > 0.01 {
                Some((elapsed / progress) - elapsed)
            } else {
                None
            };
            let _ = app_emit.emit(
                "proxy:progress",
                ProxyProgress {
                    progress,
                    elapsed_secs: elapsed,
                    eta_secs: eta,
                },
            );
        },
    )
    .await
}

#[tauri::command]
pub async fn generate_proxy(
    app: AppHandle,
    state: State<'_, ServerInfo>,
    path: String,
    info: VideoInfo,
) -> Result<ProxyResult, String> {
    // Caller has already probed; reuse the result so we don't pay another
    // ffprobe spawn (~300-500 ms on big MKVs).
    let duration_secs = info.duration_secs;
    let strategy = classify_strategy(&info);
    let start = std::time::Instant::now();

    match strategy {
        Strategy::Direct => {
            // Direct path returns the source MP4 unchanged. It's outside
            // proxy_dir, so register_file_url's scope check would otherwise
            // reject it — pre-trust it here since the user explicitly
            // selected this file.
            allowlist_trust(&state.state, std::path::Path::new(&path)).await?;
            let _ = app.emit(
                "proxy:progress",
                ProxyProgress {
                    progress: 1.0,
                    elapsed_secs: 0.0,
                    eta_secs: Some(0.0),
                },
            );
            diag(
                &app,
                format!(
                    "proxy: Direct — {}/{} in {} container, played as-is",
                    info.video_codec,
                    info.audio_codec.as_deref().unwrap_or("none"),
                    info.container
                ),
            );
            Ok(ProxyResult {
                play_path: path,
                cached: true,
                strategy: "direct".to_string(),
            })
        }
        Strategy::Remux { audio } => {
            let key = proxy_cache_key(&path)?;
            let out_path = proxy_dir(&app)?.join(format!("{}.remux.mp4", &key[..32]));
            if out_path.exists() {
                diag(&app, "proxy: Remux — cache hit");
                return Ok(ProxyResult {
                    play_path: out_path.to_string_lossy().to_string(),
                    cached: true,
                    strategy: "remux".to_string(),
                });
            }
            diag(
                &app,
                format!(
                    "proxy: Remux — {} container, {} audio {}, remuxing to MP4",
                    info.container,
                    info.audio_codec.as_deref().unwrap_or("no"),
                    match audio {
                        RemuxAudio::Copy => "copied",
                        RemuxAudio::Flac => "to FLAC",
                    }
                ),
            );
            let out_str = out_path.to_string_lossy().to_string();
            let temp_str = format!("{}.tmp.mp4", out_str);
            let result = run_remux_pass(&app, &path, &temp_str, audio, duration_secs, start).await;
            if let Err(e) = result {
                let _ = std::fs::remove_file(&temp_str);
                if crate::ffmpeg::is_cancelled(&e) {
                    // Another file was opened: no fallback, nobody's waiting.
                    return Err(e);
                }
                diag(
                    &app,
                    format!(
                        "proxy: Remux failed ({}), falling back to encode",
                        trunc(&e, 120)
                    ),
                );
                eprintln!("[clippy] remux failed: {} — falling back to encode", e);
                return encode_fallback(&app, &path, duration_secs, start, "proxy:progress").await;
            }
            std::fs::rename(&temp_str, &out_path).map_err(|e| e.to_string())?;
            let _ = app.emit(
                "proxy:progress",
                ProxyProgress {
                    progress: 1.0,
                    elapsed_secs: start.elapsed().as_secs_f64(),
                    eta_secs: Some(0.0),
                },
            );
            diag(
                &app,
                format!("proxy: Remux done in {:.1}s", start.elapsed().as_secs_f64()),
            );
            Ok(ProxyResult {
                play_path: out_str,
                cached: false,
                strategy: "remux".to_string(),
            })
        }
        Strategy::Encode => {
            encode_fallback(&app, &path, duration_secs, start, "proxy:progress").await
        }
    }
}

async fn encode_fallback(
    app: &AppHandle,
    path: &str,
    duration_secs: f64,
    start: std::time::Instant,
    event_name: &str,
) -> Result<ProxyResult, String> {
    let key = proxy_cache_key(path)?;
    let out_path = proxy_dir(app)?.join(format!("{}.proxy.mp4", &key[..32]));
    if out_path.exists() {
        diag(app, "proxy: Encode — cache hit");
        return Ok(ProxyResult {
            play_path: out_path.to_string_lossy().to_string(),
            cached: true,
            strategy: "encode (cached)".to_string(),
        });
    }
    diag(
        app,
        "proxy: Encode — codec/container needs re-encode for playback",
    );
    let out_str = out_path.to_string_lossy().to_string();
    let temp_str = format!("{}.tmp.mp4", out_str);

    let mut cascade = Cascade::start(app).await;
    let mut used: Option<&'static str> = None;

    while let Some(enc) = cascade.next() {
        let _ = std::fs::remove_file(&temp_str);
        match run_proxy_pass(app, path, &temp_str, enc, duration_secs, start, event_name).await {
            Ok(()) => {
                used = Some(enc);
                cascade.succeeded(app, enc);
                break;
            }
            Err(e) => {
                diag(app, format!("proxy: encoder {} failed", enc));
                eprintln!("[clippy] encoder {} failed: {}", enc, e);
                cascade.failed(enc, e);
            }
        }
    }

    let used = match used {
        Some(e) => e,
        None => {
            let _ = std::fs::remove_file(&temp_str);
            return Err(cascade.into_error());
        }
    };

    std::fs::rename(&temp_str, &out_path).map_err(|e| e.to_string())?;
    diag(
        app,
        format!(
            "proxy: Encode done via {} in {:.1}s",
            used,
            start.elapsed().as_secs_f64()
        ),
    );
    let _ = app.emit(
        event_name,
        ProxyProgress {
            progress: 1.0,
            elapsed_secs: start.elapsed().as_secs_f64(),
            eta_secs: Some(0.0),
        },
    );
    Ok(ProxyResult {
        play_path: out_str,
        cached: false,
        strategy: format!("encode ({})", used),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(container: &str, video: &str, audio: Option<&str>) -> VideoInfo {
        VideoInfo {
            duration_secs: 60.0,
            width: 1920,
            height: 1080,
            fps: 60.0,
            video_codec: video.into(),
            audio_codec: audio.map(String::from),
            audio_tracks: Vec::new(),
            container: container.into(),
            bit_rate_bps: None,
        }
    }

    const COPY: Strategy = Strategy::Remux {
        audio: RemuxAudio::Copy,
    };
    const FLAC: Strategy = Strategy::Remux {
        audio: RemuxAudio::Flac,
    };

    #[test]
    fn mp4_the_player_can_take_is_played_as_is() {
        for audio in [Some("aac"), Some("opus"), Some("flac"), Some("mp3"), None] {
            let i = info("mov,mp4,m4a,3gp,3g2,mj2", "h264", audio);
            assert_eq!(classify_strategy(&i), Strategy::Direct, "{audio:?}");
        }
    }

    #[test]
    fn another_container_is_rewrapped() {
        assert_eq!(
            classify_strategy(&info("matroska,webm", "h264", Some("aac"))),
            COPY
        );
        assert_eq!(
            classify_strategy(&info("matroska,webm", "hevc", Some("opus"))),
            COPY
        );
        assert_eq!(classify_strategy(&info("mpegts", "h264", None)), COPY);
    }

    /// The load-speed rule: nothing about the audio may cost a video encode.
    #[test]
    fn unplayable_audio_never_re_encodes_the_video() {
        for audio in [
            "pcm_s16le",
            "pcm_s24le",
            "ac3",
            "eac3",
            "dts",
            "vorbis",
            "alac",
        ] {
            assert_eq!(
                classify_strategy(&info("matroska,webm", "h264", Some(audio))),
                FLAC,
                "{audio} in mkv"
            );
            // An MP4 or MOV is no better off: the file plays, silently.
            assert_eq!(
                classify_strategy(&info("mov,mp4,m4a,3gp,3g2,mj2", "h264", Some(audio))),
                FLAC,
                "{audio} in mov"
            );
        }
    }

    #[test]
    fn only_unplayable_video_is_re_encoded() {
        for video in ["vp9", "av1", "mpeg2video", "prores"] {
            assert_eq!(
                classify_strategy(&info("matroska,webm", video, Some("aac"))),
                Strategy::Encode,
                "{video}"
            );
        }
    }

    #[test]
    fn remux_copies_everything_unless_the_audio_must_change() {
        let copy = remux_args("in.mkv", "out.mp4", RemuxAudio::Copy);
        assert!(!copy.iter().any(|a| a == "flac"));
        assert!(copy.windows(2).any(|w| w[0] == "-c" && w[1] == "copy"));

        let flac = remux_args("in.mkv", "out.mp4", RemuxAudio::Flac);
        // The video stays a copy: the general `-c copy` is still there, and
        // only the audio codec is overridden after it.
        let copy_at = flac.iter().position(|a| a == "-c").unwrap();
        let audio_at = flac.iter().position(|a| a == "-c:a").unwrap();
        assert!(audio_at > copy_at);
        assert_eq!(flac[audio_at + 1], "flac");
        assert!(!flac.iter().any(|a| a == "-c:v" || a == "-vf"));
        assert_eq!(flac.last().unwrap(), "out.mp4");
    }
}
