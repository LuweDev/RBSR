//! RAM replay buffer: 64 MB chunks of encoded packets, oldest evicted first.
//! A save holds references to the chunks it needs, so recording never stops.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::GetCurrentProcess;

pub const CHUNK_SIZE: usize = 64 * 1024 * 1024;
pub const STREAM_VIDEO: u8 = 0;
// Audio tracks are streams 1..=N (1 = the mix).

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Codec {
    H264,
    Av1,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoParams {
    pub codec: Codec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct RecHdr {
    pub stream: u8,
    pub key: bool,
    /// Video: parameter segment id. Audio: 0.
    pub seg: u32,
    /// QPC time of the first sample.
    pub pts: i64,
    pub size: u32,
}

pub struct Chunk {
    ptr: *mut u8,
    cap: usize,
    locked: bool,
}
unsafe impl Send for Chunk {}
unsafe impl Sync for Chunk {}

impl Chunk {
    fn new(lock: bool) -> Option<Chunk> {
        unsafe {
            let p =
                VirtualAlloc(None, CHUNK_SIZE, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as *mut u8;
            if p.is_null() {
                return None;
            }
            let locked = lock && VirtualLock(p as *const _, CHUNK_SIZE).is_ok();
            Some(Chunk {
                ptr: p,
                cap: CHUNK_SIZE,
                locked,
            })
        }
    }
    /// Bytes [off, off+len) of a record that was fully written before it was indexed.
    pub fn bytes(&self, off: u32, len: u32) -> &[u8] {
        let off = off as usize;
        let len = len as usize;
        assert!(off + len <= self.cap);
        unsafe { std::slice::from_raw_parts(self.ptr.add(off), len) }
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        unsafe {
            if self.locked {
                let _ = VirtualUnlock(self.ptr as *const _, self.cap);
            }
            let _ = VirtualFree(self.ptr as *mut _, 0, MEM_RELEASE);
        }
    }
}

struct Entry {
    hdr: RecHdr,
    chunk: u64,
    off: u32,
}

struct Inner {
    chunks: VecDeque<(u64, Arc<Chunk>)>,
    used: usize, // bytes used in the newest chunk
    next_seq: u64,
    entries: VecDeque<Entry>,
    spare: Vec<Arc<Chunk>>,
    limit_chunks: usize,
    lock_pages: bool,
    lock_warned: bool,
    segments: VecDeque<(u32, VideoParams)>,
    cur_seg: u32,
    /// Time of the newest video frame (for the buffered length).
    last_video_pts: i64,
    /// Time of the oldest video frame still held in the current segment (for the buffered length; `None` until
    /// known). Kept here so the status readout doesn't walk the whole index twice a second.
    cur_seg_first_pts: Option<i64>,
    audio_tracks: Vec<String>,
    /// (pts, bytes) of recent video packets for the bitrate estimate.
    recent: VecDeque<(i64, u32)>,
    recent_bytes: u64,
}

pub struct Ring {
    inner: Mutex<Inner>,
}

pub struct SnapRec {
    pub hdr: RecHdr,
    pub chunk: Arc<Chunk>,
    pub off: u32,
}

impl SnapRec {
    pub fn data(&self) -> &[u8] {
        self.chunk.bytes(self.off, self.hdr.size)
    }
}

pub struct Snapshot {
    pub params: VideoParams,
    /// Video records from a keyframe to the end frame.
    pub video: Vec<SnapRec>,
    /// Frames at the start of `video` that are decoded but not shown (the requested start is mid-GOP).
    pub skip_frames: u32,
    /// Audio records per track (index 0 = stream 1), covering the shown video range.
    pub audio: Vec<Vec<SnapRec>>,
    pub audio_names: Vec<String>,
    /// QPC time the clip ends: the last frame stays on screen until then (it may be a still that was not
    /// re-encoded).
    pub end_pts: i64,
    /// QPC time the clip was asked to start at (the first shown frame may be older: it was still on screen).
    pub start_pts: i64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Stats {
    pub buffered_secs: f64,
    /// QPC time the newest frame ends. On a still picture only one frame a second is encoded, but a save still
    /// runs up to a second past it (see `snapshot`): the buffer keeps growing with the clock until then.
    pub last_frame_end: i64,
    /// Whether the buffer grows past `last_frame_end` like that (not H.264, which repeats frames instead).
    pub grows_while_still: bool,
    pub bytes_used: u64,
    pub limit_bytes: u64,
    pub video_kbps: f64,
}

impl Ring {
    pub fn new(limit_mb: u32) -> Ring {
        let r = Ring {
            inner: Mutex::new(Inner {
                chunks: VecDeque::new(),
                used: 0,
                next_seq: 0,
                entries: VecDeque::new(),
                spare: Vec::new(),
                limit_chunks: 2,
                lock_pages: true,
                lock_warned: false,
                segments: VecDeque::new(),
                cur_seg: 0,
                last_video_pts: 0,
                cur_seg_first_pts: None,
                audio_tracks: Vec::new(),
                recent: VecDeque::new(),
                recent_bytes: 0,
            }),
        };
        r.set_limit(limit_mb);
        r
    }

    pub fn set_limit(&self, limit_mb: u32) {
        let chunks = ((limit_mb as usize * 1024 * 1024) / CHUNK_SIZE).max(2);
        let mut g = self.inner.lock().unwrap();
        g.limit_chunks = chunks;
        // Let the process lock that much memory (VirtualLock counts against the minimum working set).
        unsafe {
            let bytes = chunks * CHUNK_SIZE;
            let _ = SetProcessWorkingSetSizeEx(
                GetCurrentProcess(),
                bytes + (96 << 20),
                bytes + (1024 << 20),
                SETPROCESSWORKINGSETSIZEEX_FLAGS(0),
            );
        }
        while g.chunks.len() > chunks {
            evict_oldest(&mut g);
        }
        g.spare.clear();
    }

    /// Starts a new video parameter segment (a new encoder session). Returns its id.
    pub fn begin_segment(&self, p: VideoParams) -> u32 {
        let mut g = self.inner.lock().unwrap();
        g.recent.clear();
        g.recent_bytes = 0;
        // Same settings as the current segment (an encoder rebuilt after a failure): keep going in it, so the
        // footage before the failure stays saveable together with what follows.
        if let Some((id, last)) = g.segments.back() {
            if *last == p {
                return *id;
            }
        }
        g.cur_seg += 1;
        g.cur_seg_first_pts = None;
        let id = g.cur_seg;
        g.segments.push_back((id, p));
        id
    }

    pub fn set_audio_tracks(&self, names: Vec<String>) {
        self.inner.lock().unwrap().audio_tracks = names;
    }

    pub fn push(&self, hdr: RecHdr, data: &[u8]) {
        if data.len() > CHUNK_SIZE / 2 {
            return;
        }
        let mut g = self.inner.lock().unwrap();
        let need = data.len();
        if g.chunks.is_empty() || g.used + need > CHUNK_SIZE {
            if g.chunks.len() >= g.limit_chunks {
                evict_oldest(&mut g);
            }
            let chunk = match g.spare.pop() {
                Some(c) => c,
                None => {
                    let lock = g.lock_pages;
                    match Chunk::new(lock) {
                        Some(c) => {
                            if lock && !c.locked && !g.lock_warned {
                                g.lock_warned = true;
                                crate::log!("ring: VirtualLock failed; buffer memory may be paged");
                            }
                            Arc::new(c)
                        }
                        None => {
                            crate::log!("ring: out of memory allocating a chunk");
                            return;
                        }
                    }
                }
            };
            let seq = g.next_seq;
            g.next_seq += 1;
            g.chunks.push_back((seq, chunk));
            g.used = 0;
        }
        let (seq, chunk) = g.chunks.back().map(|(s, c)| (*s, c.clone())).unwrap();
        let off = g.used;
        unsafe {
            std::ptr::copy_nonoverlapping(data.as_ptr(), chunk.ptr.add(off), need);
        }
        // Keep records 16-byte aligned.
        g.used = (off + need + 15) & !15;
        g.entries.push_back(Entry {
            hdr,
            chunk: seq,
            off: off as u32,
        });
        if hdr.stream == STREAM_VIDEO {
            g.last_video_pts = hdr.pts;
            if hdr.seg == g.cur_seg && g.cur_seg_first_pts.is_none() {
                g.cur_seg_first_pts = Some(hdr.pts);
            }
            g.recent.push_back((hdr.pts, hdr.size));
            g.recent_bytes += hdr.size as u64;
            let horizon = hdr.pts - crate::util::secs_to_qpc(20.0);
            while let Some(&(p, b)) = g.recent.front() {
                if p >= horizon {
                    break;
                }
                g.recent.pop_front();
                g.recent_bytes -= b as u64;
            }
        }
    }

    pub fn last_video_pts(&self) -> i64 {
        self.inner.lock().unwrap().last_video_pts
    }

    pub fn stats(&self) -> Stats {
        let g = self.inner.lock().unwrap();
        let fps = g.segments.back().map(|s| s.1.fps).unwrap_or(60).max(1);
        let mut kbps = 0.0;
        if g.recent.len() > 30 {
            let span =
                crate::util::qpc_to_secs(g.recent.back().unwrap().0 - g.recent.front().unwrap().0);
            if span > 1.0 {
                kbps = g.recent_bytes as f64 * 8.0 / 1000.0 / span;
            }
        }
        // What a save can actually cover: the current segment only (a clip never spans two segments, so frames
        // recorded before a settings change don't count).
        let buffered_secs = match g.cur_seg_first_pts {
            Some(p) => crate::util::qpc_to_secs(g.last_video_pts - p) + 1.0 / fps as f64,
            None => 0.0,
        };
        let period = crate::util::qpc_freq() / fps as i64;
        Stats {
            buffered_secs,
            last_frame_end: g.last_video_pts + period,
            grows_while_still: g.cur_seg_first_pts.is_some()
                && g.segments.back().map(|s| s.1.codec != Codec::H264).unwrap_or(false),
            bytes_used: (g.chunks.len().saturating_sub(1) * CHUNK_SIZE + g.used) as u64,
            limit_bytes: (g.limit_chunks * CHUNK_SIZE) as u64,
            video_kbps: kbps,
        }
    }

    /// Collects the records for "the last `secs` seconds of recorded video, ending at `end_qpc`".
    /// `secs: None` is the full video: everything the buffer still holds of the current segment, from its oldest
    /// decodable frame (the first key frame left after eviction, which can cut a GOP in half) to `end_qpc`.
    pub fn snapshot(&self, end_qpc: i64, secs: Option<f64>) -> Option<Snapshot> {
        let g = self.inner.lock().unwrap();
        let chunk_of = |seq: u64| -> Option<Arc<Chunk>> {
            let first = g.chunks.front()?.0;
            g.chunks.get((seq - first) as usize).map(|(_, c)| c.clone())
        };
        // Last video frame at or before end_qpc.
        let mut end_i = None;
        for (i, e) in g.entries.iter().enumerate().rev() {
            if e.hdr.stream == STREAM_VIDEO && e.hdr.pts <= end_qpc {
                end_i = Some(i);
                break;
            }
        }
        let end_i = end_i?;
        let seg = g.entries[end_i].hdr.seg;
        let params = g.segments.iter().find(|s| s.0 == seg)?.1.clone();
        let freq = crate::util::qpc_freq();
        let period = freq / params.fps.max(1) as i64;
        // Frames are only encoded when the picture changes (plus one a second while it doesn't), so the newest
        // frame may still be on screen at end_qpc. The clip runs to end_qpc, within that one-second bound.
        let last_pts = g.entries[end_i].hdr.pts;
        // H.264 repeats frames while recording (the newest ones may not be encoded yet): end with the last one.
        let end_pts = if params.codec == Codec::H264 {
            last_pts + period
        } else {
            end_qpc.clamp(last_pts + period, last_pts + freq + period)
        };
        // Full video: no start time, so the walk below runs back to the segment's oldest frame.
        let start_t = match secs {
            Some(s) => end_pts - (s * freq as f64) as i64,
            None => i64::MIN / 2,
        };
        // Walk back to the frame on screen at start_t (the first one at or before it), same segment only.
        let mut count = 0usize;
        let mut start_i = end_i;
        let mut i = end_i as isize;
        while i >= 0 {
            let e = &g.entries[i as usize];
            if e.hdr.stream == STREAM_VIDEO {
                if e.hdr.seg != seg {
                    break;
                }
                start_i = i as usize;
                count += 1;
                if e.hdr.pts <= start_t + period / 2 {
                    break;
                }
            }
            i -= 1;
        }
        // Keyframe at or before start_i (same segment); else the first keyframe after it.
        let mut key_i = None;
        let mut j = start_i as isize;
        while j >= 0 {
            let e = &g.entries[j as usize];
            if e.hdr.stream == STREAM_VIDEO {
                if e.hdr.seg != seg {
                    break;
                }
                if e.hdr.key {
                    key_i = Some(j as usize);
                    break;
                }
            }
            j -= 1;
        }
        let mut skip = 0u32;
        let key_i = match key_i {
            Some(k) => {
                skip = g
                    .entries
                    .range(k..start_i)
                    .filter(|e| e.hdr.stream == STREAM_VIDEO)
                    .count() as u32;
                k
            }
            None => {
                let k = (start_i..=end_i)
                    .find(|&x| g.entries[x].hdr.stream == STREAM_VIDEO && g.entries[x].hdr.key)?;
                k
            }
        };
        let mut video = Vec::with_capacity(count + skip as usize);
        let tracks = g.audio_tracks.len();
        let mut audio: Vec<Vec<SnapRec>> = (0..tracks).map(|_| Vec::new()).collect();
        // Audio from the keyframe on (not just the shown start), so players that ignore edit lists stay in sync.
        let shown_start_pts = g.entries[key_i].hdr.pts;
        // Audio may sit before key_i in the entry order (it is pushed with a different latency): scan a margin.
        let margin = crate::util::secs_to_qpc(1.0);
        let mut scan_from = key_i;
        while scan_from > 0 && g.entries[scan_from - 1].hdr.pts > shown_start_pts - margin {
            scan_from -= 1;
        }
        for e in g.entries.range(scan_from..) {
            if e.hdr.stream == STREAM_VIDEO {
                if e.hdr.seg == seg && e.hdr.pts >= g.entries[key_i].hdr.pts && e.hdr.pts < end_pts
                {
                    video.push(SnapRec {
                        hdr: e.hdr,
                        chunk: chunk_of(e.chunk)?,
                        off: e.off,
                    });
                }
            } else {
                let t = e.hdr.stream as usize - 1;
                let frame = crate::util::qpc_freq() * 1024 / 48000;
                if t < tracks && e.hdr.pts + frame > shown_start_pts && e.hdr.pts < end_pts {
                    audio[t].push(SnapRec {
                        hdr: e.hdr,
                        chunk: chunk_of(e.chunk)?,
                        off: e.off,
                    });
                }
            }
        }
        if video.is_empty() {
            return None;
        }
        Some(Snapshot {
            params,
            video,
            skip_frames: skip,
            audio,
            audio_names: g.audio_tracks.clone(),
            end_pts,
            // Full video starts at its first shown frame; nothing before it to trim into.
            start_pts: if secs.is_some() {
                start_t
            } else {
                g.entries[key_i].hdr.pts
            },
        })
    }
}

fn evict_oldest(g: &mut Inner) {
    if let Some((seq, chunk)) = g.chunks.pop_front() {
        let cur = g.cur_seg;
        let mut cur_evicted = false;
        while let Some(e) = g.entries.front() {
            if e.chunk != seq {
                break;
            }
            cur_evicted |= e.hdr.stream == STREAM_VIDEO && e.hdr.seg == cur;
            g.entries.pop_front();
        }
        if cur_evicted {
            // The current segment's frames are at the front now: this stops within the first few entries.
            g.cur_seg_first_pts = g
                .entries
                .iter()
                .find(|e| e.hdr.stream == STREAM_VIDEO && e.hdr.seg == cur)
                .map(|e| e.hdr.pts);
        }
        // Recycle the chunk if no save holds it.
        if Arc::strong_count(&chunk) == 1 && g.spare.len() < 2 {
            g.spare.push(chunk);
        }
        // Drop segments no record refers to any more.
        let oldest_seg = g
            .entries
            .iter()
            .find(|e| e.hdr.stream == STREAM_VIDEO)
            .map(|e| e.hdr.seg);
        if let Some(s) = oldest_seg {
            while g.segments.len() > 1 && g.segments.front().map(|f| f.0 < s).unwrap_or(false) {
                g.segments.pop_front();
            }
        }
    }
}
