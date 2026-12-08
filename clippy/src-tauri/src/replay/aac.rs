//! AAC-LC encoding for replay audio, done live in each capture thread.
//!
//! The replay ring used to hold raw PCM (192 KB/s per track at 48 kHz
//! stereo 16-bit, far more before captures were normalized) and every save
//! re-encoded every track to AAC through ffmpeg. Encoding as packets arrive
//! keeps ~24 KB/s per track in the ring and makes saving a copy.
//!
//! Uses Media Foundation's AAC encoder MFT (part of every Windows install
//! that can run the video side). Input is 16-bit PCM at 44.1 or 48 kHz,
//! mono or stereo — exactly what captures deliver since they're normalized
//! (see `audio::CAPTURE_FORMAT`). Output is raw AAC-LC, one 1024-sample
//! frame per packet, stamped by MF on the input timeline.

/// MPEG-4 AudioSpecificConfig for AAC-LC (ISO 14496-3 §1.6.2.1): what an
/// MP4 `esds` box carries and what ADTS headers are derived from.
pub fn audio_specific_config(sample_rate: u32, channels: u16) -> Option<[u8; 2]> {
    let freq_index = sampling_frequency_index(sample_rate)?;
    let object_type: u16 = 2; // AAC LC
    let v = (object_type << 11) | ((freq_index as u16) << 7) | ((channels & 0xF) << 3);
    Some(v.to_be_bytes())
}

fn sampling_frequency_index(rate: u32) -> Option<u8> {
    const RATES: [u32; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    RATES.iter().position(|&r| r == rate).map(|i| i as u8)
}

/// 7-byte ADTS header (no CRC) for one raw AAC-LC frame of `payload_len`
/// bytes — how ffmpeg reads a raw AAC track from a file.
pub fn adts_header(sample_rate: u32, channels: u16, payload_len: usize) -> Option<[u8; 7]> {
    let freq = sampling_frequency_index(sample_rate)? as u64;
    let len = (payload_len + 7) as u64;
    if len > 0x1FFF {
        return None;
    }
    let profile = 1u64; // AAC LC (object type - 1)
    let ch = channels as u64 & 0x7;
    // syncword 12 | id 1 | layer 2 | protection_absent 1 | profile 2 |
    // freq 4 | private 1 | channel 3 | orig 1 | home 1 | copyright id 1 |
    // copyright start 1 | frame length 13 | buffer fullness 11 | raw blocks 2
    let bits: u64 = (0xFFF << 44)
        | (1 << 40) // protection_absent
        | (profile << 38)
        | (freq << 34)
        | (ch << 30)
        | (len << 13)
        | (0x7FF << 2);
    let b = bits.to_be_bytes();
    Some([b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// Samples per AAC-LC frame.
pub const FRAME_SAMPLES: i64 = 1024;

/// Duration of one AAC frame in 100 ns units.
pub fn frame_duration(sample_rate: u32) -> i64 {
    FRAME_SAMPLES * 10_000_000 / sample_rate as i64
}

/// What a capture thread should do with an incoming PCM packet, given where
/// the encoder's continuous timeline expects the next sample (`expected`,
/// 100 ns; `None` before the first packet).
///
/// The encoder is fed a gapless stream so AAC frame k always plays at
/// `start + k·1024 samples`. Loopback endpoints deliver nothing while nothing
/// renders to them, so real gaps happen — and concatenating across them (as
/// raw PCM saves did) slid everything after the gap earlier in the clip.
#[derive(Debug, PartialEq, Eq)]
pub enum FeedPlan {
    /// First packet: start the timeline here.
    Start,
    /// Within jitter of the expected time: feed as-is.
    Continuous,
    /// A gap: feed this many frames of silence first.
    Pad(u64),
    /// An overlap: the packet starts this many frames before the timeline
    /// says the last one ended. Leave them out, once `Overlap` agrees the
    /// overlap is there to stay.
    Drop(u64),
    /// Too far out (a gap longer than the whole buffer, or time ran
    /// backwards): restart the timeline at this packet.
    Restart,
}

/// Where a packet's timestamp came from.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Stamp {
    /// The device's own capture time for the packet's first sample.
    Device,
    /// When the capture thread read the packet: the fallback while WASAPI
    /// flags its timestamps as unreliable. Packets read in a burst all carry
    /// about the same time, so these overlap without any audio being surplus.
    ReadTime,
}

/// Jitter tolerated before a gap counts (read-time PTS fallback can wobble
/// by a poll interval or two).
const FEED_TOLERANCE: i64 = 200_000; // 20 ms

/// A jump back further than this is a clock reset, not an overlap.
const RESET_BACK: i64 = 5_000_000; // 500 ms

pub fn plan_feed(
    expected: Option<i64>,
    pts: i64,
    sample_rate: u32,
    max_pad_secs: u32,
    stamp: Stamp,
) -> FeedPlan {
    let Some(expected) = expected else {
        return FeedPlan::Start;
    };
    let gap = pts - expected;
    if gap.abs() <= FEED_TOLERANCE {
        return FeedPlan::Continuous;
    }
    if gap < 0 {
        if gap < -RESET_BACK {
            return FeedPlan::Restart;
        }
        // A device whose clock runs fast against the PC's hands over more
        // samples than the time that passed. Fed as-is they pushed the
        // timeline ahead of the capture clock, and so the track later against
        // the video, until the 500 ms reset: the mirror of the slow clock
        // that `Pad` tops up. Read-time stamps overlap for no such reason.
        // One overlapping packet proves nothing either way: see `Overlap`.
        return match stamp {
            Stamp::Device => {
                FeedPlan::Drop((-gap as i128 * sample_rate as i128 / 10_000_000) as u64)
            }
            Stamp::ReadTime => FeedPlan::Continuous,
        };
    }
    if gap > max_pad_secs as i64 * 10_000_000 {
        return FeedPlan::Restart;
    }
    FeedPlan::Pad((gap as i128 * sample_rate as i128 / 10_000_000) as u64)
}

/// How long packets must keep overlapping before any audio is left out.
const OVERLAP_HOLD: i64 = 10_000_000; // 1 s

/// Holds `FeedPlan::Drop` back until the overlap has lasted `OVERLAP_HOLD`.
///
/// A clock running fast overlaps on every packet from then on. Timestamp
/// jitter overlaps on a few: a virtual microphone measured on the dev
/// machine swung 20 ms on single packets with no drift at all, and acting on
/// those would cut audio that belongs in the track. So the run has to be
/// unbroken, and what is dropped is the smallest overlap seen during it.
#[derive(Debug, Default)]
pub struct Overlap {
    /// PTS of the first packet of the current run, and the least overlap
    /// (frames) seen in it.
    run: Option<(i64, u64)>,
}

impl Overlap {
    /// Pass every packet's plan through here, in order.
    pub fn settle(&mut self, plan: FeedPlan, pts: i64) -> FeedPlan {
        let FeedPlan::Drop(frames) = plan else {
            self.run = None;
            return plan;
        };
        let (since, least) = match self.run {
            Some((since, least)) => (since, least.min(frames)),
            None => (pts, frames),
        };
        if pts - since >= OVERLAP_HOLD {
            self.run = None;
            FeedPlan::Drop(least)
        } else {
            self.run = Some((since, least));
            FeedPlan::Continuous
        }
    }
}

/// One output frame in a saved AAC track: a captured frame (index into the
/// track's packets) or a silent filler.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum FrameRef {
    Captured(usize),
    Silent,
}

/// Lay a track's AAC frames (`pts`, ascending) onto a gapless timeline that
/// starts at the video's first frame `video_t0`: frames before it are
/// dropped, a late start is padded with silence, and any gap inside the
/// buffer (a timeline restart after a long idle) is filled with silence.
/// Alignment is to the nearest frame (±½ frame, ≤ 11 ms at 48 kHz).
pub fn align_frames(pts: &[i64], video_t0: i64, frame_dur: i64) -> Vec<FrameRef> {
    let mut out = Vec::with_capacity(pts.len());
    let Some(first) = pts.iter().position(|&p| p >= video_t0 - frame_dur / 2) else {
        return out;
    };
    // Where the next output frame plays, on the gapless timeline.
    let mut slot = video_t0;
    for (i, &p) in pts.iter().enumerate().skip(first) {
        // Silence until this frame's slot (rounded to whole frames).
        let missing = ((p - slot) as f64 / frame_dur as f64).round() as i64;
        for _ in 0..missing.max(0) {
            out.push(FrameRef::Silent);
            slot += frame_dur;
        }
        out.push(FrameRef::Captured(i));
        slot += frame_dur;
    }
    out
}

#[cfg(windows)]
pub use windows_impl::AacEncoder;

#[cfg(windows)]
mod windows_impl {
    use std::mem::ManuallyDrop;
    use windows::core::Interface;
    use windows::Win32::Media::MediaFoundation::{
        IMFActivate, IMFMediaType, IMFSample, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM,
        MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFTEnumEx,
        MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
        MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
        MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
        MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
        MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, MF_MT_AAC_PAYLOAD_TYPE,
        MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT,
        MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    };
    use windows::Win32::System::Com::CoTaskMemFree;

    /// One live AAC-LC encode session (sync MFT).
    pub struct AacEncoder {
        mft: IMFTransform,
        sample_rate: u32,
        channels: u16,
        out_size: u32,
        provides_samples: bool,
    }

    // The MFT is only ever driven from the capture thread that owns it; the
    // handle moves into that thread once at spawn.
    unsafe impl Send for AacEncoder {}

    impl AacEncoder {
        /// 16-bit PCM in at `sample_rate` (44.1/48 kHz) and `channels` (1/2);
        /// raw AAC-LC out at 96 kbps per channel (192 kbps stereo).
        pub fn new(sample_rate: u32, channels: u16) -> Result<Self, String> {
            if !matches!(sample_rate, 44_100 | 48_000) || !matches!(channels, 1 | 2) {
                return Err(format!(
                    "unsupported AAC input {sample_rate} Hz {channels} ch"
                ));
            }
            let mft = find_aac_encoder()?;
            let block_align = channels as u32 * 2;
            let input = media_type(|t| unsafe {
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)?;
                t.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
                t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, sample_rate * block_align)
            })?;
            let output = media_type(|t| unsafe {
                t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
                t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
                t.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
                t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)?;
                t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels as u32)?;
                // 12 000 bytes/s per channel = 96 kbps per channel.
                t.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 12_000 * channels as u32)?;
                t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // raw AAC
                t.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29)
            })?;
            // The encoder wants its input type before its output type.
            unsafe {
                mft.SetInputType(0, &input, 0)
                    .map_err(|e| format!("AAC input type: {e}"))?;
                mft.SetOutputType(0, &output, 0)
                    .map_err(|e| format!("AAC output type: {e}"))?;
                let info = mft
                    .GetOutputStreamInfo(0)
                    .map_err(|e| format!("AAC stream info: {e}"))?;
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
                Ok(Self {
                    mft,
                    sample_rate,
                    channels,
                    out_size: info.cbSize.max(8192),
                    provides_samples: info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                        != 0,
                })
            }
        }

        /// One encoded frame of silence at this format, from a throwaway
        /// encoder (so it can't disturb a live stream's timeline). Saves pad
        /// late-starting tracks and fill gaps with it.
        pub fn silent_frame(sample_rate: u32, channels: u16) -> Result<Vec<u8>, String> {
            let mut enc = Self::new(sample_rate, channels)?;
            let zeros = vec![0u8; 4 * super::FRAME_SAMPLES as usize * channels as usize * 2];
            enc.encode(&zeros, 0)?
                .pop()
                .map(|(f, _)| f)
                .ok_or_else(|| "encoder produced no frame of silence".into())
        }

        pub fn sample_rate(&self) -> u32 {
            self.sample_rate
        }

        pub fn channels(&self) -> u16 {
            self.channels
        }

        /// Feed interleaved 16-bit PCM whose first frame plays at `pts`
        /// (100 ns). Returns every AAC frame the encoder completed, each with
        /// its MF-assigned PTS on the same timeline.
        pub fn encode(&mut self, pcm: &[u8], pts: i64) -> Result<Vec<(Vec<u8>, i64)>, String> {
            let mut out = Vec::new();
            if pcm.is_empty() {
                return Ok(out);
            }
            let frames = pcm.len() as i64 / (self.channels as i64 * 2);
            let sample = unsafe {
                let buf = MFCreateMemoryBuffer(pcm.len() as u32).map_err(|e| e.to_string())?;
                let mut ptr = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None).map_err(|e| e.to_string())?;
                std::ptr::copy_nonoverlapping(pcm.as_ptr(), ptr, pcm.len());
                buf.Unlock().map_err(|e| e.to_string())?;
                buf.SetCurrentLength(pcm.len() as u32)
                    .map_err(|e| e.to_string())?;
                let s: IMFSample = MFCreateSample().map_err(|e| e.to_string())?;
                s.AddBuffer(&buf).map_err(|e| e.to_string())?;
                s.SetSampleTime(pts).map_err(|e| e.to_string())?;
                s.SetSampleDuration(frames * 10_000_000 / self.sample_rate as i64)
                    .map_err(|e| e.to_string())?;
                s
            };
            loop {
                match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                    Ok(()) => break,
                    Err(e) if e.code() == MF_E_NOTACCEPTING => self.drain(&mut out)?,
                    Err(e) => return Err(format!("AAC ProcessInput: {e}")),
                }
            }
            self.drain(&mut out)?;
            Ok(out)
        }

        /// Pull every frame the encoder has ready.
        fn drain(&mut self, out: &mut Vec<(Vec<u8>, i64)>) -> Result<(), String> {
            loop {
                let pre: Option<IMFSample> = if self.provides_samples {
                    None
                } else {
                    unsafe {
                        let buf = MFCreateMemoryBuffer(self.out_size).map_err(|e| e.to_string())?;
                        let s: IMFSample = MFCreateSample().map_err(|e| e.to_string())?;
                        s.AddBuffer(&buf).map_err(|e| e.to_string())?;
                        Some(s)
                    }
                };
                let mut data = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(pre),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let r = unsafe { self.mft.ProcessOutput(0, &mut data, &mut status) };
                // Take ownership back so the sample/events are released.
                let sample = unsafe { ManuallyDrop::take(&mut data[0].pSample) };
                let _events = unsafe { ManuallyDrop::take(&mut data[0].pEvents) };
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(format!("AAC ProcessOutput: {e}")),
                }
                let Some(sample) = sample else { continue };
                unsafe {
                    let pts = sample.GetSampleTime().unwrap_or(0);
                    let buf = sample
                        .ConvertToContiguousBuffer()
                        .map_err(|e| e.to_string())?;
                    let mut ptr = std::ptr::null_mut();
                    let mut len = 0u32;
                    buf.Lock(&mut ptr, None, Some(&mut len))
                        .map_err(|e| e.to_string())?;
                    let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
                    let _ = buf.Unlock();
                    if !bytes.is_empty() {
                        out.push((bytes, pts));
                    }
                }
            }
        }
    }

    fn media_type(
        f: impl FnOnce(&IMFMediaType) -> windows::core::Result<()>,
    ) -> Result<IMFMediaType, String> {
        let t: IMFMediaType = unsafe { MFCreateMediaType() }.map_err(|e| e.to_string())?;
        f(&t).map_err(|e| format!("AAC media type: {e}"))?;
        Ok(t)
    }

    fn find_aac_encoder() -> Result<IMFTransform, String> {
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_PCM,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };
        let mut pactivates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input as *const _),
                Some(&output as *const _),
                &mut pactivates,
                &mut count,
            )
            .map_err(|e| format!("enumerate AAC encoders: {e}"))?;
            let mut chosen = None;
            for i in 0..count as isize {
                if let Some(act) = (*pactivates.offset(i)).take() {
                    if chosen.is_none() {
                        chosen = act.ActivateObject::<IMFTransform>().ok();
                    }
                }
            }
            if !pactivates.is_null() {
                CoTaskMemFree(Some(pactivates as *const _));
            }
            chosen.ok_or_else(|| "no AAC encoder MFT available".to_string())
        }
    }

    // Keep `Interface` in use for `.cast()`-free builds.
    #[allow(dead_code)]
    fn _assert_interface<T: Interface>() {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asc_for_48k_stereo_lc() {
        // object 2, freq index 3, channels 2 → 0001 0 | 0011 | 0010 | 000
        assert_eq!(audio_specific_config(48_000, 2), Some([0x11, 0x90]));
        assert_eq!(audio_specific_config(44_100, 2), Some([0x12, 0x10]));
        assert_eq!(audio_specific_config(12_345, 2), None);
    }

    const SR: u32 = 48_000;

    #[test]
    fn feed_plan_starts_continues_pads_and_restarts() {
        for stamp in [Stamp::Device, Stamp::ReadTime] {
            assert_eq!(plan_feed(None, 123, SR, 60, stamp), FeedPlan::Start);
            // Within 20 ms either way: continuous.
            assert_eq!(
                plan_feed(Some(1_000_000), 1_150_000, SR, 60, stamp),
                FeedPlan::Continuous
            );
            assert_eq!(
                plan_feed(Some(1_000_000), 850_000, SR, 60, stamp),
                FeedPlan::Continuous
            );
            // 1 s gap → 48 000 frames of silence.
            assert_eq!(
                plan_feed(Some(0), 10_000_000, SR, 60, stamp),
                FeedPlan::Pad(48_000)
            );
            // Gap longer than the buffer, or a big jump back: restart.
            assert_eq!(
                plan_feed(Some(0), 61 * 10_000_000, SR, 60, stamp),
                FeedPlan::Restart
            );
            assert_eq!(
                plan_feed(Some(10_000_000), 0, SR, 60, stamp),
                FeedPlan::Restart
            );
        }
    }

    #[test]
    fn an_overlap_is_dropped_only_on_a_device_timestamp() {
        // The packet starts 30 ms before the timeline says the last ended.
        assert_eq!(
            plan_feed(Some(1_000_000), 700_000, SR, 60, Stamp::Device),
            FeedPlan::Drop(1_440)
        );
        // Read-time stamps bunch up when packets are read in a burst.
        assert_eq!(
            plan_feed(Some(1_000_000), 700_000, SR, 60, Stamp::ReadTime),
            FeedPlan::Continuous
        );
    }

    const PACKET: i64 = 480;

    fn dur(frames: i64) -> i64 {
        frames * 10_000_000 / SR as i64
    }

    /// The capture thread's bookkeeping around the plan, without an encoder.
    #[derive(Default)]
    struct Feeder {
        expected: Option<i64>,
        overlap: Overlap,
        dropped: i64,
        padded: i64,
    }

    impl Feeder {
        fn feed(&mut self, pts: i64) {
            let plan = plan_feed(self.expected, pts, SR, 60, Stamp::Device);
            let mut frames = PACKET;
            let at = match self.overlap.settle(plan, pts) {
                FeedPlan::Start | FeedPlan::Restart => pts,
                FeedPlan::Continuous => self.expected.unwrap(),
                FeedPlan::Pad(n) => {
                    self.padded += n as i64;
                    self.expected.unwrap() + dur(n as i64)
                }
                FeedPlan::Drop(n) => {
                    let n = (n as i64).min(PACKET);
                    self.dropped += n;
                    frames -= n;
                    self.expected.unwrap()
                }
            };
            if frames > 0 {
                self.expected = Some(at + dur(frames));
            }
        }
    }

    /// Run 10 ms packets from a device whose clock is off by `ppm` for
    /// `secs` of PC time. Returns the furthest the timeline got from the
    /// capture clock (100 ns).
    fn worst_offset(ppm: i64, secs: i64) -> i64 {
        let mut f = Feeder::default();
        let mut worst = 0i64;
        // A fast clock fills a packet in less PC time than its 10 ms.
        let step = dur(PACKET) * 1_000_000 / (1_000_000 + ppm);
        let mut pts = 0i64;
        while pts < secs * 10_000_000 {
            f.feed(pts);
            worst = worst.max((f.expected.unwrap() - (pts + step)).abs());
            pts += step;
        }
        worst
    }

    #[test]
    fn a_clock_off_in_either_direction_stays_within_tolerance() {
        // 500 ppm for an hour is 1.8 s of drift. Uncorrected, a fast clock
        // carried the track 500 ms late before the timeline reset.
        // Tolerance, plus what drifts in during the hold, plus rounding.
        let limit = FEED_TOLERANCE + 20_000;
        assert!(worst_offset(500, 3_600) <= limit, "fast clock");
        assert!(worst_offset(-500, 3_600) <= limit, "slow clock");
        assert!(worst_offset(0, 600) <= 10_000, "true clock");
    }

    #[test]
    fn jittery_timestamps_cost_no_audio() {
        // No drift, but every fifth packet is stamped 25 ms early: an
        // overlap past the tolerance that never lasts.
        let mut f = Feeder::default();
        for k in 0..60_000i64 {
            let jitter = if k % 5 == 4 { -250_000 } else { 0 };
            f.feed(k * dur(PACKET) + jitter);
        }
        assert_eq!((f.dropped, f.padded), (0, 0));
    }

    #[test]
    fn a_lasting_overlap_is_worked_off_a_packet_at_a_time() {
        // The timeline is 45 ms ahead of the device from here on (a late
        // anchor, say). Nothing goes for the first second; then one packet a
        // second until it is back inside the tolerance.
        let mut f = Feeder::default();
        f.feed(0);
        let ahead = 450_000;
        let mut dropped_at = Vec::new();
        for k in 1..600i64 {
            let before = f.dropped;
            f.feed(k * dur(PACKET) - ahead);
            if f.dropped > before {
                dropped_at.push(k);
            }
        }
        assert_eq!(f.dropped, 3 * PACKET, "45 ms → 15 ms, in whole packets");
        assert_eq!(dropped_at.len(), 3);
        assert!(dropped_at[0] >= 100, "held for a second first");
    }

    #[test]
    fn align_trims_to_the_nearest_frame_at_video_start() {
        let d = frame_duration(SR);
        let pts: Vec<i64> = (0..10).map(|k| k * d).collect();
        // Video starts 3.4 frames in: frame 3 is nearest-but-earlier (within
        // half a frame), so the track starts there.
        let v0 = 3 * d + d * 4 / 10;
        let out = align_frames(&pts, v0, d);
        assert_eq!(out.first(), Some(&FrameRef::Captured(3)));
        assert_eq!(out.len(), 7);
    }

    #[test]
    fn align_pads_a_late_start_and_fills_internal_gaps() {
        let d = frame_duration(SR);
        // Track starts 2 frames after the video; frames 0..3, then a
        // 4-frame hole (timeline restart), then 2 more.
        let pts = [2 * d, 3 * d, 4 * d, 9 * d, 10 * d];
        let out = align_frames(&pts, 0, d);
        use FrameRef::*;
        assert_eq!(
            out,
            vec![
                Silent,
                Silent,
                Captured(0),
                Captured(1),
                Captured(2),
                Silent,
                Silent,
                Silent,
                Silent,
                Captured(3),
                Captured(4)
            ]
        );
    }

    #[test]
    fn align_returns_nothing_when_the_track_ends_before_the_video() {
        let d = frame_duration(SR);
        assert!(align_frames(&[0, d], 10 * d, d).is_empty());
    }

    #[test]
    fn adts_header_encodes_length_and_format() {
        let h = adts_header(48_000, 2, 300).unwrap();
        assert_eq!(h[0], 0xFF);
        assert_eq!(h[1], 0xF1); // MPEG-4, layer 0, no CRC
                                // profile LC (1) << 6 | freq 3 << 2 | channel high bit 0
        assert_eq!(h[2], 0x4C);
        // frame length = 307, split across bytes 3..6
        let len = ((h[3] as usize & 0x3) << 11) | ((h[4] as usize) << 3) | (h[5] as usize >> 5);
        assert_eq!(len, 307);
        // channel config 2 in the top bits of byte 3
        assert_eq!(h[3] >> 6, 2);
        assert!(adts_header(48_000, 2, 9000).is_none());
    }
}
