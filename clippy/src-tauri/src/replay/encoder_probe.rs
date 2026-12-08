//! Out-of-process health probe for hardware H.264 encoders.
//!
//! On the system this was found on (RX 7900 XTX + Ryzen iGPU, AMD driver
//! 2026-11) MF lists three registration-identical `AMDh264Encoder` entries.
//! The first accepts one frame and then never requests input or emits output
//! — an empty replay buffer — and once that instance exists, every AMD
//! encoder created later in the same process stalls too, even on a separate
//! D3D11 device. An in-process probe would wedge the very app it protects.
//!
//! So each candidate is probed in a short-lived child (`<exe> --probe-encoder
//! <index>`, handled before any Tauri setup in `main`), and indices that
//! stall are passed to `encoder::create_h264_encoder_hw_async` as a skip
//! list. Results are cached in `<app data>/encoder_probe.json`, keyed by GPU
//! vendor/device, user-mode driver version and encoder count, so the ~1–2 s
//! probe only re-runs after a driver or hardware change.
//!
//! Index semantics: positions in MF's `HARDWARE | SORTANDFILTER` enumeration
//! order, which is stable across processes for a given driver install.
//!
//! The healthy child also **calibrates the bitrate**. The same AMD MFT
//! ignores the frame rate in its media types and budgets bits per frame as
//! if the stream were 25 fps, so at 60 fps it lands ~2.4× over the configured
//! bitrate (linear across 10–40 Mbps targets; declaring 30/60/120 fps changes
//! nothing; feeding 30 fps halves it). The child encodes ~1 s of
//! low-amplitude noise — hard enough that the encoder spends its whole
//! budget — and reports output/target; workers divide their bitrate request
//! by that ratio. Encoders that honor the frame rate measure ~1.0 and are left
//! alone (see [`compensated_kbps`]).

#![cfg(windows)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::IMFTransform;

pub const PROBE_ARG: &str = "--probe-encoder";

const EXIT_HEALTHY: i32 = 0;
const EXIT_STALLED: i32 = 1;
const EXIT_SETUP_FAILED: i32 = 2;

/// Small frames keep the probe cheap; a broken instance stalls at any size.
const PROBE_W: u32 = 1280;
const PROBE_H: u32 = 720;
/// A healthy encoder re-requests input within milliseconds.
const EVENT_TIMEOUT: Duration = Duration::from_millis(1000);
/// Upper bound on one child, including process start, encoder setup and
/// calibration.
const CHILD_TIMEOUT: Duration = Duration::from_secs(6);
/// Bitrate the child configures; calibration compares output against it.
const PROBE_KBPS: u32 = 8_000;
/// Frames fed for calibration, and the window measured (skipping the IDR and
/// rate-control warm-up). Validated against 3 s runs: within ~5%.
const CALIBRATION_FRAMES: u32 = 60;
const CALIBRATION_WINDOW: std::ops::Range<u32> = 10..60;
/// Child stdout line carrying the measured output/target bitrate ratio.
const RATIO_PREFIX: &str = "bitrate_ratio=";
/// …or why calibration failed, surfaced in the probe summary.
const CALIBRATION_ERROR_PREFIX: &str = "calibration_error=";
/// Bumped when the cache's meaning changes, forcing a re-probe.
/// 3: the mean-bitrate / GOP properties now reach the encoder (their GUIDs
/// were wrong), so a ratio calibrated before that no longer applies.
const CACHE_VERSION: u32 = 3;

/// Child-process entry. If argv is `<exe> --probe-encoder <index>`, probe that
/// encoder and return the process exit code; otherwise `None`.
pub fn child_entry_from_args() -> Option<i32> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() != Some(PROBE_ARG) {
        return None;
    }
    Some(match args.next().and_then(|a| a.parse().ok()) {
        Some(index) => run_child(index),
        None => EXIT_SETUP_FAILED,
    })
}

fn run_child(index: usize) -> i32 {
    use super::capture::windows_impl::create_d3d11_device;
    use super::encoder::windows_impl::{create_h264_encoder_hw_async, mf_startup};

    let Ok(bundle) = create_d3d11_device() else {
        return EXIT_SETUP_FAILED;
    };
    if mf_startup().is_err() {
        return EXIT_SETUP_FAILED;
    }
    // Skipping every earlier slot makes `index` the one that gets activated.
    let skip: Vec<usize> = (0..index).collect();
    let Ok((encoder, _dm, _name, _report)) = create_h264_encoder_hw_async(
        &bundle.device,
        PROBE_W,
        PROBE_H,
        PROBE_KBPS,
        60,
        1,
        super::EncoderPreference::Auto,
        Some(1),
        &skip,
    ) else {
        return EXIT_SETUP_FAILED;
    };
    let Ok(wants_input) = probe(&encoder, &bundle.device) else {
        return EXIT_STALLED;
    };
    // Healthy. A failed calibration just means no ratio line — the parent
    // then leaves the bitrate as configured.
    match calibrate(&encoder, &bundle.device, &bundle.context, wants_input) {
        Ok(ratio) => println!("{RATIO_PREFIX}{ratio:.4}"),
        Err(e) => println!("{CALIBRATION_ERROR_PREFIX}{e}"),
    }
    EXIT_HEALTHY
    // No teardown: process exit releases everything, wedged or not.
}

/// Encode `CALIBRATION_FRAMES` of low-amplitude noise and return measured
/// output bitrate ÷ `PROBE_KBPS`, assuming the 60 fps the frames are stamped
/// at. Continues the stream `probe` started (its blank frame is packet 0).
fn calibrate(
    encoder: &IMFTransform,
    device: &ID3D11Device,
    context: &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    wants_input: bool,
) -> Result<f64, String> {
    use super::encoder::windows_impl::{process_output_async, submit_nv12_texture};
    use super::vproc::windows_impl::VideoProcessor;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Media::MediaFoundation::{
        IMFMediaEventGenerator, METransformHaveOutput, METransformNeedInput,
        MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MF_EVENT_FLAG_NO_WAIT,
    };

    let desc = D3D11_TEXTURE2D_DESC {
        Width: PROBE_W,
        Height: PROBE_H,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut bgra: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut bgra)) }.map_err(|e| e.to_string())?;
    let bgra = bgra.ok_or("calibration texture")?;
    let vp = VideoProcessor::new(device, context, PROBE_W, PROBE_H, PROBE_W, PROBE_H, 60)
        .map_err(|e| e.to_string())?;
    // Eight distinct frames, as validated: fewer lets an encoder with
    // multiple reference frames predict the repeats and understate the ratio.
    let frames = noise_frames(8);

    let events: IMFMediaEventGenerator = encoder.cast().map_err(|e| e.to_string())?;
    let nowait = MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(MF_EVENT_FLAG_NO_WAIT.0);
    // `probe` already collected the blank frame's output if it arrived, so
    // count it; whether input is wanted is exactly what `probe` consumed.
    let (mut need_input, mut submitted, mut packets) = (wants_input, 0u32, 0u32);
    let mut window_bytes = 0u64;
    let deadline = Instant::now() + Duration::from_secs(3);
    while packets < CALIBRATION_WINDOW.end && Instant::now() < deadline {
        while let Ok(ev) = unsafe { events.GetEvent(nowait) } {
            let t = unsafe { ev.GetType() }.unwrap_or(0);
            if t == METransformNeedInput.0 as u32 {
                need_input = true;
            } else if t == METransformHaveOutput.0 as u32 {
                if let Ok(Some((data, _, _))) = process_output_async(encoder) {
                    if CALIBRATION_WINDOW.contains(&packets) {
                        window_bytes += data.len() as u64;
                    }
                    packets += 1;
                }
            }
        }
        if need_input && submitted < CALIBRATION_FRAMES {
            let frame = &frames[submitted as usize % frames.len()];
            unsafe {
                context.UpdateSubresource(
                    &bgra,
                    0,
                    None,
                    frame.as_ptr() as *const _,
                    PROBE_W * 4,
                    0,
                )
            };
            vp.convert(&bgra).map_err(|e| e.to_string())?;
            let pts = (submitted as i64 + 1) * 166_666;
            submit_nv12_texture(encoder, vp.nv12_texture(), pts, 166_666)
                .map_err(|e| e.to_string())?;
            submitted += 1;
            need_input = false;
        } else {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    if packets < CALIBRATION_WINDOW.end {
        return Err(format!("only {packets} packets"));
    }
    let window = (CALIBRATION_WINDOW.end - CALIBRATION_WINDOW.start) as f64;
    let bits_per_frame = window_bytes as f64 * 8.0 / window;
    Ok(bits_per_frame * 60.0 / (PROBE_KBPS as f64 * 1000.0))
}

/// BGRA frames of low-amplitude noise (gray ±8): hard to compress, yet well
/// above the encoder's max-QP floor at `PROBE_KBPS`, so output size tracks
/// the bit budget rather than "can't go lower". Pure noise at this size has a
/// ~54 Mbps floor on AMD and would understate the ratio.
fn noise_frames(n: usize) -> Vec<Vec<u8>> {
    let mut rng: u64 = 0x2545_F491_4F6C_DD1D;
    (0..n)
        .map(|_| {
            let mut f = vec![0u8; (PROBE_W * PROBE_H * 4) as usize];
            for chunk in f.as_chunks_mut::<8>().0 {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                for (d, s) in chunk.iter_mut().zip(rng.to_le_bytes()) {
                    *d = 120 + (s & 15);
                }
            }
            f
        })
        .collect()
}

/// Bitrate to request from an encoder whose measured output/target ratio is
/// `ratio`, so it lands at `target_kbps`. Ratios within ±25% of 1.0 (or
/// unknown) leave the request untouched — calibration noise isn't worth
/// chasing, and honest encoders measure ~1.0.
pub fn compensated_kbps(target_kbps: u32, ratio: Option<f64>) -> u32 {
    match ratio {
        Some(r) if r.is_finite() && !(0.8..=1.25).contains(&r) && r > 0.0 => {
            ((target_kbps as f64 / r).round() as u32).max(500)
        }
        _ => target_kbps,
    }
}

/// Feed one blank frame and wait for the encoder to ask for the next (or to
/// emit output). `Ok(true)` when it is now waiting for input — consumed here,
/// so the caller may submit straight away; `Ok(false)` when it only produced
/// output (collected here so it isn't held up).
fn probe(encoder: &IMFTransform, device: &ID3D11Device) -> Result<bool, String> {
    use super::encoder::windows_impl::{process_output_async, submit_nv12_texture};
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
    use windows::Win32::Media::MediaFoundation::{
        IMFMediaEventGenerator, METransformHaveOutput, METransformNeedInput,
        MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MF_EVENT_FLAG_NO_WAIT,
    };

    let events: IMFMediaEventGenerator = encoder.cast().map_err(|e| e.to_string())?;
    let nowait = MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(MF_EVENT_FLAG_NO_WAIT.0);
    let need_input = METransformNeedInput.0 as u32;
    let have_output = METransformHaveOutput.0 as u32;
    let wait_for = |want: &dyn Fn(u32) -> bool| -> bool {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        while Instant::now() < deadline {
            while let Ok(ev) = unsafe { events.GetEvent(nowait) } {
                if want(unsafe { ev.GetType() }.unwrap_or(0)) {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        false
    };

    // Same format and bind flags as the video processor's output texture.
    let desc = D3D11_TEXTURE2D_DESC {
        Width: PROBE_W,
        Height: PROBE_H,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex: Option<ID3D11Texture2D> = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut tex)) }.map_err(|e| e.to_string())?;
    let tex = tex.ok_or("probe texture")?;

    if !wait_for(&|t| t == need_input) {
        return Err("never requested input".into());
    }
    submit_nv12_texture(encoder, &tex, 0, 166_666).map_err(|e| e.to_string())?;
    let mut produced_output = false;
    let deadline = Instant::now() + EVENT_TIMEOUT;
    while Instant::now() < deadline {
        while let Ok(ev) = unsafe { events.GetEvent(nowait) } {
            let t = unsafe { ev.GetType() }.unwrap_or(0);
            if t == need_input {
                return Ok(true);
            }
            if t == have_output {
                let _ = process_output_async(encoder);
                produced_output = true;
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    if produced_output {
        Ok(false)
    } else {
        Err("stalled after first frame".into())
    }
}

#[derive(Serialize, Deserialize)]
struct ProbeCache {
    #[serde(default)]
    version: u32,
    fingerprint: String,
    stalled: Vec<usize>,
    #[serde(default)]
    bitrate_ratio: Option<f64>,
}

/// What the probe learned about this machine's hardware encoders.
#[derive(Clone, Debug, Default)]
pub struct ProbeResult {
    /// HW enumeration indices that stall; pass to `create_h264_encoder_hw_async`.
    pub stalled: Vec<usize>,
    /// Measured output ÷ configured bitrate of the encoder that will be used,
    /// if calibration ran. Feed to [`compensated_kbps`].
    pub bitrate_ratio: Option<f64>,
}

/// The probe result for this process. The first caller probes (or reads the
/// cache) and logs the outcome; concurrent and later callers get the same
/// answer without re-probing.
pub fn probe_result(app: &tauri::AppHandle) -> &'static ProbeResult {
    use tauri::Manager;
    static RESULT: OnceLock<ProbeResult> = OnceLock::new();
    RESULT.get_or_init(|| {
        let cache = app
            .path()
            .app_data_dir()
            .ok()
            .map(|d| d.join("encoder_probe.json"));
        let (result, summary) = resolve(cache.as_deref());
        crate::diag(app, format!("[replay] encoder probe: {summary}"));
        result
    })
}

/// Probe (or read the cache) and return the result plus a one-line summary.
/// `cache_path = None` always probes and never writes.
pub fn resolve(cache_path: Option<&Path>) -> (ProbeResult, String) {
    use super::encoder::windows_impl::{hw_encoder_count, mf_shutdown, mf_startup};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    let co = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let mf = mf_startup().is_ok();
    let count = hw_encoder_count() as usize;
    let fingerprint = fingerprint(count);
    if mf {
        mf_shutdown();
    }
    if co.is_ok() {
        unsafe { CoUninitialize() };
    }

    // Single-encoder systems are probed too: nothing to choose between, but
    // the bitrate calibration still applies.
    if count == 0 {
        return (ProbeResult::default(), "no HW encoders".into());
    }
    let ratio_note = |r: Option<f64>| match r {
        Some(r) => format!("bitrate ×{r:.2} measured"),
        None => "bitrate not calibrated".into(),
    };
    if let (Some(path), Some(fp)) = (cache_path, &fingerprint) {
        if let Some(cached) = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<ProbeCache>(&b).ok())
            .filter(|c| c.version == CACHE_VERSION && &c.fingerprint == fp)
        {
            return (
                ProbeResult {
                    stalled: cached.stalled.clone(),
                    bitrate_ratio: cached.bitrate_ratio,
                },
                format!(
                    "{count} HW encoder(s), cached for this driver · skipping {:?} · {}",
                    cached.stalled,
                    ratio_note(cached.bitrate_ratio)
                ),
            );
        }
    }

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return (
                ProbeResult::default(),
                format!("can't locate own exe ({e}); not probing"),
            )
        }
    };
    let t0 = Instant::now();
    let Survey {
        skip: stalled,
        outcomes,
        healthy,
        bitrate_ratio,
        any_failed,
    } = survey(count, |index| run_probe_child(&exe, index));
    let ms = t0.elapsed().as_millis();

    let Some(healthy) = healthy else {
        // Nothing worked: skipping would only change which broken encoder we
        // get. Don't cache, so the next launch tries again.
        return (
            ProbeResult::default(),
            format!(
                "{count} HW encoder(s), none passed ({}) in {ms}ms · using default pick",
                outcomes.join(", ")
            ),
        );
    };
    // A failed child may be a passing fault (see `survey`): skip its encoder
    // now, but probe again next launch instead of remembering the verdict.
    if let (Some(path), Some(fingerprint), false) = (cache_path, fingerprint, any_failed) {
        if let Ok(json) = serde_json::to_vec_pretty(&ProbeCache {
            version: CACHE_VERSION,
            fingerprint,
            stalled: stalled.clone(),
            bitrate_ratio,
        }) {
            let _ = std::fs::write(path, json);
        }
    }
    let summary = format!(
        "{count} HW encoder(s) probed in {ms}ms ({}) · using #{healthy}, skipping {stalled:?} · {}",
        outcomes.join(", "),
        ratio_note(bitrate_ratio)
    );
    (
        ProbeResult {
            stalled,
            bitrate_ratio,
        },
        summary,
    )
}

/// `vendor:device:umd-driver-version:encoder-count` of the default adapter —
/// what the capture device is created on. `None` if DXGI can't say.
fn fingerprint(count: usize) -> Option<String> {
    use super::capture::windows_impl::create_d3d11_device;
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;

    let bundle = create_d3d11_device().ok()?;
    let dxgi: IDXGIDevice = bundle.device.cast().ok()?;
    let adapter = unsafe { dxgi.GetAdapter() }.ok()?;
    let desc = unsafe { adapter.GetDesc() }.ok()?;
    let umd = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) }.ok()?;
    Some(format!(
        "{:04x}:{:04x}:{umd:#x}:{count}",
        desc.VendorId, desc.DeviceId
    ))
}

/// What probing the encoders in order found.
struct Survey {
    /// Encoders a worker must not be handed: every one before the healthy
    /// one, since each of those stalled or failed.
    skip: Vec<usize>,
    outcomes: Vec<String>,
    healthy: Option<usize>,
    bitrate_ratio: Option<f64>,
    any_failed: bool,
}

/// Probe encoders `0..count` in order until one is healthy.
///
/// An encoder whose child failed (crashed, timed out, never started) is
/// skipped like one that stalled. It used to be left off the list, so with
/// #0 failing and #1 healthy the worker was still handed #0, the default
/// pick: the one encoder just seen not to work.
fn survey(count: usize, mut probe: impl FnMut(usize) -> ChildOutcome) -> Survey {
    let mut s = Survey {
        skip: Vec::new(),
        outcomes: Vec::new(),
        healthy: None,
        bitrate_ratio: None,
        any_failed: false,
    };
    for index in 0..count {
        let outcome = probe(index);
        s.outcomes.push(format!("#{index} {outcome}"));
        match outcome {
            ChildOutcome::Healthy(ratio) => {
                s.healthy = Some(index);
                s.bitrate_ratio = ratio;
                break;
            }
            ChildOutcome::Stalled => s.skip.push(index),
            ChildOutcome::Failed(_) => {
                s.skip.push(index);
                s.any_failed = true;
            }
        }
    }
    s
}

enum ChildOutcome {
    /// With the calibration ratio, if the child reported one.
    Healthy(Option<f64>),
    Stalled,
    Failed(String),
}

impl std::fmt::Display for ChildOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChildOutcome::Healthy(_) => f.write_str("ok"),
            ChildOutcome::Stalled => f.write_str("stalled"),
            ChildOutcome::Failed(why) => write!(f, "failed: {why}"),
        }
    }
}

fn run_probe_child(exe: &Path, index: usize) -> ChildOutcome {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let mut child = match Command::new(exe)
        .arg(PROBE_ARG)
        .arg(index.to_string())
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return ChildOutcome::Failed(format!("spawn: {e}")),
    };
    let deadline = Instant::now() + CHILD_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return match status.code() {
                    Some(EXIT_HEALTHY) => {
                        // One short line, written before exit — the pipe
                        // buffer holds it, so reading after exit can't block.
                        let mut out = String::new();
                        if let Some(mut stdout) = child.stdout.take() {
                            use std::io::Read;
                            let _ = stdout.read_to_string(&mut out);
                        }
                        ChildOutcome::Healthy(
                            out.lines()
                                .find_map(|l| l.trim().strip_prefix(RATIO_PREFIX))
                                .and_then(|v| v.parse().ok()),
                        )
                    }
                    Some(EXIT_STALLED) => ChildOutcome::Stalled,
                    other => ChildOutcome::Failed(format!("exit {other:?}")),
                };
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return ChildOutcome::Failed("timed out".into());
            }
            Err(e) => return ChildOutcome::Failed(format!("wait: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{compensated_kbps, survey, ChildOutcome};

    #[test]
    fn an_encoder_whose_probe_failed_is_skipped_but_not_remembered() {
        let s = survey(3, |i| match i {
            0 => ChildOutcome::Failed("timed out".into()),
            _ => ChildOutcome::Healthy(Some(2.3)),
        });
        assert_eq!(s.healthy, Some(1));
        // Without #0 on the list the worker's default pick was #0.
        assert_eq!(s.skip, vec![0]);
        assert!(s.any_failed);
        assert_eq!(s.bitrate_ratio, Some(2.3));
        // It stopped at the healthy one.
        assert_eq!(s.outcomes.len(), 2);
    }

    #[test]
    fn a_stalled_encoder_is_skipped_and_may_be_remembered() {
        let s = survey(3, |i| match i {
            0 => ChildOutcome::Stalled,
            _ => ChildOutcome::Healthy(None),
        });
        assert_eq!(
            (s.healthy, s.skip.clone(), s.any_failed),
            (Some(1), vec![0], false)
        );
    }

    #[test]
    fn no_healthy_encoder_is_reported_as_none() {
        let s = survey(2, |_| ChildOutcome::Stalled);
        assert_eq!(s.healthy, None);
        assert_eq!(s.outcomes.len(), 2);
    }

    #[test]
    fn compensation_divides_by_measured_ratio() {
        // The AMD MFT case: ~2.4× over → request 50 Mbps / 2.4.
        assert_eq!(compensated_kbps(50_000, Some(2.4)), 20_833);
        // An encoder that undershoots badly gets asked for more.
        assert_eq!(compensated_kbps(10_000, Some(0.5)), 20_000);
    }

    #[test]
    fn compensation_ignores_near_one_and_unknown_ratios() {
        assert_eq!(compensated_kbps(30_000, None), 30_000);
        assert_eq!(compensated_kbps(30_000, Some(1.0)), 30_000);
        assert_eq!(compensated_kbps(30_000, Some(1.2)), 30_000);
        assert_eq!(compensated_kbps(30_000, Some(0.85)), 30_000);
    }

    #[test]
    fn compensation_rejects_garbage_ratios() {
        assert_eq!(compensated_kbps(30_000, Some(f64::NAN)), 30_000);
        assert_eq!(compensated_kbps(30_000, Some(f64::INFINITY)), 30_000);
        assert_eq!(compensated_kbps(30_000, Some(0.0)), 30_000);
        assert_eq!(compensated_kbps(30_000, Some(-2.0)), 30_000);
        // Never asks for less than 500 kbps.
        assert_eq!(compensated_kbps(1_000, Some(100.0)), 500);
    }
}
