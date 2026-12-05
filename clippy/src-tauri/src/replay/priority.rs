//! Scheduling priority for the capture pipeline.
//!
//! Two knobs, the same ones OBS and SteelSeries Moments use to keep capture
//! smooth while a game saturates the machine:
//!
//! - **MMCSS** (`AvSetMmThreadCharacteristicsW`) registers a thread with the
//!   Multimedia Class Scheduler so it is woken on time under CPU load —
//!   "Capture" for the video worker's pacing loop, "Audio" for the WASAPI
//!   threads. Per-thread, no privileges needed; reverted when the guard drops.
//! - **GPU scheduling priority** (`D3DKMTSetProcessSchedulingPriorityClass`)
//!   is process-wide. HIGH (not REALTIME) lets the convert + encode
//!   submissions get scheduled ahead of normal-priority GPU work when the GPU
//!   is pegged, without the starvation REALTIME can cause under hardware-
//!   accelerated GPU scheduling. Clippy's own process only does capture work
//!   on the GPU — the WebView renders in separate processes — so this boosts
//!   nothing else.
//!
//! Both are best-effort: failure is logged by the caller and capture carries
//! on at normal priority.

use std::sync::OnceLock;
use windows::core::PCWSTR;
use windows::Wdk::Graphics::Direct3D::{
    D3DKMTSetProcessSchedulingPriorityClass, D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, GetCurrentProcess,
};

/// MMCSS registration for the current thread; reverted on drop. Must be
/// dropped on the thread that created it.
pub struct MmcssGuard(HANDLE);

impl MmcssGuard {
    /// `task` is a key under
    /// `HKLM\...\Multimedia\SystemProfile\Tasks` — "Capture", "Audio", ...
    pub fn enter(task: &str) -> Result<Self, String> {
        let wide: Vec<u16> = task.encode_utf16().chain(Some(0)).collect();
        let mut task_index = 0u32;
        unsafe { AvSetMmThreadCharacteristicsW(PCWSTR(wide.as_ptr()), &mut task_index) }
            .map(MmcssGuard)
            .map_err(|e| format!("MMCSS \"{task}\": {e}"))
    }
}

impl Drop for MmcssGuard {
    fn drop(&mut self) {
        let _ = unsafe { AvRevertMmThreadCharacteristics(self.0) };
    }
}

/// Raise this process's GPU scheduling priority to HIGH. Process-wide and
/// idempotent, so it runs once; every caller gets the first attempt's
/// outcome (callers log it only when they were the first, see `first`).
pub fn raise_gpu_priority() -> (&'static Result<(), String>, bool) {
    static RESULT: OnceLock<Result<(), String>> = OnceLock::new();
    let mut first = false;
    let result = RESULT.get_or_init(|| {
        first = true;
        let status = unsafe {
            D3DKMTSetProcessSchedulingPriorityClass(
                GetCurrentProcess(),
                D3DKMT_SCHEDULINGPRIORITYCLASS_HIGH,
            )
        };
        if status.0 >= 0 {
            Ok(())
        } else {
            Err(format!(
                "D3DKMTSetProcessSchedulingPriorityClass(HIGH): NTSTATUS {:#010x}",
                status.0 as u32
            ))
        }
    });
    (result, first)
}
