//! Standalone hardware/system smoke test for Clippy's replay buffer.
//!
//! Exercises each subsystem in isolation so a user can run this before
//! opening a support ticket. Prints one JSON line per check plus a final
//! summary line, then exits 0 if every required check passed.
//!
//! Required checks fail the binary; optional checks (Process Loopback,
//! HW encoders) only fail when actually unavailable on the host.
//!
//! Usage:
//!   clippy-self-test           # JSON line per check + summary line
//!   clippy-self-test --pretty  # human-friendly text instead

use serde::Serialize;
use std::time::Instant;

#[derive(Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Status {
    Ok,
    Fail,
    Skip,
}

#[derive(Serialize, Clone)]
struct Step {
    step: &'static str,
    required: bool,
    result: Status,
    detail: String,
}

#[derive(Serialize)]
struct Summary {
    step: &'static str,
    required_total: u32,
    required_passed: u32,
    optional_total: u32,
    optional_passed: u32,
    exit_status: &'static str,
}

fn emit(step: &Step, pretty: bool) {
    if pretty {
        let tag = match step.result {
            Status::Ok => "PASS",
            Status::Fail => "FAIL",
            Status::Skip => "SKIP",
        };
        let req = if step.required {
            "(required)"
        } else {
            "(optional)"
        };
        println!("[{tag}] {} {req}\n        {}", step.step, step.detail);
    } else {
        println!("{}", serde_json::to_string(step).unwrap());
    }
}

/// Run `f`; map Ok→Status::Ok, Err→Status::Fail. Emit + tally.
fn run<F>(name: &'static str, required: bool, pretty: bool, f: F) -> Status
where
    F: FnOnce() -> Result<String, String>,
{
    let step = match f() {
        Ok(detail) => Step {
            step: name,
            required,
            result: Status::Ok,
            detail,
        },
        Err(detail) => Step {
            step: name,
            required,
            result: Status::Fail,
            detail,
        },
    };
    emit(&step, pretty);
    step.result
}

fn skip(name: &'static str, required: bool, pretty: bool, why: &str) -> Status {
    let step = Step {
        step: name,
        required,
        result: Status::Skip,
        detail: why.to_string(),
    };
    emit(&step, pretty);
    Status::Skip
}

#[cfg(not(windows))]
fn main() {
    eprintln!("clippy-self-test is Windows-only (the replay buffer is too).");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    // The encode step probes HW encoders by re-launching this binary with
    // `--probe-encoder <index>` (see replay::encoder_probe).
    if let Some(code) = clippy_lib::replay::encoder_probe::child_entry_from_args() {
        std::process::exit(code);
    }
    let pretty = std::env::args().any(|a| a == "--pretty");

    let mut required_total = 0u32;
    let mut required_passed = 0u32;
    let mut optional_total = 0u32;
    let mut optional_passed = 0u32;
    let tally = |req: bool, status: Status, totals: (&mut u32, &mut u32, &mut u32, &mut u32)| {
        let (rt, rp, ot, op) = totals;
        if req {
            *rt += 1;
            if matches!(status, Status::Ok) {
                *rp += 1;
            }
        } else {
            *ot += 1;
            if matches!(status, Status::Ok | Status::Skip) {
                *op += 1;
            }
        }
    };

    // 1. D3D11 device — gates everything else.
    let r = run("d3d11_device", true, pretty, check_d3d11);
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 2. GPU + RAM + HW encoder probe (informational).
    let r = run("sysinfo_probe", true, pretty, check_sysinfo);
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 3. Monitor enumeration.
    let r = run("monitor_enumeration", true, pretty, check_monitor_enum);
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 4. WGC monitor capture session (open + close).
    let r = run(
        "wgc_monitor_capture_session",
        true,
        pretty,
        check_wgc_monitor,
    );
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 5. WGC window capture session — uses our own console window as target.
    let r = run("wgc_window_capture_session", true, pretty, check_wgc_window);
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 5b. Restarting a capture session on a picture that isn't changing:
    // what the worker's no-new-frames watchdog relies on.
    let r = run(
        "capture_restart_on_still_picture",
        false,
        pretty,
        check_capture_restart,
    );
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 6. MF startup + shutdown.
    let r = run("mf_startup_shutdown", true, pretty, check_mf_lifecycle);
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 7. WASAPI render endpoint enumeration.
    let r = run(
        "wasapi_render_endpoints",
        true,
        pretty,
        check_wasapi_endpoints,
    );
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 8. Game allowlist scan (no crash on missing launchers).
    let r = run("game_allowlist_scan", true, pretty, check_game_scan);
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 9. HW encoder enumeration. Optional — pure-software systems still
    //    work (falls back to software MFT), so a zero count is "skip".
    let r = run("hw_encoder_enumeration", false, pretty, check_hw_encoders);
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 10. Process Loopback activation (Win11 22H2+). Optional — older
    //     Windows correctly fails this and falls back to system loopback.
    let r = run(
        "process_loopback_activation",
        false,
        pretty,
        check_process_loopback,
    );
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 10b. A Sonar-style app channel, end to end: route this process to a
    //      channel, play a quiet tone, read the channel's AAC ring back.
    //      Optional for the same reason as 10.
    let r = run("app_channel", false, pretty, check_app_channel);
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 10c. The Game track as a worker builds it: this process pinned as the
    //      game, its exe also routed to Game (must not capture it twice).
    let r = run("game_mix", false, pretty, check_game_mix);
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 10d. The session's device tracks: the default output recorded once
    //      and read by two games' workers on their own clocks, as two
    //      tracked games' saves do. Optional for the same reason as 10.
    let r = run("device_set_shared", false, pretty, check_device_set);
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 9b. Capture format per device: every endpoint should deliver the
    //     48 kHz stereo 16-bit the replay ring and AAC encoder expect.
    //     Optional — an endpoint that refuses conversion still records in
    //     its own mix format.
    let r = run("audio_capture_formats", false, pretty, check_audio_formats);
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 9c. Live AAC encoding, as capture threads do it. Optional while the
    //     ring still falls back to PCM when the encoder is unavailable.
    let r = run("aac_encode", false, pretty, check_aac_encode);
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 10a. End-to-end encode at normal priority (before 10b raises it —
    //       GPU priority is process-wide and sticky). Required: this is the
    //       replay buffer's whole hot path.
    let r = run("encode_pipeline", true, pretty, check_encode_pipeline);
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 10a'. Rate control: does the encoder land on the configured bitrate
    //       (after the probe's calibration)? Optional — overshoot costs RAM
    //       and disk, not correctness.
    let r = run("rate_control", false, pretty, check_rate_control);
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 10b. Scheduling priority (MMCSS + GPU). Optional — capture still runs
    //      at normal priority when either call is refused.
    let r = run(
        "scheduling_priority",
        false,
        pretty,
        check_scheduling_priority,
    );
    tally(
        false,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // 11. Save-path integration: synthesize a 5s H.264 fixture via the
    //     bundled ffmpeg, feed it through save::write_and_mux, then probe
    //     the result. Catches the v0.2.3-style class of bug where an
    //     ffmpeg-arg rename slips past unit tests because nothing actually
    //     drives the production save pipeline end-to-end.
    let r = run("save_path", true, pretty, check_save_path);
    tally(
        true,
        r,
        (
            &mut required_total,
            &mut required_passed,
            &mut optional_total,
            &mut optional_passed,
        ),
    );

    // Tray icon construction requires a live Tauri AppHandle, which a
    // standalone binary can't synthesize. Marked skip so the JSON output
    // still records that we considered it.
    let _ = skip(
        "tray_icon_construction",
        false,
        pretty,
        "requires Tauri runtime; covered by app integration test in Tier 4",
    );
    optional_total += 1;
    optional_passed += 1;

    let exit_status = if required_passed == required_total {
        "ok"
    } else {
        "fail"
    };
    let summary = Summary {
        step: "summary",
        required_total,
        required_passed,
        optional_total,
        optional_passed,
        exit_status,
    };
    if pretty {
        println!(
            "\nSummary: required {}/{}, optional {}/{} — {}",
            required_passed, required_total, optional_passed, optional_total, exit_status
        );
    } else {
        println!("{}", serde_json::to_string(&summary).unwrap());
    }
    std::process::exit(if exit_status == "ok" { 0 } else { 1 });
}

// ----- individual checks (Windows) -----

#[cfg(windows)]
fn check_d3d11() -> Result<String, String> {
    use clippy_lib::replay::capture::windows_impl::create_d3d11_device;
    create_d3d11_device().map_err(|e| format!("{e}"))?;
    Ok("D3D11 hardware device created".into())
}

#[cfg(windows)]
fn check_sysinfo() -> Result<String, String> {
    let info = clippy_lib::replay::sysinfo::collect();
    if info.gpu_name.is_empty() && info.gpu_vram_mb == 0 {
        return Err("no GPU adapter info available".into());
    }
    let mut detail = format!(
        "GPU=\"{}\" VRAM={}MB RAM={}MB encoders={}",
        info.gpu_name,
        info.gpu_vram_mb,
        info.ram_total_mb,
        info.hw_encoders.len()
    );
    for n in &info.hw_encoders {
        detail.push_str(&format!(" | {}", n));
    }
    Ok(detail)
}

#[cfg(windows)]
fn check_monitor_enum() -> Result<String, String> {
    let mons = clippy_lib::replay::capture::list_monitors();
    if mons.is_empty() {
        return Err("no monitors enumerated".into());
    }
    let labels: Vec<String> = mons
        .iter()
        .map(|m| format!("{}={}x{}", m.label, m.width, m.height))
        .collect();
    Ok(format!("{} monitor(s): {}", mons.len(), labels.join(", ")))
}

#[cfg(windows)]
fn check_wgc_monitor() -> Result<String, String> {
    use clippy_lib::replay::capture::windows_impl::{
        capture_item_for_monitor, create_d3d11_device, open_capture_session_for,
    };
    use windows::Win32::Graphics::Gdi::HMONITOR;

    let mons = clippy_lib::replay::capture::list_monitors();
    let primary = mons
        .iter()
        .find(|m| m.primary)
        .or_else(|| mons.first())
        .ok_or_else(|| "no monitor to capture".to_string())?;
    let h: isize = primary
        .hmonitor
        .parse()
        .map_err(|e| format!("parse hmonitor {}: {e}", primary.hmonitor))?;

    let bundle = create_d3d11_device().map_err(|e| format!("D3D11: {e}"))?;
    let item = capture_item_for_monitor(HMONITOR(h as *mut _))
        .map_err(|e| format!("capture item: {e}"))?;
    let session =
        open_capture_session_for(&item, &bundle.device).map_err(|e| format!("session: {e}"))?;
    // Process exit cleans up. Drop explicitly so the WGC border (if any)
    // disappears before our summary line prints.
    let _ = session.session.Close();
    Ok(format!("opened WGC session on {}", primary.label))
}

#[cfg(windows)]
fn check_wgc_window() -> Result<String, String> {
    use clippy_lib::replay::capture::windows_impl::{
        capture_item_for_hwnd, create_d3d11_device, open_capture_session_for,
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Console::GetConsoleWindow;
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    // Try foreground window first (terminal that launched us — almost always
    // a valid WGC target). Modern Windows Terminal hosts conhost in a separate
    // process so GetConsoleWindow returns a pseudo-HWND WGC rejects with
    // E_INVALIDARG; only fall back to it if no foreground window exists.
    let bundle = create_d3d11_device().map_err(|e| format!("D3D11: {e}"))?;

    let candidates = unsafe { [GetForegroundWindow(), GetConsoleWindow()] };
    let mut last_err: Option<String> = None;
    for (i, hwnd) in candidates.into_iter().enumerate() {
        if hwnd.0.is_null() {
            continue;
        }
        let item = match capture_item_for_hwnd(HWND(hwnd.0 as *mut _)) {
            Ok(it) => it,
            Err(e) => {
                last_err = Some(format!("candidate {i} item: {e}"));
                continue;
            }
        };
        match open_capture_session_for(&item, &bundle.device) {
            Ok(session) => {
                let _ = session.session.Close();
                let label = if i == 0 {
                    "foreground window"
                } else {
                    "console window"
                };
                return Ok(format!(
                    "opened WGC session on {label} (hwnd {:#x})",
                    hwnd.0 as isize
                ));
            }
            Err(e) => {
                last_err = Some(format!("candidate {i} session: {e}"));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| "no usable HWND for window capture".into()))
}

/// The premise of the worker's no-new-frames watchdog, on this machine: WGC
/// sends nothing while a picture stays the same, and a *new* session on the
/// same item delivers one frame at once all the same. Captures a small
/// window of our own that never repaints.
#[cfg(windows)]
fn check_capture_restart() -> Result<String, String> {
    use clippy_lib::replay::capture::windows_impl::{
        capture_item_for_hwnd, create_d3d11_device, open_capture_session_for, CaptureSession,
    };
    use std::time::{Duration, Instant};
    use windows::core::w;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, DispatchMessageW, PeekMessageW, TranslateMessage, MSG,
        PM_REMOVE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
    };

    fn pump() {
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    /// Frames arriving within `window`, and the delay to the first.
    fn frames_within(session: &CaptureSession, window: Duration) -> (u32, Option<Duration>) {
        let t0 = Instant::now();
        let (mut n, mut first) = (0, None);
        while t0.elapsed() < window {
            pump();
            while let Ok(frame) = session.frame_pool.TryGetNextFrame() {
                n += 1;
                first.get_or_insert(t0.elapsed());
                let _ = frame.Close();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        (n, first)
    }

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            w!("STATIC"),
            w!("clippy self-test"),
            WS_POPUP | WS_VISIBLE,
            40,
            40,
            320,
            180,
            None,
            None,
            None,
            None,
        )
    }
    .map_err(|e| format!("create window: {e}"))?;
    let result = (|| {
        // Let it paint and settle before watching for frames.
        let settle = Instant::now();
        while settle.elapsed() < Duration::from_millis(300) {
            pump();
            std::thread::sleep(Duration::from_millis(10));
        }
        let bundle = create_d3d11_device().map_err(|e| format!("D3D11: {e}"))?;
        let item = capture_item_for_hwnd(HWND(hwnd.0)).map_err(|e| format!("capture item: {e}"))?;
        let mut session =
            open_capture_session_for(&item, &bundle.device).map_err(|e| format!("session: {e}"))?;

        let (first_n, first_at) = frames_within(&session, Duration::from_millis(1000));
        let first_at = first_at.ok_or("a new session delivered no frame within 1 s")?;
        // Now nothing changes: this is the silence the watchdog sees.
        let (quiet_n, _) = frames_within(&session, Duration::from_millis(1500));

        session
            .restart(&item, &bundle.device)
            .map_err(|e| format!("restart: {e}"))?;
        let (again_n, again_at) = frames_within(&session, Duration::from_millis(1000));
        let _ = session.session.Close();
        let again_at = again_at
            .ok_or("the restarted session delivered no frame within 1 s on a still picture")?;
        if quiet_n > 2 {
            return Err(format!(
                "the window was not still ({quiet_n} frames in 1.5 s), so the restart proves nothing"
            ));
        }
        Ok(format!(
            "still window: first frame after {} ms ({first_n} in 1 s), then {quiet_n} in 1.5 s · restarted: frame after {} ms ({again_n} in 1 s)",
            first_at.as_millis(),
            again_at.as_millis()
        ))
    })();
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    result
}

#[cfg(windows)]
fn check_mf_lifecycle() -> Result<String, String> {
    use clippy_lib::replay::encoder::windows_impl::{mf_shutdown, mf_startup};
    mf_startup().map_err(|e| format!("MFStartup: {e}"))?;
    mf_shutdown();
    Ok("MFStartup/MFShutdown returned clean".into())
}

#[cfg(windows)]
fn check_wasapi_endpoints() -> Result<String, String> {
    let devs = clippy_lib::replay::audio::enumerate_render_devices();
    if devs.is_empty() {
        return Err("no WASAPI render endpoints enumerated".into());
    }
    let labels: Vec<String> = devs
        .iter()
        .map(|d| {
            if d.is_default {
                format!("{} (default)", d.name)
            } else {
                d.name.clone()
            }
        })
        .collect();
    Ok(format!("{} device(s): {}", devs.len(), labels.join(", ")))
}

#[cfg(windows)]
fn check_game_scan() -> Result<String, String> {
    let games = clippy_lib::replay::games::scan_launchers();
    Ok(format!(
        "scan returned {} executable(s) without crash",
        games.len()
    ))
}

#[cfg(windows)]
fn check_hw_encoders() -> Result<String, String> {
    let info = clippy_lib::replay::sysinfo::collect();
    if info.hw_encoders.is_empty() {
        return Err("no hardware H.264 encoders enumerated".into());
    }
    Ok(format!(
        "{} HW encoder(s): {}",
        info.hw_encoders.len(),
        info.hw_encoders.join(", ")
    ))
}

/// Production capture → convert → HW encode chain on the primary monitor for
/// `secs`, paced at 60 fps like the worker. Returns a summary or an error
/// naming where the chain stalled. A healthy encoder emits ~one packet per
/// submitted frame (minus a few frames of pipeline latency).
#[cfg(windows)]
/// Encoder probe, run once per self-test process and shared by every step
/// that creates an encoder.
#[cfg(windows)]
fn probe_once() -> &'static (clippy_lib::replay::encoder_probe::ProbeResult, String) {
    static PROBE: std::sync::OnceLock<(clippy_lib::replay::encoder_probe::ProbeResult, String)> =
        std::sync::OnceLock::new();
    PROBE.get_or_init(|| clippy_lib::replay::encoder_probe::resolve(None))
}

struct EncodeRun {
    detail: String,
    encoder_name: String,
    width: u32,
    height: u32,
    /// Encoded packets as a replay worker would buffer them (SPS/PPS
    /// repeated onto keyframes that lacked them).
    packets: Vec<clippy_lib::replay::buffer::VideoPacket>,
}

fn run_encode_pipeline(secs: f64) -> Result<EncodeRun, String> {
    use clippy_lib::replay::capture::windows_impl::{
        capture_item_for_monitor, create_d3d11_device, extract_texture_from_frame,
        open_capture_session_for,
    };
    use clippy_lib::replay::encoder::windows_impl::{
        create_h264_encoder_hw_async, mf_shutdown, mf_startup, process_output_async,
        submit_nv12_texture,
    };
    use clippy_lib::replay::vproc::windows_impl::VideoProcessor;
    use windows::core::Interface;
    use windows::Win32::Graphics::Gdi::HMONITOR;
    use windows::Win32::Media::MediaFoundation::{
        IMFMediaEventGenerator, METransformHaveOutput, METransformNeedInput,
        MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MF_EVENT_FLAG_NO_WAIT,
    };

    let mons = clippy_lib::replay::capture::list_monitors();
    let primary = mons
        .iter()
        .find(|m| m.primary)
        .or_else(|| mons.first())
        .ok_or_else(|| "no monitor to capture".to_string())?;
    let h: isize = primary
        .hmonitor
        .parse()
        .map_err(|e| format!("parse hmonitor: {e}"))?;

    let bundle = create_d3d11_device().map_err(|e| format!("D3D11: {e}"))?;
    let item = capture_item_for_monitor(HMONITOR(h as *mut _))
        .map_err(|e| format!("capture item: {e}"))?;
    let size = item.Size().map_err(|e| format!("item size: {e}"))?;
    let (src_w, src_h) = (size.Width as u32, size.Height as u32);
    let (enc_w, enc_h) = ((src_w + 15) & !15, (src_h + 15) & !15);
    let session =
        open_capture_session_for(&item, &bundle.device).map_err(|e| format!("session: {e}"))?;
    let vp = VideoProcessor::new(
        &bundle.device,
        &bundle.context,
        src_w,
        src_h,
        enc_w,
        enc_h,
        60,
    )
    .map_err(|e| format!("video processor: {e}"))?;
    mf_startup().map_err(|e| format!("MFStartup: {e}"))?;
    // Same selection as a replay worker: out-of-process probe (uncached
    // here), skip whatever stalled, compensate the bitrate.
    let (probe, probe_summary) = probe_once();
    let (encoder, _dm, name, report) = create_h264_encoder_hw_async(
        &bundle.device,
        enc_w,
        enc_h,
        clippy_lib::replay::encoder_probe::compensated_kbps(30_000, probe.bitrate_ratio),
        60,
        1,
        clippy_lib::replay::EncoderPreference::Auto,
        Some(1),
        &probe.stalled,
    )
    .map_err(|e| format!("HW encoder: {e}"))?;
    let events: IMFMediaEventGenerator = encoder.cast().map_err(|e| e.to_string())?;
    let nowait = MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(MF_EVENT_FLAG_NO_WAIT.0);

    let (mut need_input, mut have_frame) = (false, false);
    let (mut captured, mut submitted, mut packets, mut need_events) = (0u32, 0u32, 0u32, 0u32);
    let mut out: Vec<clippy_lib::replay::buffer::VideoPacket> = Vec::new();
    let mut param_cache: Option<Vec<u8>> = None;
    // Keyframes the encoder emitted, and how many already carried SPS/PPS.
    let (mut keyframes, mut keyframes_with_sets) = (0u32, 0u32);
    // Same keyframe enforcement as a replay worker (1 s GOP requested below).
    let mut kf = clippy_lib::replay::buffer::KeyframeEnforcer::new(10_000_000);
    let (mut forced, mut force_path, mut force_err) = (0u32, None, None);
    let frame = std::time::Duration::from_micros(16_667);
    let t0 = Instant::now();
    let mut next_slot = 0u32;
    while t0.elapsed().as_secs_f64() < secs {
        while let Ok(ev) = unsafe { events.GetEvent(nowait) } {
            let t = unsafe { ev.GetType() }.unwrap_or(0);
            if t == METransformNeedInput.0 as u32 {
                need_input = true;
                need_events += 1;
            } else if t == METransformHaveOutput.0 as u32 {
                if let Ok(Some((data, pts, key))) = process_output_async(&encoder) {
                    packets += 1;
                    kf.on_output(pts, key);
                    if key {
                        keyframes += 1;
                        if clippy_lib::replay::buffer::parameter_sets(&data).is_some() {
                            keyframes_with_sets += 1;
                        }
                    }
                    let data = clippy_lib::replay::buffer::ensure_parameter_sets(
                        data,
                        key,
                        &mut param_cache,
                    );
                    out.push(clippy_lib::replay::buffer::VideoPacket {
                        data: std::sync::Arc::from(data.into_boxed_slice()),
                        pts,
                        is_keyframe: key,
                    });
                }
            }
        }
        let slot = (t0.elapsed().as_micros() / frame.as_micros()) as u32;
        if need_input && slot >= next_slot {
            if let Ok(f) = session.frame_pool.TryGetNextFrame() {
                captured += 1;
                if let Ok(tex) = extract_texture_from_frame(&f) {
                    have_frame |= vp.convert(&tex).is_ok();
                }
                let _ = f.Close();
            }
            if have_frame {
                let pts = slot as i64 * 166_666;
                if kf.should_force(pts) {
                    forced += 1;
                    match clippy_lib::replay::encoder::windows_impl::force_keyframe(&encoder) {
                        Ok(path) => force_path = Some(path),
                        Err(e) => force_err = Some(e),
                    }
                }
                submit_nv12_texture(&encoder, vp.nv12_texture(), pts, 166_666)
                    .map_err(|e| format!("ProcessInput after {submitted} frames: {e}"))?;
                submitted += 1;
                need_input = false;
                next_slot = slot + 1;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    let _ = session.session.Close();
    drop(encoder);
    mf_shutdown();

    let mut detail = format!(
        "{name} {enc_w}x{enc_h}: captured={captured} submitted={submitted} \
         need_input_events={need_events} packets={packets} in {secs:.0}s · \
         keyframes={keyframes} (encoder sent SPS/PPS on {keyframes_with_sets}) · forced={forced} via {force_path:?}{}",
        force_err.map(|e| format!(" (force error: {e})")).unwrap_or_default()
    );
    detail.push_str(&format!(" · probe: {probe_summary}"));
    if !report.notes.is_empty() {
        detail.push_str(&format!(
            " · encoder notes: {}",
            report.notes.trim_end_matches("; ")
        ));
    }
    if submitted < 10 || packets < submitted / 2 {
        Err(format!("encoder stalled — {detail}"))
    } else {
        Ok(EncodeRun {
            detail,
            encoder_name: name,
            width: enc_w,
            height: enc_h,
            packets: out,
        })
    }
}

/// Encode 3 s of low-amplitude noise at a fixed target, with the same
/// calibration compensation a replay worker applies, and check the output
/// lands near the target. (Gray ±8 noise is hard to compress yet above the
/// encoder's max-QP floor, so output tracks the bit budget.)
#[cfg(windows)]
fn check_rate_control() -> Result<String, String> {
    use clippy_lib::replay::capture::windows_impl::create_d3d11_device;
    use clippy_lib::replay::encoder::windows_impl::{
        create_h264_encoder_hw_async, force_keyframe, mf_shutdown, mf_startup,
        process_output_async, submit_nv12_texture,
    };
    use clippy_lib::replay::encoder_probe::compensated_kbps;
    use clippy_lib::replay::vproc::windows_impl::VideoProcessor;
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D11::{
        ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::Win32::Media::MediaFoundation::{
        IMFMediaEventGenerator, METransformHaveOutput, METransformNeedInput,
        MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, MF_EVENT_FLAG_NO_WAIT,
    };

    const W: u32 = 1280;
    const H: u32 = 720;
    const TARGET_KBPS: u32 = 20_000;
    const SECS: f64 = 3.0;

    let bundle = create_d3d11_device().map_err(|e| format!("D3D11: {e}"))?;
    let desc = D3D11_TEXTURE2D_DESC {
        Width: W,
        Height: H,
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
    unsafe { bundle.device.CreateTexture2D(&desc, None, Some(&mut bgra)) }
        .map_err(|e| format!("noise texture: {e}"))?;
    let bgra = bgra.ok_or("noise texture")?;
    let vp = VideoProcessor::new(&bundle.device, &bundle.context, W, H, W, H, 60)
        .map_err(|e| format!("video processor: {e}"))?;
    mf_startup().map_err(|e| format!("MFStartup: {e}"))?;
    let (probe, _) = probe_once();
    let request_kbps = compensated_kbps(TARGET_KBPS, probe.bitrate_ratio);
    let (encoder, _dm, name, _report) = create_h264_encoder_hw_async(
        &bundle.device,
        W,
        H,
        request_kbps,
        60,
        1,
        clippy_lib::replay::EncoderPreference::Auto,
        Some(1),
        &probe.stalled,
    )
    .map_err(|e| format!("HW encoder: {e}"))?;
    let events: IMFMediaEventGenerator = encoder.cast().map_err(|e| e.to_string())?;
    let nowait = MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(MF_EVENT_FLAG_NO_WAIT.0);

    // Pre-generated and cycled: building 3.7 MB of noise per frame live
    // can't keep 60 fps in a debug build. The encoder references only the
    // previous frame, so each is new content.
    let mut rng: u64 = 0x2545_F491_4F6C_DD1D;
    let frames: Vec<Vec<u8>> = (0..8)
        .map(|_| {
            let mut f = vec![0u8; (W * H * 4) as usize];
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
        .collect();
    let mut kf = clippy_lib::replay::buffer::KeyframeEnforcer::new(10_000_000);
    let (mut need_input, mut next_slot) = (false, 0i64);
    let (mut submitted, mut packets, mut bytes) = (0u32, 0u32, 0u64);
    let t0 = Instant::now();
    while t0.elapsed().as_secs_f64() < SECS {
        while let Ok(ev) = unsafe { events.GetEvent(nowait) } {
            let t = unsafe { ev.GetType() }.unwrap_or(0);
            if t == METransformNeedInput.0 as u32 {
                need_input = true;
            } else if t == METransformHaveOutput.0 as u32 {
                if let Ok(Some((data, pts, key))) = process_output_async(&encoder) {
                    kf.on_output(pts, key);
                    packets += 1;
                    bytes += data.len() as u64;
                }
            }
        }
        let slot = (t0.elapsed().as_micros() / 16_667) as i64;
        if need_input && slot >= next_slot {
            let frame = &frames[submitted as usize % frames.len()];
            unsafe {
                bundle.context.UpdateSubresource(
                    &bgra,
                    0,
                    None,
                    frame.as_ptr() as *const _,
                    W * 4,
                    0,
                )
            };
            vp.convert(&bgra).map_err(|e| format!("convert: {e}"))?;
            let pts = slot * 166_666;
            if kf.should_force(pts) {
                let _ = force_keyframe(&encoder);
            }
            submit_nv12_texture(&encoder, vp.nv12_texture(), pts, 166_666)
                .map_err(|e| format!("ProcessInput: {e}"))?;
            submitted += 1;
            need_input = false;
            next_slot = slot + 1;
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    drop(encoder);
    mf_shutdown();

    if packets < 60 {
        return Err(format!(
            "{name}: only {packets} packets for {submitted} frames in {SECS}s"
        ));
    }
    // Rate over the frames actually encoded (60 fps PTS), so pipeline latency
    // at the end of the run doesn't skew it.
    let kbps = (bytes as f64 * 8.0 / (packets as f64 / 60.0) / 1000.0) as u32;
    let ratio = kbps as f64 / TARGET_KBPS as f64;
    let calibration = match probe.bitrate_ratio {
        Some(r) => format!("calibrated ×{r:.2} → requested {request_kbps}kbps"),
        None => "uncalibrated".into(),
    };
    let detail = format!(
        "{name} {W}x{H} noise: target {TARGET_KBPS}kbps → actual {kbps}kbps ({ratio:.2}×) over {packets} packets · {calibration}"
    );
    if (0.7..=1.35).contains(&ratio) {
        Ok(detail)
    } else {
        Err(format!("bitrate off target — {detail}"))
    }
}

#[cfg(windows)]
fn check_encode_pipeline() -> Result<String, String> {
    use clippy_lib::replay::save;

    let run = run_encode_pipeline(3.0)?;
    // Save as a replay buffer would after trimming: starting at the second
    // keyframe, so the stream's very first IDR (the only one some encoders
    // put SPS/PPS on) is gone. Same production save path, encoder name and
    // all — on AMD that includes the SPS-rewrite pre-pass.
    let second_key = run
        .packets
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_keyframe)
        .nth(1)
        .map(|(i, _)| i)
        .ok_or_else(|| format!("fewer than 2 keyframes in 3s · {}", run.detail))?;
    let trimmed = &run.packets[second_key..];
    let temp = std::env::temp_dir().join("clippy-self-test");
    std::fs::create_dir_all(&temp).map_err(|e| format!("create temp dir: {e}"))?;
    let out_mp4 = temp.join("encode-pipeline-output.mp4");
    let _ = std::fs::remove_file(&out_mp4);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("build tokio runtime: {e}"))?;
    let timings = rt
        .block_on(save::write_and_mux(
            trimmed,
            &[],
            60,
            &run.encoder_name,
            run.width,
            run.height,
            &out_mp4,
            None,
        ))
        .map_err(|e| format!("save of trimmed buffer failed: {e} · {}", run.detail))?;
    let (fps, dur) = timings
        .probed
        .ok_or_else(|| format!("saved MP4 didn't probe · {}", run.detail))?;
    let _ = std::fs::remove_file(&out_mp4);
    Ok(format!(
        "{} · trimmed save OK ({} pkts → {fps:.2}fps, {dur:.2}s, bsf={}ms)",
        run.detail,
        trimmed.len(),
        timings.bsf_pass_ms
    ))
}

#[cfg(windows)]
fn check_scheduling_priority() -> Result<String, String> {
    use clippy_lib::replay::priority::{raise_gpu_priority, MmcssGuard};
    // Same calls, same order as a replay worker: MMCSS on the thread, then
    // process GPU priority once a D3D11 device exists.
    let capture = MmcssGuard::enter("Capture")?;
    let audio_thread = std::thread::spawn(|| MmcssGuard::enter("Audio").map(|_| ()));
    let audio = audio_thread
        .join()
        .map_err(|_| "audio MMCSS thread panicked".to_string())?;
    drop(capture);
    audio?;
    clippy_lib::replay::capture::windows_impl::create_d3d11_device()
        .map_err(|e| format!("D3D11: {e}"))?;
    raise_gpu_priority().0.clone()?;
    Ok("MMCSS Capture + Audio entered; GPU scheduling priority HIGH".into())
}

/// Encode 2 s of a 440 Hz tone in 10 ms chunks (as a capture thread feeds
/// it), check frame count and timestamp spacing, then write ADTS and have
/// ffprobe confirm it decodes as 48 kHz stereo AAC of the right length.
#[cfg(windows)]
fn check_aac_encode() -> Result<String, String> {
    use clippy_lib::replay::aac::{adts_header, AacEncoder};
    use clippy_lib::replay::encoder::windows_impl::{mf_shutdown, mf_startup};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    let co = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    mf_startup().map_err(|e| format!("MFStartup: {e}"))?;
    let result = (|| -> Result<String, String> {
        let mut enc = AacEncoder::new(48_000, 2)?;
        let mut frames: Vec<(Vec<u8>, i64)> = Vec::new();
        for n in 0..200usize {
            let mut pcm = Vec::with_capacity(480 * 4);
            for f in 0..480usize {
                let t = (n * 480 + f) as f32 / 48_000.0;
                let v = ((t * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16;
                pcm.extend_from_slice(&v.to_le_bytes());
                pcm.extend_from_slice(&v.to_le_bytes());
            }
            frames.extend(enc.encode(&pcm, n as i64 * 100_000)?);
        }
        if frames.len() < 85 {
            return Err(format!("only {} AAC frames for 2 s of audio", frames.len()));
        }
        let first = frames[0].1;
        let gaps: Vec<i64> = frames.windows(2).map(|w| w[1].1 - w[0].1).collect();
        let (min_gap, max_gap) = (*gaps.iter().min().unwrap(), *gaps.iter().max().unwrap());
        // 1024 samples at 48 kHz = 213 333 (100 ns)
        if !(213_000..=213_700).contains(&min_gap) || !(213_000..=213_700).contains(&max_gap) {
            return Err(format!(
                "AAC frame spacing {min_gap}..{max_gap} (want ~213333 per 1024 samples)"
            ));
        }

        let path = std::env::temp_dir()
            .join("clippy-self-test")
            .join("aac-encode.aac");
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let mut adts = Vec::new();
        for (f, _) in &frames {
            adts.extend_from_slice(&adts_header(48_000, 2, f.len()).ok_or("frame too large")?);
            adts.extend_from_slice(f);
        }
        std::fs::write(&path, &adts).map_err(|e| e.to_string())?;
        let probe = clippy_lib::replay::save::ffprobe_path()?;
        let out = std::process::Command::new(&probe)
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name,sample_rate,channels:format=duration",
                "-of",
                "csv=p=0",
                path.to_string_lossy().as_ref(),
            ])
            .output()
            .map_err(|e| format!("ffprobe spawn: {e}"))?;
        // Encoder delay: decode and find where the tone (which starts at
        // sample 0 of the input) actually begins in the output.
        let ffmpeg = clippy_lib::replay::save::ffmpeg_path()?;
        let decoded = std::process::Command::new(&ffmpeg)
            .args([
                "-v",
                "error",
                "-i",
                path.to_string_lossy().as_ref(),
                "-f",
                "s16le",
                "-ac",
                "1",
                "-",
            ])
            .output()
            .map_err(|e| format!("ffmpeg decode spawn: {e}"))?;
        let onset = decoded
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .position(|&c| i16::from_le_bytes(c).unsigned_abs() > 1000);
        let _ = std::fs::remove_file(&path);
        let listing = String::from_utf8_lossy(&out.stdout).replace(['\r', '\n'], " ");
        if !out.status.success() || !listing.contains("aac,48000,2") {
            return Err(format!(
                "ffprobe didn't read it as 48 kHz stereo AAC: {listing} {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let avg = frames.iter().map(|(f, _)| f.len()).sum::<usize>() / frames.len();
        Ok(format!(
            "{} frames for 2 s (first pts {:.1} ms), spacing {}..{} · avg {avg} B/frame (~{} kbps) · decoded tone onset at sample {:?} · ffprobe: {}",
            frames.len(),
            first as f64 / 10_000.0,
            min_gap,
            max_gap,
            avg * 8 * 48_000 / 1024 / 1000,
            onset,
            listing.trim()
        ))
    })();
    mf_shutdown();
    if co.is_ok() {
        unsafe { CoUninitialize() };
    }
    result
}

/// Open every active output (loopback) and input endpoint the way a replay
/// worker does and report the format each delivers.
#[cfg(windows)]
fn check_audio_formats() -> Result<String, String> {
    use clippy_lib::replay::audio::{
        enumerate_capture_devices, enumerate_render_devices, AudioCaptureHandle, AudioCodec,
    };
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    let co = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let epoch = Instant::now();
    let mut converted = 0;
    let mut open: Vec<(String, AudioCaptureHandle, Instant)> = Vec::new();
    let mut native: Vec<String> = Vec::new();
    let mut failed: Vec<String> = Vec::new();
    let outputs = enumerate_render_devices();
    let inputs = enumerate_capture_devices();
    for (d, is_input) in outputs
        .iter()
        .map(|d| (d, false))
        .chain(inputs.iter().map(|d| (d, true)))
    {
        let started = Instant::now();
        let handle = if is_input {
            AudioCaptureHandle::start_input(Some(d.id.clone()), epoch, 2, None)
        } else {
            AudioCaptureHandle::start(Some(d.id.clone()), epoch, 2, None)
        };
        match handle {
            Ok(h) => {
                let f = h.format();
                if (f.sample_rate, f.channels, f.bits_per_sample, f.is_float)
                    == (48_000, 2, 16, false)
                {
                    converted += 1;
                    open.push((d.name.clone(), h, started));
                } else {
                    native.push(format!(
                        "{} ({}Hz {}ch {}-bit{})",
                        d.name,
                        f.sample_rate,
                        f.channels,
                        f.bits_per_sample,
                        if f.is_float { " float" } else { "" }
                    ));
                }
            }
            Err(e) => failed.push(format!("{}: {e}", d.name)),
        }
    }
    // Let the converted streams run, then check the rate of every one that
    // delivered data (idle outputs deliver nothing in loopback — fine).
    // Each is measured against its own start time.
    std::thread::sleep(std::time::Duration::from_millis(600));
    let mut flowing = 0;
    let mut aac_live = 0;
    let mut bad_rate: Vec<String> = Vec::new();
    for (name, h, started) in &open {
        let is_aac = matches!(h.format().codec, AudioCodec::Aac { .. });
        aac_live += is_aac as usize;
        let packets = h.snapshot().unwrap_or_default();
        if packets.len() < 10 {
            continue;
        }
        flowing += 1;
        // Seconds of audio captured: AAC frames are 1024 samples; PCM is
        // 192 000 bytes/s at the converted format.
        let content = if is_aac {
            packets.len() as f64 * 1024.0 / 48_000.0
        } else {
            packets.iter().map(|p| p.data.len()).sum::<usize>() as f64 / 192_000.0
        };
        let elapsed = started.elapsed().as_secs_f64();
        // More audio than wall-clock time means the stream isn't what it's
        // labelled (an unconverted 96 kHz 7.1 float stream runs 16x over).
        // Less is fine: a loopback source only delivers while something
        // renders to it.
        if content > elapsed * 1.25 + 0.1 {
            bad_rate.push(format!("{name}: {content:.2}s of audio in {elapsed:.2}s"));
        }
    }
    drop(open);
    if co.is_ok() {
        unsafe { CoUninitialize() };
    }
    let total = outputs.len() + inputs.len();
    let mut detail = format!(
        "{converted}/{total} endpoints deliver 48 kHz stereo 16-bit · {aac_live} encoding AAC live · {flowing} carrying data, none faster than real time"
    );
    if !bad_rate.is_empty() {
        detail.push_str(&format!(" · unexpected byte rate: {}", bad_rate.join(", ")));
        failed.push("byte rate".into());
    }
    if !native.is_empty() {
        detail.push_str(&format!(" · native format: {}", native.join(", ")));
    }
    if !failed.is_empty() {
        detail.push_str(&format!(" · failed: {}", failed.join("; ")));
    }
    if native.is_empty() && failed.is_empty() {
        Ok(detail)
    } else {
        Err(detail)
    }
}

#[cfg(windows)]
fn check_process_loopback() -> Result<String, String> {
    // Try to activate Process Loopback against this very test process. On
    // Win11 22H2+ this succeeds; older Windows fails with a documented HRESULT
    // and the worker falls back to system loopback. Either way the call must
    // not panic / hang past the activation timeout.
    //
    // ActivateAudioInterfaceAsync requires an apartment-initialized thread.
    // The production worker gets this implicitly via prior D3D11/MF calls;
    // in this standalone test we initialize COM explicitly so the failure
    // path we report reflects Windows version, not missing apartment state.
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    let co = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if co.is_err() {
        return Err(format!("CoInitializeEx failed: {:?}", co));
    }
    let pid = std::process::id();
    let epoch = Instant::now();
    // No Tauri runtime here — None skips diag-entry plumbing inside the
    // audio thread (we surface failures via this binary's own JSON output).
    let res =
        clippy_lib::replay::audio::AudioCaptureHandle::start_for_process(pid, epoch, 10, None);
    unsafe { CoUninitialize() };
    match res {
        Ok(handle) => {
            let f = handle.format();
            Ok(format!(
                "activated process loopback for pid {pid} · {}Hz {}ch {}-bit",
                f.sample_rate, f.channels, f.bits_per_sample
            ))
        }
        // This step exercises the same code path as the in-app worker. (The
        // 0x8000000E failure it used to report — once blamed on this
        // harness — was the completion handler not being IAgileObject, and
        // hit the app identically.) Older Windows fails here legitimately;
        // the worker then falls back to system loopback.
        Err(e) => Err(format!(
            "activation failed ({e}). Pre-22H2 Windows can't do per-process \
             capture; replay falls back to whole-device loopback."
        )),
    }
}

/// Plays a quiet sine on the default output from this process until
/// dropped — something for per-process capture to pick up.
#[cfg(windows)]
struct ToneOut {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

#[cfg(windows)]
impl ToneOut {
    fn start(hz: f64, amplitude: f64) -> Result<Self, String> {
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let flag = std::sync::Arc::clone(&stop);
        let join = std::thread::spawn(move || render_tone(hz, amplitude, &flag, ready_tx));
        match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(Self {
                stop,
                join: Some(join),
            }),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("tone renderer didn't start".into()),
        }
    }
}

#[cfg(windows)]
impl Drop for ToneOut {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

#[cfg(windows)]
fn render_tone(
    hz: f64,
    amplitude: f64,
    stop: &std::sync::atomic::AtomicBool,
    ready: std::sync::mpsc::SyncSender<Result<(), String>>,
) {
    use windows::Win32::Media::Audio::{
        eConsole, eRender, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, WAVEFORMATEX,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    let co = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let setup = || -> Result<(IAudioClient, IAudioRenderClient, u32), String> {
        unsafe {
            let e: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .map_err(|e| format!("device enumerator: {e}"))?;
            let dev = e
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| format!("default output: {e}"))?;
            let client: IAudioClient = dev
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("activate output: {e}"))?;
            let wfx = WAVEFORMATEX {
                wFormatTag: 1, // PCM
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 192_000,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    1_000_000,
                    0,
                    &wfx,
                    None,
                )
                .map_err(|e| format!("output Initialize: {e}"))?;
            let frames = client
                .GetBufferSize()
                .map_err(|e| format!("GetBufferSize: {e}"))?;
            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| format!("render client: {e}"))?;
            client.Start().map_err(|e| format!("output Start: {e}"))?;
            Ok((client, render, frames))
        }
    };
    match setup() {
        Ok((client, render, frames)) => {
            let _ = ready.send(Ok(()));
            let step = std::f64::consts::TAU * hz / 48_000.0;
            let mut phase = 0f64;
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let n = frames - unsafe { client.GetCurrentPadding() }.unwrap_or(frames);
                if n > 0 {
                    if let Ok(buf) = unsafe { render.GetBuffer(n) } {
                        let out = unsafe {
                            std::slice::from_raw_parts_mut(buf as *mut i16, n as usize * 2)
                        };
                        for frame in out.as_chunks_mut::<2>().0 {
                            let v = (phase.sin() * amplitude * i16::MAX as f64) as i16;
                            *frame = [v, v];
                            phase += step;
                        }
                        let _ = unsafe { render.ReleaseBuffer(n, 0) };
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let _ = unsafe { client.Stop() };
        }
        Err(e) => {
            let _ = ready.send(Err(e));
        }
    }
    if co.is_ok() {
        unsafe { CoUninitialize() };
    }
}

#[cfg(windows)]
fn check_app_channel() -> Result<String, String> {
    use clippy_lib::replay::channels::ChannelCapture;
    use clippy_lib::replay::ChannelSpec;

    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
        .ok_or("can't name this executable")?;
    let ch = ChannelCapture::start(
        ChannelSpec {
            name: "Self-test".into(),
            exes: vec![exe.clone()],
        },
        30,
        None,
    )?;
    // Let the channel find this process and attach a capture.
    std::thread::sleep(std::time::Duration::from_millis(600));
    // The asking worker's clock — any instant works; PTS come back on it.
    let worker_epoch = Instant::now();
    if !ch.snapshot(worker_epoch)?.is_empty() {
        return Err("channel reported audio before anything played".into());
    }

    let played = Instant::now();
    let tone = ToneOut::start(440.0, 0.01)?; // -40 dBFS: quiet, well above the floor
    std::thread::sleep(std::time::Duration::from_millis(1500));
    drop(tone);
    let tone_secs = played.elapsed().as_secs_f64();
    // Past the mixer's 150 ms hold-back.
    std::thread::sleep(std::time::Duration::from_millis(400));

    let pk = ch.snapshot(worker_epoch)?;
    if pk.is_empty() {
        return Err(format!(
            "played {tone_secs:.1} s of tone from {exe} but the channel recorded nothing audible"
        ));
    }
    // A continuous AAC timeline: 1024 samples at 48 kHz per frame (213333⅓
    // ticks, so steps round either way — allow 5 µs).
    let frame = 1024 * 10_000_000 / 48_000;
    let bad_steps: Vec<String> = pk
        .windows(2)
        .enumerate()
        .filter(|(_, w)| (w[1].pts - w[0].pts - frame).abs() > 50)
        .map(|(i, w)| {
            format!(
                "#{}: {:+.2} ms",
                i + 1,
                (w[1].pts - w[0].pts - frame) as f64 / 1e4
            )
        })
        .collect();
    if !bad_steps.is_empty() {
        return Err(format!(
            "{} discontinuities in {} frames ({})",
            bad_steps.len(),
            pk.len(),
            bad_steps.join(", ")
        ));
    }
    let first_ms = pk[0].pts as f64 / 1e4;
    let last_ms = pk[pk.len() - 1].pts as f64 / 1e4;
    let span = (last_ms - first_ms) / 1e3;
    if span < tone_secs - 0.3 {
        return Err(format!(
            "ring spans {span:.2} s for {tone_secs:.2} s of tone"
        ));
    }
    // Rebased onto the worker's clock, nothing can land after the snapshot.
    let now_ms = worker_epoch.elapsed().as_secs_f64() * 1e3;
    if last_ms > now_ms {
        return Err(format!(
            "last frame at {last_ms:.0} ms is after the snapshot ({now_ms:.0} ms) - rebase is off"
        ));
    }
    let f = ch.format();
    Ok(format!(
        "{exe}: {} AAC frames {}Hz {}ch · {first_ms:.0}..{last_ms:.0} ms on the worker clock (tone at 0..{:.0}) · silent before the tone",
        pk.len(),
        f.sample_rate,
        f.channels,
        tone_secs * 1e3
    ))
}

#[cfg(windows)]
fn check_device_set() -> Result<String, String> {
    use clippy_lib::replay::devices::DeviceSet;
    use clippy_lib::replay::ReplaySettings;
    use std::time::Duration;

    let out = clippy_lib::replay::audio::enumerate_render_devices()
        .into_iter()
        .find(|d| d.is_default)
        .ok_or("no default output device")?;
    let settings = ReplaySettings {
        duration_secs: 30,
        audio_device_ids: vec![out.id.clone()],
        audio_device_names: vec!["Self-test".into()],
        audio_device_os_names: vec![out.name.clone()],
        ..ReplaySettings::default()
    };
    // Game A's worker spawned as the buffer started; game B's a bit later.
    let game_a = Instant::now();
    let set = DeviceSet::start(&settings, None);
    set.wait_ready(Duration::from_secs(5));
    let tracks = set.tracks();
    if tracks.len() != 1 {
        return Err(format!(
            "{} track(s) opened for 1 selected device",
            tracks.len()
        ));
    }
    std::thread::sleep(Duration::from_millis(300));
    let game_b = Instant::now();

    let tone = ToneOut::start(440.0, 0.01)?;
    std::thread::sleep(Duration::from_millis(1200));
    drop(tone);
    std::thread::sleep(Duration::from_millis(300));

    let a = tracks[0].snapshot(game_a)?;
    let b = tracks[0].snapshot(game_b)?;
    if a.is_empty() {
        return Err(format!(
            "played a tone on \"{}\" but its device track recorded nothing",
            out.name
        ));
    }
    // Anything else playing may add frames between the two reads. Every
    // frame game A got, game B got too — `shift` lower, B's clock having
    // started later.
    let shift = (game_b - game_a).as_nanos() as i64 / 100;
    if b.len() < a.len() {
        return Err(format!(
            "game B's save got {} frames, game A's {}",
            b.len(),
            a.len()
        ));
    }
    if let Some(i) = a
        .iter()
        .zip(&b)
        .position(|(x, y)| x.data != y.data || (x.pts - shift - y.pts).abs() > 1)
    {
        return Err(format!(
            "frame #{i} differs between the two games' saves (pts {} vs {}, shift {shift})",
            a[i].pts, b[i].pts
        ));
    }
    Ok(format!(
        "\"{}\": {} AAC frames, the same for both games, {:.0} ms apart on their clocks",
        out.name,
        a.len(),
        shift as f64 / 1e4
    ))
}

#[cfg(windows)]
fn check_game_mix() -> Result<String, String> {
    use clippy_lib::replay::channels::ChannelCapture;

    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_lowercase()))
        .ok_or("can't name this executable")?;
    let worker_epoch = Instant::now();
    let mix = ChannelCapture::start_game(
        "Self-test (game audio)".into(),
        Some(std::process::id()),
        Vec::new(),
        vec![exe.clone()],
        30,
        None,
    )?;
    std::thread::sleep(std::time::Duration::from_millis(800));
    // A pinned game's track is kept while silent.
    let quiet = mix.snapshot(worker_epoch)?;
    if quiet.is_empty() {
        return Err("game track came back empty while the game was silent".into());
    }
    let tone = ToneOut::start(440.0, 0.01)?;
    std::thread::sleep(std::time::Duration::from_millis(1000));
    drop(tone);
    std::thread::sleep(std::time::Duration::from_millis(400));
    let pk = mix.snapshot(worker_epoch)?;
    let frame = 1024 * 10_000_000 / 48_000;
    let gaps = pk
        .windows(2)
        .filter(|w| (w[1].pts - w[0].pts - frame).abs() > 50)
        .count();
    if gaps > 0 {
        return Err(format!("{gaps} discontinuities in {} frames", pk.len()));
    }
    let span = (pk[pk.len() - 1].pts - pk[0].pts) as f64 / 1e7;
    if span < 1.6 {
        return Err(format!(
            "track spans {span:.2} s, expected silence + 1 s of tone"
        ));
    }
    Ok(format!(
        "pinned pid {} + {exe} routed to Game: {} frames before the tone, {} after · {span:.2} s continuous",
        std::process::id(),
        quiet.len(),
        pk.len()
    ))
}

#[cfg(windows)]
fn check_save_path() -> Result<String, String> {
    use clippy_lib::replay::buffer::VideoPacket;
    use clippy_lib::replay::save;
    use std::sync::Arc;

    // Resolve the bundled ffmpeg sidecar — same path resolver the production
    // save uses, so this also exercises the prod/dev layout lookup.
    let ffmpeg = save::ffmpeg_path().map_err(|e| format!("resolve ffmpeg: {e}"))?;
    if !ffmpeg.exists() {
        return Err(format!(
            "ffmpeg sidecar not found at {} — did you run the binaries download step?",
            ffmpeg.display()
        ));
    }

    // Stage 1: generate a 5-second H.264 fixture stream. libx264 with a
    // synthesized solid-color source — no capture hardware, no environment
    // dependencies. ultrafast preset keeps the fixture build under a second.
    let temp = std::env::temp_dir().join("clippy-self-test");
    std::fs::create_dir_all(&temp).map_err(|e| format!("create temp dir: {e}"))?;
    let fixture_h264 = temp.join("save-path-fixture.h264");
    let _ = std::fs::remove_file(&fixture_h264);
    let out = std::process::Command::new(&ffmpeg)
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=red:duration=5:rate=60:size=320x240",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            // Access-unit delimiters so the stream can be split into one
            // packet per frame, as an encoder hands them to a replay worker.
            "-bsf:v",
            "h264_metadata=aud=insert",
            "-f",
            "h264",
            fixture_h264.to_string_lossy().as_ref(),
        ])
        .output()
        .map_err(|e| format!("ffmpeg fixture spawn: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "fixture generation failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let h264_bytes = std::fs::read(&fixture_h264).map_err(|e| format!("read fixture: {e}"))?;
    let h264_size = h264_bytes.len();
    if h264_size == 0 {
        return Err("fixture was generated but is empty".into());
    }

    // One packet per access unit (split at each AUD), stamped at 60 fps
    // like a worker's buffer — the save writes them as timestamped MP4
    // samples, so packet boundaries and PTS matter.
    let aud_starts: Vec<usize> = h264_bytes
        .windows(5)
        .enumerate()
        .filter(|(_, w)| w[..4] == [0, 0, 0, 1] && w[4] & 0x1F == 9)
        .map(|(i, _)| i)
        .collect();
    if aud_starts.len() < 2 {
        return Err(format!(
            "fixture has {} access-unit delimiters — aud=insert didn't apply",
            aud_starts.len()
        ));
    }
    let packets: Vec<VideoPacket> = aud_starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let end = aud_starts.get(n + 1).copied().unwrap_or(h264_bytes.len());
            let au = &h264_bytes[start..end];
            let is_keyframe = clippy_lib::replay::buffer::parameter_sets(au).is_some();
            VideoPacket {
                data: Arc::from(au.to_vec().into_boxed_slice()),
                pts: n as i64 * 166_667,
                is_keyframe,
            }
        })
        .collect();

    // Stage 2: mux to MP4 via the production save pipeline. encoder_name
    // "libx264" means the bsf gate should correctly skip the AMD-specific
    // SPS rewrite. That's part of what this test verifies — without the
    // skip, the assertion at the end catches a mis-fired gate.
    let out_mp4 = temp.join("save-path-output.mp4");
    let _ = std::fs::remove_file(&out_mp4);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("build tokio runtime: {e}"))?;
    // Two audio tracks bracketing the video: one starting 0.5 s before the
    // first frame (must be trimmed to it), one 0.25 s after (must be padded
    // with silence back to it). 440 Hz stereo f32 at 48 kHz in 10 ms packets, like WASAPI.
    let tone = |name: &str, start_secs: f64, secs: f64| {
        use clippy_lib::replay::audio::{AudioFormat, AudioPacket};
        let frames_per_packet = 480usize;
        let packets = (0..(secs * 100.0) as usize)
            .map(|n| {
                let mut data = Vec::with_capacity(frames_per_packet * 8);
                for f in 0..frames_per_packet {
                    let t = (n * frames_per_packet + f) as f32 / 48_000.0;
                    let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.2;
                    data.extend_from_slice(&v.to_le_bytes());
                    data.extend_from_slice(&v.to_le_bytes());
                }
                AudioPacket {
                    data: Arc::from(data.into_boxed_slice()),
                    pts: ((start_secs + n as f64 * 0.01) * 10_000_000.0) as i64,
                }
            })
            .collect();
        clippy_lib::replay::worker::AudioTrackSnapshot {
            format: AudioFormat {
                sample_rate: 48_000,
                channels: 2,
                bits_per_sample: 32,
                is_float: true,
                codec: clippy_lib::replay::audio::AudioCodec::Pcm,
            },
            packets,
            name: name.into(),
            device_id: String::new(),
        }
    };
    // The late track goes through the live AAC encoder, as a capture
    // thread's ring would hold it (16-bit PCM in, AAC frames out, plus the
    // silent frame used to pad): it exercises AAC alignment, silent-frame
    // padding and the ADTS stream copy. The early one stays PCM — the path
    // for an endpoint that refused conversion.
    let aac_tone = |name: &str, start_secs: f64, secs: f64| -> Result<_, String> {
        use clippy_lib::replay::aac::AacEncoder;
        use clippy_lib::replay::audio::{AudioCodec, AudioFormat, AudioPacket};
        let mut enc = AacEncoder::new(48_000, 2)?;
        let silent = AacEncoder::silent_frame(48_000, 2)?;
        let mut packets = Vec::new();
        for n in 0..(secs * 100.0) as usize {
            let mut pcm = Vec::with_capacity(480 * 4);
            for f in 0..480usize {
                let t = (n * 480 + f) as f32 / 48_000.0;
                let v = ((t * 440.0 * std::f32::consts::TAU).sin() * 6000.0) as i16;
                pcm.extend_from_slice(&v.to_le_bytes());
                pcm.extend_from_slice(&v.to_le_bytes());
            }
            let pts = ((start_secs + n as f64 * 0.01) * 10_000_000.0) as i64;
            for (data, pts) in enc.encode(&pcm, pts)? {
                packets.push(AudioPacket {
                    data: Arc::from(data.into_boxed_slice()),
                    pts,
                });
            }
        }
        Ok(clippy_lib::replay::worker::AudioTrackSnapshot {
            format: AudioFormat {
                sample_rate: 48_000,
                channels: 2,
                bits_per_sample: 16,
                is_float: false,
                codec: AudioCodec::Aac {
                    silent_frame: Arc::from(silent.into_boxed_slice()),
                },
            },
            packets,
            name: name.into(),
            device_id: String::new(),
        })
    };
    let co = unsafe {
        windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_MULTITHREADED,
        )
    };
    clippy_lib::replay::encoder::windows_impl::mf_startup()
        .map_err(|e| format!("MFStartup: {e}"))?;
    let late = aac_tone("late", 0.25, 4.0);
    let early = aac_tone("early", -0.5, 6.0);
    clippy_lib::replay::encoder::windows_impl::mf_shutdown();
    if co.is_ok() {
        unsafe { windows::Win32::System::Com::CoUninitialize() };
    }
    let (late, early) = (late?, early?);

    // A: a PCM track forces the ffmpeg path (endpoint that refused
    //    conversion); B: all-AAC takes the in-process muxer.
    let a = save_and_check(
        &rt,
        &packets,
        &[tone("early", -0.5, 6.0), late.clone()],
        &out_mp4,
        "ffmpeg",
    )
    .map_err(|e| format!("ffmpeg path: {e}"))?;
    let b = save_and_check(&rt, &packets, &[early, late], &out_mp4, "in-process")
        .map_err(|e| format!("in-process path: {e}"))?;

    // Cleanup (best-effort; temp dir survives for inspection on failure).
    // CLIPPY_SELFTEST_KEEP=1 keeps the in-process output for inspection.
    let _ = std::fs::remove_file(&fixture_h264);
    if std::env::var_os("CLIPPY_SELFTEST_KEEP").is_none() {
        let _ = std::fs::remove_file(&out_mp4);
    }
    Ok(format!(
        "fixture {h264_size}B + early/late audio tracks · {a} · {b}"
    ))
}

/// Save `packets` + `audio` through the production pipeline and check the
/// result: the expected muxer ran, 60 fps / ~5 s video, both audio tracks
/// start at 0 (early one trimmed to ~5.5 s, late one padded to ~4.25 s),
/// track names survive, and ffmpeg decodes every stream without an error.
#[cfg(windows)]
fn save_and_check(
    rt: &tokio::runtime::Runtime,
    packets: &[clippy_lib::replay::buffer::VideoPacket],
    audio: &[clippy_lib::replay::worker::AudioTrackSnapshot],
    out_mp4: &std::path::Path,
    expect_muxer: &str,
) -> Result<String, String> {
    use clippy_lib::replay::save;
    let _ = std::fs::remove_file(out_mp4);
    let timings = rt
        .block_on(save::write_and_mux(
            packets, audio, 60, "libx264", 320, 240, out_mp4, None,
        ))
        .map_err(|e| format!("write_and_mux: {e}"))?;
    if timings.muxer != expect_muxer {
        return Err(format!(
            "muxed by {} — expected {expect_muxer}",
            timings.muxer
        ));
    }
    let (fps, dur) = timings
        .probed
        .ok_or("post-save ffprobe did not return a result (probe sidecar missing?)")?;
    if (fps - 60.0).abs() > 0.5 {
        return Err(format!(
            "muxed fps {fps:.2} differs from expected 60.0 by > 0.5"
        ));
    }
    if !(4.5..=5.5).contains(&dur) {
        return Err(format!("muxed duration {dur:.2}s outside [4.5, 5.5]"));
    }
    if timings.bsf_pass_ms != 0 {
        return Err(format!(
            "bsf gate misfire — expected skip on libx264, got {}ms",
            timings.bsf_pass_ms
        ));
    }

    let probe = save::ffprobe_path().map_err(|e| format!("resolve ffprobe: {e}"))?;
    let run = |args: &[&str]| -> Result<String, String> {
        let out = std::process::Command::new(&probe)
            .args(args)
            .arg(out_mp4)
            .output()
            .map_err(|e| format!("ffprobe spawn: {e}"))?;
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    };
    // Audio aligned to the first video frame: start times and durations.
    let listing = run(&[
        "-v",
        "error",
        "-show_entries",
        "stream=codec_type,start_time,duration",
        "-of",
        "csv=p=0",
    ])?;
    let rows: Vec<(f64, f64)> = listing
        .lines()
        .filter(|l| l.starts_with("audio"))
        .filter_map(|l| {
            let mut f = l.split(',').skip(1);
            Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
        })
        .collect();
    let near0 = |a: f64| a.abs() <= 0.05;
    match rows.as_slice() {
        [(s0, d0), (s1, d1)]
            if near0(*s0)
                && near0(*s1)
                && (5.4..=5.55).contains(d0)
                && (4.15..=4.3).contains(d1) => {}
        _ => {
            return Err(format!(
                "audio not aligned to the first video frame (want early ~5.5 s, late ~4.25 s, both from 0) — ffprobe: {}",
                listing.trim().replace(['\r', '\n'], " | ")
            ))
        }
    }
    // Track names, where the editor's probe reads them.
    let tags = run(&[
        "-v",
        "error",
        "-select_streams",
        "a",
        "-show_entries",
        "stream_tags=title,name",
        "-of",
        "csv=p=0",
    ])?;
    if !(tags.contains("early") && tags.contains("late")) {
        return Err(format!(
            "track names lost — ffprobe tags: {}",
            tags.trim().replace(['\r', '\n'], " | ")
        ));
    }
    // Decode everything: catches bad sample tables / avcC / esds that
    // ffprobe's header read wouldn't.
    let ffmpeg = save::ffmpeg_path()?;
    let decode = std::process::Command::new(&ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(out_mp4)
        .args(["-map", "0", "-f", "null", "-"])
        .output()
        .map_err(|e| format!("ffmpeg decode spawn: {e}"))?;
    let errors = String::from_utf8_lossy(&decode.stderr);
    if !decode.status.success() || !errors.trim().is_empty() {
        return Err(format!("decode errors: {}", errors.trim()));
    }
    Ok(format!(
        "{}: {fps:.2}fps {dur:.2}s, audio aligned, names kept, decodes clean ({}ms mux)",
        timings.muxer,
        timings.h264_write_ms + timings.ffmpeg_mux_ms
    ))
}
