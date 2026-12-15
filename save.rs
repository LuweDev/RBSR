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

fn local_stamp() -> String {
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
    out = out.trim().trim_end_matches('.').to_string();
    if out.is_empty() {
        "Desktop".into()
    } else {
        out.chars().take(60).collect()
    }
}

/// A free file name for a new clip. Its .part file is created here, so two saves made in the same second
/// (each on its own thread) can never pick the same name.
pub fn clip_path(dir: &str, title: &str) -> PathBuf {
    let t = sanitize_name(title);
    let folder = Path::new(dir).join(&t);
    let _ = std::fs::create_dir_all(&folder);
    let base = format!("{t} {}", local_stamp());
    let mut n = 1;
    loop {
        let p = if n == 1 {
            folder.join(format!("{base}.mp4"))
        } else {
            folder.join(format!("{base} ({n}).mp4"))
        };
        n += 1;
        if p.exists() {
            continue;
        }
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(part_of(&p))
        {
            Ok(_) => return p,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 1000 => continue,
            // Let the save report the real problem (folder missing, no permission, ...).
            Err(_) => return p,
        }
    }
}

fn part_of(p: &Path) -> PathBuf {
    p.with_extension("mp4.part")
}

/// Writes the clip. Takes the snapshot by value: its buffer chunks are let go as soon as the data has been handed
/// to the OS, before the (slow, background-priority) flush to disk, so the ring can recycle them sooner.
pub fn write_clip(snap: Snapshot, path: &Path, audio_kbps: u32) -> Result<SaveResult, String> {
    let part = part_of(path);
    let muxed = mux(&snap, &part, audio_kbps);
    drop(snap);
    let written = muxed.and_then(|(f, bytes, secs)| {
        f.sync_all().ok();
        drop(f);
        std::fs::rename(&part, path).map_err(|e| format!("rename failed: {e}"))?;
        Ok((bytes, secs))
    });
    match written {
        Ok((bytes, secs)) => Ok(SaveResult {
            path: path.to_path_buf(),
            secs,
            bytes,
        }),
        Err(e) => {
            // A disk that filled up mid-save: don't leave the partial file taking space.
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
}

/// Builds the MP4 from the snapshot into `part`. Returns the file (data written, not yet flushed to disk), its size
/// and the clip length in seconds.
fn mux(snap: &Snapshot, part: &Path, audio_kbps: u32) -> Result<(File, u64, f64), String> {
    let fps = snap.params.fps;
    let freq = qpc_freq();
    // Repeat frames for an unchanged picture (declared first: samples borrow them).
    // Video samples.
    let mut samples = Vec::with_capacity(snap.video.len());
    let mut config = Vec::new();
    // A rebuilt encoder continues the same segment when its settings match; if its stream headers still
    // differ, only the part after the last change can go in one file.
    let mut start = 0usize;
    let mut prev_cfg: Option<Vec<u8>> = None;
    for (i, r) in snap.video.iter().enumerate() {
        if !r.hdr.key {
            continue;
        }
        let cfg = match snap.params.codec {
            Codec::Av1 => mp4::av1_seq_header(r.data()),
            Codec::H264 => match mp4::h264_param_sets(r.data()) {
                (Some(a), Some(b)) => Some([a, b].concat()),
                _ => None,
            },
        };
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
    let cuts = pause_cuts(video, audio_ref, period, frame_q);
    if !cuts.is_empty() {
        crate::log!(
            "save: {} pause(s) cut, {:.1} s in all",
            cuts.len(),
            cuts.iter().map(|c| c.1 - c.0).sum::<i64>() as f64 / freq as f64
        );
    }
    let m = |t: i64| cut_time(&cuts, t);
    // A gap that is not a pause (an encoder rebuilt while the audio carried on) is held on the last frame for its
    // whole length, so the audio after it stays in sync.
    let max_dur = (fps.max(1) as i64 * 3600).min(u32::MAX as i64 / 1000);
    let mut durs: Vec<u32> = (0..video.len())
        .map(|i| match video.get(i + 1) {
            Some(n) => (((m(n.hdr.pts) - m(video[i].hdr.pts)) as f64 / period).round() as i64)
                .clamp(1, max_dur) as u32,
            // The last frame stays up until the end of the clip.
            None => (((m(snap.end_pts) - m(video[i].hdr.pts)) as f64 / period).round() as i64)
                .clamp(1, max_dur) as u32,
        })
        .collect();
    // Only sizes are worked out here; the bytes are converted while the file is written.
    let (mut sps, mut pps): (Option<&[u8]>, Option<&[u8]>) = (None, None);
    for r in video {
        let d = r.data();
        match snap.params.codec {
            Codec::Av1 => {
                if config.is_empty() && r.hdr.key {
                    if let Some(seq) = mp4::av1_seq_header(d) {
                        config = mp4::av1c(&seq);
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
        // by repeating the frame after it (just after a pause that is the quiet fade-in).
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
                data: SampleData::Raw(r.data()),
                key: true,
            };
            while s.len() < slot && s.len() < max_samples {
                s.push(smp.clone());
                filled += 1;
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
            enabled: ti == 0,
        });
    }

    let f = File::create(part).map_err(|e| format!("cannot create {}: {e}", part.display()))?;
    let mut w = BufWriter::with_capacity(4 << 20, f);
    let bytes = mp4::write(&mut w, &vt, &tracks, audio_kbps * 1000, |w, n| {
        reserve(w.get_ref(), n)
    })
    .map_err(|e| format!("write failed: {e}"))?;
    let f = w.into_inner().map_err(|e| format!("write failed: {e}"))?;
    Ok((f, bytes, shown_frames as f64 / fps.max(1) as f64))
}

/// Allocates the whole file up front (the size is known before writing): the file system can lay it out in one
/// run instead of growing it 4 MB at a time, which also keeps two saves running at once from interleaving on disk.
/// Only the allocation changes, not the end of file, so nothing gets zero-filled (FAT32 included). A disk without
/// room fails here, before anything is written; any other refusal is ignored and the file just grows as before.
fn reserve(f: &File, size: u64) -> std::io::Result<()> {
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
        .filter(|h| h.1 > h.0)
        .collect();
    if audio.is_empty() {
        // Still pictures repeat at least once a second (AV1) and H.264 fills holes up to two seconds.
        let long = qpc_freq() * 5 / 2;
        return vholes.into_iter().filter(|h| h.1 - h.0 > long).collect();
    }
    let aholes: Vec<(i64, i64)> = audio
        .windows(2)
        .map(|w| (w[0].hdr.pts + frame_q, w[1].hdr.pts))
        .filter(|h| h.1 - h.0 > frame_q / 2)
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

/// A recording time on the clip timeline: minus the cut spans before it (a time inside one maps to its start).
fn cut_time(cuts: &[(i64, i64)], t: i64) -> i64 {
    let mut removed = 0;
    for &(a, b) in cuts {
        if t >= b {
            removed += b - a;
        } else {
            if t > a {
                removed += t - a;
            }
            break;
        }
    }
    t - removed
}

/// Removes leftover .part files (a crash during a save) older than a minute.
pub fn clean_parts(dir: &str) {
    fn walk(p: &Path, depth: u32) {
        let Ok(rd) = std::fs::read_dir(p) else { return };
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() && depth < 2 {
                walk(&path, depth + 1);
            } else if path.to_string_lossy().ends_with(".mp4.part") {
                let old = e
                    .metadata()
                    .and_then(|m| m.modified())
                    .map(|t| t.elapsed().map(|d| d.as_secs() > 60).unwrap_or(false))
                    .unwrap_or(false);
                if old {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
    }
    walk(Path::new(dir), 0);
}
