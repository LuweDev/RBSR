//! Lossless cuts of RBSR fast-start MP4 files. Read only the metadata up front.
//! Keep decoder preroll in the file and hide it using the same edit list as replay saves.
use super::*;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};

fn u32at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?))
}
fn u64at(b: &[u8], i: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(i..i + 8)?.try_into().ok()?))
}
fn boxes<'a>(mut b: &'a [u8], kind: &[u8; 4]) -> Option<Vec<&'a [u8]>> {
    let mut found = Vec::new();
    while !b.is_empty() {
        let n = u32at(b, 0)? as usize;
        if n < 8 || n > b.len() {
            return None;
        }
        if &b[4..8] == kind {
            if found.len() >= 32 {
                return None;
            }
            found.push(&b[8..n]);
        }
        b = &b[n..];
    }
    Some(found)
}
fn one<'a>(b: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    let v = boxes(b, kind)?;
    (v.len() == 1).then(|| v[0])
}

struct Chunk {
    src: u64,
    len: u32,
    patch: usize,
}
struct Plan {
    removed: f64,
    header: B,
    chunks: Vec<Chunk>,
    remaining: usize,
}

impl Plan {
    fn track(&mut self, data: &[u8], from: f64, to: f64, video: bool) -> Option<()> {
        let tk = one(data, b"tkhd")?;
        let mdia = one(data, b"mdia")?;
        let mdhd = one(mdia, b"mdhd")?;
        let hd = one(mdia, b"hdlr")?;
        let minf = one(mdia, b"minf")?;
        let table = one(minf, b"stbl")?;
        let edit = one(one(data, b"edts")?, b"elst")?;
        let scale = u32at(mdhd, 20)?;
        let handler = if video { b"vide" } else { b"soun" };
        if tk.len() != 96
            || tk[0] != 1
            || *edit.first()? != 1
            || *mdhd.first()? != 1
            || hd.get(8..12)? != handler
            || !(1..=1_000_000).contains(&scale)
            || !boxes(table, b"ctts")?.is_empty()
        {
            return None;
        }
        let delay = match u32at(edit, 4)? {
            1 => 0,
            2 if !video && u64at(edit, 16)? == u64::MAX => u64at(edit, 8)?,
            _ => return None,
        };
        let entry = if u32at(edit, 4)? == 2 { 28 } else { 8 };
        let prior = u64at(edit, entry + 8)?;
        let span = u64at(edit, entry)?;
        if prior > scale as u64 * 86400 || delay > 86400000 || span > 86400000 {
            return None;
        }
        let offset = delay as f64 / 1000.;
        let ticks = |t: f64| ((t - offset) * scale as f64).round() as u64 + prior;
        let start = ticks(from);
        let end = ticks(to);
        let sizes = one(table, b"stsz")?;
        let offsets = one(table, b"co64")?;
        let times = one(table, b"stts")?;
        let n = u32at(sizes, 8)? as usize;
        self.remaining = self.remaining.checked_sub(n)?;
        if n == 0
            || sizes.len() != 12 + n * 4
            || offsets.len() != 8 + n * 8
            || u32at(sizes, 4)? != 0
            || u32at(offsets, 4)? as usize != n
            || one(table, b"stsc")?.get(4..)? != [0, 0, 0, 1].repeat(4)
        {
            return None;
        }
        let mut pts = Vec::with_capacity(n + 1);
        let mut clock = 0u64;
        for i in 0..u32at(times, 4)? as usize {
            let count = u32at(times, 8 + i * 8)? as usize;
            let delta = u32at(times, 12 + i * 8)?;
            if count == 0 || count > n - pts.len() || delta == 0 {
                return None;
            }
            for _ in 0..count {
                pts.push(clock);
                clock += delta as u64;
            }
        }
        if pts.len() != n || clock > scale as u64 * 86400 {
            return None;
        }
        pts.push(clock);
        // An audio track may finish early. Never turn a truncated video
        // timeline into a successful replacement with a frozen tail.
        if video && end > clock + (scale as u64).div_ceil(1000) {
            return None;
        }
        let end = end.min(clock);
        if end <= start || from >= offset + span as f64 / 1000. {
            return (!video).then_some(());
        }
        let first = pts.partition_point(|&x| x <= start) - 1;
        let stop = pts.partition_point(|&x| x < end);
        let begin;
        let mut keys = None;
        if video {
            let sync = one(table, b"stss")?;
            let count = u32at(sync, 4)? as usize;
            if count > n {
                return None;
            }
            let mut list = Vec::new();
            for i in 0..count {
                let k = (u32at(sync, 8 + i * 4)? as usize).checked_sub(1)?;
                if k >= n || list.last().is_some_and(|&prev| prev >= k) {
                    return None;
                }
                list.push(k);
            }
            begin = *list.iter().rev().find(|&&k| k <= first)?;
            // A cut may start inside a held picture. Give that picture the
            // first visible timestamp so players discarding preroll still
            // display it, even if the whole selection is a single frame.
            if first > begin && start - pts[first - 1] > u32::MAX as u64 {
                return None;
            }
            pts[first] = start;
            self.removed = pts[begin] as f64 / scale as f64;
            keys = Some(
                list.into_iter()
                    .filter(|&k| k >= begin && k < stop)
                    .map(|k| (k - begin + 1) as u32)
                    .collect(),
            );
        } else {
            // Media Foundation exposes the raw GOP. Remove the same raw
            // duration from each stream, preserving any sub-packet offset
            // already present in the source. The edit list below still uses
            // the precise audible start for players that honour it.
            let at = ((self.removed * scale as f64).round() as u64).min(start);
            // Pick the closest AAC boundary, without dropping any audible
            // portion of the selection. Always rounding down adds up to a
            // packet of lag in players that ignore the edit list.
            let before = pts.partition_point(|&x| x <= at) - 1;
            begin = if before < first && pts[before + 1] - at < at - pts[before] {
                before + 1
            } else {
                before
            };
        }
        let mut samples = Vec::with_capacity(stop - begin);
        let mut durs = Vec::with_capacity(stop - begin);
        for i in begin..stop {
            let size = u32at(sizes, 12 + 4 * i)?;
            if size == 0 {
                return None;
            }
            samples.push(Sample {
                data: SampleData::Raw(&[]),
                size,
                key: false,
            });
            durs.push((pts[i + 1].min(end) - pts[i]) as u32);
        }
        let layout = TrackLayout {
            id: u32at(tk, 20)?,
            timescale: scale,
            delta: 0,
            durs: Some(durs),
            samples: &samples,
            keys,
            media_skip: start - pts[begin],
            delay_secs: (offset - from).max(0.),
            duration_media: end - pts[begin],
            movie_end: u64::MAX,
        };
        let name = std::str::from_utf8(hd.get(24..)?)
            .ok()?
            .trim_end_matches('\0');
        let header = if video { b"vmhd" } else { b"smhd" };
        let patch = trak(
            &mut self.header,
            &layout,
            1000,
            handler,
            name,
            boxed(header, one(minf, header)?),
            boxed(b"stsd", one(table, b"stsd")?),
            u32at(tk, 88)? >> 16,
            u32at(tk, 92)? >> 16,
            tk[3] & 1 != 0,
            if video { 0 } else { 1 },
        );
        for (j, s) in samples.iter().enumerate() {
            self.chunks.push(Chunk {
                src: u64at(offsets, 8 + 8 * (begin + j))?,
                len: s.size,
                patch: patch + j * 8,
            });
        }
        Some(())
    }
}

fn invalid() -> io::Error {
    io::Error::other("Unsupported or damaged clip. Trim requires an RBSR MP4.")
}
fn read_box(src: &mut File, kind: &[u8; 4], limit: usize) -> io::Result<Vec<u8>> {
    let mut h = [0; 8];
    src.read_exact(&mut h)?;
    let n = u32at(&h, 0).unwrap() as usize;
    if &h[4..] != kind || !(8..=limit).contains(&n) || n as u64 > src.metadata()?.len() {
        return Err(invalid());
    }
    let mut bytes = vec![0; n - 8];
    src.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn remux(src: &mut File, out: &mut File, from: f64, to: f64) -> io::Result<()> {
    let ftyp = read_box(src, b"ftyp", 1024)?;
    let moov = read_box(src, b"moov", 128 << 20)?;
    let mut data = [0; 16];
    src.read_exact(&mut data)?;
    let low = src.stream_position()?;
    let high = src.metadata()?.len();
    if &data[..8] != b"\0\0\0\x01mdat" || u64at(&data, 8) != Some(high - low + 16) {
        return Err(invalid());
    }
    let mut mv = one(&moov, b"mvhd").ok_or_else(invalid)?.to_vec();
    let duration = u64at(&mv, 24).ok_or_else(invalid)? as f64 / 1000.;
    if mv[0] != 1
        || u32at(&mv, 20) != Some(1000)
        || !(0. <= from && from < to && to <= duration + 0.1 && to <= 86400.)
    {
        return Err(invalid());
    }
    let to = to.min(duration);
    if to - from < 0.01 {
        return Err(invalid());
    }
    mv[24..32].copy_from_slice(&(((to - from) * 1000.).round() as u64).to_be_bytes());
    let mut plan = Plan {
        removed: 0.,
        header: B::new(),
        chunks: vec![],
        // Hours of video with several audio tracks.
        remaining: 8_000_000,
    };
    plan.header.bytes(&boxed(b"ftyp", &ftyp));
    let root = plan.header.begin(b"moov");
    plan.header.bytes(&boxed(b"mvhd", &mv));
    let tracks = boxes(&moov, b"trak").ok_or_else(invalid)?;
    if tracks.is_empty() {
        return Err(invalid());
    }
    for (i, t) in tracks.iter().enumerate() {
        plan.track(t, from, to, i == 0).ok_or_else(invalid)?;
    }
    drop(moov);
    plan.header.finish(root);
    plan.chunks.sort_unstable_by_key(|c| c.src);
    let head = plan.header.0.len() as u64;
    let mut dest = head + 16;
    let mut previous = low;
    for c in &plan.chunks {
        if c.src < previous || c.src > high || c.len as u64 > high - c.src {
            return Err(invalid());
        }
        previous = c.src + c.len as u64;
        plan.header.0[c.patch..c.patch + 8].copy_from_slice(&dest.to_be_bytes());
        dest += c.len as u64;
    }
    // A full disk fails here instead of after copying part of the clip.
    crate::save::reserve(out, dest)?;
    out.write_all(&plan.header.0)?;
    drop(plan.header);
    out.write_all(&data[..8])?;
    out.write_all(&(dest - head).to_be_bytes())?;
    // Interleaved tracks normally form one continuous run. Skip gaps at the edges.
    let mut chunks = plan.chunks.into_iter().peekable();
    let mut buf = vec![0; (dest - head - 16).min(1024 * 1024) as usize];
    while let Some(c) = chunks.next() {
        let mut end = c.src + c.len as u64;
        while let Some(next) = chunks.next_if(|x| x.src == end) {
            end += next.len as u64;
        }
        src.seek(SeekFrom::Start(c.src))?;
        let mut left = end - c.src;
        while left > 0 {
            let n = left.min(buf.len() as u64) as usize;
            src.read_exact(&mut buf[..n])?;
            out.write_all(&buf[..n])?;
            left -= n as u64;
        }
    }
    if out.stream_position()? != dest || out.metadata()?.len() != dest {
        return Err(io::Error::other("Incomplete trim output"));
    }
    out.sync_all()
}

#[cfg(test)]
pub fn save(path: &Path, from: f64, to: f64) -> io::Result<PathBuf> {
    export(path, from, to, None)
}

pub type Original = (u64, std::time::SystemTime);

pub fn export(path: &Path, from: f64, to: f64, original: Option<Original>) -> io::Result<PathBuf> {
    use std::os::windows::fs::OpenOptionsExt;
    let check = |meta: std::fs::Metadata| -> io::Result<()> {
        if let Some(expected) = original
            && (meta.file_type().is_symlink() || (meta.len(), meta.modified()?) != expected)
        {
            return Err(io::Error::other(
                "Original changed. Reopen the clip before replacing it.",
            ));
        }
        Ok(())
    };
    // Deny writes and renames while copying the source for replacement.
    let mut src = if original.is_some() {
        check(path.symlink_metadata()?)?;
        let f = File::options()
            .read(true)
            .share_mode(windows::Win32::Storage::FileSystem::FILE_SHARE_READ.0)
            .open(path)?;
        check(f.metadata()?)?;
        f
    } else {
        File::open(path)?
    };
    // Replacement does not need a new visible filename. Keep the staging
    // name short even for a clip already near the filesystem name limit.
    let base = if original.is_some() {
        "RBSR trim".to_owned()
    } else if let Some(name) = path.file_name().and_then(|s| s.to_str()).and_then(|s| {
        s.strip_suffix(crate::save::REVIEW_SUFFIX)
            .or_else(|| s.strip_suffix(".mp4.rbsr-writing"))
    }) {
        name.to_owned()
    } else {
        // Leave room in the 255 character limit for a number and the staging suffix.
        let stem = path.file_stem().ok_or_else(invalid)?.to_string_lossy();
        let mut units = 0;
        let stem: String = stem
            .chars()
            .take_while(|c| {
                units += c.len_utf16();
                units <= 215
            })
            .collect();
        format!("{} - Trim", stem.trim_end())
    };
    let (dest, part, mut file) =
        crate::save::reserve_media(path.parent().ok_or_else(invalid)?, &base, "mp4")?;
    let result = remux(&mut src, &mut file, from, to);
    drop(file);
    let result = result.and_then(|_| {
        if original.is_some() {
            // Keep the source locked through validation. Windows requires
            // closing this handle immediately before the same-folder swap.
            check(path.symlink_metadata()?)?;
            drop(src);
            // The player closes its file in the background, which can take longer than a short trim.
            crate::save::retry_busy(&crate::save::BUSY_WAITS, || {
                check(path.symlink_metadata()?)?;
                std::fs::rename(&part, path)
            })?;
            Ok(path.to_owned())
        } else {
            crate::save::publish_unique(&part, &dest)
        }
    });
    if result.is_err() {
        let _ = std::fs::remove_file(part);
    }
    result
}

#[test]
fn held_picture_and_multiple_audio_tracks_survive_a_cut() {
    let tmp = crate::regression::Temp::new();
    let path = tmp.0.join("Replay.mp4");
    let sample = |data: &'static [u8]| Sample {
        size: data.len() as u32,
        data: SampleData::Raw(data),
        key: true,
    };
    let video = VideoTrack {
        codec: Codec::Av1,
        width: 800,
        height: 600,
        fps: 30,
        config: vec![0; 4],
        samples: vec![sample(b"frame1"), sample(b"frame2")],
        durs: vec![30, 30],
        skip: 0,
    };
    let audio: Vec<_> = ["Mix", "Game", "Microphone"]
        .into_iter()
        .enumerate()
        .map(|(i, name)| AudioTrack {
            name: name.into(),
            samples: vec![sample(&b"abc"[i..i + 1]); 94],
            skip: 0,
            delay: 0.,
            enabled: i == 0,
        })
        .collect();
    write(
        &mut File::create(&path).unwrap(),
        &video,
        &audio,
        192000,
        |_, _| Ok(()),
    )
    .unwrap();
    let replace = tmp.0.join("Replace.mp4");
    std::fs::copy(&path, &replace).unwrap();
    let meta = replace.metadata().unwrap();
    let original = Some((meta.len(), meta.modified().unwrap()));
    assert!(export(&replace, 1., 0.1, original).is_err());
    assert!(export(&replace, 0.3, 0.7, Some((1, meta.modified().unwrap()))).is_err());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        std::fs::read(&replace).unwrap()
    );
    // A second reader lets remux finish, but prevents the final rename.
    use std::os::windows::fs::OpenOptionsExt;
    let locked = File::options()
        .read(true)
        .share_mode(1)
        .open(&replace)
        .unwrap();
    assert!(export(&replace, 0.3, 0.7, original).is_err());
    assert_eq!(
        std::fs::read(&path).unwrap(),
        std::fs::read(&replace).unwrap()
    );
    assert_eq!(std::fs::read_dir(&tmp.0).unwrap().count(), 2);
    drop(locked);
    assert_eq!(export(&replace, 0.3, 0.7, original).unwrap(), replace);
    let replaced_bytes = std::fs::read(&replace).unwrap();
    assert!(export(&replace, 0.1, 0.3, original).is_err());
    assert_eq!(std::fs::read(&replace).unwrap(), replaced_bytes);
    assert_eq!(crate::library::mp4_duration(&replace), Some(0.4));
    // A player that is still closing its file only delays the replacement.
    let meta = replace.metadata().unwrap();
    let closing = File::options()
        .read(true)
        .share_mode(1)
        .open(&replace)
        .unwrap();
    let player = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(closing);
    });
    let original = Some((meta.len(), meta.modified().unwrap()));
    assert_eq!(export(&replace, 0.1, 0.3, original).unwrap(), replace);
    player.join().unwrap();
    // The longest name Windows allows still leaves room for the copy's suffix.
    let long = tmp.0.join(format!("{}.mp4", "n".repeat(251)));
    std::fs::copy(&path, &long).unwrap();
    assert!(save(&long, 0.3, 0.7).unwrap().exists());
    let cut = save(&path, 0.3, 0.7).unwrap();
    assert_eq!(crate::library::mp4_duration(&cut), Some(0.4));
    let mut file = File::open(cut).unwrap();
    read_box(&mut file, b"ftyp", 1024).unwrap();
    let moov = read_box(&mut file, b"moov", 65536).unwrap();
    let tracks = boxes(&moov, b"trak").unwrap();
    assert_eq!(tracks.len(), 4);
    for (t, (name, expected)) in tracks.iter().zip([
        ("Video", b"frame1".as_slice()),
        ("Microphone", b"c"),
        ("Game", b"b"),
        ("Mix", b"a"),
    ]) {
        let mdia = one(t, b"mdia").unwrap();
        let hd = one(mdia, b"hdlr").unwrap();
        assert_eq!(&hd[24..hd.len() - 1], name.as_bytes());
        let table = one(one(mdia, b"minf").unwrap(), b"stbl").unwrap();
        let offsets = one(table, b"co64").unwrap();
        let times = one(table, b"stts").unwrap();
        if name == "Video" {
            assert_eq!(u32at(times, 12), Some(12000));
            assert_eq!(
                u64at(one(one(t, b"edts").unwrap(), b"elst").unwrap(), 16),
                Some(0)
            );
        }
        for i in 0..u32at(offsets, 4).unwrap() as usize {
            file.seek(SeekFrom::Start(u64at(offsets, 8 + i * 8).unwrap()))
                .unwrap();
            let mut payload = vec![0; expected.len()];
            file.read_exact(&mut payload).unwrap();
            assert_eq!(payload, expected);
        }
    }
}
