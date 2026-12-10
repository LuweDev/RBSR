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

pub fn write_clip(snap: &Snapshot, path: &Path, audio_kbps: u32) -> Result<SaveResult, String> {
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
    let mut durs: Vec<u32> = (0..video.len())
        .map(|i| match video.get(i + 1) {
            Some(n) => (((n.hdr.pts - video[i].hdr.pts) as f64 / period).round() as i64)
                .clamp(1, 600) as u32,
            // The last frame stays up until the end of the clip.
            None => (((snap.end_pts - video[i].hdr.pts) as f64 / period).round() as i64)
                .clamp(1, 600) as u32,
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
    let mut shown_start = video[skip as usize].hdr.pts;
    // A held picture that was already up before the requested start: begin the clip at the start, partway into it.
    let late = (((snap.start_pts - shown_start) as f64 / period)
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
    let frame_q = freq * 1024 / 48000;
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
        let p0 = recs[first].hdr.pts;
        let (skip, delay) = if p0 <= shown_start {
            (
                ((shown_start - p0) as i128 * 48000 / freq as i128) as u32,
                0.0,
            )
        } else {
            (0, (p0 - shown_start) as f64 / freq as f64)
        };
        let total_secs = shown_frames as f64 / fps as f64 + skip as f64 / 48000.0;
        let max_samples = ((total_secs - delay) * 48000.0 / 1024.0).ceil() as usize + 1;
        let s: Vec<Sample> = recs[first..]
            .iter()
            .take(max_samples)
            .map(|r| Sample {
                size: r.hdr.size,
                data: SampleData::Raw(r.data()),
                key: true,
            })
            .collect();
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

    let part = part_of(path);
    let written = (|| -> Result<u64, String> {
        let f =
            File::create(&part).map_err(|e| format!("cannot create {}: {e}", part.display()))?;
        let mut w = BufWriter::with_capacity(4 << 20, f);
        let bytes = mp4::write(&mut w, &vt, &tracks, audio_kbps * 1000)
            .map_err(|e| format!("write failed: {e}"))?;
        let f = w.into_inner().map_err(|e| format!("write failed: {e}"))?;
        f.sync_all().ok();
        drop(f);
        std::fs::rename(&part, path).map_err(|e| format!("rename failed: {e}"))?;
        Ok(bytes)
    })();
    match written {
        Ok(bytes) => Ok(SaveResult {
            path: path.to_path_buf(),
            secs: shown_frames as f64 / fps as f64,
            bytes,
        }),
        Err(e) => {
            // A disk that filled up mid-save: don't leave the partial file taking space.
            let _ = std::fs::remove_file(&part);
            Err(e)
        }
    }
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
