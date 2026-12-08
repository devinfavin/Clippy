//! Sonar-style audio channels: "Chat", "Media", "Aux" … each recording the
//! apps assigned to it as one track, with no virtual audio driver.
//!
//! A channel thread watches for running instances of its assigned apps
//! (every 2 s), runs a process-loopback capture at the root of each one's
//! process tree in sink mode, sums them on a [`MixBus`] and encodes the mix
//! to AAC into its own ring — the same shape a device capture's ring has, so
//! saves treat a channel like any other AAC track. Apps that aren't running
//! or aren't playing contribute silence; a channel with nothing audible in
//! its ring is left out of the save.
//!
//! Channels don't depend on the game being captured, so one set is shared by
//! every game worker (kept in `ReplayState`) rather than duplicated per game.
//! A channel keeps its own clock; [`ChannelCapture::snapshot`] rebases onto
//! the asking worker's epoch. Reassigning apps takes effect live (like
//! dragging an app between Sonar channels) without losing the channel's ring.
//!
//! The Game channel is the exception: each game worker runs its own
//! ([`ChannelCapture::start_game`]) because its track belongs to that game —
//! the game's process tree, pinned, plus the apps routed to Game.
//!
//! Windows-only: process loopback is Windows 11 22H2+.

#![cfg(windows)]

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::mpsc::{self, SyncSender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::aac::AacEncoder;
use super::audio::{AudioCaptureHandle, AudioCodec, AudioFormat, AudioPacket, PcmChunk};
use super::mixbus::{pcm16, MixBus};
use super::threads;
use super::{ChannelSpec, GAME_CHANNEL};

/// Mixed audio is released this far behind real time, so packets from a
/// slower source still land in place.
const MIX_LATENCY: i64 = 1_500_000; // 150 ms
const RESCAN: Duration = Duration::from_secs(2);
const RATE: u32 = 48_000;
const CHANNELS: u16 = 2;
/// Peak below which a mixed block counts as silence (≈ −66 dBFS) — above
/// dither, below anything a person would hear.
const SIGNAL_FLOOR: u16 = 16;

enum ChannelCmd {
    Snapshot(SyncSender<Vec<AudioPacket>>),
    SetExes(Vec<String>),
    Stop,
}

/// What a channel records besides the apps routed to it.
struct Extras {
    /// A process captured for the channel's whole life (the game).
    pinned: Option<u32>,
    /// Apps recorded no matter how routing changes (monitor mode's games).
    base_exes: Vec<String>,
    /// Hand back an empty snapshot when nothing audible was recorded.
    drop_silent: bool,
}

pub struct ChannelCapture {
    name: String,
    format: AudioFormat,
    epoch: Instant,
    cmd_tx: SyncSender<ChannelCmd>,
    join: Option<thread::JoinHandle<()>>,
}

impl ChannelCapture {
    /// An app channel ("Chat", "Media", …).
    pub fn start(
        spec: ChannelSpec,
        duration_secs: u32,
        app: Option<tauri::AppHandle>,
    ) -> Result<Self, String> {
        let extras = Extras {
            pinned: None,
            base_exes: Vec::new(),
            drop_silent: true,
        };
        Self::spawn(spec, extras, duration_secs, app)
    }

    /// A game worker's Game track: `pinned` (the game's process, captured
    /// from the start — failing to attach it fails the call), the apps in
    /// `base_exes`, and `exes` routed to Game. With a pinned game the track
    /// is kept even when silent, as a game track always was.
    pub fn start_game(
        name: String,
        pinned: Option<u32>,
        base_exes: Vec<String>,
        exes: Vec<String>,
        duration_secs: u32,
        app: Option<tauri::AppHandle>,
    ) -> Result<Self, String> {
        let extras = Extras {
            pinned,
            base_exes,
            drop_silent: pinned.is_none(),
        };
        Self::spawn(ChannelSpec { name, exes }, extras, duration_secs, app)
    }

    fn spawn(
        spec: ChannelSpec,
        extras: Extras,
        duration_secs: u32,
        app: Option<tauri::AppHandle>,
    ) -> Result<Self, String> {
        let epoch = Instant::now();
        let (cmd_tx, cmd_rx) = mpsc::sync_channel(8);
        let (init_tx, init_rx) = mpsc::sync_channel(1);
        let name = spec.name.clone();
        let join = thread::Builder::new()
            .name(format!("clippy-channel-{}", spec.name))
            .spawn(move || run_channel(spec, extras, epoch, duration_secs, app, cmd_rx, init_tx))
            .map_err(|e| format!("spawn channel thread: {e}"))?;
        let format = threads::reply_within(&init_rx, threads::INIT_LIMIT, "channel init")??;
        Ok(Self {
            name,
            format,
            epoch,
            cmd_tx,
            join: Some(join),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn format(&self) -> &AudioFormat {
        &self.format
    }

    /// Reassign the channel's apps; the ring keeps what's been recorded.
    pub fn set_exes(&self, exes: Vec<String>) {
        let _ = threads::offer(&self.cmd_tx, ChannelCmd::SetExes(exes));
    }

    /// The channel's ring — AAC frames for the last `duration_secs` — with
    /// PTS rebased onto `epoch` (the asking worker's clock). An app channel
    /// comes back empty when nothing audible was recorded in that span.
    pub fn snapshot(&self, epoch: Instant) -> Result<Vec<AudioPacket>, String> {
        let (tx, rx) = mpsc::sync_channel(1);
        threads::offer(&self.cmd_tx, ChannelCmd::Snapshot(tx))
            .map_err(|why| format!("channel is {why}"))?;
        let mut packets = threads::reply_within(&rx, threads::TRACK_REPLY_LIMIT, "channel")?;
        let shift = rebase_100ns(self.epoch, epoch);
        for p in &mut packets {
            p.pts += shift;
        }
        Ok(packets)
    }
}

/// What to add to a PTS on `from`'s clock to put it on `to`'s (100 ns).
pub(super) fn rebase_100ns(from: Instant, to: Instant) -> i64 {
    if from >= to {
        (from - to).as_nanos() as i64 / 100
    } else {
        -((to - from).as_nanos() as i64 / 100)
    }
}

impl Drop for ChannelCapture {
    fn drop(&mut self) {
        let _ = threads::offer(&self.cmd_tx, ChannelCmd::Stop);
        if let Some(j) = self.join.take() {
            threads::join_within(j, threads::STOP_LIMIT, "app channel thread");
        }
    }
}

/// The running channels of a replay session.
pub struct ChannelSet {
    duration_secs: u32,
    app: Option<tauri::AppHandle>,
    running: Vec<Arc<ChannelCapture>>,
}

impl ChannelSet {
    pub fn start(specs: &[ChannelSpec], duration_secs: u32, app: Option<tauri::AppHandle>) -> Self {
        let mut set = Self {
            duration_secs,
            app,
            running: Vec::new(),
        };
        set.apply(specs);
        set
    }

    /// Bring the running channels in line with `specs`: reassign apps on
    /// channels that stay, start new ones, stop ones that were removed or
    /// have no apps left. Game is left to the workers.
    pub fn apply(&mut self, specs: &[ChannelSpec]) {
        let wanted: Vec<&ChannelSpec> = specs
            .iter()
            .filter(|s| !s.exes.is_empty() && s.name != GAME_CHANNEL)
            .collect();
        self.running
            .retain(|c| wanted.iter().any(|s| s.name == c.name()));
        for spec in wanted {
            match self.running.iter().find(|c| c.name() == spec.name) {
                Some(c) => c.set_exes(spec.exes.clone()),
                None => {
                    match ChannelCapture::start(spec.clone(), self.duration_secs, self.app.clone())
                    {
                        Ok(c) => self.running.push(Arc::new(c)),
                        Err(e) => {
                            if let Some(a) = &self.app {
                                crate::diag(
                                    a,
                                    format!(
                                        "[replay] channel \"{}\" failed to start: {e}",
                                        spec.name
                                    ),
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// The running channels, for a save snapshot to read without holding
    /// the set's lock.
    pub fn captures(&self) -> Vec<Arc<ChannelCapture>> {
        self.running.clone()
    }
}

fn run_channel(
    spec: ChannelSpec,
    extras: Extras,
    epoch: Instant,
    duration_secs: u32,
    app: Option<tauri::AppHandle>,
    cmd_rx: mpsc::Receiver<ChannelCmd>,
    init_tx: SyncSender<Result<AudioFormat, String>>,
) {
    use super::encoder::windows_impl::{mf_shutdown, mf_startup};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};

    let diag = |msg: String| {
        if let Some(a) = &app {
            crate::diag(a, format!("[replay] channel \"{}\": {msg}", spec.name));
        }
    };
    let co = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let setup = mf_startup()
        .map_err(|e| format!("MFStartup: {e}"))
        .and_then(|()| {
            let enc = AacEncoder::new(RATE, CHANNELS)?;
            let silent = AacEncoder::silent_frame(RATE, CHANNELS)?;
            Ok((enc, silent))
        });
    let (pcm_tx, pcm_rx) = mpsc::channel::<PcmChunk>();
    let mut sources: HashMap<u32, AudioCaptureHandle> = HashMap::new();
    let setup = setup.and_then(|(enc, silent)| {
        if let Some(pid) = extras.pinned {
            let h =
                AudioCaptureHandle::start_process_sink(pid, epoch, app.clone(), pcm_tx.clone())?;
            let f = h.format();
            if (f.sample_rate, f.channels, f.bits_per_sample) != (RATE, CHANNELS, 16) {
                return Err(format!(
                    "game pid {pid} delivers {} Hz {} ch, the mix needs 48 kHz stereo",
                    f.sample_rate, f.channels
                ));
            }
            sources.insert(pid, h);
        }
        Ok((enc, silent))
    });
    let (mut enc, silent) = match setup {
        Ok(t) => t,
        Err(e) => {
            let _ = init_tx.send(Err(e));
            drop(sources);
            mf_shutdown();
            if co.is_ok() {
                unsafe { CoUninitialize() };
            }
            return;
        }
    };
    let _ = init_tx.send(Ok(AudioFormat {
        sample_rate: RATE,
        channels: CHANNELS,
        bits_per_sample: 16,
        is_float: false,
        codec: AudioCodec::Aac {
            silent_frame: Arc::from(silent.into_boxed_slice()),
        },
    }));

    let base: HashSet<String> = extras.base_exes.iter().map(|e| e.to_lowercase()).collect();
    let with_base = |v: &[String]| -> HashSet<String> {
        v.iter()
            .map(|e| e.to_lowercase())
            .chain(base.iter().cloned())
            .collect()
    };
    let mut exes = with_base(&spec.exes);
    let mut refused: HashSet<u32> = HashSet::new();
    let mut bus = MixBus::new(RATE, CHANNELS);
    let mut ring: VecDeque<AudioPacket> = VecDeque::new();
    // PTS just past the last audible mixed block.
    let mut last_signal: Option<i64> = None;
    let duration_pts = duration_secs as i64 * 10_000_000;
    let mut last_scan: Option<Instant> = None;
    let now_pts = || epoch.elapsed().as_nanos() as i64 / 100;

    'main: loop {
        // Commands.
        loop {
            match cmd_rx.try_recv() {
                Ok(ChannelCmd::Snapshot(reply)) => {
                    let audible = match (last_signal, ring.front()) {
                        (Some(s), Some(first)) => s > first.pts,
                        _ => false,
                    };
                    let packets = if audible || !extras.drop_silent {
                        ring.iter().cloned().collect()
                    } else {
                        Vec::new()
                    };
                    let _ = reply.send(packets);
                }
                Ok(ChannelCmd::SetExes(v)) => {
                    exes = with_base(&v);
                    refused.clear();
                    last_scan = None;
                }
                Ok(ChannelCmd::Stop) | Err(mpsc::TryRecvError::Disconnected) => break 'main,
                Err(mpsc::TryRecvError::Empty) => break,
            }
        }

        // Follow the assigned apps as they start and exit.
        if last_scan.is_none_or(|t| t.elapsed() >= RESCAN) {
            last_scan = Some(Instant::now());
            let procs = super::procs::list_processes();
            let mut roots = super::procs::tree_roots(&procs, &exes);
            if let Some(game) = extras.pinned {
                let parent_of: HashMap<u32, u32> =
                    procs.iter().map(|p| (p.pid, p.parent)).collect();
                roots = super::procs::outside_tree_of(roots, game, &parent_of);
            }
            let live: HashSet<u32> = roots
                .iter()
                .map(|(pid, _)| *pid)
                .chain(extras.pinned)
                .collect();
            sources.retain(|pid, _| {
                let keep = live.contains(pid);
                if !keep {
                    diag(format!("stopped capturing pid {pid}"));
                }
                keep
            });
            refused.retain(|pid| live.contains(pid));
            for (pid, exe) in roots {
                if sources.contains_key(&pid) || refused.contains(&pid) {
                    continue;
                }
                match AudioCaptureHandle::start_process_sink(
                    pid,
                    epoch,
                    app.clone(),
                    pcm_tx.clone(),
                ) {
                    Ok(h) => {
                        let f = h.format();
                        if (f.sample_rate, f.channels, f.bits_per_sample) == (RATE, CHANNELS, 16) {
                            diag(format!("capturing {exe} (pid {pid})"));
                            sources.insert(pid, h);
                        } else {
                            // Can't mix without resampling; the 48 kHz request
                            // was refused for this process.
                            diag(format!(
                                "{exe} (pid {pid}) delivers {} Hz {} ch — skipped",
                                f.sample_rate, f.channels
                            ));
                            refused.insert(pid);
                        }
                    }
                    Err(e) => {
                        diag(format!("{exe} (pid {pid}) capture failed: {e}"));
                        refused.insert(pid);
                    }
                }
            }
        }

        // Mix what arrived and encode everything old enough to be final.
        while let Ok(chunk) = pcm_rx.try_recv() {
            bus.add(chunk.pts, &pcm16(&chunk.data));
        }
        if let Some((pts, block)) = bus.drain_until(now_pts() - MIX_LATENCY) {
            if block.iter().any(|s| s.unsigned_abs() > SIGNAL_FLOOR) {
                let frames = (block.len() / CHANNELS as usize) as i64;
                last_signal = Some(pts + frames * 10_000_000 / RATE as i64);
            }
            let bytes: Vec<u8> = block.iter().flat_map(|s| s.to_le_bytes()).collect();
            match enc.encode(&bytes, pts) {
                Ok(frames) => ring.extend(frames.into_iter().map(|(data, pts)| AudioPacket {
                    data: data.into(),
                    pts,
                })),
                Err(e) => {
                    diag(format!("AAC encode failed, channel stops recording: {e}"));
                    break 'main;
                }
            }
        }
        let cutoff = now_pts() - duration_pts;
        while ring.front().is_some_and(|p| p.pts < cutoff) {
            ring.pop_front();
        }

        thread::sleep(Duration::from_millis(10));
    }

    drop(sources);
    drop(enc);
    mf_shutdown();
    if co.is_ok() {
        unsafe { CoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebase_moves_pts_between_clocks() {
        let a = Instant::now();
        let b = a + Duration::from_millis(250);
        // A channel started at `a`, a worker at `b`: channel PTS 1 s is
        // worker PTS 0.75 s, and vice versa.
        assert_eq!(rebase_100ns(a, b), -2_500_000);
        assert_eq!(rebase_100ns(b, a), 2_500_000);
        assert_eq!(rebase_100ns(a, a), 0);
    }
}
