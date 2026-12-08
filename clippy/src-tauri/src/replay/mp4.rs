//! MP4 writer for the replay save path: one H.264 video track with each
//! sample's real presentation timestamp, plus any number of AAC-LC tracks.
//!
//! History: saves used to dump a raw Annex B `.h264` stream and raw PCM for
//! ffmpeg. Raw H.264 has no timing, which forced muxing at an estimated
//! constant rate (`-r eff_fps`) and, for AMD's MFT, an SPS-rewrite pass
//! (~7–10 s per clip-minute); every save also re-encoded every audio track.
//! Now video keeps its encoder timestamps and audio arrives already encoded
//! (live, see `aac`), so the whole clip is written here in one pass.
//!
//! Layout: `ftyp` · `moov` · `mdat`. Every sample size is known before
//! anything is written (Annex B → length-prefixed conversion is computable
//! up front), so the header goes first — faststart for free — and samples
//! follow in ~½ s chunks interleaved by time. Video timescale is 10 MHz,
//! Media Foundation's native 100 ns units, so timestamps carry over
//! exactly; each audio track's timescale is its sample rate. Decode order
//! must equal presentation order (no B-frames — the low-latency encoders
//! we configure don't emit them); anything else is rejected so the caller
//! can fall back to ffmpeg.

use std::io::{BufWriter, Write};
use std::path::Path;

use super::buffer::{annexb_nals, split_parameter_sets, VideoPacket};

/// 100 ns units, as Media Foundation stamps samples. Also the movie
/// timescale.
const TIMESCALE: u32 = 10_000_000;
const NAL_SPS: u8 = 7;
const NAL_PPS: u8 = 8;
const NAL_AUD: u8 = 9;
/// Target chunk length when interleaving tracks.
const CHUNK_SECS: f64 = 0.5;

#[derive(Debug)]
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

/// One AAC-LC track for [`write_mp4`]: raw frames (1024 samples each)
/// contiguous from t = 0, i.e. already aligned to the video's first frame
/// with any gaps filled (see `aac::align_frames`).
pub struct AudioTrackInput<'a> {
    pub name: &'a str,
    pub sample_rate: u32,
    pub channels: u16,
    pub frames: Vec<&'a [u8]>,
}

/// Write `packets` (Annex B access units, PTS in 100 ns) as a video-only MP4.
/// How a failure to write the file starts, as opposed to a stream this
/// writer can't take (B-frames, no keyframe). The second kind is worth
/// handing to ffmpeg; the first would fail there too, on the same disk.
const WRITE_FAILED: &str = "write ";

/// Whether `err` (from [`write_mp4`] or [`write_video_mp4`]) is the disk or
/// the folder refusing the write.
pub fn is_write_failure(err: &str) -> bool {
    err.starts_with(WRITE_FAILED)
}

pub fn write_video_mp4(
    packets: &[VideoPacket],
    width: u32,
    height: u32,
    path: &Path,
) -> Result<VideoMp4, String> {
    write_mp4(packets, width, height, &[], path)
}

/// Write the video plus `audio` tracks as one MP4 at `path`.
pub fn write_mp4(
    packets: &[VideoPacket],
    width: u32,
    height: u32,
    audio: &[AudioTrackInput],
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

    let video = TrackTables {
        sizes: packets.iter().map(|p| avcc_len(&p.data)).collect(),
        durations: sample_durations(&packets.iter().map(|p| p.pts).collect::<Vec<_>>()),
        timescale: TIMESCALE,
        sync: Some(
            packets
                .iter()
                .enumerate()
                .filter(|(_, p)| p.is_keyframe)
                .map(|(i, _)| i as u32 + 1)
                .collect(),
        ),
    };
    let audio_tables: Vec<TrackTables> = audio
        .iter()
        .map(|a| TrackTables {
            sizes: a.frames.iter().map(|f| f.len() as u32).collect(),
            durations: vec![super::aac::FRAME_SAMPLES as u32; a.frames.len()],
            timescale: a.sample_rate,
            sync: None,
        })
        .collect();
    let mut tracks: Vec<&TrackTables> = vec![&video];
    tracks.extend(audio_tables.iter());

    // Interleave ~½ s chunks of every track by start time, then lay them
    // out after ftyp + moov + mdat header. The moov's size doesn't depend
    // on the offset values (co64 entries are fixed width), so build it once
    // to measure, then again with the real offsets.
    let chunks = plan_chunks(&tracks);
    let ftyp = ftyp_box();
    let build = |data_start: u64| {
        let offsets = chunk_offsets(&chunks, &tracks, data_start);
        moov_box(
            width,
            height,
            &avcc,
            &video,
            audio,
            &audio_tables,
            &chunks,
            &offsets,
        )
    };
    let moov_len = build(0).len() as u64;
    let data_start = ftyp.len() as u64 + moov_len + 16;
    let moov = build(data_start);
    let payload: u64 = tracks
        .iter()
        .flat_map(|t| t.sizes.iter())
        .map(|&s| s as u64)
        .sum();

    let io = |e: std::io::Error| format!("{WRITE_FAILED}{}: {e}", path.display());
    let file = std::fs::File::create(path).map_err(io)?;
    let mut w = BufWriter::with_capacity(1 << 20, file);
    w.write_all(&ftyp).map_err(io)?;
    w.write_all(&moov).map_err(io)?;
    w.write_all(&1u32.to_be_bytes()).map_err(io)?;
    w.write_all(b"mdat").map_err(io)?;
    w.write_all(&(16 + payload).to_be_bytes()).map_err(io)?;
    let mut sample = Vec::new();
    for c in &chunks {
        let range = c.first..c.first + c.count;
        if c.track == 0 {
            for p in &packets[range] {
                annexb_to_avcc(&p.data, &mut sample);
                w.write_all(&sample).map_err(io)?;
            }
        } else {
            for frame in &audio[c.track - 1].frames[range] {
                w.write_all(frame).map_err(io)?;
            }
        }
    }
    w.flush().map_err(io)?;

    let total: i64 = video.durations.iter().map(|&d| d as i64).sum();
    Ok(VideoMp4 {
        first_pts: packets[0].pts,
        end_pts: packets[0].pts + total,
        samples: packets.len(),
        bytes: data_start + payload,
        skipped_leading: start,
    })
}

/// Per-track sample tables.
struct TrackTables {
    sizes: Vec<u32>,
    durations: Vec<u32>,
    timescale: u32,
    /// 1-based sync sample numbers; `None` = every sample is a sync sample.
    sync: Option<Vec<u32>>,
}

/// A run of consecutive samples of one track stored together in `mdat`.
#[derive(Debug, Clone, PartialEq)]
struct Chunk {
    /// 0 = video, 1.. = audio tracks in order.
    track: usize,
    first: usize,
    count: usize,
    /// Start time of the chunk's first sample, seconds.
    start: f64,
}

/// Split every track into ~`CHUNK_SECS` chunks and order them by start
/// time (video first on ties), so playback reads each track from nearby.
fn plan_chunks(tracks: &[&TrackTables]) -> Vec<Chunk> {
    let mut chunks = Vec::new();
    for (track, t) in tracks.iter().enumerate() {
        let mut time = 0u64;
        let mut i = 0;
        while i < t.sizes.len() {
            let first = i;
            let start = time as f64 / t.timescale as f64;
            let mut span = 0u64;
            while i < t.sizes.len() && (span as f64) < CHUNK_SECS * t.timescale as f64 {
                span += t.durations[i] as u64;
                i += 1;
            }
            time += span;
            chunks.push(Chunk {
                track,
                first,
                count: i - first,
                start,
            });
        }
    }
    chunks.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.track.cmp(&b.track)));
    chunks
}

/// File offset of every chunk, given where sample data begins.
fn chunk_offsets(chunks: &[Chunk], tracks: &[&TrackTables], data_start: u64) -> Vec<u64> {
    let mut at = data_start;
    chunks
        .iter()
        .map(|c| {
            let here = at;
            at += tracks[c.track].sizes[c.first..c.first + c.count]
                .iter()
                .map(|&s| s as u64)
                .sum::<u64>();
            here
        })
        .collect()
}

/// Size of an Annex B access unit once converted by [`annexb_to_avcc`].
fn avcc_len(data: &[u8]) -> u32 {
    annexb_nals(data)
        .filter(|nal| {
            !matches!(
                nal.first().map(|h| h & 0x1F),
                None | Some(NAL_SPS | NAL_PPS | NAL_AUD)
            )
        })
        .map(|nal| 4 + nal.len() as u32)
        .sum()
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

/// `esds` for AAC-LC: ES_Descriptor › DecoderConfigDescriptor (MPEG-4
/// audio) › DecoderSpecificInfo (AudioSpecificConfig) + SLConfig.
fn esds_box(track_id: u16, sample_rate: u32, channels: u16, avg_bitrate: u32) -> Vec<u8> {
    let asc = super::aac::audio_specific_config(sample_rate, channels).unwrap_or([0x11, 0x90]);
    let desc = |tag: u8, body: &[u8]| {
        let mut d = vec![tag, body.len() as u8];
        d.extend_from_slice(body);
        d
    };
    let dsi = desc(0x05, &asc);
    let mut dcd = vec![0x40, 0x15]; // MPEG-4 Audio, AudioStream
    dcd.extend_from_slice(&[0, 0x18, 0]); // bufferSizeDB 6144 (one frame per channel)
    dcd.extend_from_slice(&avg_bitrate.to_be_bytes()); // maxBitrate
    dcd.extend_from_slice(&avg_bitrate.to_be_bytes()); // avgBitrate
    dcd.extend_from_slice(&dsi);
    let mut es = track_id.to_be_bytes().to_vec();
    es.push(0); // no stream dependence / URL / OCR
    es.extend_from_slice(&desc(0x04, &dcd));
    es.extend_from_slice(&desc(0x06, &[0x02]));
    full_bx(b"esds", 0, 0, &desc(0x03, &es))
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

/// Media duration in the track's own timescale.
fn media_duration(t: &TrackTables) -> u64 {
    t.durations.iter().map(|&d| d as u64).sum()
}

/// Duration in the movie timescale.
fn movie_duration(t: &TrackTables) -> u64 {
    (media_duration(t) as u128 * TIMESCALE as u128 / t.timescale as u128) as u64
}

#[allow(clippy::too_many_arguments)]
fn moov_box(
    width: u32,
    height: u32,
    avcc: &[u8],
    video: &TrackTables,
    audio: &[AudioTrackInput],
    audio_tables: &[TrackTables],
    chunks: &[Chunk],
    offsets: &[u64],
) -> Vec<u8> {
    let tracks: Vec<&TrackTables> = std::iter::once(video).chain(audio_tables.iter()).collect();
    let duration = tracks.iter().map(|t| movie_duration(t)).max().unwrap_or(0);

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
    mvhd.extend_from_slice(&(tracks.len() as u32 + 1).to_be_bytes()); // next_track_ID
    let mut moov = full_bx(b"mvhd", 1, 0, &mvhd);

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
    moov.extend(trak_box(
        1,
        TrackKind::Video { width, height },
        video,
        &bx(b"avc1", &avc1),
        "",
        chunks,
        offsets,
        0,
    ));

    for (i, (a, t)) in audio.iter().zip(audio_tables).enumerate() {
        let track_id = i as u32 + 2;
        // Encoded at 96 kbps per channel (see `aac::AacEncoder::new`).
        let bitrate = 96_000 * a.channels as u32;
        let mut mp4a = Vec::new();
        mp4a.extend_from_slice(&[0; 6]);
        mp4a.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
        mp4a.extend_from_slice(&[0; 8]); // version, revision, vendor
        mp4a.extend_from_slice(&a.channels.to_be_bytes());
        mp4a.extend_from_slice(&16u16.to_be_bytes()); // samplesize
        mp4a.extend_from_slice(&[0; 4]); // pre_defined, reserved
        mp4a.extend_from_slice(&(a.sample_rate << 16).to_be_bytes());
        mp4a.extend_from_slice(&esds_box(
            track_id as u16,
            a.sample_rate,
            a.channels,
            bitrate,
        ));
        moov.extend(trak_box(
            track_id,
            TrackKind::Audio { default: i == 0 },
            t,
            &bx(b"mp4a", &mp4a),
            a.name,
            chunks,
            offsets,
            i + 1,
        ));
    }
    bx(b"moov", &moov)
}

enum TrackKind {
    Video {
        width: u32,
        height: u32,
    },
    /// Only the first audio track is the default (enabled) one, as ffmpeg
    /// marks it; the rest are alternates the editor's mixer still reads.
    Audio {
        default: bool,
    },
}

#[allow(clippy::too_many_arguments)]
fn trak_box(
    track_id: u32,
    kind: TrackKind,
    t: &TrackTables,
    sample_entry: &[u8],
    name: &str,
    chunks: &[Chunk],
    offsets: &[u64],
    chunk_track: usize,
) -> Vec<u8> {
    let is_video = matches!(kind, TrackKind::Video { .. });

    // tkhd v1: enabled + in movie (+ in preview) for the default tracks.
    let (flags, group, volume, w, h) = match kind {
        TrackKind::Video { width, height } => (3, 0u16, 0u16, width, height),
        TrackKind::Audio { default } => (if default { 3 } else { 2 }, 1, 0x0100, 0, 0),
    };
    let mut tkhd = Vec::new();
    tkhd.extend_from_slice(&[0; 16]);
    tkhd.extend_from_slice(&track_id.to_be_bytes());
    tkhd.extend_from_slice(&[0; 4]);
    tkhd.extend_from_slice(&movie_duration(t).to_be_bytes());
    tkhd.extend_from_slice(&[0; 8]);
    tkhd.extend_from_slice(&0u16.to_be_bytes()); // layer
    tkhd.extend_from_slice(&group.to_be_bytes()); // alternate_group
    tkhd.extend_from_slice(&volume.to_be_bytes());
    tkhd.extend_from_slice(&[0; 2]);
    push_matrix(&mut tkhd);
    tkhd.extend_from_slice(&(w << 16).to_be_bytes());
    tkhd.extend_from_slice(&(h << 16).to_be_bytes());
    let tkhd = full_bx(b"tkhd", 1, flags, &tkhd);

    // mdhd v1
    let mut mdhd = Vec::new();
    mdhd.extend_from_slice(&[0; 16]);
    mdhd.extend_from_slice(&t.timescale.to_be_bytes());
    mdhd.extend_from_slice(&media_duration(t).to_be_bytes());
    mdhd.extend_from_slice(&0x55C4u16.to_be_bytes()); // language "und"
    mdhd.extend_from_slice(&[0; 2]);
    let mdhd = full_bx(b"mdhd", 1, 0, &mdhd);

    let mut hdlr = Vec::new();
    hdlr.extend_from_slice(&[0; 4]);
    hdlr.extend_from_slice(if is_video { b"vide" } else { b"soun" });
    hdlr.extend_from_slice(&[0; 12]);
    hdlr.extend_from_slice(if is_video {
        b"VideoHandler\0".as_slice()
    } else {
        b"SoundHandler\0".as_slice()
    });
    let hdlr = full_bx(b"hdlr", 0, 0, &hdlr);

    let media_header = if is_video {
        full_bx(b"vmhd", 0, 1, &[0; 8])
    } else {
        full_bx(b"smhd", 0, 0, &[0; 4])
    };
    let dref = full_bx(
        b"dref",
        0,
        0,
        &[&1u32.to_be_bytes()[..], &full_bx(b"url ", 0, 1, &[])].concat(),
    );
    let dinf = bx(b"dinf", &dref);

    let stsd = full_bx(
        b"stsd",
        0,
        0,
        &[&1u32.to_be_bytes()[..], sample_entry].concat(),
    );

    // stts: run-length encoded durations
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in &t.durations {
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

    // This track's chunks, in file order (= time order).
    let mine: Vec<(usize, u64)> = chunks
        .iter()
        .zip(offsets)
        .filter(|(c, _)| c.track == chunk_track)
        .map(|(c, &o)| (c.count, o))
        .collect();
    // stsc: a new entry wherever samples-per-chunk changes.
    let mut stsc_entries: Vec<(u32, u32)> = Vec::new();
    for (i, &(count, _)) in mine.iter().enumerate() {
        if stsc_entries.last().map(|&(_, n)| n) != Some(count as u32) {
            stsc_entries.push((i as u32 + 1, count as u32));
        }
    }
    let mut stsc = (stsc_entries.len() as u32).to_be_bytes().to_vec();
    for (first, n) in stsc_entries {
        stsc.extend_from_slice(&first.to_be_bytes());
        stsc.extend_from_slice(&n.to_be_bytes());
        stsc.extend_from_slice(&1u32.to_be_bytes());
    }
    let stsc = full_bx(b"stsc", 0, 0, &stsc);

    let mut stsz = 0u32.to_be_bytes().to_vec();
    stsz.extend_from_slice(&(t.sizes.len() as u32).to_be_bytes());
    for s in &t.sizes {
        stsz.extend_from_slice(&s.to_be_bytes());
    }
    let stsz = full_bx(b"stsz", 0, 0, &stsz);

    let mut co64 = (mine.len() as u32).to_be_bytes().to_vec();
    for &(_, o) in &mine {
        co64.extend_from_slice(&o.to_be_bytes());
    }
    let co64 = full_bx(b"co64", 0, 0, &co64);

    let mut stbl = [stsd, stts].concat();
    if let Some(sync) = &t.sync {
        let mut stss = (sync.len() as u32).to_be_bytes().to_vec();
        for k in sync {
            stss.extend_from_slice(&k.to_be_bytes());
        }
        stbl.extend(full_bx(b"stss", 0, 0, &stss));
    }
    stbl.extend([stsc, stsz, co64].concat());
    let stbl = bx(b"stbl", &stbl);
    let minf = bx(b"minf", &[media_header, dinf, stbl].concat());
    let mdia = bx(b"mdia", &[mdhd, hdlr, minf].concat());

    // Track name where ffmpeg puts a stream title (udta › name), which is
    // what the editor's probe reads for its mixer labels.
    let mut trak = [tkhd, mdia].concat();
    let name: String = name.chars().filter(|c| !c.is_control()).take(128).collect();
    if !name.is_empty() {
        trak.extend(bx(b"udta", &bx(b"name", name.as_bytes())));
    }
    bx(b"trak", &trak)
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

    /// Top-level box (type, size, offset) walk.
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

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("clippy-mp4-{name}-{}.mp4", std::process::id()))
    }

    #[test]
    fn a_refused_write_is_told_apart_from_an_unsupported_stream() {
        let packets = vec![pkt(0, true, au(&[SPS, PPS, IDR]))];
        // A folder that isn't there: the write is what fails.
        let nowhere = std::env::temp_dir()
            .join(format!("clippy-mp4-missing-{}", std::process::id()))
            .join("clip.mp4");
        let err = write_mp4(&packets, 1920, 1080, &[], &nowhere).unwrap_err();
        assert!(is_write_failure(&err), "{err}");
        // No keyframe: nothing was written, the stream is the problem.
        let no_key = vec![pkt(0, false, au(&[IDR]))];
        let err = write_mp4(&no_key, 1920, 1080, &[], &temp("nokey")).unwrap_err();
        assert!(!is_write_failure(&err), "{err}");
    }

    #[test]
    fn avcc_sample_drops_parameter_sets_and_aud() {
        let mut out = Vec::new();
        let unit = au(&[&[0x09, 0x10], SPS, PPS, IDR]);
        annexb_to_avcc(&unit, &mut out);
        assert_eq!(out, [&(IDR.len() as u32).to_be_bytes()[..], IDR].concat());
        // The precomputed size matches the conversion.
        assert_eq!(avcc_len(&unit) as usize, out.len());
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
    fn esds_carries_the_audio_specific_config() {
        let e = esds_box(2, 48_000, 2, 192_000);
        assert_eq!(&e[4..8], b"esds");
        // ES_Descriptor tag, then the AudioSpecificConfig 0x1190 inside.
        assert_eq!(e[12], 0x03);
        assert!(e.windows(4).any(|w| w == [0x05, 0x02, 0x11, 0x90]));
    }

    #[test]
    fn chunks_interleave_by_time() {
        let video = TrackTables {
            sizes: vec![1; 60],
            durations: vec![TIMESCALE / 60; 60],
            timescale: TIMESCALE,
            sync: Some(vec![1]),
        };
        let audio = TrackTables {
            sizes: vec![1; 47],
            durations: vec![1024; 47],
            timescale: 48_000,
            sync: None,
        };
        let chunks = plan_chunks(&[&video, &audio]);
        // ~½ s chunks: two per track, in time order, both tracks opening
        // the file together (video first on the tie) rather than one
        // track's data all ahead of the other's.
        assert_eq!(chunks.len(), 4);
        assert_eq!((chunks[0].track, chunks[1].track), (0, 1));
        assert!(chunks.windows(2).all(|w| w[0].start <= w[1].start));
        // Every sample lands in exactly one chunk.
        assert_eq!(
            chunks
                .iter()
                .filter(|c| c.track == 0)
                .map(|c| c.count)
                .sum::<usize>(),
            60
        );
        assert_eq!(
            chunks
                .iter()
                .filter(|c| c.track == 1)
                .map(|c| c.count)
                .sum::<usize>(),
            47
        );
    }

    #[test]
    fn rejects_out_of_order_timestamps() {
        let path = temp("order");
        let p = [
            pkt(0, true, au(&[SPS, PPS, IDR])),
            pkt(2, false, au(&[P])),
            pkt(1, false, au(&[P])),
        ];
        assert!(write_video_mp4(&p, 64, 64, &path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn writes_moov_first_with_offsets_into_mdat() {
        let path = temp("layout");
        let frame = TIMESCALE as i64 / 60;
        let p = [
            pkt(5 * frame, false, au(&[P])), // trimmed: before the first IDR
            pkt(6 * frame, true, au(&[SPS, PPS, IDR])),
            pkt(7 * frame, false, au(&[P])),
            pkt(9 * frame, false, au(&[P])), // a skipped slot: longer gap
        ];
        let aac_a = [0xAAu8; 10];
        let aac_b = [0xBBu8; 12];
        let audio = [AudioTrackInput {
            name: "Game",
            sample_rate: 48_000,
            channels: 2,
            frames: vec![&aac_a, &aac_b],
        }];
        let info = write_mp4(&p, 1920, 1080, &audio, &path).unwrap();
        assert_eq!(info.skipped_leading, 1);
        assert_eq!(info.samples, 3);
        assert_eq!(info.first_pts, 6 * frame);
        assert_eq!(info.end_pts, 11 * frame); // durations 1, 2, 2 frames

        let buf = std::fs::read(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(info.bytes as usize, buf.len());
        let top = boxes(&buf);
        let kinds: Vec<&[u8; 4]> = top.iter().map(|(k, _, _)| k).collect();
        assert_eq!(kinds, vec![b"ftyp", b"moov", b"mdat"]);
        assert_eq!(top.iter().map(|(_, s, _)| s).sum::<u64>(), buf.len() as u64);
        let (_, mdat_size, mdat_at) = top[2];
        let video_bytes: usize = [IDR.len(), P.len(), P.len()].iter().map(|l| l + 4).sum();
        assert_eq!(mdat_size as usize, 16 + video_bytes + 22);

        // Every co64 offset points at a sample inside mdat; the video's
        // first sample is the length-prefixed IDR, the audio's is frame A.
        let moov = &buf[top[1].2..top[1].2 + top[1].1 as usize];
        let offsets: Vec<usize> = moov
            .windows(4)
            .enumerate()
            .filter(|(_, w)| *w == b"co64")
            .map(|(i, _)| {
                let at = i + 12; // skip type, version/flags, entry_count
                u64::from_be_bytes(moov[at..at + 8].try_into().unwrap()) as usize
            })
            .collect();
        assert_eq!(offsets.len(), 2);
        assert!(offsets.iter().all(|&o| o >= mdat_at + 16 && o < buf.len()));
        assert_eq!(&buf[offsets[0] + 4..offsets[0] + 4 + IDR.len()], IDR);
        assert_eq!(&buf[offsets[1]..offsets[1] + 10], &aac_a);
        // The track name rides in udta › name.
        assert!(moov.windows(8).any(|w| w == b"nameGame"));
    }
}
