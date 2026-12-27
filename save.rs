//! Turning a ring snapshot into an MP4 file: .part first, then an atomic rename.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};

use crate::mp4::{self, AudioTrack, Sample, SampleData, VideoTrack};
use crate::ring::{Codec, Snapshot};
use crate::util::qpc_freq;

pub struct SaveResult {
    pub path: PathBuf,
    pub secs: f64,
    pub bytes: u64,
}

pub(crate) fn local_stamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

pub fn sanitize_name(s: &str) -> String {
    let mut out: String = s
        .chars()
        .map(|c| {
            if "<>:\"/\\|?*".contains(c) || c.is_control() {
                ' '
            } else {
                c
            }
        })
        .collect();
    out = out.trim().chars().take(60).collect();
    out.truncate(out.trim_end_matches(['.', ' ']).len());
    if out.is_empty() {
        return "Desktop".into();
    }
    if reserved_name(&out) {
        out.insert(0, '_');
    }
    out
}

pub(crate) fn reserved_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            (n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
                || matches!(n, "\u{b9}" | "\u{b2}" | "\u{b3}")
        })
    })
}

pub(crate) const REVIEW_SUFFIX: &str = ".mp4.rbsr-review";
const PART_SUFFIX: &str = ".mp4.rbsr-writing";

/// Keep the exclusive handle through mux and flush. Never reopen or clean up someone else's reservation.
fn reserve_path(folder: &Path, base: &str) -> std::io::Result<(PathBuf, PathBuf, File)> {
    reserve_media(folder, base, "mp4")
}

pub(crate) fn reserve_media(
    folder: &Path,
    base: &str,
    ext: &str,
) -> std::io::Result<(PathBuf, PathBuf, File)> {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::create_dir_all(folder)?;
    for n in 1..=10000 {
        let name = if n == 1 {
            base.to_owned()
        } else {
            format!("{base} ({n})")
        };
        let path = folder.join(format!("{name}.{ext}"));
        let part = if ext == "review" {
            folder.join(format!("{name}{REVIEW_SUFFIX}"))
        } else {
            folder.join(format!("{name}.{ext}.rbsr-writing"))
        };
        if path.try_exists()? {
            continue;
        }
        match File::options()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&part)
        {
            Ok(f) => return Ok((path, part, f)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("Too many recordings with this name"))
}

pub(crate) fn publish(part: &Path, path: &Path) -> std::io::Result<()> {
    use windows::Win32::Storage::FileSystem::MoveFileW;
    // Unlike std::fs::rename this fails if another writer created the destination.
    unsafe { MoveFileW(&long_path(part), &long_path(path)) }.map_err(|e| {
        let hr = e.code().0 as u32;
        if hr >> 16 == 0x8007 {
            std::io::Error::from_raw_os_error((hr & 0xffff) as i32)
        } else {
            std::io::Error::other(e.to_string())
        }
    })
}

/// std::fs extends long paths by itself, a direct Win32 call does not. Without
/// this a deep Library folder could be written to, but never published into.
fn long_path(path: &Path) -> windows::core::HSTRING {
    use std::os::windows::ffi::OsStrExt;
    if path.as_os_str().encode_wide().count() >= 248
        && let Ok(full) = std::path::absolute(path)
    {
        let s = full.as_os_str();
        let bytes = s.as_encoded_bytes();
        if bytes.starts_with(br"\\?\") || bytes.starts_with(br"\\.\") {
            return s.into();
        }
        let mut long = std::ffi::OsString::from(r"\\?\");
        if bytes.starts_with(br"\\") {
            long.push(r"UNC\");
            long.push(full.to_string_lossy().trim_start_matches('\\'));
        } else {
            long.push(s);
        }
        return long.as_os_str().into();
    }
    path.as_os_str().into()
}

/// A virus scanner, the search indexer or a closing player can hold a file for a moment.
pub(crate) fn is_busy(e: &std::io::Error) -> bool {
    // Access denied, sharing violation, lock violation.
    matches!(e.raw_os_error(), Some(5 | 32 | 33))
}

pub(crate) fn retry_busy(
    delays_ms: &[u64],
    mut f: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    for &ms in delays_ms {
        match f() {
            Err(e) if is_busy(&e) => std::thread::sleep(std::time::Duration::from_millis(ms)),
            done => return done,
        }
    }
    f()
}
/// For background work only.
pub(crate) const BUSY_WAITS: [u64; 5] = [50, 100, 250, 500, 1000];

/// Publishes a finished file. The footage already exists only here, so a name taken
/// while it was written gets a number instead of discarding the clip.
pub(crate) fn publish_unique(part: &Path, path: &Path) -> std::io::Result<PathBuf> {
    let mut dest = path.to_owned();
    for n in 2..=10000 {
        match retry_busy(&BUSY_WAITS, || publish(part, &dest)) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let mut name = path.file_stem().unwrap_or_default().to_owned();
                name.push(format!(" ({n})."));
                name.push(path.extension().unwrap_or_default());
                dest = path.with_file_name(name);
            }
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("Too many recordings with this name"))
}

/// Unpublished snapshot. Its final reader (overlay or background export)
/// owns cleanup, including cancellation during preparation.
pub struct Review(pub crate::library::Clip, pub(crate) Option<File>);
pub type Ready = Result<std::sync::Arc<Review>, String>;
impl Drop for Review {
    fn drop(&mut self) {
        drop(self.1.take());
        let path = &self.0.path;
        if std::fs::remove_file(path).is_err_and(|e| is_busy(&e)) {
            // Media Foundation can release its handle asynchronously.
            let path = path.clone();
            let _ = std::thread::Builder::new()
                .name("ir-review-cleanup".into())
                .spawn(move || {
                    let _ = retry_busy(&[100, 400, 1500, 5000], || std::fs::remove_file(&path));
                });
        }
    }
}

pub fn review(
    snap: Snapshot,
    dir: &str,
    title: &str,
    kbps: u32,
    owner: &std::sync::Weak<()>,
) -> Ready {
    if owner.strong_count() == 0 {
        return Err("Review cancelled".into());
    }
    let title = sanitize_name(title);
    let name = format!("{title} {}", local_stamp());
    let (_, path, file) = reserve_media(&Path::new(dir).join(&title), &name, "review")
        .map_err(|e| format!("Cannot prepare review. {e}"))?;
    let mut review = Review(
        crate::library::Clip {
            path,
            name,
            game: title,
            secs: 0.,
            modified: std::time::SystemTime::now(),
            bytes: 0,
        },
        None,
    );
    let (file, bytes, secs) = mux(&snap, file, kbps, Some(owner))?;
    drop(file);
    // A Library folder may be shared between sessions. A live Review must
    // survive another recorder's startup cleanup even between reads.
    use std::os::windows::fs::OpenOptionsExt;
    review.1 = Some(
        File::options()
            .read(true)
            .share_mode(windows::Win32::Storage::FileSystem::FILE_SHARE_READ.0)
            .open(&review.0.path)
            .map_err(|e| format!("Cannot open review. {e}"))?,
    );
    review.0.bytes = bytes;
    review.0.secs = secs;
    Ok(std::sync::Arc::new(review))
}

pub fn write_clip(
    snap: Snapshot,
    dir: &str,
    title: &str,
    audio_kbps: u32,
) -> Result<SaveResult, String> {
    let title = sanitize_name(title);
    let folder = Path::new(dir).join(&title);
    let (path, part, file) = reserve_path(&folder, &format!("{title} {}", local_stamp()))
        .map_err(|e| format!("Cannot create clip in {}. {e}", folder.display()))?;
    let muxed = mux(&snap, file, audio_kbps, None);
    drop(snap);
    let result = muxed.and_then(|(file, bytes, secs)| {
        file.sync_all()
            .map_err(|e| format!("Could not flush recording to disk. {e}"))?;
        drop(file);
        let path = publish_unique(&part, &path)
            .map_err(|e| format!("Could not finish saving clip. {e}"))?;
        Ok(SaveResult { path, secs, bytes })
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

// Check at buffered write boundaries, not on individual video/audio samples.
struct Sink<'a>(File, Option<&'a std::sync::Weak<()>>);
impl std::io::Write for Sink<'_> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.1.is_some_and(|owner| owner.strong_count() == 0) {
            return Err(std::io::Error::other("Review cancelled"));
        }
        self.0.write(data)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

pub(crate) fn stream_headers(codec: Codec, data: &[u8]) -> Option<(&[u8], &[u8])> {
    match codec {
        Codec::Av1 => mp4::av1_frame_info(data).1.map(|h| (h, &[][..])),
        Codec::H264 => match mp4::h264_param_sets(data) {
            (Some(a), Some(b)) => Some((a, b)),
            _ => None,
        },
    }
}

fn mux(
    snap: &Snapshot,
    f: File,
    audio_kbps: u32,
    owner: Option<&std::sync::Weak<()>>,
) -> Result<(File, u64, f64), String> {
    let fps = snap.params.fps;
    let freq = qpc_freq();
    // Video samples.
    let mut samples = Vec::with_capacity(snap.video.len());
    let mut config = Vec::new();
    // A rebuilt encoder continues the same segment when its settings match; if its stream headers still
    // differ, only the part after the last change can go in one file.
    let mut start = 0usize;
    let mut prev_cfg = None;
    for (i, r) in snap.video.iter().enumerate() {
        if !r.hdr.key {
            continue;
        }
        let cfg = stream_headers(snap.params.codec, snap.data(r));
        if let Some(c) = cfg {
            if prev_cfg.as_ref().is_some_and(|p| *p != c) {
                start = i;
            }
            prev_cfg = Some(c);
        }
    }
    if start > 0 {
        crate::log!("save: stream headers changed mid-buffer, starting at frame {start}");
    }
    let video = &snap.video[start..];
    // Frame periods each sample covers (more than one across a gap, e.g. an encoder restart).
    let period = (freq as f64 / fps.max(1) as f64).max(1.0);
    let frame_q = freq * 1024 / 48000;
    // Recording pauses (paused by hand, game minimised, overlay open with "pause while open") are cut from the
    // clip: they leave a hole in both streams. Everything below works on the timeline with those holes taken out.
    let audio_ref = snap
        .audio
        .iter()
        .find(|a| !a.is_empty())
        .map(|a| a.as_slice())
        .unwrap_or(&[]);
    let cuts = if !snap.pauses.is_empty() {
        // With sparse video, the last frame can already have been displayed
        // for almost a second when pause is pressed. Keep that visible time.
        snap.pauses
            .iter()
            .copied()
            .filter(|&(a, b)| b > video[0].hdr.pts && a < snap.end_pts)
            .collect()
    } else {
        pause_cuts(video, audio_ref, period, frame_q)
    };
    if !cuts.is_empty() {
        crate::log!(
            "save: {} pause(s) cut, {:.1} s in all",
            cuts.len(),
            cuts.iter().map(|c| c.1 - c.0).sum::<i64>() as f64 / freq as f64
        );
    }
    let timeline = cut_index(&cuts);
    let m = |t: i64| cut_time(&timeline, t);
    // A gap that is not a pause (an encoder rebuilt while the audio carried on) is held on the last frame for its
    // whole length, so the audio after it stays in sync. The last frame stays up until the end of the clip.
    let times = video
        .iter()
        .map(|r| m(r.hdr.pts))
        .chain([m(snap.end_pts)])
        .collect::<Vec<_>>();
    let mut durs = frame_periods(&times, period);
    drop(times);
    // Only sizes are worked out here; the bytes are converted while the file is written.
    let (mut sps, mut pps): (Option<&[u8]>, Option<&[u8]>) = (None, None);
    for r in video {
        let d = snap.data(r);
        match snap.params.codec {
            Codec::Av1 => {
                if config.is_empty() && r.hdr.key {
                    if let Some(seq) = mp4::av1_frame_info(d).1 {
                        config = mp4::av1c(seq);
                    }
                }
                match mp4::av1_stripped_len(d) {
                    Some(n) if n != d.len() => samples.push(Sample {
                        size: n as u32,
                        data: SampleData::Av1(d),
                        key: r.hdr.key,
                    }),
                    _ => samples.push(Sample {
                        size: d.len() as u32,
                        data: SampleData::Raw(d),
                        key: r.hdr.key,
                    }),
                }
            }
            Codec::H264 => {
                if r.hdr.key {
                    let (a, b) = mp4::h264_param_sets(d);
                    sps = a.or(sps);
                    pps = b.or(pps);
                }
                samples.push(Sample {
                    size: mp4::h264_avcc_len(d) as u32,
                    data: SampleData::AnnexB(d),
                    key: r.hdr.key,
                });
            }
        }
    }
    if snap.params.codec == Codec::H264 {
        match (sps, pps) {
            (Some(s), Some(p)) => config = mp4::avcc(s, p),
            _ => return Err("no H.264 parameter sets in the buffer".into()),
        }
    }
    if config.is_empty() {
        return Err("no AV1 sequence header in the buffer".into());
    }
    let skip = (snap.skip_frames as usize)
        .saturating_sub(start)
        .min(samples.len().saturating_sub(1)) as u32;
    // (Clip timeline: pauses cut.)
    let mut shown_start = m(video[skip as usize].hdr.pts);
    // A held picture that was already up before the requested start: begin the clip at the start, partway into it.
    let late = (((m(snap.start_pts) - shown_start) as f64 / period)
        .round()
        .max(0.0) as u32)
        .min(durs[skip as usize].saturating_sub(1));
    durs[skip as usize] -= late;
    shown_start += (late as f64 * period) as i64;
    let shown_frames: u32 = durs[skip as usize..].iter().sum();
    let vt = VideoTrack {
        codec: snap.params.codec,
        width: snap.params.width,
        height: snap.params.height,
        fps,
        config,
        samples,
        durs,
        skip,
    };

    // Audio: starts with the keyframe (so a player that ignores edit lists stays in sync) and the edit list skips
    // the same pre-roll as the video.
    let key_pts = video[0].hdr.pts;
    // Most recordings have no missing audio packets. Only start the separate
    // Media Foundation silence encoder if we actually need to fill a gap.
    let silence = std::cell::OnceCell::<Vec<u8>>::new();
    let mut tracks = Vec::new();
    for (ti, recs) in snap.audio.iter().enumerate() {
        let mut first = 0;
        while first < recs.len() && recs[first].hdr.pts + frame_q <= key_pts {
            first += 1;
        }
        if first >= recs.len() {
            continue;
        }
        let p0 = m(recs[first].hdr.pts);
        let (skip, delay) = if p0 <= shown_start {
            (
                ((shown_start - p0) as i128 * 48000 / freq as i128) as u32,
                0.0,
            )
        } else {
            (0, (p0 - shown_start) as f64 / freq as f64)
        };
        let total_secs = shown_frames as f64 / fps.max(1) as f64 + skip as f64 / 48000.0;
        let max_samples = ((total_secs - delay) * 48000.0 / 1024.0).ceil() as usize + 1;
        // The file has no timestamps for audio: AAC frames play back to back. Place each one by its time on the
        // clip timeline instead of just counting, so the track can't drift from the video across a pause (or a
        // short hole either side of one): a frame that would overlap the one before is dropped, a hole is filled
        // with encoded silence where available.
        let pkt = freq as f64 * 1024.0 / 48000.0;
        let mut s: Vec<Sample> = Vec::with_capacity(max_samples.min(recs.len() - first + 64));
        let (mut dropped, mut filled) = (0usize, 0usize);
        for r in &recs[first..] {
            if s.len() >= max_samples {
                break;
            }
            let slot = ((m(r.hdr.pts) - p0) as f64 / pkt).round().max(0.0) as usize;
            if slot < s.len() {
                dropped += 1;
                continue;
            }
            let smp = Sample {
                size: r.hdr.size,
                data: SampleData::Raw(snap.data(r)),
                key: true,
            };
            if s.len() < slot {
                let fill = silence.get_or_init(|| {
                    crate::audio::aac_silence(audio_kbps).unwrap_or_else(|| SILENT_AAC.to_vec())
                });
                let pad = Sample {
                    size: fill.len() as u32,
                    data: SampleData::Raw(fill),
                    key: true,
                };
                let until = slot.min(max_samples);
                filled += until - s.len();
                s.resize(until, pad);
            }
            if s.len() < max_samples {
                s.push(smp);
            }
        }
        if dropped + filled > 0 {
            crate::log!(
                "save: audio track {ti}: {dropped} frame(s) dropped, {filled} filled to stay in sync"
            );
        }
        if s.is_empty() {
            continue;
        }
        tracks.push(AudioTrack {
            name: snap
                .audio_names
                .get(ti)
                .cloned()
                .unwrap_or_else(|| format!("Audio {}", ti + 1)),
            samples: s,
            skip,
            delay,
            enabled: tracks.is_empty(),
        });
    }

    let mut w = BufWriter::with_capacity(4 << 20, Sink(f, owner));
    let bytes = mp4::write(&mut w, &vt, &tracks, audio_kbps * 1000, |w, n| {
        reserve(&w.get_ref().0, n)
    })
    .map_err(|e| format!("write failed: {e}"))?;
    let f = w.into_inner().map_err(|e| format!("write failed: {e}"))?;
    Ok((f.0, bytes, shown_frames as f64 / fps.max(1) as f64))
}

/// An AAC-LC stereo frame with no signal, if Windows' encoder can't make one. Repeating the next
/// audible frame across a gap instead would buzz.
const SILENT_AAC: [u8; 9] = [0x21, 0x00, 0x49, 0x90, 0x02, 0x19, 0x00, 0x23, 0x80];

/// Whole frame periods from each time to the next (one fewer than `times`, at least 1 each).
/// Every pause or encoder restart leaves part of a period over. Rounding each gap alone let those add
/// up until the picture ran ahead of or behind the sound. Correct once it is off by a whole frame, and
/// not sooner, so that small timestamp jitter never turns into uneven motion.
fn frame_periods(times: &[i64], period: f64) -> Vec<u32> {
    let max = u32::MAX as i64 / 1000;
    let mut at = 0i64;
    times
        .windows(2)
        .map(|w| {
            let mut n = ((w[1] - w[0]) as f64 / period).round() as i64;
            let want = (w[1] - times[0]) as f64 / period;
            if ((at + n) as f64 - want).abs() > 1. {
                n = want.round() as i64 - at;
            }
            let n = n.clamp(1, max);
            at += n;
            n as u32
        })
        .collect()
}

/// Allocates the whole file up front (the size is known before writing): the file system can lay it out in one
/// run instead of growing it 4 MB at a time, which also keeps two saves running at once from interleaving on disk.
/// Only the allocation changes, not the end of file, so nothing gets zero-filled (FAT32 included). A disk without
/// room fails here, before anything is written; any other refusal is ignored and the file just grows as before.
pub(crate) fn reserve(f: &File, size: u64) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{ERROR_DISK_FULL, HANDLE};
    use windows::Win32::Storage::FileSystem::{
        FILE_ALLOCATION_INFO, FileAllocationInfo, SetFileInformationByHandle,
    };
    let info = FILE_ALLOCATION_INFO {
        AllocationSize: size as i64,
    };
    let r = unsafe {
        SetFileInformationByHandle(
            HANDLE(f.as_raw_handle()),
            FileAllocationInfo,
            &info as *const _ as *const _,
            std::mem::size_of::<FILE_ALLOCATION_INFO>() as u32,
        )
    };
    match r {
        Err(e) if e.code() == ERROR_DISK_FULL.to_hresult() => Err(std::io::Error::other(format!(
            "not enough disk space ({:.0} MB needed)",
            size as f64 / 1e6
        ))),
        _ => Ok(()),
    }
}

/// Spans of time (QPC, [start, end)) to take out of the clip: recording pauses. A pause leaves a hole in the
/// video and in the audio at the same time; a hole in only one of them (a still picture, an encoder rebuild) is
/// real time that stays in. Without audio, only video holes much longer than a still picture's are cut.
fn pause_cuts(
    video: &[crate::ring::SnapRec],
    audio: &[crate::ring::SnapRec],
    period: f64,
    frame_q: i64,
) -> Vec<(i64, i64)> {
    let period = period as i64;
    let min_cut = qpc_freq() / 10;
    let vholes: Vec<(i64, i64)> = video
        .windows(2)
        .map(|w| (w[0].hdr.pts + period, w[1].hdr.pts))
        .filter(|h| h.1 - h.0 > min_cut)
        .collect();
    if audio.is_empty() {
        // Still pictures repeat once per second on both codecs.
        let long = qpc_freq() * 5 / 2;
        return vholes.into_iter().filter(|h| h.1 - h.0 > long).collect();
    }
    let aholes: Vec<(i64, i64)> = audio
        .windows(2)
        .map(|w| (w[0].hdr.pts + frame_q, w[1].hdr.pts))
        .filter(|h| h.1 - h.0 > min_cut)
        .collect();
    let mut cuts = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < vholes.len() && j < aholes.len() {
        let a = vholes[i].0.max(aholes[j].0);
        let b = vholes[i].1.min(aholes[j].1);
        if b - a > min_cut {
            cuts.push((a, b));
        }
        if vholes[i].1 < aholes[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    cuts
}

// Store cumulative cuts once. A long session with many pauses used to
// revisit every preceding pause for every audio packet and video frame.
fn cut_index(cuts: &[(i64, i64)]) -> Vec<(i64, i64, i64)> {
    let mut removed = 0;
    cuts.iter()
        .map(|&(a, b)| {
            removed += b - a;
            (a, b, removed)
        })
        .collect()
}

fn cut_time(cuts: &[(i64, i64, i64)], t: i64) -> i64 {
    let n = cuts.partition_point(|&(a, _, _)| a < t);
    if n == 0 {
        return t;
    }
    let (_, end, removed) = cuts[n - 1];
    t.max(end) - removed
}

/// Only clean our own abandoned writes, wherever the Library lists clips (a trim is written next to
/// its source). Never follow junctions.
pub fn clean_parts(dir: &str, started: std::time::SystemTime) {
    clean_folder(Path::new(dir), 0, started);
}

fn clean_folder(dir: &Path, depth: u32, started: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        // Neither is true for a link. Both come from the listing, without opening the file.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && depth < crate::library::DEPTH {
            clean_folder(&entry.path(), depth + 1, started);
        }
        if !kind.is_file() {
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // A file still being written is locked, so removing it fails. The margin covers the moment
        // between closing and publishing it. An open Review stays locked.
        let margin = if name.ends_with(REVIEW_SUFFIX) {
            0
        } else if name.ends_with(PART_SUFFIX) || name.ends_with(".png.rbsr-writing") {
            300
        } else {
            continue;
        };
        if entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.checked_add(std::time::Duration::from_secs(margin)))
            .is_some_and(|t| t < started)
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regression::Temp;
    #[test]
    fn reserved_windows_names_and_trailing_dots() {
        assert_eq!(sanitize_name(" CON.txt. "), "_CON.txt");
        assert_eq!(sanitize_name("..."), "Desktop");
        assert_eq!(sanitize_name("Lpt3"), "_Lpt3");
        assert_eq!(
            sanitize_name(&format!("{}.and more", "z".repeat(59))),
            "z".repeat(59)
        );
    }
    #[test]
    fn only_removes_abandoned_recorder_files() {
        let root = Temp::new();
        let dir = root.0.join("Game");
        std::fs::create_dir(&dir).unwrap();
        let mine = dir.join(format!("old{PART_SUFFIX}"));
        let other = dir.join("old.mp4.part");
        for path in [&mine, &other] {
            File::create(path)
                .unwrap()
                .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
                .unwrap();
        }
        let (_, fresh, f) = reserve_path(&dir, "fresh").unwrap();
        drop(f);
        let review = dir.join(format!("prior{REVIEW_SUFFIX}"));
        drop(File::create(&review).unwrap());
        use std::os::windows::fs::OpenOptionsExt;
        let active = dir.join(format!("active{REVIEW_SUFFIX}"));
        let _guard = File::options()
            .write(true)
            .share_mode(0)
            .create_new(true)
            .open(&active)
            .unwrap();
        let started = std::time::SystemTime::now();
        let live = dir.join(format!("live{REVIEW_SUFFIX}"));
        File::create(&live)
            .unwrap()
            .set_modified(started + std::time::Duration::from_secs(5))
            .unwrap();
        clean_parts(root.0.to_str().unwrap(), started);
        assert!(active.exists() && live.exists() && !review.exists());
        assert!(fresh.exists() && other.exists() && !mine.exists());
    }
    #[test]
    fn concurrent_saves_reserve_different_paths() {
        let dir = Temp::new();
        let mut workers = Vec::new();
        for _ in 0..4 {
            let folder = dir.0.clone();
            workers.push(std::thread::spawn(move || {
                reserve_path(&folder, "same").unwrap().0
            }));
        }
        let paths: std::collections::HashSet<_> =
            workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(paths.len(), 4);
    }
    #[test]
    fn publishing_never_overwrites_an_existing_clip() {
        let dir = Temp::new();
        let (path, part, f) = reserve_path(&dir.0, "clip").unwrap();
        drop(f);
        std::fs::write(&path, b"existing").unwrap();
        assert!(publish(&part, &path).is_err());
        assert_eq!(std::fs::read(path).unwrap(), b"existing");
    }
    #[test]
    fn finished_clip_survives_a_taken_name_and_a_deep_folder() {
        let dir = Temp::new();
        let mut folder = dir.0.clone();
        while folder.as_os_str().len() < 300 {
            folder.push("a rather long folder name");
        }
        let (path, part, mut f) = reserve_path(&folder, "clip").unwrap();
        std::io::Write::write_all(&mut f, b"footage").unwrap();
        drop(f);
        std::fs::write(&path, b"existing").unwrap();
        std::fs::write(folder.join("clip (2).mp4"), b"another").unwrap();
        let saved = publish_unique(&part, &path).unwrap();
        assert_eq!(saved, folder.join("clip (3).mp4"));
        assert_eq!(std::fs::read(saved).unwrap(), b"footage");
        assert_eq!(std::fs::read(path).unwrap(), b"existing");
        assert!(!part.exists());
    }
    #[test]
    fn short_lock_does_not_lose_a_finished_clip() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = Temp::new();
        let (path, part, f) = reserve_path(&dir.0, "clip").unwrap();
        drop(f);
        let scanner = File::options()
            .read(true)
            .share_mode(1)
            .open(&part)
            .unwrap();
        assert!(is_busy(&publish(&part, &path).unwrap_err()));
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(120));
            drop(scanner);
        });
        assert_eq!(publish_unique(&part, &path).unwrap(), path);
        t.join().unwrap();
        assert!(path.exists() && !part.exists());
    }
    #[test]
    fn abandoned_writes_are_found_beside_any_listed_clip() {
        let root = Temp::new();
        let deep = root.0.join("Game").join("Best");
        std::fs::create_dir_all(deep.join("Too deep")).unwrap();
        let now = std::time::SystemTime::now();
        let make = |dir: &Path, age| {
            let path = dir.join(format!("clip{PART_SUFFIX}"));
            File::create(&path)
                .unwrap()
                .set_modified(now - std::time::Duration::from_secs(age))
                .unwrap();
            path
        };
        let old = [make(&root.0, 900), make(&deep, 900)];
        let recent = make(&root.0.join("Game"), 100);
        let outside = make(&deep.join("Too deep"), 900);
        clean_parts(root.0.to_str().unwrap(), now);
        assert!(old.iter().all(|p| !p.exists()));
        assert!(recent.exists() && outside.exists());
    }
    #[test]
    fn partial_periods_do_not_add_up() {
        let span = |t: &[i64]| frame_periods(t, 100.).iter().sum::<u32>();
        // Forty pauses that each leave 0.4 of a period over.
        let gaps: Vec<_> = (0..=40).map(|i| i * 140).collect();
        assert!((span(&gaps) as i64 - 56).abs() <= 1);
        // Frames closer together than a period still get one each, and are caught up later.
        assert_eq!(frame_periods(&[0, 10, 20, 30, 500], 100.), [1, 1, 1, 2]);
        // Jitter around half a period keeps an even pace.
        let mut jitter: Vec<_> = (0..60).map(|i| i * 100 + 50 + (i % 2) * 8 - 4).collect();
        jitter[0] = 0;
        assert!(frame_periods(&jitter, 100.)[1..].iter().all(|&d| d == 1));
        assert_eq!(frame_periods(&[0, 100, 700, 800], 100.), [1, 6, 1]);
    }
    #[test]
    fn multiple_cuts_are_monotonic() {
        let cuts = cut_index(&[(5, 11), (18, 20)]);
        assert_eq!(
            [4, 5, 8, 11, 15, 20, 30].map(|t| cut_time(&cuts, t)),
            [4, 5, 5, 5, 9, 12, 22]
        );
    }
}
