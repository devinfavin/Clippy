//! Buffer-internal packet types shared across capture, save, and snapshot.
//!
//! Earlier iterations of this module hosted `WindowBuffer` / `AudioPacket` /
//! `trim_video` / `trim_audio` machinery for a pre-Phase-2 design where one
//! struct owned every track's deque. That model was replaced by worker-local
//! storage (the video VecDeque lives in `run_worker`; each audio track owns
//! its own deque inside `audio::AudioCaptureHandle`), so the old types were
//! dead and have been removed. `VideoPacket` remains because it's still the
//! exchange type for encoded video chunks between worker → snapshot → save.

use std::sync::Arc;

#[derive(Clone)]
pub struct VideoPacket {
    pub data: Arc<[u8]>,
    pub pts: i64,
    pub is_keyframe: bool,
}

const NAL_SLICE: u8 = 1;
const NAL_IDR_SLICE: u8 = 5;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;

/// The SPS + PPS NAL units at the head of an Annex B access unit, re-emitted
/// with 4-byte start codes, or `None` unless both are present. Scanning stops
/// at the first slice NAL — parameter sets precede the slices, and the slice
/// payload is where nearly all the bytes are, so this stays cheap per packet.
pub fn parameter_sets(data: &[u8]) -> Option<Vec<u8>> {
    let (mut sps, mut pps) = (false, false);
    let mut out = Vec::new();
    for nal in annexb_nals(data) {
        let Some(&header) = nal.first() else { continue };
        match header & 0x1F {
            NAL_SLICE | NAL_IDR_SLICE => break,
            t @ (NAL_SPS | NAL_PPS) => {
                sps |= t == NAL_SPS;
                pps |= t == NAL_PPS;
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(nal);
            }
            _ => {}
        }
    }
    (sps && pps).then_some(out)
}

/// The first SPS and PPS NAL units (header byte onward, no start codes) at
/// the head of an access unit — what an MP4 `avcC` box carries.
pub fn split_parameter_sets(data: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let (mut sps, mut pps) = (None, None);
    for nal in annexb_nals(data) {
        let Some(&header) = nal.first() else { continue };
        match header & 0x1F {
            NAL_SLICE | NAL_IDR_SLICE => break,
            NAL_SPS if sps.is_none() => sps = Some(nal.to_vec()),
            NAL_PPS if pps.is_none() => pps = Some(nal.to_vec()),
            _ => {}
        }
    }
    Some((sps?, pps?))
}

/// Keep every keyframe self-describing. Remembers the latest SPS/PPS seen in
/// any packet and prepends them to a keyframe that arrives without.
///
/// Some encoders emit parameter sets only with the very first IDR (AMD's MFT
/// on the 2026-11 driver does). Once the ring buffer trims past that first
/// keyframe, a save would start with a keyframe nothing can decode — ffmpeg:
/// "non-existing PPS 0 referenced … dimensions not set". Repeating them costs
/// ~50 bytes per keyframe.
pub fn ensure_parameter_sets(
    data: Vec<u8>,
    is_keyframe: bool,
    cache: &mut Option<Vec<u8>>,
) -> Vec<u8> {
    if let Some(ps) = parameter_sets(&data) {
        *cache = Some(ps);
        return data;
    }
    match (is_keyframe, cache.as_ref()) {
        (true, Some(ps)) => {
            let mut with = Vec::with_capacity(ps.len() + data.len());
            with.extend_from_slice(ps);
            with.extend_from_slice(&data);
            with
        }
        _ => data,
    }
}

/// Decides when to force an IDR because the encoder isn't producing them.
///
/// Some encoders ignore the configured GOP length: the AMD MFT slot in use
/// after the 2026-11 driver emitted a single IDR per stream. The ring buffer
/// then holds one keyframe — the keyframe-aligned trim can never advance, the
/// byte cap ends up discarding that lone IDR, and every save fails as
/// undecodable. Forcing only kicks in once the encoder is a quarter-interval
/// late, so encoders that honor the GOP are never touched.
pub struct KeyframeEnforcer {
    interval: i64,
    last_key_pts: Option<i64>,
    requested_at: Option<i64>,
}

impl KeyframeEnforcer {
    /// `interval` in PTS units (100 ns).
    pub fn new(interval: i64) -> Self {
        Self {
            interval: interval.max(1),
            last_key_pts: None,
            requested_at: None,
        }
    }

    /// Feed every encoded packet.
    pub fn on_output(&mut self, pts: i64, is_keyframe: bool) {
        if is_keyframe {
            self.last_key_pts = Some(pts);
            self.requested_at = None;
        }
    }

    /// Whether the frame about to be submitted at `pts` should be forced to an
    /// IDR. Waits for the stream's first (natural) keyframe, and doesn't
    /// re-request every frame while a forced one is still in the pipeline.
    pub fn should_force(&mut self, pts: i64) -> bool {
        let Some(last) = self.last_key_pts else {
            return false;
        };
        let grace = self.interval / 4;
        if pts - last < self.interval + grace {
            return false;
        }
        if self.requested_at.is_some_and(|at| pts - at < grace) {
            return false;
        }
        self.requested_at = Some(pts);
        true
    }
}

/// NAL unit payloads (header byte onward, start codes stripped) in an Annex B
/// byte stream. Accepts 3- and 4-byte start codes.
pub(crate) fn annexb_nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    // Positions just past each 00 00 01 start code.
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts
        .iter()
        .skip(1)
        .map(|&s| {
            // The next start code begins 3 bytes back; a 4-byte one has one
            // more leading zero that belongs to it, not to this NAL.
            let mut e = s - 3;
            if e > 0 && data[e - 1] == 0 {
                e -= 1;
            }
            e
        })
        .chain(std::iter::once(data.len()))
        .collect();
    starts
        .into_iter()
        .zip(ends)
        .map(move |(s, e)| &data[s..e.max(s)])
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x2a, 0xac];
    const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0x80];
    const AUD: &[u8] = &[0x09, 0x10];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x00, 0x03, 0x01];
    const P_SLICE: &[u8] = &[0x41, 0x9a, 0x02];

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|n| [&[0u8, 0, 0, 1][..], n].concat())
            .collect()
    }

    fn sets() -> Vec<u8> {
        au(&[SPS, PPS])
    }

    #[test]
    fn parameter_sets_found_before_idr() {
        assert_eq!(parameter_sets(&au(&[AUD, SPS, PPS, IDR])), Some(sets()));
    }

    #[test]
    fn parameter_sets_need_both_sps_and_pps() {
        assert_eq!(parameter_sets(&au(&[SPS, IDR])), None);
        assert_eq!(parameter_sets(&au(&[IDR])), None);
    }

    #[test]
    fn parameter_sets_accept_three_byte_start_codes() {
        let mut data = vec![0, 0, 1];
        data.extend_from_slice(SPS);
        data.extend_from_slice(&[0, 0, 1]);
        data.extend_from_slice(PPS);
        data.extend_from_slice(&[0, 0, 1]);
        data.extend_from_slice(IDR);
        assert_eq!(parameter_sets(&data), Some(sets()));
    }

    #[test]
    fn parameter_sets_ignored_after_first_slice() {
        // Bytes inside slice payload that happen to look like an SPS must not
        // be picked up — scanning stops at the slice.
        assert_eq!(parameter_sets(&au(&[IDR, SPS, PPS])), None);
    }

    #[test]
    fn keyframe_without_sets_gets_cached_sets_prepended() {
        let mut cache = None;
        // First IDR carries the sets → cached, packet untouched.
        let first = au(&[SPS, PPS, IDR]);
        assert_eq!(
            ensure_parameter_sets(first.clone(), true, &mut cache),
            first
        );
        // Later IDR without them → prepended.
        let later = au(&[IDR]);
        let fixed = ensure_parameter_sets(later.clone(), true, &mut cache);
        assert_eq!(fixed, [sets(), later].concat());
        assert_eq!(parameter_sets(&fixed), Some(sets()));
    }

    #[test]
    fn non_keyframes_and_unknown_sets_pass_through() {
        let mut cache = None;
        // No sets seen yet: nothing to prepend.
        let idr = au(&[IDR]);
        assert_eq!(ensure_parameter_sets(idr.clone(), true, &mut cache), idr);
        // Sets delivered on their own (not flagged keyframe) are cached …
        let lone = au(&[SPS, PPS]);
        assert_eq!(ensure_parameter_sets(lone.clone(), false, &mut cache), lone);
        // … P-frames are never touched …
        let p = au(&[P_SLICE]);
        assert_eq!(ensure_parameter_sets(p.clone(), false, &mut cache), p);
        // … and the next keyframe gets them.
        assert_eq!(
            ensure_parameter_sets(idr.clone(), true, &mut cache),
            [sets(), idr].concat()
        );
    }

    const SEC: i64 = 10_000_000;
    const FRAME: i64 = SEC / 60;

    /// Run an encoder that emits a keyframe every `natural` frames (or only
    /// the first if None), honoring forced requests after `latency` frames.
    /// Returns the PTS of every keyframe produced over `secs`.
    fn simulate_gop(natural: Option<i64>, latency: usize, secs: i64) -> Vec<i64> {
        let mut kf = KeyframeEnforcer::new(SEC);
        let mut pending: std::collections::VecDeque<(i64, bool)> = Default::default();
        let mut keys = Vec::new();
        for n in 0..secs * 60 {
            let pts = n * FRAME;
            let forced = kf.should_force(pts);
            let is_key = n == 0 || forced || natural.is_some_and(|g| n % g == 0);
            pending.push_back((pts, is_key));
            if pending.len() > latency {
                let (p, k) = pending.pop_front().unwrap();
                kf.on_output(p, k);
                if k {
                    keys.push(p);
                }
            }
        }
        keys
    }

    #[test]
    fn enforcer_never_forces_an_encoder_that_honors_the_gop() {
        let keys = simulate_gop(Some(60), 4, 10);
        // Exactly the natural keyframes: every 60th frame, nothing forced.
        let natural: Vec<i64> = (0..10).map(|k| k * 60 * FRAME).collect();
        assert_eq!(keys, natural);
    }

    #[test]
    fn enforcer_restores_keyframes_when_the_encoder_ignores_gop() {
        let keys = simulate_gop(None, 4, 10);
        // One keyframe at most every 1.25 s, never bunched up.
        assert!(keys.len() >= 7, "{keys:?}");
        for w in keys.windows(2) {
            let gap = w[1] - w[0];
            assert!(gap <= SEC + SEC / 4 + 5 * FRAME, "gap {gap} in {keys:?}");
            assert!(gap >= SEC, "gap {gap} in {keys:?}");
        }
    }

    #[test]
    fn enforcer_waits_for_the_first_keyframe() {
        let mut kf = KeyframeEnforcer::new(SEC);
        assert!(!kf.should_force(5 * SEC));
    }

    #[test]
    fn newer_sets_replace_cached_ones() {
        let mut cache = Some(sets());
        let sps2: &[u8] = &[0x67, 0x4d, 0x00, 0x1f];
        ensure_parameter_sets(au(&[sps2, PPS, IDR]), true, &mut cache);
        assert_eq!(cache, Some(au(&[sps2, PPS])));
    }
}
