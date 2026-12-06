//! Minimal MP4 writer for the replay save path: one H.264 video track with
//! each sample's real presentation timestamp.
//!
//! Replaces dumping a raw Annex B `.h264` stream for ffmpeg. Raw H.264 has
//! no timing, which forced two workarounds: muxing at an estimated constant
//! rate (`-r eff_fps`), and for AMD's MFT an SPS-rewrite pass (~7–10 s per
//! clip-minute) because ffmpeg read AMD's VUI timing as half rate. An MP4
//! carries every sample's timestamp, so ffmpeg just stream-copies it — and
//! the save can line audio up against the true first-frame time.
//!
//! Layout: `ftyp` · `mdat` (samples as written, one chunk) · `moov` at the
//! end — the file is a local intermediate, so there's no point paying for
//! faststart. Timescale is 10 MHz, Media Foundation's native 100 ns units,
//! so timestamps carry over exactly. Decode order must equal presentation
//! order (no B-frames — the low-latency encoders we configure don't emit
//! them); anything else is rejected so the caller can fall back.

use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;

use super::buffer::{annexb_nals, split_parameter_sets, VideoPacket};

/// 100 ns units, as Media Foundation stamps samples.
const TIMESCALE: u32 = 10_000_000;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;

pub struct VideoMp4 {
    /// PTS (100 ns) of the first written sample — t = 0 in the file.
    pub first_pts: i64,
    /// PTS (100 ns) just past the last sample (its PTS + its duration).
    pub end_pts: i64,
    pub samples: usize,
    pub bytes: u64,
    /// Leading packets dropped because the snapshot didn't open on a keyframe.
    pub skipped_leading: usize,
}

/// Write `packets` (Annex B access units, PTS in 100 ns) as a video-only MP4.
pub fn write_video_mp4(
    packets: &[VideoPacket],
    width: u32,
    height: u32,
    path: &Path,
) -> Result<VideoMp4, String> {
    let start = packets
        .iter()
        .position(|p| p.is_keyframe)
        .ok_or("no keyframe in buffer")?;
    let packets = &packets[start..];
    if packets.windows(2).any(|w| w[1].pts <= w[0].pts) {
        return Err("timestamps not strictly increasing (B-frames?)".into());
    }
    let (sps, pps) =
        split_parameter_sets(&packets[0].data).ok_or("first keyframe carries no SPS/PPS")?;
    let avcc = avc_decoder_config(&sps, &pps).ok_or("SPS too short")?;
    let durations = sample_durations(&packets.iter().map(|p| p.pts).collect::<Vec<_>>());
    let keyframes: Vec<u32> = packets
        .iter()
        .enumerate()
        .filter(|(_, p)| p.is_keyframe)
        .map(|(i, _)| i as u32 + 1)
        .collect();

    let io = |e: std::io::Error| format!("write {}: {e}", path.display());
    let file = std::fs::File::create(path).map_err(io)?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    let ftyp = ftyp_box();
    w.write_all(&ftyp).map_err(io)?;
    // mdat with a 64-bit size, patched once the samples are written.
    let mdat_start = ftyp.len() as u64;
    w.write_all(&1u32.to_be_bytes()).map_err(io)?;
    w.write_all(b"mdat").map_err(io)?;
    w.write_all(&0u64.to_be_bytes()).map_err(io)?;
    let data_offset = mdat_start + 16;
    let mut sizes = Vec::with_capacity(packets.len());
    let mut sample = Vec::new();
    for p in packets {
        annexb_to_avcc(&p.data, &mut sample);
        w.write_all(&sample).map_err(io)?;
        sizes.push(sample.len() as u32);
    }
    let payload: u64 = sizes.iter().map(|&s| s as u64).sum();
    let moov = moov_box(
        width,
        height,
        &avcc,
        &sizes,
        &durations,
        &keyframes,
        data_offset,
    );
    w.write_all(&moov).map_err(io)?;
    let mut file = w.into_inner().map_err(|e| io(e.into_error()))?;
    file.seek(SeekFrom::Start(mdat_start + 8)).map_err(io)?;
    file.write_all(&(16 + payload).to_be_bytes()).map_err(io)?;
    file.flush().map_err(io)?;

    let total: i64 = durations.iter().map(|&d| d as i64).sum();
    Ok(VideoMp4 {
        first_pts: packets[0].pts,
        end_pts: packets[0].pts + total,
        samples: packets.len(),
        bytes: mdat_start + 16 + payload + moov.len() as u64,
        skipped_leading: start,
    })
}

/// Annex B access unit → MP4 sample: each NAL prefixed with its 4-byte
/// length. SPS/PPS live in `avcC` and AUDs mean nothing in MP4, so those are
/// dropped. Reuses `out`'s allocation.
fn annexb_to_avcc(data: &[u8], out: &mut Vec<u8>) {
    out.clear();
    for nal in annexb_nals(data) {
        let Some(&header) = nal.first() else { continue };
        if matches!(header & 0x1F, NAL_SPS | NAL_PPS | NAL_AUD) {
            continue;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
}

/// `AVCDecoderConfigurationRecord` (ISO 14496-15 §5.2.4.1) for one SPS + PPS,
/// with 4-byte NAL lengths.
fn avc_decoder_config(sps: &[u8], pps: &[u8]) -> Option<Vec<u8>> {
    if sps.len() < 4 {
        return None;
    }
    let mut c = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
    c.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    c.extend_from_slice(sps);
    c.push(1);
    c.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    c.extend_from_slice(pps);
    Some(c)
}

/// Per-sample durations from strictly increasing PTS: the gap to the next
/// sample, and for the last one the gap before it (one frame at 60 fps if
/// there's only one sample).
fn sample_durations(pts: &[i64]) -> Vec<u32> {
    let mut d: Vec<u32> = pts.windows(2).map(|w| (w[1] - w[0]) as u32).collect();
    d.push(d.last().copied().unwrap_or(TIMESCALE / 60));
    d
}

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(8 + body.len());
    b.extend_from_slice(&(8 + body.len() as u32).to_be_bytes());
    b.extend_from_slice(kind);
    b.extend_from_slice(body);
    b
}

fn full_bx(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version];
    b.extend_from_slice(&flags.to_be_bytes()[1..]);
    b.extend_from_slice(body);
    bx(kind, &b)
}

fn ftyp_box() -> Vec<u8> {
    let mut b = Vec::new();
    b.extend_from_slice(b"isom");
    b.extend_from_slice(&0x200u32.to_be_bytes());
    for brand in [b"isom", b"iso2", b"avc1", b"mp41"] {
        b.extend_from_slice(brand);
    }
    bx(b"ftyp", &b)
}

/// Unity transformation matrix (16.16 / 2.30 fixed point).
const MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

fn push_matrix(b: &mut Vec<u8>) {
    for v in MATRIX {
        b.extend_from_slice(&v.to_be_bytes());
    }
}

fn moov_box(
    width: u32,
    height: u32,
    avcc: &[u8],
    sizes: &[u32],
    durations: &[u32],
    keyframes: &[u32],
    data_offset: u64,
) -> Vec<u8> {
    let duration: u64 = durations.iter().map(|&d| d as u64).sum();

    // mvhd v1
    let mut mvhd = Vec::new();
    mvhd.extend_from_slice(&[0; 16]); // creation + modification time
    mvhd.extend_from_slice(&TIMESCALE.to_be_bytes());
    mvhd.extend_from_slice(&duration.to_be_bytes());
    mvhd.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
    mvhd.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
    mvhd.extend_from_slice(&[0; 10]);
    push_matrix(&mut mvhd);
    mvhd.extend_from_slice(&[0; 24]); // pre_defined
    mvhd.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID
    let mvhd = full_bx(b"mvhd", 1, 0, &mvhd);

    // tkhd v1, enabled + in movie
    let mut tkhd = Vec::new();
    tkhd.extend_from_slice(&[0; 16]);
    tkhd.extend_from_slice(&1u32.to_be_bytes()); // track_ID
    tkhd.extend_from_slice(&[0; 4]);
    tkhd.extend_from_slice(&duration.to_be_bytes());
    tkhd.extend_from_slice(&[0; 8]);
    tkhd.extend_from_slice(&[0; 4]); // layer, alternate_group
    tkhd.extend_from_slice(&[0; 4]); // volume (0 for video), reserved
    push_matrix(&mut tkhd);
    tkhd.extend_from_slice(&(width << 16).to_be_bytes());
    tkhd.extend_from_slice(&(height << 16).to_be_bytes());
    let tkhd = full_bx(b"tkhd", 1, 3, &tkhd);

    // mdhd v1
    let mut mdhd = Vec::new();
    mdhd.extend_from_slice(&[0; 16]);
    mdhd.extend_from_slice(&TIMESCALE.to_be_bytes());
    mdhd.extend_from_slice(&duration.to_be_bytes());
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes()); // language "und"
    mdhd.extend_from_slice(&[0; 2]);
    let mdhd = full_bx(b"mdhd", 1, 0, &mdhd);

    let mut hdlr = Vec::new();
    hdlr.extend_from_slice(&[0; 4]);
    hdlr.extend_from_slice(b"vide");
    hdlr.extend_from_slice(&[0; 12]);
    hdlr.extend_from_slice(b"VideoHandler\0");
    let hdlr = full_bx(b"hdlr", 0, 0, &hdlr);

    let vmhd = full_bx(b"vmhd", 0, 1, &[0; 8]);
    let dref = full_bx(
        b"dref",
        0,
        0,
        &[&1u32.to_be_bytes()[..], &full_bx(b"url ", 0, 1, &[])].concat(),
    );
    let dinf = bx(b"dinf", &dref);

    // avc1 visual sample entry
    let mut avc1 = Vec::new();
    avc1.extend_from_slice(&[0; 6]);
    avc1.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
    avc1.extend_from_slice(&[0; 16]);
    avc1.extend_from_slice(&(width as u16).to_be_bytes());
    avc1.extend_from_slice(&(height as u16).to_be_bytes());
    avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // 72 dpi
    avc1.extend_from_slice(&0x0048_0000u32.to_be_bytes());
    avc1.extend_from_slice(&[0; 4]);
    avc1.extend_from_slice(&1u16.to_be_bytes()); // frame_count
    avc1.extend_from_slice(&[0; 32]); // compressorname
    avc1.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
    avc1.extend_from_slice(&(-1i16).to_be_bytes());
    avc1.extend_from_slice(&bx(b"avcC", avcc));
    let stsd = full_bx(
        b"stsd",
        0,
        0,
        &[&1u32.to_be_bytes()[..], &bx(b"avc1", &avc1)].concat(),
    );

    // stts: run-length encoded durations
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in durations {
        match runs.last_mut() {
            Some((n, delta)) if *delta == d => *n += 1,
            _ => runs.push((1, d)),
        }
    }
    let mut stts = (runs.len() as u32).to_be_bytes().to_vec();
    for (n, d) in runs {
        stts.extend_from_slice(&n.to_be_bytes());
        stts.extend_from_slice(&d.to_be_bytes());
    }
    let stts = full_bx(b"stts", 0, 0, &stts);

    let mut stss = (keyframes.len() as u32).to_be_bytes().to_vec();
    for k in keyframes {
        stss.extend_from_slice(&k.to_be_bytes());
    }
    let stss = full_bx(b"stss", 0, 0, &stss);

    // One chunk holding every sample.
    let mut stsc = 1u32.to_be_bytes().to_vec();
    stsc.extend_from_slice(&1u32.to_be_bytes());
    stsc.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    stsc.extend_from_slice(&1u32.to_be_bytes());
    let stsc = full_bx(b"stsc", 0, 0, &stsc);

    let mut stsz = 0u32.to_be_bytes().to_vec();
    stsz.extend_from_slice(&(sizes.len() as u32).to_be_bytes());
    for s in sizes {
        stsz.extend_from_slice(&s.to_be_bytes());
    }
    let stsz = full_bx(b"stsz", 0, 0, &stsz);

    let mut co64 = 1u32.to_be_bytes().to_vec();
    co64.extend_from_slice(&data_offset.to_be_bytes());
    let co64 = full_bx(b"co64", 0, 0, &co64);

    let stbl = bx(b"stbl", &[stsd, stts, stss, stsc, stsz, co64].concat());
    let minf = bx(b"minf", &[vmhd, dinf, stbl].concat());
    let mdia = bx(b"mdia", &[mdhd, hdlr, minf].concat());
    let trak = bx(b"trak", &[tkhd, mdia].concat());
    bx(b"moov", &[mvhd, trak].concat())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const SPS: &[u8] = &[0x67, 0x64, 0x00, 0x2a, 0xac, 0xd9];
    const PPS: &[u8] = &[0x68, 0xee, 0x3c, 0x80];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21];
    const P: &[u8] = &[0x41, 0x9a, 0x02];

    fn au(nals: &[&[u8]]) -> Vec<u8> {
        nals.iter()
            .flat_map(|n| [&[0u8, 0, 0, 1][..], n].concat())
            .collect()
    }

    fn pkt(pts: i64, key: bool, data: Vec<u8>) -> VideoPacket {
        VideoPacket {
            data: Arc::from(data.into_boxed_slice()),
            pts,
            is_keyframe: key,
        }
    }

    /// Top-level and nested box (type, size) walk.
    fn boxes(buf: &[u8]) -> Vec<([u8; 4], u64, usize)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i + 8 <= buf.len() {
            let mut size = u32::from_be_bytes(buf[i..i + 4].try_into().unwrap()) as u64;
            let kind: [u8; 4] = buf[i + 4..i + 8].try_into().unwrap();
            if size == 1 {
                size = u64::from_be_bytes(buf[i + 8..i + 16].try_into().unwrap());
            }
            out.push((kind, size, i));
            i += size as usize;
        }
        out
    }

    #[test]
    fn avcc_sample_drops_parameter_sets_and_aud() {
        let mut out = Vec::new();
        annexb_to_avcc(&au(&[&[0x09, 0x10], SPS, PPS, IDR]), &mut out);
        assert_eq!(out, [&(IDR.len() as u32).to_be_bytes()[..], IDR].concat());
    }

    #[test]
    fn decoder_config_record_layout() {
        let c = avc_decoder_config(SPS, PPS).unwrap();
        assert_eq!(&c[..6], &[1, 0x64, 0x00, 0x2a, 0xFF, 0xE1]);
        assert_eq!(u16::from_be_bytes([c[6], c[7]]) as usize, SPS.len());
        let pps_at = 8 + SPS.len();
        assert_eq!(c[pps_at], 1);
        assert_eq!(&c[pps_at + 3..], PPS);
    }

    #[test]
    fn durations_follow_pts_gaps() {
        assert_eq!(sample_durations(&[0, 100, 250]), vec![100, 150, 150]);
        assert_eq!(sample_durations(&[42]), vec![TIMESCALE / 60]);
    }

    #[test]
    fn rejects_out_of_order_timestamps() {
        let dir = std::env::temp_dir().join("clippy-mp4-test-order");
        let p = [
            pkt(0, true, au(&[SPS, PPS, IDR])),
            pkt(2, false, au(&[P])),
            pkt(1, false, au(&[P])),
        ];
        assert!(write_video_mp4(&p, 64, 64, &dir).is_err());
        let _ = std::fs::remove_file(&dir);
    }

    #[test]
    fn writes_a_well_formed_file_starting_at_the_first_keyframe() {
        let path = std::env::temp_dir().join(format!("clippy-mp4-test-{}.mp4", std::process::id()));
        let frame = TIMESCALE as i64 / 60;
        let p = [
            pkt(5 * frame, false, au(&[P])), // trimmed: before the first IDR
            pkt(6 * frame, true, au(&[SPS, PPS, IDR])),
            pkt(7 * frame, false, au(&[P])),
            pkt(9 * frame, false, au(&[P])), // a skipped slot: longer gap
        ];
        let info = write_video_mp4(&p, 1920, 1080, &path).unwrap();
        assert_eq!(info.skipped_leading, 1);
        assert_eq!(info.samples, 3);
        assert_eq!(info.first_pts, 6 * frame);
        // durations 1, 2, 2 frames
        assert_eq!(info.end_pts, 11 * frame);

        let buf = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(info.bytes as usize, buf.len());
        let top = boxes(&buf);
        let kinds: Vec<&[u8; 4]> = top.iter().map(|(k, _, _)| k).collect();
        assert_eq!(kinds, vec![b"ftyp", b"mdat", b"moov"]);
        // Sizes tile the file exactly, including the patched 64-bit mdat size.
        assert_eq!(top.iter().map(|(_, s, _)| s).sum::<u64>(), buf.len() as u64);
        let (_, mdat_size, mdat_at) = top[1];
        let expected_payload: usize = [IDR.len(), P.len(), P.len()].iter().map(|l| l + 4).sum();
        assert_eq!(mdat_size as usize, 16 + expected_payload);
        // The single chunk offset points just past the mdat header.
        let moov = &buf[top[2].2..];
        let co64_at = moov.windows(4).position(|w| w == b"co64").unwrap();
        let offset = u64::from_be_bytes(moov[co64_at + 12..co64_at + 20].try_into().unwrap());
        assert_eq!(offset as usize, mdat_at + 16);
        // The first sample is the IDR, length-prefixed.
        assert_eq!(
            &buf[offset as usize + 4..offset as usize + 4 + IDR.len()],
            IDR
        );
    }
}
