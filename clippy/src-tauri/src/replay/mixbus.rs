//! Sums several 16-bit PCM sources onto one sample timeline — how a Sonar-
//! style channel ("Chat", "Media", …) records every app assigned to it as a
//! single track.
//!
//! Each source (one per-app process-loopback capture) hands over packets
//! stamped with the shared capture epoch (100 ns). A packet lands at sample
//! position `(pts - origin) · rate`, so sources line up by time no matter
//! when each started or how its packets are chunked; a source with nothing
//! to say contributes silence. The bus releases mixed audio only up to
//! "now − latency" so late packets from slower sources still land in place;
//! anything older than what has been released is dropped.

use std::collections::VecDeque;

pub struct MixBus {
    rate: u32,
    channels: u16,
    /// PTS of timeline sample 0; set by the first packet.
    origin: Option<i64>,
    /// Timeline sample at `acc[0]` (per channel frame).
    released: u64,
    /// Interleaved i32 accumulators from `released` onward.
    acc: VecDeque<i32>,
}

impl MixBus {
    pub fn new(rate: u32, channels: u16) -> Self {
        Self {
            rate,
            channels,
            origin: None,
            released: 0,
            acc: VecDeque::new(),
        }
    }

    fn frame_of(&self, pts: i64) -> i64 {
        let origin = self.origin.unwrap_or(pts);
        ((pts - origin) as i128 * self.rate as i128 / 10_000_000) as i64
    }

    fn pts_of(&self, frame: u64) -> i64 {
        self.origin.unwrap_or(0) + (frame as i128 * 10_000_000 / self.rate as i128) as i64
    }

    /// Mix interleaved 16-bit samples whose first frame plays at `pts`.
    pub fn add(&mut self, pts: i64, samples: &[i16]) {
        if self.origin.is_none() {
            self.origin = Some(pts);
        }
        let ch = self.channels as i64;
        let mut start = self.frame_of(pts);
        let mut samples = samples;
        // Drop whatever falls before audio already released.
        let released = self.released as i64;
        if start < released {
            let skip = ((released - start) * ch) as usize;
            if skip >= samples.len() {
                return;
            }
            samples = &samples[skip..];
            start = released;
        }
        let at = ((start - released) * ch) as usize;
        if self.acc.len() < at + samples.len() {
            self.acc.resize(at + samples.len(), 0);
        }
        for (i, &s) in samples.iter().enumerate() {
            self.acc[at + i] += s as i32;
        }
    }

    /// Release mixed audio up to `pts` (exclusive), clipped to i16, as
    /// `(pts of its first frame, interleaved samples)`. Gaps no source
    /// covered come out as silence. `None` when there's nothing to release.
    pub fn drain_until(&mut self, pts: i64) -> Option<(i64, Vec<i16>)> {
        self.origin?;
        let end = self.frame_of(pts);
        let frames = end - self.released as i64;
        if frames <= 0 {
            return None;
        }
        let n = (frames * self.channels as i64) as usize;
        if self.acc.len() < n {
            self.acc.resize(n, 0);
        }
        let first_pts = self.pts_of(self.released);
        let out = self
            .acc
            .drain(..n)
            .map(|v| v.clamp(i16::MIN as i32, i16::MAX as i32) as i16)
            .collect();
        self.released += frames as u64;
        Some((first_pts, out))
    }
}

/// Little-endian 16-bit PCM bytes → samples.
pub fn pcm16(bytes: &[u8]) -> Vec<i16> {
    bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&b| i16::from_le_bytes(b))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SR: u32 = 48_000;
    /// 100 ns per sample frame at 48 kHz is 208.33…; use whole milliseconds.
    const MS: i64 = 10_000;

    #[test]
    fn sources_sum_by_time_and_gaps_are_silent() {
        let mut bus = MixBus::new(SR, 1);
        // Source A: 10 ms of 100 at t = 0. Source B: 10 ms of 50 at t = 5 ms.
        bus.add(0, &[100; 480]);
        bus.add(5 * MS, &[50; 480]);
        let (pts, out) = bus.drain_until(20 * MS).unwrap();
        assert_eq!(pts, 0);
        assert_eq!(out.len(), 960);
        assert_eq!(out[0], 100); // A alone
        assert_eq!(out[300], 150); // overlap
        assert_eq!(out[600], 50); // B alone
        assert_eq!(out[900], 0); // nobody: silence
    }

    #[test]
    fn mix_clips_instead_of_wrapping() {
        let mut bus = MixBus::new(SR, 1);
        bus.add(0, &[30_000; 48]);
        bus.add(0, &[30_000; 48]);
        let (_, out) = bus.drain_until(MS).unwrap();
        assert!(out.iter().all(|&s| s == i16::MAX));
    }

    #[test]
    fn late_packets_before_released_audio_are_trimmed() {
        let mut bus = MixBus::new(SR, 2);
        bus.add(0, &[1; 960]); // 10 ms stereo
        let (_, first) = bus.drain_until(10 * MS).unwrap();
        assert_eq!(first.len(), 960);
        // A straggler covering 5..15 ms: only 10..15 ms is still open.
        bus.add(5 * MS, &[7; 960]);
        let (pts, out) = bus.drain_until(15 * MS).unwrap();
        assert_eq!(pts, 10 * MS);
        assert_eq!(out.len(), 480);
        assert!(out.iter().all(|&s| s == 7));
        assert!(bus.drain_until(15 * MS).is_none());
    }

    #[test]
    fn nothing_to_release_before_the_first_packet() {
        let mut bus = MixBus::new(SR, 2);
        assert!(bus.drain_until(1_000 * MS).is_none());
    }

    #[test]
    fn pcm16_decodes_little_endian() {
        assert_eq!(
            pcm16(&[0x01, 0x00, 0xFF, 0xFF, 0x00, 0x80]),
            vec![1, -1, i16::MIN]
        );
    }
}
