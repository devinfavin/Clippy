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
/// Upper bound on one child, including process start and encoder setup.
const CHILD_TIMEOUT: Duration = Duration::from_secs(4);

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
        8_000,
        60,
        1,
        super::EncoderPreference::Auto,
        Some(1),
        &skip,
    ) else {
        return EXIT_SETUP_FAILED;
    };
    match probe(&encoder, &bundle.device) {
        Ok(()) => EXIT_HEALTHY,
        Err(_) => EXIT_STALLED,
    }
    // No teardown: process exit releases everything, wedged or not.
}

/// Feed one blank frame and wait for the encoder to ask for the next (or to
/// emit output).
fn probe(encoder: &IMFTransform, device: &ID3D11Device) -> Result<(), String> {
    use super::encoder::windows_impl::submit_nv12_texture;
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
    if !wait_for(&|t| t == need_input || t == have_output) {
        return Err("stalled after first frame".into());
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct ProbeCache {
    fingerprint: String,
    stalled: Vec<usize>,
}

/// Indices to skip for this process. The first caller probes (or reads the
/// cache) and logs the outcome; concurrent and later callers get the same
/// answer without re-probing.
pub fn stalled_hw_indices(app: &tauri::AppHandle) -> &'static [usize] {
    use tauri::Manager;
    static RESULT: OnceLock<Vec<usize>> = OnceLock::new();
    RESULT.get_or_init(|| {
        let cache = app
            .path()
            .app_data_dir()
            .ok()
            .map(|d| d.join("encoder_probe.json"));
        let (stalled, summary) = resolve(cache.as_deref());
        crate::diag(app, format!("[replay] encoder probe: {summary}"));
        stalled
    })
}

/// Probe (or read the cache) and return the stalled indices plus a one-line
/// summary. `cache_path = None` always probes and never writes.
pub fn resolve(cache_path: Option<&Path>) -> (Vec<usize>, String) {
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

    if count <= 1 {
        return (
            Vec::new(),
            format!("{count} HW encoder(s), nothing to choose between"),
        );
    }
    if let (Some(path), Some(fp)) = (cache_path, &fingerprint) {
        if let Some(cached) = std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<ProbeCache>(&b).ok())
            .filter(|c| &c.fingerprint == fp)
        {
            return (
                cached.stalled.clone(),
                format!(
                    "{count} HW encoders, cached for this driver · skipping {:?}",
                    cached.stalled
                ),
            );
        }
    }

    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            return (
                Vec::new(),
                format!("can't locate own exe ({e}); not probing"),
            )
        }
    };
    let t0 = Instant::now();
    let mut stalled = Vec::new();
    let mut outcomes = Vec::new();
    let mut healthy = None;
    for index in 0..count {
        let outcome = run_probe_child(&exe, index);
        outcomes.push(format!("#{index} {outcome}"));
        match outcome {
            ChildOutcome::Healthy => {
                healthy = Some(index);
                break;
            }
            ChildOutcome::Stalled => stalled.push(index),
            ChildOutcome::Failed(_) => {}
        }
    }
    let ms = t0.elapsed().as_millis();

    let Some(healthy) = healthy else {
        // Nothing worked: skipping would only change which broken encoder we
        // get. Don't cache, so the next launch tries again.
        return (
            Vec::new(),
            format!(
                "{count} HW encoders, none passed ({}) in {ms}ms · using default pick",
                outcomes.join(", ")
            ),
        );
    };
    if let (Some(path), Some(fingerprint)) = (cache_path, fingerprint) {
        if let Ok(json) = serde_json::to_vec_pretty(&ProbeCache {
            fingerprint,
            stalled: stalled.clone(),
        }) {
            let _ = std::fs::write(path, json);
        }
    }
    (
        stalled.clone(),
        format!(
            "{count} HW encoders probed in {ms}ms ({}) · using #{healthy}, skipping {stalled:?}",
            outcomes.join(", ")
        ),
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

enum ChildOutcome {
    Healthy,
    Stalled,
    Failed(String),
}

impl std::fmt::Display for ChildOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChildOutcome::Healthy => f.write_str("ok"),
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
        .stdout(Stdio::null())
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
                    Some(EXIT_HEALTHY) => ChildOutcome::Healthy,
                    Some(EXIT_STALLED) => ChildOutcome::Stalled,
                    other => ChildOutcome::Failed(format!("exit {other:?}")),
                }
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
