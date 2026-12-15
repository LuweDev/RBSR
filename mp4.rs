//! Fast-start MP4 writer for one AV1 or H.264 track and any number of AAC tracks.

use std::io::{self, Write};

use crate::ring::Codec;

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

struct TrackLayout {
    id: u32,
    timescale: u32,
    delta: u32,
    /// Per-sample durations in timescale units; None = all `delta`.
    durs: Option<Vec<u32>>,
    sizes: Vec<u32>,
    offsets: Vec<u64>,
    keys: Option<Vec<u32>>, // 1-based sync sample numbers; None = all sync
    media_skip: u64,        // edit list media_time in track timescale
    delay_secs: f64,
    duration_media: u64,
}

fn stbl(stsd: Vec<u8>, t: &TrackLayout) -> Vec<u8> {
    let n = t.sizes.len() as u32;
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
    let mut sz = B::new();
    sz.u32(0).u32(n);
    for s in &t.sizes {
        sz.u32(*s);
    }
    let stsz = full(b"stsz", 0, 0, &sz.0);
    let mut co = B::new();
    co.u32(n);
    for o in &t.offsets {
        co.u64(*o);
    }
    let co64 = full(b"co64", 0, 0, &co.0);
    let mut parts = vec![stsd, stts];
    if let Some(k) = &t.keys {
        let mut b = B::new();
        b.u32(k.len() as u32);
        for x in k {
            b.u32(*x);
        }
        parts.push(full(b"stss", 0, 0, &b.0));
    }
    parts.extend([stsc, stsz, co64]);
    boxed(b"stbl", &cat(&parts))
}

fn trak(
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
) -> Vec<u8> {
    let now = mp4_time();
    let shown_media = t.duration_media.saturating_sub(t.media_skip);
    let movie_dur = shown_media * movie_ts as u64 / t.timescale as u64;
    let mut tk = B::new();
    tk.u64(now)
        .u64(now)
        .u32(t.id)
        .u32(0)
        .u64(movie_dur + (t.delay_secs * movie_ts as f64).round() as u64)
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
    let delay = (t.delay_secs * movie_ts as f64).round() as u64;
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
    let minf = boxed(b"minf", &cat(&[media_header, dinf, stbl(stsd, t)]));
    let mdia = boxed(b"mdia", &cat(&[mdhd, hdlr, minf]));
    boxed(b"trak", &cat(&[tkhd, edts, mdia]))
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

    // Interleave by time: (time in seconds, track index (0 = video), sample index).
    let mut order: Vec<(f64, usize, usize)> =
        Vec::with_capacity(v.samples.len() + audio.iter().map(|a| a.samples.len()).sum::<usize>());
    let mut vt_frames = 0u64;
    for i in 0..v.samples.len() {
        order.push((vt_frames as f64 / v.fps as f64, 0, i));
        vt_frames += v.durs.get(i).copied().unwrap_or(1).max(1) as u64;
    }
    let vdurs: Vec<u32> = (0..v.samples.len())
        .map(|i| v.durs.get(i).copied().unwrap_or(1).max(1) * vdelta)
        .collect();
    let vskip: u64 = vdurs.iter().take(v.skip as usize).map(|&d| d as u64).sum();
    for (ti, a) in audio.iter().enumerate() {
        for i in 0..a.samples.len() {
            order.push(((i as f64 * 1024.0) / 48000.0, ti + 1, i));
        }
    }
    order.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));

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
        sizes: v.samples.iter().map(|s| s.size).collect(),
        offsets: vec![0; v.samples.len()],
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
        duration_media: vt_frames * vdelta as u64,
    });
    for (ti, a) in audio.iter().enumerate() {
        layouts.push(TrackLayout {
            id: ti as u32 + 2,
            timescale: 48000,
            delta: 1024,
            durs: None,
            sizes: a.samples.iter().map(|s| s.size).collect(),
            offsets: vec![0; a.samples.len()],
            keys: None,
            media_skip: a.skip as u64,
            delay_secs: a.delay,
            duration_media: a.samples.len() as u64 * 1024,
        });
    }

    let build_moov = |layouts: &Vec<TrackLayout>| -> Vec<u8> {
        let now = mp4_time();
        let vdur =
            (layouts[0].duration_media - layouts[0].media_skip) * MOVIE_TS as u64 / vts as u64;
        let mut mv = B::new();
        mv.u64(now)
            .u64(now)
            .u32(MOVIE_TS)
            .u64(vdur)
            .u32(0x10000)
            .u16(0x100)
            .zeros(10);
        for m in MATRIX {
            mv.u32(m);
        }
        mv.zeros(24).u32(layouts.len() as u32 + 1);
        let mvhd = full(b"mvhd", 1, 0, &mv.0);
        let mut parts = vec![mvhd];
        let vmhd = full(b"vmhd", 0, 1, &B::new().zeros(8).0);
        parts.push(trak(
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
        ));
        // Media Foundation (Windows players) plays the first audio stream it lists, which is the last audio box,
        // and ignores the enabled flag; so the mix goes last. Other players follow the enabled flag.
        for (ti, a) in audio.iter().enumerate().rev() {
            let smhd = full(b"smhd", 0, 0, &B::new().zeros(4).0);
            parts.push(trak(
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
            ));
        }
        boxed(b"moov", &cat(&parts))
    };

    // The moov size does not depend on the offset values (co64), so compute it once with zeros.
    let moov_len = build_moov(&layouts).len() as u64;
    let data_len: u64 = order
        .iter()
        .map(|&(_, t, i)| {
            if t == 0 {
                v.samples[i].size as u64
            } else {
                audio[t - 1].samples[i].size as u64
            }
        })
        .sum();
    let mdat_hdr = 16u64; // 64-bit size header
    let mut off = ftyp.len() as u64 + moov_len + mdat_hdr;
    for &(_, t, i) in &order {
        layouts[t].offsets[i] = off;
        off += if t == 0 {
            v.samples[i].size as u64
        } else {
            audio[t - 1].samples[i].size as u64
        };
    }
    let moov = build_moov(&layouts);
    if moov.len() as u64 != moov_len {
        // Every sample offset depends on this size: writing on would produce a broken file.
        return Err(io::Error::other(format!(
            "moov size {} differs from the planned {moov_len}",
            moov.len()
        )));
    }
    reserve(out, off)?;
    out.write_all(&ftyp)?;
    out.write_all(&moov)?;
    out.write_all(&1u32.to_be_bytes())?;
    out.write_all(b"mdat")?;
    out.write_all(&(data_len + mdat_hdr).to_be_bytes())?;
    for &(_, t, i) in &order {
        let s = if t == 0 {
            &v.samples[i]
        } else {
            &audio[t - 1].samples[i]
        };
        // Converted straight into the writer's buffer: no scratch copy of each sample.
        let n = write_sample(out, s.data)?;
        // The offsets in moov were laid out from these sizes: a mismatch would corrupt every later sample.
        if n != s.size as usize {
            return Err(io::Error::other("sample size changed while writing"));
        }
    }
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
    for i in 0..8.min(b.len()) {
        v |= ((b[i] & 0x7f) as u64) << (7 * i);
        if b[i] & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

/// The sequence header OBU (with its header) from a keyframe.
pub fn av1_seq_header(b: &[u8]) -> Option<Vec<u8>> {
    let mut p = 0;
    while p < b.len() {
        let hdr = b[p];
        let ty = (hdr >> 3) & 15;
        let ext = hdr & 4 != 0;
        if hdr & 2 == 0 {
            return None;
        }
        let q0 = p + 1 + ext as usize;
        let (len, n) = leb128(b.get(q0..)?)?;
        let end = (q0 + n).checked_add(usize::try_from(len).ok()?)?;
        if ty == 1 {
            // Only a complete OBU: av1c() parses it.
            return b.get(p..end).map(|o| o.to_vec());
        }
        p = end;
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

/// Whether a temporal unit's first frame is a shown key frame, from its frame header. None if there is no
/// frame header to read.
pub fn av1_is_key(b: &[u8]) -> Option<bool> {
    let mut key = None;
    av1_obus(b, |ty, _, pl| {
        if ty == 3 || ty == 6 {
            // show_existing_frame (1 bit), then frame_type (2 bits, 0 = KEY_FRAME). Video sequences never use
            // reduced_still_picture_header, which would leave these out.
            key = pl.first().map(|&x| x & 0x80 == 0 && (x >> 5) & 3 == 0);
            return false;
        }
        true
    });
    key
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

pub fn av1_has_seq(b: &[u8]) -> bool {
    let mut found = false;
    av1_obus(b, |ty, _, _| {
        found = ty == 1;
        !found && ty != 3 && ty != 6
    });
    found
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
fn h264_nals<'a>(b: &'a [u8], mut f: impl FnMut(&'a [u8]) -> bool) {
    let mut start: Option<usize> = None;
    let mut i = 0;
    let mut emit = |s: usize, mut e: usize| -> bool {
        while e > s && b[e - 1] == 0 {
            e -= 1;
        }
        e <= s || f(&b[s..e])
    };
    // Start code search: look at the third byte first, so most positions are skipped three at a time.
    while i + 2 < b.len() {
        if b[i + 2] > 1 {
            i += 3;
        } else if b[i + 2] == 1 && b[i + 1] == 0 && b[i] == 0 {
            if let Some(s) = start {
                if !emit(s, i) {
                    return;
                }
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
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
    h264_nals(b, |nal| {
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
    h264_nals(b, |nal| match nal[0] & 0x1f {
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
