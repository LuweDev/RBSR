//! Fast-start MP4 writer for one AV1 or H.264 track and any number of AAC tracks.

use std::io::{self, Write};

use crate::ring::Codec;
pub mod trim;

pub struct VideoTrack<'a> {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Codec configuration record body (av1C payload or avcC payload).
    pub config: Vec<u8>,
    pub samples: Vec<Sample<'a>>,
    /// Display length of each sample in whole frame periods (1 normally; more across a capture gap).
    pub durs: Vec<u32>,
    /// Leading decoded-but-hidden frames.
    pub skip: u32,
}

pub struct AudioTrack<'a> {
    pub name: String,
    pub samples: Vec<Sample<'a>>,
    /// Samples (at 48 kHz) to hide at the start of the first AAC frame.
    pub skip: u32,
    /// Seconds of nothing before the first sample (the source started after the clip).
    pub delay: f64,
    pub enabled: bool,
}

#[derive(Clone, Copy)]
pub struct Sample<'a> {
    pub data: SampleData<'a>,
    pub size: u32,
    pub key: bool,
}

/// Sample bytes, straight from the replay buffer. Conversions happen while the file is written, one sample at a
/// time, so a long save never holds a second copy of the clip in memory.
#[derive(Clone, Copy)]
pub enum SampleData<'a> {
    /// Written as is.
    Raw(&'a [u8]),
    /// H.264 Annex B, written as length-prefixed NAL units.
    AnnexB(&'a [u8]),
    /// AV1 OBUs, written without temporal delimiters and padding.
    Av1(&'a [u8]),
}

struct B(Vec<u8>);
impl B {
    fn new() -> B {
        B(Vec::with_capacity(256))
    }
    // Build nested boxes directly in their final buffer, fixing lengths on exit.
    fn begin(&mut self, kind: &[u8; 4]) -> usize {
        let start = self.0.len();
        self.u32(0).bytes(kind);
        start
    }
    fn finish(&mut self, start: usize) {
        let size = (self.0.len() - start) as u32;
        self.0[start..start + 4].copy_from_slice(&size.to_be_bytes());
    }
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
    fn zeros(&mut self, n: usize) -> &mut Self {
        self.0.extend(std::iter::repeat_n(0u8, n));
        self
    }
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 8);
    v.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

fn full(kind: &[u8; 4], ver: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(body.len() + 4);
    b.push(ver);
    b.extend_from_slice(&flags.to_be_bytes()[1..]);
    b.extend_from_slice(body);
    boxed(kind, &b)
}

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

fn mp4_time() -> u64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    unix + 2_082_844_800
}

struct TrackLayout<'a> {
    id: u32,
    timescale: u32,
    delta: u32,
    /// Per-sample durations in timescale units; None = all `delta`.
    durs: Option<Vec<u32>>,
    samples: &'a [Sample<'a>],
    keys: Option<Vec<u32>>, // 1-based sync sample numbers; None = all sync
    media_skip: u64,        // edit list media_time in track timescale
    delay_secs: f64,
    duration_media: u64,
    /// The movie ends here (movie timescale). Sound is stored in whole packets, so the last ones run past it.
    movie_end: u64,
}

fn stbl(out: &mut B, stsd: Vec<u8>, t: &TrackLayout) -> usize {
    let n = t.samples.len() as u32;
    let start = out.begin(b"stbl");
    let stts = match &t.durs {
        None => full(b"stts", 0, 0, &B::new().u32(1).u32(n).u32(t.delta).0),
        Some(d) => {
            let mut runs: Vec<(u32, u32)> = Vec::new();
            for &x in d {
                match runs.last_mut() {
                    Some(r) if r.1 == x => r.0 += 1,
                    _ => runs.push((1, x)),
                }
            }
            let mut b = B::new();
            b.u32(runs.len() as u32);
            for (c, x) in runs {
                b.u32(c).u32(x);
            }
            full(b"stts", 0, 0, &b.0)
        }
    };
    let stsc = full(b"stsc", 0, 0, &B::new().u32(1).u32(1).u32(1).u32(1).0);
    out.bytes(&stsd).bytes(&stts);
    if let Some(k) = &t.keys {
        let stss = out.begin(b"stss");
        out.u32(0).u32(k.len() as u32);
        for &x in k {
            out.u32(x);
        }
        out.finish(stss);
    }
    out.bytes(&stsc);
    let stsz = out.begin(b"stsz");
    out.u32(0).u32(0).u32(n);
    for s in t.samples {
        out.u32(s.size);
    }
    out.finish(stsz);
    let co64 = out.begin(b"co64");
    out.u32(0).u32(n);
    let offsets = out.0.len();
    out.zeros(t.samples.len() * 8);
    out.finish(co64);
    out.finish(start);
    offsets
}

fn trak(
    out: &mut B,
    t: &TrackLayout,
    movie_ts: u32,
    handler: &[u8; 4],
    name: &str,
    media_header: Vec<u8>,
    stsd: Vec<u8>,
    w: u32,
    h: u32,
    enabled: bool,
    alt_group: u16,
) -> usize {
    let now = mp4_time();
    let shown_media = t.duration_media.saturating_sub(t.media_skip);
    let delay = (t.delay_secs * movie_ts as f64).round() as u64;
    let movie_dur = (shown_media * movie_ts as u64 / t.timescale as u64)
        .min(t.movie_end.saturating_sub(delay).max(1));
    let mut tk = B::new();
    tk.u64(now)
        .u64(now)
        .u32(t.id)
        .u32(0)
        .u64(movie_dur + delay)
        .zeros(8)
        .u16(0)
        .u16(alt_group)
        .u16(if handler == b"soun" { 0x0100 } else { 0 })
        .u16(0);
    for m in MATRIX {
        tk.u32(m);
    }
    tk.u32(w << 16).u32(h << 16);
    let tkhd = full(b"tkhd", 1, if enabled { 3 } else { 2 }, &tk.0);
    let mut el = B::new();
    if delay > 0 {
        el.u32(2).u64(delay).u64(u64::MAX).u16(1).u16(0);
    } else {
        el.u32(1);
    }
    el.u64(movie_dur).u64(t.media_skip).u16(1).u16(0);
    let edts = boxed(b"edts", &full(b"elst", 1, 0, &el.0));
    let mdhd = full(
        b"mdhd",
        1,
        0,
        &B::new()
            .u64(now)
            .u64(now)
            .u32(t.timescale)
            .u64(t.duration_media)
            .u16(0x55c4)
            .u16(0)
            .0,
    );
    let mut hd = B::new();
    hd.u32(0)
        .bytes(handler)
        .zeros(12)
        .bytes(name.as_bytes())
        .u8(0);
    let hdlr = full(b"hdlr", 0, 0, &hd.0);
    let dref = full(
        b"dref",
        0,
        0,
        &cat(&[1u32.to_be_bytes().to_vec(), full(b"url ", 0, 1, &[])]),
    );
    let dinf = boxed(b"dinf", &dref);
    let trak = out.begin(b"trak");
    out.bytes(&tkhd).bytes(&edts);
    let mdia = out.begin(b"mdia");
    out.bytes(&mdhd).bytes(&hdlr);
    let minf = out.begin(b"minf");
    out.bytes(&media_header).bytes(&dinf);
    let offsets = stbl(out, stsd, t);
    out.finish(minf);
    out.finish(mdia);
    out.finish(trak);
    offsets
}

fn video_stsd(v: &VideoTrack) -> Vec<u8> {
    let mut e = B::new();
    e.zeros(6)
        .u16(1)
        .zeros(16)
        .u16(v.width as u16)
        .u16(v.height as u16)
        .u32(0x0048_0000)
        .u32(0x0048_0000)
        .u32(0)
        .u16(1);
    let mut name = [0u8; 32];
    let n = b"RBSR";
    name[0] = n.len() as u8;
    name[1..=n.len()].copy_from_slice(n);
    e.bytes(&name).u16(0x18).u16(0xffff);
    let (kind, cfg) = match v.codec {
        Codec::Av1 => (b"av01", boxed(b"av1C", &v.config)),
        Codec::H264 => (b"avc1", boxed(b"avcC", &v.config)),
    };
    // colr nclx: BT.709, limited range
    let colr = boxed(
        b"colr",
        &B::new().bytes(b"nclx").u16(1).u16(1).u16(1).u8(0).0,
    );
    let pasp = boxed(b"pasp", &B::new().u32(1).u32(1).0);
    let entry = boxed(kind, &cat(&[e.0, cfg, colr, pasp]));
    full(b"stsd", 0, 0, &cat(&[1u32.to_be_bytes().to_vec(), entry]))
}

/// AudioSpecificConfig for AAC-LC 48 kHz stereo.
const ASC: [u8; 2] = [0x11, 0x90];

fn audio_stsd(bitrate: u32) -> Vec<u8> {
    let mut e = B::new();
    e.zeros(6)
        .u16(1)
        .zeros(8)
        .u16(2)
        .u16(16)
        .u16(0)
        .u16(0)
        .u32(48000 << 16);
    // esds
    let dsi = cat(&[vec![0x05, ASC.len() as u8], ASC.to_vec()]);
    let mut dcd = B::new();
    dcd.u8(0x40)
        .u8(0x15)
        .u8(0)
        .u16(0)
        .u32(bitrate)
        .u32(bitrate)
        .bytes(&dsi);
    let dcd = cat(&[vec![0x04, dcd.0.len() as u8], dcd.0]);
    let sl = vec![0x06, 0x01, 0x02];
    let mut es = B::new();
    es.u16(1).u8(0).bytes(&dcd).bytes(&sl);
    let es = cat(&[vec![0x03, es.0.len() as u8], es.0]);
    let esds = full(b"esds", 0, 0, &es);
    let entry = boxed(b"mp4a", &cat(&[e.0, esds]));
    full(b"stsd", 0, 0, &cat(&[1u32.to_be_bytes().to_vec(), entry]))
}

// AAC packets all advance on the same 1024/48000 clock. Merge the two
// ordered timelines in integer units, video first on ties. Use the same walk
// to fill the offset table and write the media, with only per-track scratch.
// A source that joined late is stored from the moment it is heard, not from the
// start of the file, so players never have to read from two distant places.
fn interleave(
    v: &VideoTrack,
    audio: &[AudioTrack],
    mut emit: impl FnMut(usize, usize, &Sample) -> io::Result<()>,
) -> io::Result<()> {
    let hidden: u64 = (0..v.skip as usize)
        .map(|i| v.durs.get(i).copied().unwrap_or(1).max(1) as u64)
        .sum();
    let hidden = hidden as f64 / v.fps.max(1) as f64;
    let mut active: Vec<_> = audio
        .iter()
        .enumerate()
        .filter(|(_, a)| !a.samples.is_empty())
        .map(|(t, a)| {
            let first = (hidden + a.delay) * 48000. - a.skip as f64;
            (t, a, (first / 1024.).round().max(0.) as usize)
        })
        .collect();
    let mut a = 0usize;
    let mut vt = 0u64;
    let mut vi = 0;
    while vi < v.samples.len() || !active.is_empty() {
        if vi < v.samples.len()
            && (active.is_empty() || vt * 48000 <= a as u64 * 1024 * v.fps as u64)
        {
            emit(0, vi, &v.samples[vi])?;
            vt += v.durs.get(vi).copied().unwrap_or(1).max(1) as u64;
            vi += 1;
        } else {
            for &(t, track, first) in &active {
                if let Some(i) = a.checked_sub(first) {
                    emit(t + 1, i, &track.samples[i])?;
                }
            }
            a += 1;
            active.retain(|(_, track, first)| a < first + track.samples.len());
        }
    }
    Ok(())
}

/// Writes the file. `reserve` is called once with the exact file size before anything is written, so the caller
/// can allocate the space up front (one contiguous run on disk, and a full disk fails before any writing).
pub fn write<W: Write>(
    out: &mut W,
    v: &VideoTrack,
    audio: &[AudioTrack],
    audio_bitrate: u32,
    reserve: impl FnOnce(&mut W, u64) -> io::Result<()>,
) -> io::Result<u64> {
    const MOVIE_TS: u32 = 1000;
    let vts = v.fps * 1000;
    let vdelta = 1000;
    let ftyp = boxed(
        b"ftyp",
        &B::new()
            .bytes(b"isom")
            .u32(0x200)
            .bytes(b"isom")
            .bytes(b"iso6")
            .bytes(if v.codec == Codec::Av1 {
                b"av01"
            } else {
                b"avc1"
            })
            .bytes(b"mp41")
            .0,
    );

    let vdurs: Vec<u32> = (0..v.samples.len())
        .map(|i| v.durs.get(i).copied().unwrap_or(1).max(1) * vdelta)
        .collect();
    let vskip: u64 = vdurs.iter().take(v.skip as usize).map(|&d| d as u64).sum();
    let duration_media: u64 = vdurs.iter().map(|&d| d as u64).sum();
    let movie_end = (duration_media - vskip) * MOVIE_TS as u64 / vts as u64;
    let mut layouts: Vec<TrackLayout> = Vec::new();
    layouts.push(TrackLayout {
        id: 1,
        timescale: vts,
        delta: vdelta,
        durs: if vdurs.iter().all(|&d| d == vdelta) {
            None
        } else {
            Some(vdurs)
        },
        samples: &v.samples,
        keys: Some(
            v.samples
                .iter()
                .enumerate()
                .filter(|(_, s)| s.key)
                .map(|(i, _)| i as u32 + 1)
                .collect(),
        ),
        media_skip: vskip,
        delay_secs: 0.0,
        duration_media,
        movie_end,
    });
    for (ti, a) in audio.iter().enumerate() {
        layouts.push(TrackLayout {
            id: ti as u32 + 2,
            timescale: 48000,
            delta: 1024,
            durs: None,
            samples: &a.samples,
            keys: None,
            media_skip: a.skip as u64,
            delay_secs: a.delay,
            duration_media: a.samples.len() as u64 * 1024,
            movie_end,
        });
    }

    // Reserve room for sample sizes, 64-bit offsets and container headers.
    let capacity = layouts.iter().map(|t| t.samples.len() * 12 + 1024).sum();
    let mut moov = B(Vec::with_capacity(capacity));
    let mut offsets = vec![0usize; layouts.len()];
    let root = moov.begin(b"moov");
    {
        let now = mp4_time();
        let mut mv = B::new();
        mv.u64(now)
            .u64(now)
            .u32(MOVIE_TS)
            .u64(movie_end)
            .u32(0x10000)
            .u16(0x100)
            .zeros(10);
        for m in MATRIX {
            mv.u32(m);
        }
        mv.zeros(24).u32(layouts.len() as u32 + 1);
        let mvhd = full(b"mvhd", 1, 0, &mv.0);
        moov.bytes(&mvhd);
        let vmhd = full(b"vmhd", 0, 1, &B::new().zeros(8).0);
        offsets[0] = trak(
            &mut moov,
            &layouts[0],
            MOVIE_TS,
            b"vide",
            "Video",
            vmhd,
            video_stsd(v),
            v.width,
            v.height,
            true,
            0,
        );
        // Media Foundation (Windows players) plays the first audio stream it lists, which is the last audio box,
        // and ignores the enabled flag; so the mix goes last. Other players follow the enabled flag.
        for (ti, a) in audio.iter().enumerate().rev() {
            let smhd = full(b"smhd", 0, 0, &B::new().zeros(4).0);
            offsets[ti + 1] = trak(
                &mut moov,
                &layouts[ti + 1],
                MOVIE_TS,
                b"soun",
                &a.name,
                smhd,
                audio_stsd(audio_bitrate),
                0,
                0,
                a.enabled,
                1,
            );
        }
    }
    moov.finish(root);
    let mdat_hdr = 16u64;
    let data_start = ftyp.len() as u64 + moov.0.len() as u64 + mdat_hdr;
    let mut off = data_start;
    interleave(v, audio, |t, i, s| {
        let pos = offsets[t] + i * 8;
        moov.0[pos..pos + 8].copy_from_slice(&off.to_be_bytes());
        off += s.size as u64;
        Ok(())
    })?;
    let data_len = off - data_start;
    reserve(out, off)?;
    out.write_all(&ftyp)?;
    out.write_all(&moov.0)?;
    drop(moov);
    out.write_all(&1u32.to_be_bytes())?;
    out.write_all(b"mdat")?;
    out.write_all(&(data_len + mdat_hdr).to_be_bytes())?;
    interleave(v, audio, |_, _, s| {
        // Converted straight into the writer's buffer: no scratch copy of each sample.
        let n = write_sample(out, s.data)?;
        // The offsets in moov were laid out from these sizes: a mismatch would corrupt every later sample.
        if n != s.size as usize {
            return Err(io::Error::other("sample size changed while writing"));
        }
        Ok(())
    })?;
    Ok(off)
}

// ------------------------------------------------------------------------------------------------ bitstreams

/// Calls `keep` with each OBU that belongs in an MP4 sample (everything but temporal delimiters and padding).
/// None if the data is malformed.
fn av1_kept(b: &[u8], mut keep: impl FnMut(&[u8])) -> Option<()> {
    let mut p = 0;
    while p < b.len() {
        let hdr = b[p];
        let ty = (hdr >> 3) & 15;
        let drop = ty == 2 || ty == 15;
        if hdr & 2 == 0 {
            // No size field: the OBU runs to the end.
            if !drop {
                keep(&b[p..]);
            }
            return Some(());
        }
        let mut q = p + 1 + (hdr & 4 != 0) as usize;
        let (len, n) = leb128(b.get(q..)?)?;
        q += n;
        let end = q.checked_add(usize::try_from(len).ok()?)?;
        if end > b.len() {
            return None;
        }
        if !drop {
            keep(&b[p..end]);
        }
        p = end;
    }
    Some(())
}

/// Size of an AV1 sample once stripped for MP4; None if malformed.
pub fn av1_stripped_len(b: &[u8]) -> Option<usize> {
    let mut n = 0;
    av1_kept(b, |o| n += o.len())?;
    Some(n)
}

/// Writes one sample in its MP4 form. Returns the number of bytes written.
fn write_sample<W: Write>(out: &mut W, d: SampleData) -> io::Result<usize> {
    let mut n = 0;
    let mut err = None;
    match d {
        SampleData::Raw(b) => {
            out.write_all(b)?;
            n = b.len();
        }
        SampleData::AnnexB(b) => h264_nals(b, |nal| {
            if nal[0] & 0x1f == 9 {
                return true;
            }
            match out
                .write_all(&(nal.len() as u32).to_be_bytes())
                .and_then(|_| out.write_all(nal))
            {
                Ok(()) => {
                    n += 4 + nal.len();
                    true
                }
                Err(e) => {
                    err = Some(e);
                    false
                }
            }
        }),
        SampleData::Av1(b) => {
            let _ = av1_kept(b, |o| {
                if err.is_none() {
                    match out.write_all(o) {
                        Ok(()) => n += o.len(),
                        Err(e) => err = Some(e),
                    }
                }
            });
        }
    }
    match err {
        Some(e) => Err(e),
        None => Ok(n),
    }
}

fn leb128(b: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for (i, &byte) in b.iter().take(8).enumerate() {
        v |= ((byte & 0x7f) as u64) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

/// Walks the OBUs of a temporal unit: `f(type, whole OBU, payload)` until it returns false.
fn av1_obus<'a>(b: &'a [u8], mut f: impl FnMut(u8, &'a [u8], &'a [u8]) -> bool) {
    let mut p = 0;
    while p < b.len() {
        let hdr = b[p];
        let q0 = p + 1 + (hdr & 4 != 0) as usize;
        let (q, end) = if hdr & 2 == 0 {
            (q0, b.len())
        } else {
            let Some((len, n)) = b.get(q0..).and_then(leb128) else {
                return;
            };
            let Some(end) = usize::try_from(len)
                .ok()
                .and_then(|l| (q0 + n).checked_add(l))
            else {
                return;
            };
            (q0 + n, end)
        };
        if q > b.len() || end > b.len() || !f((hdr >> 3) & 15, &b[p..end], &b[q..end]) {
            return;
        }
        p = end;
    }
}

/// Read both pieces of capture metadata during one walk up to the first frame.
/// Borrow the sequence header so callers can compare it without allocating.
pub fn av1_frame_info(b: &[u8]) -> (Option<bool>, Option<&[u8]>) {
    let (mut key, mut seq) = (None, None);
    av1_obus(b, |ty, obu, pl| {
        if ty == 1 && obu[0] & 2 != 0 && seq.is_none() {
            seq = Some(obu);
        }
        if ty == 3 || ty == 6 {
            // show_existing_frame, then the two frame_type bits (0 = KEY_FRAME).
            key = pl.first().map(|&x| x & 0xe0 == 0);
            return false;
        }
        true
    });
    (key, seq)
}

/// The temporal unit with `seq` (a sequence header OBU) put in after its temporal delimiter, for keyframes the
/// encoder sent without one.
pub fn av1_with_seq(b: &[u8], seq: &[u8], v: &mut Vec<u8>) {
    let mut at = 0;
    av1_obus(b, |ty, o, _| {
        if ty == 2 {
            at += o.len();
        }
        false
    });
    v.clear();
    v.extend_from_slice(&b[..at]);
    v.extend_from_slice(seq);
    v.extend_from_slice(&b[at..]);
}

struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}
impl Bits<'_> {
    fn get(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            let byte = self.b.get(self.pos / 8).copied().unwrap_or(0);
            v = (v << 1) | ((byte >> (7 - self.pos % 8)) & 1) as u32;
            self.pos += 1;
        }
        v
    }
    fn uvlc(&mut self) -> u32 {
        let mut lz = 0;
        while self.get(1) == 0 && lz < 32 {
            lz += 1;
        }
        if lz >= 32 {
            u32::MAX
        } else {
            self.get(lz) + ((1u32 << lz) - 1)
        }
    }
}

/// av1C payload (4 bytes + the sequence header OBU), from a sequence header OBU.
pub fn av1c(seq: &[u8]) -> Vec<u8> {
    let ext = seq.first().is_some_and(|&h| h & 4 != 0);
    let mut q = 1 + ext as usize;
    let (_, n) = leb128(seq.get(q..).unwrap_or(&[])).unwrap_or((0, 1));
    q += n;
    let mut r = Bits {
        b: seq.get(q..).unwrap_or(&[]),
        pos: 0,
    };
    let profile = r.get(3);
    let _still = r.get(1);
    let reduced = r.get(1);
    let (mut level, mut tier) = (0, 0);
    if reduced == 1 {
        level = r.get(5);
    } else {
        let timing = r.get(1);
        let mut decoder_model = 0;
        let mut buf_delay_len = 0;
        if timing == 1 {
            r.get(32);
            r.get(32);
            if r.get(1) == 1 {
                r.uvlc();
            }
            decoder_model = r.get(1);
            if decoder_model == 1 {
                buf_delay_len = r.get(5) + 1;
                r.get(32);
                r.get(5);
                r.get(5);
            }
        }
        let initial_display = r.get(1);
        let cnt = r.get(5) + 1;
        for i in 0..cnt {
            r.get(12);
            let l = r.get(5);
            let t = if l > 7 { r.get(1) } else { 0 };
            if i == 0 {
                level = l;
                tier = t;
            }
            if decoder_model == 1 && r.get(1) == 1 {
                r.get(buf_delay_len);
                r.get(buf_delay_len);
                r.get(1);
            }
            if initial_display == 1 && r.get(1) == 1 {
                r.get(4);
            }
        }
    }
    let mut v = vec![
        0x81,
        ((profile << 5) | level) as u8,
        ((tier << 7) | (1 << 3) | (1 << 2)) as u8,
        0,
    ];
    // tier | high_bitdepth=0 | twelve_bit=0 | mono=0 | subsampling_x=1 | subsampling_y=1 | chroma_sample_position=0
    v.extend_from_slice(seq);
    v
}

/// NAL unit ranges in an H.264 Annex B access unit (start codes and trailing zeros removed, empty ones skipped).
fn h264_nals<'a>(b: &'a [u8], f: impl FnMut(&'a [u8]) -> bool) {
    h264_walk(b, false, f)
}

/// With `headers`, stops at the first slice and passes on only its header byte. The picture data after it,
/// nearly the whole access unit, is not searched.
fn h264_walk<'a>(b: &'a [u8], headers: bool, mut f: impl FnMut(&'a [u8]) -> bool) {
    let mut start: Option<usize> = None;
    let mut emit = |s: usize, mut e: usize| -> bool {
        while e > s && b[e - 1] == 0 {
            e -= 1;
        }
        e <= s || f(&b[s..e])
    };
    // Search for the common suffix of both Annex B prefixes. memchr selects the
    // vectorized implementation at runtime. The optional fourth zero is trimmed by emit.
    static PREFIX: std::sync::OnceLock<memchr::memmem::Finder<'static>> =
        std::sync::OnceLock::new();
    let prefix = PREFIX.get_or_init(|| memchr::memmem::Finder::new(&[0, 0, 1]));
    for i in prefix.find_iter(b) {
        if let Some(s) = start
            && !emit(s, i)
        {
            return;
        }
        start = Some(i + 3);
        if headers && b.get(i + 3).is_some_and(|h| matches!(h & 0x1f, 1..=5)) {
            f(&b[i + 3..i + 4]);
            return;
        }
    }
    match start {
        Some(s) => {
            emit(s, b.len());
        }
        None if !b.is_empty() => {
            emit(0, b.len());
        }
        None => {}
    }
}

/// Size of an access unit once written as 4-byte length prefixed NAL units (access unit delimiters dropped).
pub fn h264_avcc_len(b: &[u8]) -> usize {
    let mut n = 0;
    h264_nals(b, |nal| {
        if nal[0] & 0x1f != 9 {
            n += 4 + nal.len();
        }
        true
    });
    n
}

/// The SPS and PPS of an access unit (they come before its first slice, so the search stops there).
pub fn h264_param_sets(b: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    let (mut sps, mut pps) = (None, None);
    h264_walk(b, true, |nal| {
        match nal[0] & 0x1f {
            7 => sps = Some(nal),
            8 => pps = Some(nal),
            1..=5 => return false,
            _ => {}
        }
        true
    });
    (sps, pps)
}

/// Whether an access unit is an IDR picture, from its first slice. None if there is no slice.
pub fn h264_is_idr(b: &[u8]) -> Option<bool> {
    let mut idr = None;
    h264_walk(b, true, |nal| match nal[0] & 0x1f {
        5 => {
            idr = Some(true);
            false
        }
        1..=4 => {
            idr = Some(false);
            false
        }
        _ => true,
    });
    idr
}

pub fn avcc(sps: &[u8], pps: &[u8]) -> Vec<u8> {
    let mut v = vec![
        1,
        sps.get(1).copied().unwrap_or(100),
        sps.get(2).copied().unwrap_or(0),
        sps.get(3).copied().unwrap_or(40),
        0xff,
        0xe1,
    ];
    v.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    v.extend_from_slice(sps);
    v.push(1);
    v.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    v.extend_from_slice(pps);
    if matches!(sps.get(1), Some(100 | 110 | 122 | 144 | 244 | 44)) {
        v.extend_from_slice(&[0xfc | 1, 0xf8, 0xf8, 0]);
    }
    v
}

#[test]
fn annex_b_mixed_prefixes_and_emulation_prevention() {
    let data = [
        0, 0, 0, 1, 9, 240, 0, 0, 1, 0, 0, 0, 1, 103, 1, 0, 0, 3, 1, 2, 0, 0, 1, 104, 3, 0, 0, 1,
        101, 4, 0, 0,
    ];
    let mut dst = Vec::new();
    let n = write_sample(&mut dst, SampleData::AnnexB(&data)).unwrap();
    assert_eq!(n, h264_avcc_len(&data));
    assert_eq!(
        dst,
        [
            0, 0, 0, 7, 103, 1, 0, 0, 3, 1, 2, 0, 0, 0, 2, 104, 3, 0, 0, 0, 2, 101, 4
        ]
    );
    assert_eq!(h264_is_idr(&data), Some(true));
    let sets = (Some(&[103u8, 1, 0, 0, 3, 1, 2][..]), Some(&[104u8, 3][..]));
    assert_eq!(h264_param_sets(&data), sets);
    assert_eq!(h264_is_idr(&[0, 0, 1, 9, 16, 0, 0, 1, 65, 2]), Some(false));
    assert_eq!(h264_is_idr(&data[..21]), None);
    assert_eq!(h264_avcc_len(&[0, 0, 0, 0]), 0);
    assert_eq!(h264_avcc_len(&[65, 2]), 6);
}

#[test]
fn interleaved_tracks_have_correct_sample_offsets() {
    // At 30 fps the second picture at 16/30s is simultaneous with AAC packet 25.
    // The shorter stem ends before the tie. Each sample has a unique payload.
    fn sample(b: &u8) -> Sample<'_> {
        Sample {
            data: SampleData::Raw(std::slice::from_ref(b)),
            size: 1,
            key: true,
        }
    }
    let bytes: Vec<_> = (0..35).collect();
    let v = VideoTrack {
        codec: Codec::H264,
        width: 320,
        height: 240,
        fps: 30,
        config: vec![0; 30],
        samples: bytes[..3].iter().map(sample).collect(),
        durs: vec![16, 1, 1],
        skip: 0,
    };
    let audio: Vec<_> = [3..31, 31..35]
        .into_iter()
        .map(|range| AudioTrack {
            name: "Audio".into(),
            samples: bytes[range].iter().map(sample).collect(),
            skip: 0,
            delay: 0.,
            enabled: true,
        })
        .collect();
    let mut dst = Vec::new();
    let mut reserved = 0;
    let size = write(&mut dst, &v, &audio, 192000, |_, n| {
        reserved = n;
        Ok(())
    })
    .unwrap();
    assert_eq!(size, reserved);
    assert_eq!(size, dst.len() as u64);
    let mut expected = vec![0, 3, 31, 4, 32, 5, 33, 6, 34];
    expected.extend(7..28);
    expected.extend([1, 28, 29, 2, 30]);
    assert_eq!(&dst[dst.len() - 35..], &expected);
    let tables: Vec<_> = dst
        .windows(4)
        .enumerate()
        .filter(|(_, tag)| *tag == b"co64")
        .map(|(i, _)| i + 12)
        .collect();
    assert_eq!(tables.len(), 3);
    for (pos, range) in tables.into_iter().zip([0..3, 31..35, 3..31]) {
        let count = u32::from_be_bytes(dst[pos - 4..pos].try_into().unwrap()) as usize;
        assert_eq!(count, range.len());
        for (i, b) in bytes[range].iter().enumerate() {
            let at = pos + i * 8;
            let offset = u64::from_be_bytes(dst[at..at + 8].try_into().unwrap());
            assert_eq!(dst[offset as usize], *b);
        }
    }
}

#[test]
fn late_audio_is_stored_where_it_plays_and_ends_with_the_picture() {
    let sample = |b: &'static [u8]| Sample {
        data: SampleData::Raw(b),
        size: 1,
        key: true,
    };
    let v = VideoTrack {
        codec: Codec::H264,
        width: 320,
        height: 240,
        fps: 30,
        config: vec![0; 30],
        samples: vec![sample(b"v"); 90],
        durs: vec![1; 90],
        skip: 30,
    };
    let track = |b, n, skip, delay| AudioTrack {
        name: "Audio".into(),
        samples: vec![sample(b); n],
        skip,
        delay,
        enabled: true,
    };
    // One from the first keyframe on, one that joins a second into the visible part (packet 94, 2.005 s).
    let audio = [track(b"m", 142, 48000, 0.), track(b"s", 48, 0, 1.)];
    let mut dst = Vec::new();
    let size = write(&mut dst, &v, &audio, 192000, |_, _| Ok(())).unwrap();
    assert_eq!(size, dst.len() as u64);
    let media = &dst[dst.len() - 280..];
    assert_eq!(media.iter().filter(|&&b| b == b's').count(), 48);
    let first = media.iter().position(|&b| b == b's').unwrap();
    assert_eq!(media[..first].iter().filter(|&&b| b == b'v').count(), 61);
    // The edit list ends every track with the movie (2 s), though the packets run on a little.
    let edits: Vec<_> = dst
        .windows(4)
        .enumerate()
        .filter(|(_, tag)| *tag == b"elst")
        .map(|(i, _)| {
            let at = i + 12 + 20 * (dst[i + 11] as usize - 1);
            u64::from_be_bytes(dst[at..at + 8].try_into().unwrap())
        })
        .collect();
    assert_eq!(edits, [2000, 1000, 2000]);
}

#[test]
fn av1_frame_metadata_handles_delimiters_and_incomplete_units() {
    let key = [0x12, 0, 0x0a, 2, 11, 12, 0x32, 1, 0x10];
    assert_eq!(av1_frame_info(&key), (Some(true), Some(&key[2..6])));
    assert_eq!(av1_frame_info(&[0x32, 1, 0x30]), (Some(false), None));
    assert_eq!(av1_frame_info(&[0x0a, 2, 12]), (None, None));
    let mut restored = Vec::new();
    av1_with_seq(&[0x12, 0, 0x32, 1, 0x10], &key[2..6], &mut restored);
    assert_eq!(restored, key);
}
