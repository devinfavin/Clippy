//! WASAPI loopback audio capture.
//!
//! Each `AudioCaptureHandle` runs a dedicated thread that pulls PCM from one
//! WASAPI render endpoint in loopback mode, timestamps each packet against
//! a shared wall-clock epoch (so video and audio stay in sync), and buffers
//! the most recent N seconds. Snapshot returns the current buffer for save.

use std::sync::Arc;

/// WASAPI endpoint direction. `Render` endpoints are outputs that we capture
/// via loopback (game audio, music). `Capture` endpoints are inputs we open
/// directly (microphones) — opening a render endpoint as if it were a mic
/// returns silence because nothing is rendering to it (the SteelSeries Sonar
/// "Microphone" virtual device is the canonical example: its render side is
/// a sink other apps write to, not a source).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointKind {
    Render,
    Capture,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub kind: EndpointKind,
}

/// How a track's packets are encoded.
#[derive(Clone, Debug, serde::Serialize)]
pub enum AudioCodec {
    /// Raw interleaved PCM as the format's other fields describe.
    Pcm,
    /// Raw AAC-LC frames (1024 samples each) encoded live from 16-bit PCM
    /// at the format's rate and channel count (see `aac`). `silent_frame` is
    /// one encoded frame of silence, for padding saves.
    Aac {
        #[serde(skip_serializing)]
        silent_frame: Arc<[u8]>,
    },
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    /// True when the format is 32-bit IEEE float; false for integer PCM.
    pub is_float: bool,
    pub codec: AudioCodec,
}

/// Raw 16-bit PCM handed from a sink-mode capture to a channel mixer.
pub struct PcmChunk {
    /// 100-ns units from the shared epoch.
    pub pts: i64,
    pub data: Vec<u8>,
}

#[derive(Clone)]
pub struct AudioPacket {
    pub data: Arc<[u8]>,
    /// 100-ns units, measured from the epoch passed to `start()`.
    pub pts: i64,
}

#[cfg(windows)]
pub fn enumerate_render_devices() -> Vec<AudioDevice> {
    windows_impl::enumerate_endpoints(EndpointKind::Render)
}

#[cfg(not(windows))]
pub fn enumerate_render_devices() -> Vec<AudioDevice> {
    Vec::new()
}

#[cfg(windows)]
pub fn enumerate_capture_devices() -> Vec<AudioDevice> {
    windows_impl::enumerate_endpoints(EndpointKind::Capture)
}

#[cfg(not(windows))]
pub fn enumerate_capture_devices() -> Vec<AudioDevice> {
    Vec::new()
}

/// A saved device selection resolved against the endpoints present now.
#[derive(Debug, PartialEq, Eq)]
pub enum DeviceResolution {
    /// The saved endpoint ID is present.
    Present { index: usize, id: String },
    /// The saved ID is gone but exactly one present device carries the saved
    /// Windows name — the same device under a new endpoint ID.
    Remapped {
        index: usize,
        from: String,
        to: String,
    },
    /// The name points at a device that's already being captured (its own
    /// saved entry, or an earlier remap). Skipped so it isn't recorded twice.
    Duplicate {
        index: usize,
        id: String,
        of: String,
    },
    /// Not connected: no such ID, and no unambiguous name match.
    Missing { index: usize, id: String },
}

/// Resolve saved device IDs (with their saved Windows names, parallel by
/// index, "" when unknown) against the devices present now.
///
/// Endpoint IDs aren't stable across driver reinstalls — reinstalling
/// SteelSeries GG recreated every Sonar virtual device under a new ID, and
/// each saved selection then failed with "Element not found" on every worker
/// spawn. Exact ID matches claim their devices first, so a remap can never
/// steal a device another entry selected directly; a name shared by several
/// present devices is ambiguous and treated as missing.
pub fn resolve_saved_devices(
    ids: &[String],
    os_names: &[String],
    present: &[AudioDevice],
) -> Vec<DeviceResolution> {
    use std::collections::HashSet;
    let present_ids: HashSet<&str> = present.iter().map(|d| d.id.as_str()).collect();
    let mut taken: HashSet<String> = ids
        .iter()
        .filter(|id| present_ids.contains(id.as_str()))
        .cloned()
        .collect();
    ids.iter()
        .enumerate()
        .map(|(index, id)| {
            if present_ids.contains(id.as_str()) {
                return DeviceResolution::Present {
                    index,
                    id: id.clone(),
                };
            }
            let name = os_names.get(index).map(String::as_str).unwrap_or("");
            let mut matches = present
                .iter()
                .filter(|d| !name.is_empty() && d.name == name);
            match (matches.next(), matches.next()) {
                (Some(d), None) if taken.insert(d.id.clone()) => DeviceResolution::Remapped {
                    index,
                    from: id.clone(),
                    to: d.id.clone(),
                },
                (Some(d), None) => DeviceResolution::Duplicate {
                    index,
                    id: id.clone(),
                    of: d.id.clone(),
                },
                _ => DeviceResolution::Missing {
                    index,
                    id: id.clone(),
                },
            }
        })
        .collect()
}

#[cfg(test)]
mod resolve_tests {
    use super::*;

    fn dev(id: &str, name: &str) -> AudioDevice {
        AudioDevice {
            id: id.into(),
            name: name.into(),
            is_default: false,
            kind: EndpointKind::Render,
        }
    }
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn present_ids_resolve_directly() {
        let r = resolve_saved_devices(&s(&["a"]), &s(&[""]), &[dev("a", "Chat")]);
        assert_eq!(
            r,
            vec![DeviceResolution::Present {
                index: 0,
                id: "a".into()
            }]
        );
    }

    #[test]
    fn missing_id_remaps_by_windows_name() {
        // GG reinstall: Sonar Chat came back under a new endpoint ID.
        let r = resolve_saved_devices(
            &s(&["old"]),
            &s(&["SteelSeries Sonar - Chat"]),
            &[dev("new", "SteelSeries Sonar - Chat")],
        );
        assert_eq!(
            r,
            vec![DeviceResolution::Remapped {
                index: 0,
                from: "old".into(),
                to: "new".into()
            }]
        );
    }

    #[test]
    fn remap_never_steals_a_directly_selected_device() {
        // The user already re-selected "new"; the stale "old" entry with the
        // same name must not capture it a second time.
        let r = resolve_saved_devices(
            &s(&["old", "new"]),
            &s(&["Sonar - Chat", "Sonar - Chat"]),
            &[dev("new", "Sonar - Chat")],
        );
        assert_eq!(
            r[0],
            DeviceResolution::Duplicate {
                index: 0,
                id: "old".into(),
                of: "new".into()
            }
        );
        assert!(matches!(r[1], DeviceResolution::Present { index: 1, .. }));
    }

    #[test]
    fn unknown_or_ambiguous_names_are_missing() {
        let present = [dev("x", "Speakers"), dev("y", "Speakers")];
        let r = resolve_saved_devices(&s(&["gone", "gone2"]), &s(&["", "Speakers"]), &present);
        assert!(matches!(r[0], DeviceResolution::Missing { index: 0, .. }));
        assert!(matches!(r[1], DeviceResolution::Missing { index: 1, .. }));
    }

    #[test]
    fn two_stale_entries_with_one_device_remap_once() {
        let r = resolve_saved_devices(
            &s(&["old1", "old2"]),
            &s(&["Mic", "Mic"]),
            &[dev("new", "Mic")],
        );
        assert!(matches!(r[0], DeviceResolution::Remapped { .. }));
        assert!(matches!(r[1], DeviceResolution::Duplicate { .. }));
    }
}

// ---------- lost-stream recovery ----------
//
// A device's WASAPI stream dies when the endpoint is removed, reset or
// reconfigured — Sonar restarting its virtual devices does it — and never
// delivers again. The capture thread reopens it (same device, same format)
// and carries on, keeping the ring and the encoder; the gap is silence.

/// HRESULTs after which a stream never delivers again: device invalidated,
/// audio service not running, resources invalidated.
fn stream_is_dead(hresult: u32) -> bool {
    matches!(hresult, 0x8889_0004 | 0x8889_0010 | 0x8889_0026)
}

/// Any other error this long without a good read also counts as lost.
const LOST_AFTER: std::time::Duration = std::time::Duration::from_secs(2);

/// Wait before reopening attempt `attempt` (0-based): 1, 2, 4, then 8 s.
fn reopen_backoff(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_secs(1 << attempt.min(3))
}

/// A reopened stream continues the ring only in the format it started in.
fn same_pcm(a: &AudioFormat, b: &AudioFormat) -> bool {
    a.sample_rate == b.sample_rate
        && a.channels == b.channels
        && a.bits_per_sample == b.bits_per_sample
        && a.is_float == b.is_float
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    #[test]
    fn dead_stream_codes() {
        // AUDCLNT_E_DEVICE_INVALIDATED, _SERVICE_NOT_RUNNING, _RESOURCES_INVALIDATED.
        for hr in [0x8889_0004, 0x8889_0010, 0x8889_0026] {
            assert!(stream_is_dead(hr), "{hr:#x}");
        }
        // AUDCLNT_E_BUFFER_OPERATION_PENDING passes; E_FAIL isn't one either.
        assert!(!stream_is_dead(0x8889_000B));
        assert!(!stream_is_dead(0x8000_4005));
    }

    #[test]
    fn backoff_caps_at_eight_seconds() {
        let secs: Vec<u64> = (0..6).map(|a| reopen_backoff(a).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 8, 8]);
    }

    #[test]
    fn same_pcm_ignores_the_codec() {
        let pcm = AudioFormat {
            sample_rate: 48_000,
            channels: 2,
            bits_per_sample: 16,
            is_float: false,
            codec: AudioCodec::Pcm,
        };
        let aac = AudioFormat {
            codec: AudioCodec::Aac {
                silent_frame: Arc::from(vec![0u8; 4]),
            },
            ..pcm.clone()
        };
        assert!(same_pcm(&pcm, &aac));
        assert!(!same_pcm(
            &pcm,
            &AudioFormat {
                sample_rate: 44_100,
                ..pcm.clone()
            }
        ));
    }
}

#[cfg(windows)]
pub(crate) use windows_impl::capture_wave_format;
#[cfg(windows)]
pub use windows_impl::AudioCaptureHandle;

#[cfg(windows)]
mod windows_impl {
    use super::{
        reopen_backoff, same_pcm, stream_is_dead, AudioCodec, AudioDevice, AudioFormat,
        AudioPacket, EndpointKind, LOST_AFTER,
    };
    use crate::replay::threads;
    use std::collections::VecDeque;
    use std::sync::mpsc::{self, SyncSender};
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};
    use windows::core::PCWSTR;
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, eRender, IAudioCaptureClient, IAudioClient, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY,
        AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
        WAVEFORMATEXTENSIBLE,
    };

    // wFormatTag values from mmeapi.h — not re-exported by name in this windows-rs.
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoGetApartmentType, CoInitializeEx, CoUninitialize, APTTYPE,
        APTTYPEQUALIFIER, CLSCTX_ALL, COINIT_MULTITHREADED,
    };

    // Well-known GUID for IEEE-float audio in WAVEFORMATEXTENSIBLE.SubFormat.
    // Not re-exported by name in this windows-rs version.
    const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: windows::core::GUID =
        windows::core::GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

    pub fn enumerate_endpoints(kind: EndpointKind) -> Vec<AudioDevice> {
        let mut out = Vec::new();
        let data_flow = match kind {
            EndpointKind::Render => eRender,
            EndpointKind::Capture => eCapture,
        };
        let fallback_label = match kind {
            EndpointKind::Render => "Output",
            EndpointKind::Capture => "Input",
        };
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let enumerator: IMMDeviceEnumerator =
                match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                    Ok(e) => e,
                    Err(_) => return out,
                };

            let default_id = enumerator
                .GetDefaultAudioEndpoint(data_flow, eConsole)
                .ok()
                .and_then(|d| d.GetId().ok())
                .map(|p| pcwstr_to_string(p))
                .unwrap_or_default();

            let collection = match enumerator.EnumAudioEndpoints(data_flow, DEVICE_STATE_ACTIVE) {
                Ok(c) => c,
                Err(_) => return out,
            };
            let count = collection.GetCount().unwrap_or(0);
            for i in 0..count {
                let Ok(device) = collection.Item(i) else {
                    continue;
                };
                let Ok(id_pwstr) = device.GetId() else {
                    continue;
                };
                let id = pcwstr_to_string(id_pwstr);
                let is_default = id == default_id;
                let resolved = friendly_name(&device);
                let name = match resolved {
                    Some(n) if is_default => format!("{n} (Default)"),
                    Some(n) => n,
                    None if is_default => {
                        format!(
                            "Default {} (device #{})",
                            fallback_label.to_lowercase(),
                            i + 1
                        )
                    }
                    None => format!("{fallback_label} #{}", i + 1),
                };
                out.push(AudioDevice {
                    id,
                    name,
                    is_default,
                    kind,
                });
            }
        }
        out
    }

    unsafe fn pcwstr_to_string(p: windows::core::PWSTR) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while *p.0.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(p.0, len);
        String::from_utf16_lossy(slice)
    }

    /// Resolve the device's `PKEY_Device_FriendlyName` via raw FFI. Bypasses
    /// the windows-rs PROPVARIANT union access (which has incompatible field
    /// naming across versions) by reading the C ABI layout directly.
    unsafe fn friendly_name(device: &IMMDevice) -> Option<String> {
        use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
        use windows::Win32::System::Com::STGM_READ;
        use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

        // PKEY_Device_FriendlyName = {a45c254e-df1c-4efd-8020-67d146a850e0}, pid 14
        let key = PROPERTYKEY {
            fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
            pid: 14,
        };
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let mut value = store.GetValue(&key).ok()?;

        // PROPVARIANT C layout:
        //   offset 0:  vt (u16)
        //   offset 8:  pwszVal (PWSTR / *mut u16) when vt == VT_LPWSTR (31)
        // The 8-byte gap holds wReservedN fields. We read directly so we don't
        // depend on which generation of windows-rs union naming is in use.
        let raw = &value as *const _ as *const u8;
        let vt = std::ptr::read_unaligned(raw as *const u16);

        let result = if vt == 31 {
            let pw_ptr = std::ptr::read_unaligned(raw.add(8) as *const *mut u16);
            if pw_ptr.is_null() {
                None
            } else {
                let mut len = 0usize;
                while *pw_ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(pw_ptr, len);
                Some(String::from_utf16_lossy(slice))
            }
        } else {
            None
        };

        let _ = PropVariantClear(&mut value);
        result
    }

    // ---------- capture handle + thread ----------

    pub enum AudioCmd {
        Snapshot(SyncSender<Result<Vec<AudioPacket>, String>>),
        Stop,
    }

    pub struct AudioCaptureHandle {
        cmd_tx: SyncSender<AudioCmd>,
        join_handle: Option<thread::JoinHandle<()>>,
        format: AudioFormat,
    }

    /// Where the capture thread should pull audio from.
    #[derive(Clone)]
    pub enum CaptureSource {
        /// Output endpoint loopback. `None` = default render device.
        Device(Option<String>),
        /// Input endpoint (microphone / line-in). `None` = default capture
        /// device. Distinct from `Device` because the WASAPI Initialize call
        /// must omit `AUDCLNT_STREAMFLAGS_LOOPBACK` — opening a capture
        /// endpoint with loopback returns silence.
        InputDevice(Option<String>),
        /// Process Loopback (Win11 22H2+) — captures only this PID's audio
        /// (and its child processes).
        Process(u32),
    }

    impl AudioCaptureHandle {
        /// `app` is the Tauri handle the capture thread uses for diag entries
        /// (Start / GetBuffer / GetNextPacketSize failures, which used to be
        /// silent). `None` skips diagnostics — the `clippy-self-test` binary
        /// passes `None` because it has no Tauri runtime.
        pub fn start(
            device_id: Option<String>,
            epoch: Instant,
            duration_secs: u32,
            app: Option<tauri::AppHandle>,
        ) -> Result<Self, String> {
            Self::start_with_source(
                CaptureSource::Device(device_id),
                epoch,
                duration_secs,
                app,
                None,
            )
        }

        /// Capture from a microphone / line-in (eCapture endpoint). `None`
        /// uses the system's default capture device. Unlike `start`, the
        /// underlying WASAPI client is opened WITHOUT the loopback flag — the
        /// "Microphone" virtual devices that virtual mixers (Sonar,
        /// Voicemeeter) expose are render endpoints by name only; their mic
        /// audio lives on the capture side and must be opened as such.
        pub fn start_input(
            device_id: Option<String>,
            epoch: Instant,
            duration_secs: u32,
            app: Option<tauri::AppHandle>,
        ) -> Result<Self, String> {
            Self::start_with_source(
                CaptureSource::InputDevice(device_id),
                epoch,
                duration_secs,
                app,
                None,
            )
        }

        /// Phase 3.3 — capture only the given process's audio.
        /// Requires Windows 11 22H2 or later. On older systems this fails and
        /// the caller is expected to fall back to `start(None, ...)` for system
        /// loopback.
        pub fn start_for_process(
            pid: u32,
            epoch: Instant,
            duration_secs: u32,
            app: Option<tauri::AppHandle>,
        ) -> Result<Self, String> {
            Self::start_with_source(CaptureSource::Process(pid), epoch, duration_secs, app, None)
        }

        /// Capture `pid`'s process tree and forward raw PCM to `sink` instead
        /// of keeping a ring — a source for a Sonar-style channel's mixer
        /// (see `channels`). The thread stops when the sink's receiver goes.
        pub fn start_process_sink(
            pid: u32,
            epoch: Instant,
            app: Option<tauri::AppHandle>,
            sink: mpsc::Sender<super::PcmChunk>,
        ) -> Result<Self, String> {
            Self::start_with_source(CaptureSource::Process(pid), epoch, 0, app, Some(sink))
        }

        fn start_with_source(
            source: CaptureSource,
            epoch: Instant,
            duration_secs: u32,
            app: Option<tauri::AppHandle>,
            sink: Option<mpsc::Sender<super::PcmChunk>>,
        ) -> Result<Self, String> {
            let (cmd_tx, cmd_rx) = mpsc::sync_channel::<AudioCmd>(8);
            let (init_tx, init_rx) = mpsc::sync_channel::<Result<AudioFormat, String>>(1);

            let join_handle = thread::Builder::new()
                .name("clippy-audio-capture".into())
                .spawn(move || {
                    run_capture(source, epoch, duration_secs, cmd_rx, init_tx, app, sink);
                })
                .map_err(|e| format!("spawn audio thread: {e}"))?;

            // Bounded: opening an endpoint is a call into its driver.
            let format = threads::reply_within(&init_rx, threads::INIT_LIMIT, "audio init")?
                .map_err(|e| format!("audio init: {e}"))?;

            Ok(AudioCaptureHandle {
                cmd_tx,
                join_handle: Some(join_handle),
                format,
            })
        }

        pub fn snapshot(&self) -> Result<Vec<AudioPacket>, String> {
            let (tx, rx) = mpsc::sync_channel(1);
            threads::offer(&self.cmd_tx, AudioCmd::Snapshot(tx))
                .map_err(|why| format!("audio thread is {why}"))?;
            threads::reply_within(&rx, threads::TRACK_REPLY_LIMIT, "audio thread")?
        }

        pub fn format(&self) -> &AudioFormat {
            &self.format
        }

        pub fn stop(mut self) {
            self.stop_thread();
        }

        fn stop_thread(&mut self) {
            let _ = threads::offer(&self.cmd_tx, AudioCmd::Stop);
            if let Some(h) = self.join_handle.take() {
                threads::join_within(h, threads::STOP_LIMIT, "audio capture thread");
            }
        }
    }

    impl Drop for AudioCaptureHandle {
        fn drop(&mut self) {
            self.stop_thread();
        }
    }

    fn run_capture(
        source: CaptureSource,
        epoch: Instant,
        duration_secs: u32,
        cmd_rx: mpsc::Receiver<AudioCmd>,
        init_tx: SyncSender<Result<AudioFormat, String>>,
        app: Option<tauri::AppHandle>,
        sink: Option<mpsc::Sender<super::PcmChunk>>,
    ) {
        // Stable label for diag entries from this thread. Built before
        // `source` is consumed by the init match below so we can reference
        // it from any of the error paths inside the capture loop. Process
        // loopback uses the pid; device captures use the WASAPI endpoint
        // id (verbose by design — it's what the Settings UI also persists,
        // so a copy-pasted diag can be matched back to a specific row).
        let label: String = match &source {
            CaptureSource::Device(Some(id)) => format!("device {id}"),
            CaptureSource::Device(None) => "default device".to_string(),
            CaptureSource::InputDevice(Some(id)) => format!("input device {id}"),
            CaptureSource::InputDevice(None) => "default input device".to_string(),
            CaptureSource::Process(pid) => format!("process loopback pid {pid}"),
        };

        // MMCSS "Audio" so the 5 ms poll keeps draining WASAPI on time while
        // a game saturates the CPU (see replay::priority). Best-effort.
        let _mmcss = match crate::replay::priority::MmcssGuard::enter("Audio") {
            Ok(g) => Some(g),
            Err(e) => {
                if let Some(a) = &app {
                    crate::diag(a, format!("[audio] {label}: {e} (normal priority)"));
                }
                None
            }
        };

        // COM init for this thread. We request MTA because the WASAPI
        // activation path used by process loopback (`ActivateAudioInterfaceAsync`)
        // returns E_ILLEGAL_METHOD_CALL synchronously when called from STA.
        // The raw HRESULT is informative here: S_OK = freshly initialized as
        // MTA; S_FALSE (folded into Ok in windows-rs) = MTA already; an Err
        // typically means RPC_E_CHANGED_MODE (0x80010106), which signals
        // someone else got here first and put us in STA — explains the
        // process-loopback failure we see in production logs.
        //
        // Only logged when this thread is wired up for process loopback so
        // the diag isn't spammy for the dozens-of-tracks setups some users
        // run; the device-loopback / input-capture paths don't depend on
        // apartment state and have never failed in the field.
        let is_process_source = matches!(source, CaptureSource::Process(_));
        let init_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if is_process_source {
            let init_msg = match init_hr.0 as u32 {
                0x00000000 => "S_OK (MTA initialized this call)".to_string(),
                0x00000001 => "S_FALSE (already initialized; same apartment)".to_string(),
                0x80010106 => "RPC_E_CHANGED_MODE (already initialized as STA — process-loopback ActivateAudioInterfaceAsync will fail E_ILLEGAL_METHOD_CALL)".to_string(),
                other => format!("HRESULT {:#010x}", other),
            };
            let apt_msg = unsafe {
                let mut apt: APTTYPE = std::mem::zeroed();
                let mut qual: APTTYPEQUALIFIER = std::mem::zeroed();
                match CoGetApartmentType(&mut apt, &mut qual) {
                    Ok(()) => format!("apt={:?} qual={:?}", apt, qual),
                    Err(e) => format!("CoGetApartmentType Err {e}"),
                }
            };
            if let Some(a) = &app {
                crate::diag(
                    a,
                    format!(
                        "[replay] audio thread COM state for {label}: CoInitializeEx(MTA) → {init_msg} · {apt_msg}"
                    ),
                );
            }
        }

        let (audio_client, capture_client, mut format) = match init_source(&source) {
            Ok(t) => t,
            Err(e) => {
                let _ = init_tx.send(Err(e));
                unsafe { CoUninitialize() };
                return;
            }
        };

        // Start the WASAPI capture stream BEFORE signalling init success.
        // If Start() fails (rare — typically a device-state issue after a
        // clean Initialize) the worker's existing per-device init-error log
        // captures the cause via the init_tx error path. Previously the
        // failure was `.is_err()`-discarded and the thread silently exited,
        // leaving the worker convinced the track was healthy and the saved
        // clip missing that audio with no breadcrumb in the diag log.
        if let Err(e) = unsafe { audio_client.Start() } {
            let _ = init_tx.send(Err(format!("Start: {e}")));
            unsafe { CoUninitialize() };
            return;
        }

        // Live AAC (see `aac`) for the normalized 16-bit 44.1/48 kHz mono or
        // stereo formats; anything else — an endpoint that refused
        // conversion — keeps raw PCM in the ring, as before.
        let bytes_per_frame = (format.channels as u32) * (format.bits_per_sample as u32) / 8;
        let mut aac = if sink.is_some() {
            None
        } else {
            start_aac(&format, &label, app.as_ref())
        };
        // `start_aac` started MF for this thread when it returned an encoder.
        let mf_started = aac.is_some();
        if let Some((_, silent)) = &aac {
            format.codec = AudioCodec::Aac {
                silent_frame: silent.clone(),
            };
        }
        let mut aac_expected: Option<i64> = None;
        let mut aac_overlap = crate::replay::aac::Overlap::default();

        // We own a started stream from here on; the worker commits to
        // expecting packets from us once it sees this Ok.
        let _ = init_tx.send(Ok(format.clone()));

        // The open stream; `None` while a lost one waits to be reopened. A
        // device's stream is reopened (see `stream_is_dead`); a process
        // capture ends with its process, which the channel mixer handles.
        let recovers = !matches!(source, CaptureSource::Process(_));
        let mut stream = Some((audio_client, capture_client));
        let mut first_err_at: Option<Instant> = None;
        let mut lost_at = Instant::now();
        let mut reopen_attempt: u32 = 0;
        let mut reopen_at = Instant::now();

        let bytes_per_sec = format.sample_rate * bytes_per_frame;
        // Rough cap on stored bytes to bound memory: duration_secs of audio + a little slack.
        let buffer_byte_cap: usize = (bytes_per_sec as usize) * (duration_secs as usize + 1);
        let duration_pts: i64 = duration_secs as i64 * 10_000_000;

        let mut buffer: VecDeque<AudioPacket> = VecDeque::with_capacity(2048);
        let mut current_bytes: usize = 0;
        // One-shot diag gates: a persistently-failing WASAPI call would
        // otherwise spam the 200-entry diag ring at ~200/sec and evict every
        // other entry within a second. Log the first hit so the user has a
        // breadcrumb; further occurrences fall through silently.
        let mut logged_get_size_err = false;
        let mut logged_get_buffer_err = false;
        // QPC-anchored PTS state. WASAPI's `pu64QPCPosition` (returned in
        // 100-ns units) records when the audio device actually captured the
        // frame, not when our 5-ms poll happened to read it out. Anchoring on
        // the first valid sample and adding QPC deltas thereafter removes
        // read-jitter from the PTS clock — important for buffer trim accuracy
        // and (more visibly) for keeping the audio's wall-clock relationship
        // to video consistent across the saved clip.
        //
        // The anchor is `(first_qpc_100ns, first_pts_100ns)`. `first_pts_100ns`
        // is `epoch.elapsed()` at the moment we received the first packet —
        // it's the only PTS we can't get from QPC because we have no QPC
        // sample before the first packet to compute against. All subsequent
        // packets get `first_pts + (packet_qpc - first_qpc)`, which is
        // jitter-free in the absence of WASAPI timestamp errors.
        let mut qpc_anchor: Option<(u64, i64)> = None;
        let mut logged_timestamp_err = false;

        'main: loop {
            // Wall-clock-driven trim. Runs every iteration so an idle WASAPI
            // endpoint can't strand pre-idle packets in the buffer past their
            // retention window. Previously the trim only ran inside the drain
            // loop below — for endpoints whose render path goes dormant (e.g.
            // Sonar virtual outputs when nothing's routing through them,
            // observed delivering a single burst then no packets for hours),
            // the trim never fired and a save would surface audio from the
            // last burst regardless of how long ago it played.
            //
            // Cutoff is `now - duration_pts` of wall-clock time. After a
            // prolonged silence the buffer correctly empties; the save then
            // reports the track as "dropped (no captured packets)" rather
            // than splicing in hours-old audio at the start of the clip.
            {
                let now_pts = epoch.elapsed().as_nanos() as i64 / 100;
                let cutoff_pts = now_pts - duration_pts;
                while let Some(front) = buffer.front() {
                    if front.pts < cutoff_pts || current_bytes > buffer_byte_cap {
                        let removed = buffer.pop_front().unwrap();
                        current_bytes = current_bytes.saturating_sub(removed.data.len());
                    } else {
                        break;
                    }
                }
            }

            // Process commands. The Snapshot reply uses the buffer state
            // produced by the trim above — so a snapshot taken after a long
            // idle window correctly reports zero packets instead of leaking
            // stale audio into the saved clip.
            loop {
                match cmd_rx.try_recv() {
                    Ok(AudioCmd::Stop) => break 'main,
                    Ok(AudioCmd::Snapshot(reply)) => {
                        let snap: Vec<AudioPacket> = buffer.iter().cloned().collect();
                        let _ = reply.send(Ok(snap));
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => break 'main,
                }
            }

            // Drain whatever WASAPI has for us.
            let mut lost: Option<windows::core::Error> = None;
            while let Some((_, capture_client)) = &stream {
                let next_size = match unsafe { capture_client.GetNextPacketSize() } {
                    Ok(n) => {
                        first_err_at = None;
                        n
                    }
                    Err(e) => {
                        if !logged_get_size_err {
                            logged_get_size_err = true;
                            if let Some(a) = &app {
                                crate::diag(
                                    a,
                                    format!(
                                        "[replay] audio: {label}: GetNextPacketSize error (first hit; thread continues polling): {e}"
                                    ),
                                );
                            }
                        }
                        let since = *first_err_at.get_or_insert_with(Instant::now);
                        if recovers
                            && (stream_is_dead(e.code().0 as u32) || since.elapsed() >= LOST_AFTER)
                        {
                            lost = Some(e);
                        }
                        0
                    }
                };
                if next_size == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut frames: u32 = 0;
                let mut flags: u32 = 0;
                let mut device_pos: u64 = 0;
                let mut qpc_pos: u64 = 0;
                let r = unsafe {
                    capture_client.GetBuffer(
                        &mut data_ptr,
                        &mut frames,
                        &mut flags,
                        Some(&mut device_pos),
                        Some(&mut qpc_pos),
                    )
                };
                if let Err(e) = r {
                    if !logged_get_buffer_err {
                        logged_get_buffer_err = true;
                        if let Some(a) = &app {
                            crate::diag(
                                a,
                                format!(
                                    "[replay] audio: {label}: GetBuffer error (first hit; capture will skip packets until WASAPI recovers): {e}"
                                ),
                            );
                        }
                    }
                    if recovers && stream_is_dead(e.code().0 as u32) {
                        lost = Some(e);
                    }
                    break;
                }

                let byte_len = (frames as usize) * (bytes_per_frame as usize);
                let read_time_pts = epoch.elapsed().as_nanos() as i64 / 100;

                // Compute PTS from QPC unless WASAPI flagged the timestamp as
                // unreliable. On `TIMESTAMP_ERROR` or `DATA_DISCONTINUITY` we
                // fall back to read-time and reset the anchor so the next
                // valid sample re-establishes it without inheriting drift.
                let timestamp_unreliable = (flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32)
                    != 0
                    || (flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32) != 0;
                let pts = if timestamp_unreliable {
                    if !logged_timestamp_err {
                        logged_timestamp_err = true;
                        if let Some(a) = &app {
                            crate::diag(
                                a,
                                format!(
                                    "[replay] audio: {label}: WASAPI flagged QPC timestamp unreliable (first hit; falling back to read-time PTS until QPC clears)"
                                ),
                            );
                        }
                    }
                    qpc_anchor = None;
                    read_time_pts
                } else {
                    match qpc_anchor {
                        None => {
                            qpc_anchor = Some((qpc_pos, read_time_pts));
                            read_time_pts
                        }
                        Some((anchor_qpc, anchor_pts)) => {
                            // QPC is monotonic and already in 100-ns units, so
                            // `qpc_pos - anchor_qpc` is the exact time delta
                            // since the anchor sample. Wrap as i64 for the PTS
                            // arithmetic; the underlying counter is plenty
                            // wide that u64 → i64 won't overflow in any realistic
                            // session lifetime.
                            anchor_pts + (qpc_pos as i64 - anchor_qpc as i64)
                        }
                    }
                };

                let payload: Arc<[u8]> = if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                    // Hardware silence — emit zeros so PTS continuity holds.
                    vec![0u8; byte_len].into()
                } else {
                    unsafe {
                        std::slice::from_raw_parts(data_ptr, byte_len)
                            .to_vec()
                            .into()
                    }
                };

                let _ = unsafe { capture_client.ReleaseBuffer(frames) };

                if let Some(sink) = &sink {
                    // Sink mode: the channel mixer owns ring + encoding. Its
                    // receiver gone means the channel stopped.
                    if sink
                        .send(super::PcmChunk {
                            pts,
                            data: payload.to_vec(),
                        })
                        .is_err()
                    {
                        break 'main;
                    }
                    continue;
                }
                if let Some((enc, _)) = aac.as_mut() {
                    match feed_aac(
                        enc,
                        &mut aac_expected,
                        &mut aac_overlap,
                        &payload,
                        pts,
                        if timestamp_unreliable {
                            crate::replay::aac::Stamp::ReadTime
                        } else {
                            crate::replay::aac::Stamp::Device
                        },
                        bytes_per_frame,
                        duration_secs,
                    ) {
                        Ok(encoded) => {
                            for (data, pts) in encoded {
                                current_bytes += data.len();
                                buffer.push_back(AudioPacket {
                                    data: data.into(),
                                    pts,
                                });
                            }
                        }
                        Err(e) => {
                            // Encoder broke mid-stream. Falling back to PCM
                            // would mix codecs in one ring, so this track
                            // stops recording — loudly.
                            if let Some(a) = &app {
                                crate::diag(
                                    a,
                                    format!("[replay] audio: {label}: AAC encode failed, track stops recording: {e}"),
                                );
                            }
                            break 'main;
                        }
                    }
                    continue;
                }
                current_bytes += payload.len();
                buffer.push_back(AudioPacket { data: payload, pts });
                // Trim moved to the wall-clock-driven block at the top of
                // 'main so it runs even when WASAPI delivers no packets for
                // long stretches. The byte-cap defense is part of that same
                // outer trim — at a 5 ms outer-loop cadence it reacts to a
                // burst within one tick, plenty fast for the cap to bound
                // RAM during a flood.
            }

            if let Some(e) = lost {
                if let Some((client, _)) = stream.take() {
                    let _ = unsafe { client.Stop() };
                }
                lost_at = Instant::now();
                reopen_attempt = 0;
                reopen_at = lost_at + reopen_backoff(0);
                first_err_at = None;
                if let Some(a) = &app {
                    crate::diag(
                        a,
                        format!("[replay] audio: {label}: stream lost ({e}) — reopening; the gap records as silence"),
                    );
                }
            }
            if stream.is_none() && Instant::now() >= reopen_at {
                match reopen(&source, &format) {
                    Ok(s) => {
                        stream = Some(s);
                        // A fresh stream's QPC positions start a new anchor;
                        // the encoder pads the gap (see `feed_aac`).
                        qpc_anchor = None;
                        logged_get_size_err = false;
                        logged_get_buffer_err = false;
                        if let Some(a) = &app {
                            crate::diag(
                                a,
                                format!(
                                    "[replay] audio: {label}: reopened after {:.1}s",
                                    lost_at.elapsed().as_secs_f64()
                                ),
                            );
                        }
                    }
                    Err(e) => {
                        if reopen_attempt == 0 {
                            if let Some(a) = &app {
                                crate::diag(
                                    a,
                                    format!("[replay] audio: {label}: reopen failed ({e}) — retrying until it's back"),
                                );
                            }
                        }
                        reopen_attempt += 1;
                        reopen_at = Instant::now() + reopen_backoff(reopen_attempt);
                    }
                }
            }

            thread::sleep(Duration::from_millis(5));
        }

        drop(aac);
        if mf_started {
            crate::replay::encoder::windows_impl::mf_shutdown();
        }
        if let Some((client, capture)) = stream.take() {
            let _ = unsafe { client.Stop() };
            drop(capture);
            drop(client);
        }
        unsafe { CoUninitialize() };
    }

    fn init_source(
        source: &CaptureSource,
    ) -> Result<(IAudioClient, IAudioCaptureClient, AudioFormat), String> {
        match source {
            CaptureSource::Device(id) => init_capture(id.clone(), EndpointKind::Render),
            CaptureSource::InputDevice(id) => init_capture(id.clone(), EndpointKind::Capture),
            CaptureSource::Process(pid) => init_process_capture(*pid),
        }
    }

    /// Open `source` again after its stream was lost — in `format`, the one
    /// the ring and encoder hold, or not at all — and start it.
    fn reopen(
        source: &CaptureSource,
        format: &AudioFormat,
    ) -> Result<(IAudioClient, IAudioCaptureClient), String> {
        let (client, capture, got) = init_source(source)?;
        if !same_pcm(&got, format) {
            return Err(format!(
                "came back as {} Hz {} ch {}-bit, not {} Hz {} ch {}-bit",
                got.sample_rate,
                got.channels,
                got.bits_per_sample,
                format.sample_rate,
                format.channels,
                format.bits_per_sample
            ));
        }
        unsafe { client.Start() }.map_err(|e| format!("Start: {e}"))?;
        Ok((client, capture))
    }

    fn init_capture(
        device_id: Option<String>,
        kind: EndpointKind,
    ) -> Result<(IAudioClient, IAudioCaptureClient, AudioFormat), String> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("device enumerator: {e}"))?;

            // Render endpoints are opened in loopback mode (we capture what
            // they're playing). Capture endpoints (microphones, line-in) are
            // opened as ordinary capture clients with no loopback flag —
            // the loopback flag on a capture endpoint returns silence.
            let (default_flow, stream_flags) = match kind {
                EndpointKind::Render => (eRender, AUDCLNT_STREAMFLAGS_LOOPBACK),
                EndpointKind::Capture => (eCapture, 0),
            };

            let device: IMMDevice = match device_id {
                Some(id) => {
                    let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
                    enumerator
                        .GetDevice(PCWSTR(wide.as_ptr()))
                        .map_err(|e| format!("get device by id: {e}"))?
                }
                None => enumerator
                    .GetDefaultAudioEndpoint(default_flow, eConsole)
                    .map_err(|e| format!("default endpoint: {e}"))?,
            };

            // Preferred: the audio engine converts to `CAPTURE_FORMAT`
            // (AUTOCONVERTPCM inserts a resampler + channel matrixer), so
            // every track arrives as 48 kHz stereo 16-bit regardless of the
            // endpoint's mix format. Loopback requires SHARED mode; buffer
            // ~200 ms.
            let activate = || -> Result<IAudioClient, String> {
                device
                    .Activate(CLSCTX_ALL, None)
                    .map_err(|e| format!("activate audio client: {e}"))
            };
            let audio_client = activate()?;
            let wanted = capture_wave_format();
            let converted = audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                stream_flags
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                2_000_000,
                0,
                &wanted,
                None,
            );
            let (audio_client, format) = match converted {
                Ok(()) => (audio_client, CAPTURE_FORMAT),
                // Endpoint refused the conversion: its own mix format, as
                // before. A fresh client — a failed Initialize isn't
                // guaranteed to leave the old one reusable.
                Err(_) => {
                    let audio_client = activate()?;
                    let mix_format_ptr = audio_client
                        .GetMixFormat()
                        .map_err(|e| format!("get mix format: {e}"))?;
                    let format = parse_wave_format(mix_format_ptr);
                    audio_client
                        .Initialize(
                            AUDCLNT_SHAREMODE_SHARED,
                            stream_flags,
                            2_000_000,
                            0,
                            mix_format_ptr,
                            None,
                        )
                        .map_err(|e| format!("init audio client: {e}"))?;
                    (audio_client, format)
                }
            };

            // CoTaskMemFree per WASAPI contract — but the WAVEFORMATEX is now
            // owned by the client which copied it, so we can free our copy.
            // In practice many examples leak this; for a long-running thread
            // it's a one-shot allocation so impact is negligible.

            let capture_client: IAudioCaptureClient = audio_client
                .GetService()
                .map_err(|e| format!("get capture client: {e}"))?;

            Ok((audio_client, capture_client, format))
        }
    }

    /// Live AAC encoder (plus its silent frame) for a capture in `format`,
    /// or `None` to keep raw PCM. Initializes MF for this thread on success.
    fn start_aac(
        format: &AudioFormat,
        label: &str,
        app: Option<&tauri::AppHandle>,
    ) -> Option<(crate::replay::aac::AacEncoder, Arc<[u8]>)> {
        use crate::replay::aac::AacEncoder;
        let encodable = !format.is_float
            && format.bits_per_sample == 16
            && matches!(format.sample_rate, 44_100 | 48_000)
            && matches!(format.channels, 1 | 2);
        if !encodable {
            return None;
        }
        use crate::replay::encoder::windows_impl::{mf_shutdown, mf_startup};
        let made = mf_startup()
            .map_err(|e| format!("MFStartup: {e}"))
            .and_then(|()| {
                let encoders =
                    AacEncoder::new(format.sample_rate, format.channels).and_then(|enc| {
                        let silent = AacEncoder::silent_frame(format.sample_rate, format.channels)?;
                        Ok((enc, Arc::from(silent.into_boxed_slice())))
                    });
                if encoders.is_err() {
                    mf_shutdown(); // balance the startup above
                }
                encoders
            });
        match made {
            Ok(t) => Some(t),
            Err(e) => {
                if let Some(a) = app {
                    crate::diag(
                        a,
                        format!("[replay] audio: {label}: AAC encoder unavailable ({e}) — keeping raw PCM"),
                    );
                }
                None
            }
        }
    }

    /// Feed one captured PCM packet into the live encoder on its gapless
    /// timeline (see `aac::plan_feed`): pads gaps with silence, leaves out
    /// what a fast device clock delivered beyond the time that passed,
    /// restarts the encoder after a gap longer than the buffer. Returns
    /// encoded frames.
    #[allow(clippy::too_many_arguments)]
    fn feed_aac(
        enc: &mut crate::replay::aac::AacEncoder,
        expected: &mut Option<i64>,
        overlap: &mut crate::replay::aac::Overlap,
        mut pcm: &[u8],
        pts: i64,
        stamp: crate::replay::aac::Stamp,
        bytes_per_frame: u32,
        duration_secs: u32,
    ) -> Result<Vec<(Vec<u8>, i64)>, String> {
        use crate::replay::aac::{plan_feed, AacEncoder, FeedPlan};
        let rate = enc.sample_rate();
        let per_frame = bytes_per_frame.max(1) as usize;
        let mut out = Vec::new();
        let plan = plan_feed(*expected, pts, rate, duration_secs, stamp);
        let mut at = match overlap.settle(plan, pts) {
            FeedPlan::Start => pts,
            FeedPlan::Continuous => expected.unwrap_or(pts),
            FeedPlan::Drop(frames) => {
                let skip = (frames as usize).min(pcm.len() / per_frame);
                pcm = &pcm[skip * per_frame..];
                if pcm.is_empty() {
                    // The whole packet is surplus. The timeline stays where
                    // it is, so the next packet is that much closer to it.
                    return Ok(out);
                }
                expected.unwrap_or(pts)
            }
            FeedPlan::Pad(frames) => {
                let mut at = expected.unwrap_or(pts);
                let mut left = frames as usize;
                let chunk = vec![0u8; 4_800 * per_frame];
                while left > 0 {
                    let n = left.min(4_800);
                    out.extend(enc.encode(&chunk[..n * per_frame], at)?);
                    at += n as i64 * 10_000_000 / rate as i64;
                    left -= n;
                }
                at
            }
            FeedPlan::Restart => {
                // Fresh encoder: the old timeline is outside the buffer (or
                // time went backwards); its frames age out of the ring, and
                // the save fills the discontinuity with silence.
                *enc = AacEncoder::new(rate, enc.channels())?;
                pts
            }
        };
        out.extend(enc.encode(pcm, at)?);
        at += (pcm.len() / per_frame) as i64 * 10_000_000 / rate as i64;
        *expected = Some(at);
        Ok(out)
    }

    /// What every capture asks WASAPI for: 48 kHz stereo 16-bit PCM.
    ///
    /// Sonar's virtual outputs run at 96 kHz 7.1 float — 3 MB/s per track
    /// held in the replay ring, vs 192 KB/s here — and saved replays fold to
    /// stereo anyway (exports did already; the user chose stereo for saves
    /// on 2026-12-06). It's also exactly what Media Foundation's AAC encoder
    /// accepts.
    pub(crate) const CAPTURE_FORMAT: AudioFormat = AudioFormat {
        sample_rate: 48_000,
        channels: 2,
        bits_per_sample: 16,
        is_float: false,
        codec: AudioCodec::Pcm,
    };

    pub(crate) fn capture_wave_format() -> WAVEFORMATEX {
        let f = CAPTURE_FORMAT;
        let block_align = f.channels * f.bits_per_sample / 8;
        WAVEFORMATEX {
            wFormatTag: 1, // WAVE_FORMAT_PCM
            nChannels: f.channels,
            nSamplesPerSec: f.sample_rate,
            nAvgBytesPerSec: f.sample_rate * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: f.bits_per_sample,
            cbSize: 0,
        }
    }

    /// Decode a WAVEFORMATEX (or extensible) pointer into our flat format struct.
    unsafe fn parse_wave_format(ptr: *const WAVEFORMATEX) -> AudioFormat {
        let base = *ptr;
        let mut is_float = base.wFormatTag == WAVE_FORMAT_IEEE_FLOAT;

        if base.wFormatTag == WAVE_FORMAT_EXTENSIBLE {
            // WAVEFORMATEX is the prefix of WAVEFORMATEXTENSIBLE.
            let ext = ptr as *const WAVEFORMATEXTENSIBLE;
            let subformat = (*ext).SubFormat;
            if subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
                is_float = true;
            }
        }

        AudioFormat {
            sample_rate: base.nSamplesPerSec,
            channels: base.nChannels,
            bits_per_sample: base.wBitsPerSample,
            is_float,
            codec: AudioCodec::Pcm,
        }
    }

    // ---------- Process Loopback (Phase 3.3, Win11 22H2+) ----------
    //
    // Real activation lives in `super::process_loopback` so the unsafe COM
    // vtable + refcount stays isolated. On Win10 / activation failure the
    // returned Err lets the worker fall back to system loopback so audio
    // still records.
    fn init_process_capture(
        pid: u32,
    ) -> Result<(IAudioClient, IAudioCaptureClient, AudioFormat), String> {
        super::super::process_loopback::init_process_capture(pid)
    }
}
