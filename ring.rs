//! RAM replay buffer: variable-size chunks of encoded packets, oldest evicted first.
//! A save holds references to the chunks it needs, so recording never stops.

use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hasher};
use std::sync::{Arc, Condvar, Mutex};

use windows::Win32::System::Memory::*;
use windows::Win32::System::Threading::GetCurrentProcess;

// VirtualLock touches every page synchronously. Keep normal rollovers small, but allow
// individual high-bitrate keyframes up to the original packet limit.
const CHUNK_SIZE: usize = 4 << 20;
const MAX_PACKET: usize = 32 << 20;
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

struct Chunk {
    ptr: *mut u8,
    cap: usize,
    locked: bool,
}
unsafe impl Send for Chunk {}
unsafe impl Sync for Chunk {}

impl Chunk {
    fn new(cap: usize) -> Option<Chunk> {
        unsafe {
            let p = VirtualAlloc(None, cap, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE) as *mut u8;
            if p.is_null() {
                return None;
            }
            let locked = VirtualLock(p as *const _, cap).is_ok();
            Some(Chunk {
                ptr: p,
                cap,
                locked,
            })
        }
    }
    /// Bytes [off, off+len) of a record that was fully written before it was indexed.
    fn bytes(&self, off: u32, len: u32) -> &[u8] {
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

#[derive(Clone, Copy)]
pub struct SnapRec {
    pub hdr: RecHdr,
    chunk: u64,
    off: u32,
    // Duplicate payloads may point backwards, so sort by arrival within a chunk.
    ordinal: u32,
}

// A bounded, direct-mapped cache for the current writable chunk only. No
// cached bytes or extra pins. A hash collision can only cause a cache miss.
const AUDIO_SLOTS: usize = 1024;
#[derive(Clone, Copy, Default)]
struct AudioLocation {
    off: u32,
    size: u32,
}

struct Inner {
    chunks: VecDeque<(u64, Arc<Chunk>)>,
    used: usize, // bytes used in the newest chunk
    next_seq: u64,
    ordinal: u32,
    audio_cache: Box<[AudioLocation]>,
    spare: Option<Arc<Chunk>>,
    entries: VecDeque<SnapRec>,
    // Keyframe locations survive audio track remapping, which can move entry indices.
    keys: VecDeque<SnapRec>,
    allocated: usize,
    limit: usize,
    history_secs: u32,
    lock_warned: bool,
    segments: VecDeque<(u32, VideoParams)>,
    headers: Option<(Vec<u8>, Vec<u8>)>,
    audio_until: Vec<i64>,
    cur_seg: u32,
    split_next: bool,
    /// Time of the newest video frame (for the buffered length).
    last_video_pts: i64,
    /// Time of the oldest video frame still held in the current segment (for the buffered length; `None` until
    /// known). Kept here so the status readout doesn't walk the whole index twice a second.
    cur_seg_first_pts: Option<i64>,
    audio_tracks: Vec<String>,
    pause_start: Option<i64>,
    /// Spans with nothing recorded (pauses, the recorder off or restarting, the PC asleep), oldest first and
    /// never overlapping. Clips cut them out.
    pauses: VecDeque<(i64, i64)>,
    /// When capture last stopped. The gap ends at the segment's next video frame.
    stopped: Option<i64>,
    /// (pts, bytes) of recent video packets for the bitrate estimate.
    recent: VecDeque<(i64, u32)>,
    recent_bytes: u64,
}

pub struct Ring {
    inner: Mutex<Inner>,
    media_ready: Condvar,
}

impl Snapshot {
    // One pin per chunk. Only the tail can still be written to after we release the lock.
    pub fn data(&self, rec: &SnapRec) -> &[u8] {
        let i = (rec.chunk - self.first_chunk) as usize;
        let chunk = &self.chunks[i];
        if i + 1 == self.chunks.len() {
            assert!(rec.off as usize + rec.hdr.size as usize <= self.tail_used);
        }
        chunk.bytes(rec.off, rec.hdr.size)
    }
}

pub struct Snapshot {
    chunks: Vec<Arc<Chunk>>,
    first_chunk: u64,
    tail_used: usize,
    pub params: VideoParams,
    /// Video records from a keyframe to the end frame.
    pub video: Vec<SnapRec>,
    /// Frames at the start of `video` that are decoded but not shown (the requested start is mid-GOP).
    pub skip_frames: u32,
    /// Audio records per track (index 0 = stream 1), covering the shown video range.
    pub audio: Vec<Vec<SnapRec>>,
    pub audio_names: Vec<String>,
    /// Explicit pause bounds for silent clips, where a held picture can straddle a pause.
    pub pauses: Vec<(i64, i64)>,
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
    /// Extra time the readout can grow while the same picture remains on screen.
    pub still_slack: f64,
    pub bytes_used: u64,
    pub limit_bytes: u64,
    pub video_kbps: f64,
}

impl Ring {
    pub fn new(limit_mb: u32) -> Ring {
        let r = Ring {
            media_ready: Condvar::new(),
            inner: Mutex::new(Inner {
                chunks: VecDeque::new(),
                used: 0,
                next_seq: 0,
                ordinal: 0,
                audio_cache: vec![AudioLocation::default(); AUDIO_SLOTS].into_boxed_slice(),
                spare: None,
                entries: VecDeque::new(),
                keys: VecDeque::new(),
                allocated: 0,
                limit: 0,
                history_secs: 0,
                lock_warned: false,
                segments: VecDeque::new(),
                headers: None,
                audio_until: Vec::new(),
                cur_seg: 0,
                split_next: false,
                last_video_pts: 0,
                cur_seg_first_pts: None,
                audio_tracks: Vec::new(),
                pause_start: None,
                pauses: VecDeque::new(),
                stopped: None,
                recent: VecDeque::new(),
                recent_bytes: 0,
            }),
        };
        r.set_limit(limit_mb);
        r
    }

    pub fn set_limit(&self, limit_mb: u32) {
        let bytes = (limit_mb as usize * 1024 * 1024).max(2 * CHUNK_SIZE);
        let mut g = self.inner.lock().unwrap();
        g.limit = bytes;
        let mut retired = Vec::new();
        retired.extend(g.spare.take());
        while g.allocated > bytes || g.entries.len() > max_records(bytes) {
            retired.push(evict_oldest(&mut g));
        }
        shrink_index(&mut g);
        drop(g);
        drop(retired);
        // Let the process lock that much memory (VirtualLock counts against the minimum working set).
        unsafe {
            let _ = SetProcessWorkingSetSizeEx(
                GetCurrentProcess(),
                bytes + (96 << 20),
                bytes + (1024 << 20),
                SETPROCESSWORKINGSETSIZEEX_FLAGS(0),
            );
        }
    }

    /// Zero keeps the whole memory budget available, as in previous versions.
    pub fn set_history(&self, seconds: u32) {
        let mut g = self.inner.lock().unwrap();
        g.history_secs = seconds;
        let retired = if seconds == 0 {
            Vec::new()
        } else {
            trim_history(&mut g)
        };
        shrink_index(&mut g);
        drop(g);
        retire(retired);
    }

    /// Keep the previous clip saveable until the first frame from a different target arrives.
    pub fn split_on_next_frame(&self) {
        self.inner.lock().unwrap().split_next = true;
    }

    /// Starts a new video parameter segment (a new encoder session). Returns its id.
    pub fn begin_segment(&self, p: VideoParams) -> u32 {
        let mut g = self.inner.lock().unwrap();
        g.recent.clear();
        g.recent_bytes = 0;
        // Same settings as the current segment (an encoder rebuilt after a failure): keep going in it, so the
        // footage before the failure stays saveable together with what follows.
        if let Some((id, last)) = g.segments.back() {
            if *last == p && !g.split_next {
                return *id;
            }
        }
        g.headers = None;
        g.split_next = false;
        g.cur_seg += 1;
        g.cur_seg_first_pts = None;
        let id = g.cur_seg;
        g.segments.push_back((id, p));
        id
    }

    /// Split on the same codec configuration changes the MP4 writer rejects.
    /// The encoder sink keeps the returned segment for subsequent delta frames.
    pub fn check_headers(&self, seg: u32, a: &[u8], b: &[u8]) -> u32 {
        let mut g = self.inner.lock().unwrap();
        if seg != g.cur_seg {
            return seg;
        }
        if let Some((old_a, old_b)) = &g.headers {
            if old_a == a && old_b == b {
                return seg;
            }
            let params = g.segments.back().unwrap().1.clone();
            g.cur_seg += 1;
            let id = g.cur_seg;
            g.segments.push_back((id, params));
            g.cur_seg_first_pts = None;
            g.recent.clear();
            g.recent_bytes = 0;
            crate::log!("video: stream headers changed, starting a new segment");
        }
        g.headers = Some((a.to_vec(), b.to_vec()));
        g.cur_seg
    }

    /// Names the live tracks (stream 1 first). Tracks that are no longer live keep their buffered packets, listed
    /// after the live ones: an app that closes must not take its last minutes out of the next clip.
    pub fn set_audio_tracks(&self, names: Vec<String>) {
        let mut g = self.inner.lock().unwrap();
        // `audio_until` has one entry per live track.
        if g.audio_until.len() == names.len() && g.audio_tracks.starts_with(&names) {
            return;
        }
        let live = names.len();
        let mut names = names;
        let mut held = vec![false; g.audio_tracks.len()];
        for e in &g.entries {
            if e.hdr.stream != STREAM_VIDEO
                && let Some(h) = held.get_mut(e.hdr.stream as usize - 1)
            {
                *h = true;
            }
        }
        // Stream 1 is always the mix. Re-map stem packets by source when an app joins or leaves.
        let mut map = Vec::with_capacity(held.len());
        for (i, name) in g.audio_tracks.iter().enumerate() {
            let to = if i == 0 {
                Some(0)
            } else if let Some(n) = names.iter().skip(1).position(|n| n == name) {
                Some(n + 1)
            } else if held[i] {
                names.push(name.clone());
                Some(names.len() - 1)
            } else {
                None
            };
            map.push(to.and_then(|i| u8::try_from(i + 1).ok()));
        }
        g.entries.retain_mut(|e| {
            if e.hdr.stream == STREAM_VIDEO {
                return true;
            }
            if let Some(Some(id)) = map.get(e.hdr.stream as usize - 1) {
                e.hdr.stream = *id;
                true
            } else {
                false
            }
        });
        g.audio_until = vec![0; live];
        g.audio_tracks = names;
    }

    pub fn mark_pause(&self, paused: bool, now: i64) {
        let mut g = self.inner.lock().unwrap();
        if paused {
            g.pause_start.get_or_insert(now);
        } else if let Some(start) = g.pause_start.take() {
            if g.cur_seg_first_pts.is_some() {
                add_gap(&mut g, start, now);
            }
        }
    }

    /// Capture stopped at `at`. If the same segment carries on later (an encoder rebuilt, the desktop recorded
    /// again), the time in between was never recorded: it doesn't count as buffered and clips skip it.
    pub fn mark_stopped(&self, at: i64) {
        self.inner.lock().unwrap().stopped.get_or_insert(at);
    }

    pub fn push(&self, hdr: RecHdr, data: &[u8]) {
        if data.is_empty() || hdr.size as usize != data.len() || data.len() > MAX_PACKET {
            return;
        }
        // The Windows AAC encoder cycles through several distinct frames even
        // during pure silence. Also catches identical mix and stem packets.
        let bucket = if hdr.stream != STREAM_VIDEO {
            let mut h = DefaultHasher::new();
            h.write(data);
            Some(h.finish() as usize % AUDIO_SLOTS)
        } else {
            None
        };
        let mut g = self.inner.lock().unwrap();
        let need = data.len();
        let mut shared = bucket.and_then(|i| {
            let loc = g.audio_cache[i];
            if loc.size != hdr.size {
                return None;
            }
            let chunk = &g.chunks.back()?.1;
            (chunk.bytes(loc.off, loc.size) == data).then_some(loc.off)
        });
        // Do not let a silent recording grow an unbounded timestamp index.
        // Leave room for multiple chunks even at very low bitrates.
        let max_entries = max_records(g.limit);
        let chunk_full = g.ordinal >= 65536 || g.ordinal as usize >= max_entries / 4;
        if chunk_full
            || g.chunks
                .back()
                .is_none_or(|(_, c)| shared.is_none() && g.used + need > c.cap)
        {
            shared = None;
            let cap = need.next_multiple_of(CHUNK_SIZE);
            if cap > g.limit {
                return;
            }
            let mut reuse = g.spare.take().filter(|c| c.cap == cap);
            while g.allocated + cap > g.limit || g.entries.len() >= max_entries {
                let old = evict_oldest(&mut g);
                if old.cap == cap && Arc::strong_count(&old) == 1 {
                    reuse = Some(old);
                }
            }
            let chunk = if let Some(chunk) = reuse {
                chunk
            } else {
                let Some(chunk) = Chunk::new(cap) else {
                    crate::log!("ring: out of memory allocating a chunk");
                    return;
                };
                if !chunk.locked && !g.lock_warned {
                    g.lock_warned = true;
                    crate::log!("ring: VirtualLock failed; buffer memory may be paged");
                }
                Arc::new(chunk)
            };
            g.allocated += cap;
            let seq = g.next_seq;
            g.next_seq += 1;
            g.chunks.push_back((seq, chunk));
            g.used = 0;
            g.ordinal = 0;
            g.audio_cache.fill(AudioLocation::default());
        } else if g.entries.len() >= max_entries {
            // The per-chunk bound guarantees the writable chunk survives.
            let old = evict_oldest(&mut g);
            recycle(&mut g, old);
        }
        let &(seq, ref chunk) = g.chunks.back().unwrap();
        let off = if let Some(off) = shared {
            off
        } else {
            let off = g.used;
            // Byte-addressed streams need no alignment. Append only. A chunk is
            // reused from offset zero only after every snapshot pin has gone.
            unsafe {
                std::ptr::copy_nonoverlapping(data.as_ptr(), chunk.ptr.add(off), need);
            }
            g.used += need;
            if let Some(i) = bucket {
                g.audio_cache[i] = AudioLocation {
                    off: off as u32,
                    size: hdr.size,
                };
            }
            off as u32
        };
        let record = SnapRec {
            hdr,
            chunk: seq,
            off,
            ordinal: g.ordinal,
        };
        g.ordinal += 1;
        g.entries.push_back(record);
        if hdr.stream != STREAM_VIDEO
            && let Some(until) = g.audio_until.get_mut(hdr.stream as usize - 1)
        {
            *until = hdr.pts + crate::util::qpc_freq() * 1024 / 48000;
            self.media_ready.notify_one();
        }
        if hdr.stream == STREAM_VIDEO {
            note_gap(&mut g, &hdr);
            g.last_video_pts = hdr.pts;
            self.media_ready.notify_one();
            let first_key = hdr.key && hdr.seg == g.cur_seg && g.cur_seg_first_pts.is_none();
            if hdr.key {
                g.keys.push_back(record);
                if hdr.seg == g.cur_seg {
                    g.cur_seg_first_pts.get_or_insert(hdr.pts);
                }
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
            if first_key || (hdr.key && g.history_secs > 0) {
                let mut retired = trim_history(&mut g);
                if first_key {
                    shrink_index(&mut g);
                }
                if !first_key && let Some(chunk) = retired.pop() {
                    recycle(&mut g, chunk);
                }
                drop(g);
                retire(retired);
            }
        }
    }

    /// Wait only for frames still in flight. Opening the overlay and picking a
    /// length can already have used up the entire quarter-second grace period.
    pub fn wait_for_media(&self, end: i64, fps: u32, audio: bool) {
        use crate::util::{qpc_freq, qpc_now, qpc_to_secs};
        let g = self.inner.lock().unwrap();
        let end = g.pause_start.map_or(end, |p| end.min(p));
        let target = end - qpc_freq() / fps.max(1) as i64;
        let remaining = (end - qpc_now() + qpc_freq() / 4).min(qpc_freq() / 4);
        let behind = |g: &Inner| {
            g.last_video_pts < target
                || (audio
                    && (g.audio_until.is_empty()
                        || g.audio_until
                            .iter()
                            .any(|&pts| pts < end - qpc_freq() / 48000)))
        };
        if remaining > 0 && behind(&g) {
            let timeout = std::time::Duration::from_secs_f64(qpc_to_secs(remaining));
            drop(
                self.media_ready
                    .wait_timeout_while(g, timeout, |g| behind(g))
                    .unwrap(),
            );
        }
    }

    #[cfg(test)]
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
            Some(p) => {
                let paused: i64 = g
                    .pauses
                    .iter()
                    .map(|&(a, b)| (b.min(g.last_video_pts) - a.max(p)).max(0))
                    .sum();
                crate::util::qpc_to_secs(g.last_video_pts - p - paused) + 1.0 / fps as f64
            }
            None => 0.0,
        };
        let period = crate::util::qpc_freq() / fps as i64;
        let max_secs = if g.history_secs == 0 {
            f64::INFINITY
        } else {
            g.history_secs as f64
        };
        Stats {
            buffered_secs: buffered_secs.min(max_secs),
            last_frame_end: g.last_video_pts + period,
            still_slack: if g.cur_seg_first_pts.is_some() {
                (max_secs - buffered_secs).clamp(0., 1.)
            } else {
                0.
            },
            bytes_used: g
                .chunks
                .back()
                .map_or(0, |(_, c)| g.allocated - c.cap + g.used) as u64,
            limit_bytes: g.limit as u64,
            video_kbps: kbps,
        }
    }

    /// Collects the records for "the last `secs` seconds of recorded video, ending at `end_qpc`".
    /// `secs: None` is the full video: everything the buffer still holds of the current segment, from its oldest
    /// decodable frame (the first key frame left after eviction, which can cut a GOP in half) to `end_qpc`.
    pub fn snapshot(&self, end_qpc: i64, secs: Option<f64>) -> Option<Snapshot> {
        let g = self.inner.lock().unwrap();
        // Nothing is on screen for the clip once capture is paused or stopped.
        let end_qpc = [g.pause_start, g.stopped]
            .into_iter()
            .flatten()
            .fold(end_qpc, i64::min);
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
        let end_pts = end_qpc.clamp(last_pts + period, last_pts + freq + period);
        let secs = if g.history_secs == 0 {
            secs
        } else {
            Some(secs.unwrap_or(f64::INFINITY).min(g.history_secs as f64))
        };
        let start_t = secs.map(|s| recorded_start(&g, end_pts, (s * freq as f64) as i64));
        // Locate the GOP in the sparse keyframe index, then the entry by its stable
        // physical address. Neither lookup walks the packet history.
        let first = g.keys.partition_point(|k| k.hdr.seg < seg);
        let last = g
            .keys
            .partition_point(|k| k.hdr.seg < seg || (k.hdr.seg == seg && k.hdr.pts <= last_pts));
        if first >= last {
            return None;
        }
        let key = if let Some(t) = start_t {
            let after = g.keys.partition_point(|k| {
                k.hdr.seg < seg || (k.hdr.seg == seg && k.hdr.pts <= t + period / 2)
            });
            g.keys[after.clamp(first + 1, last) - 1]
        } else {
            g.keys[first]
        };
        let key_i = g
            .entries
            .partition_point(|e| (e.chunk, e.ordinal) < (key.chunk, key.ordinal));
        let tracks = g.audio_tracks.len();
        // Audio from the keyframe on (not just the shown start), so players that ignore edit lists stay in sync.
        let shown_start_pts = g.entries[key_i].hdr.pts;
        // Audio may sit before key_i in the entry order (it is pushed with a different latency): scan a margin.
        let margin = crate::util::secs_to_qpc(1.0);
        let mut scan_from = key_i;
        while scan_from > 0 && g.entries[scan_from - 1].hdr.pts > shown_start_pts - margin {
            scan_from -= 1;
        }
        let first_chunk = g.entries[scan_from].chunk;
        let pin_from = (first_chunk - g.chunks.front()?.0) as usize;
        let chunks = g
            .chunks
            .range(pin_from..)
            .map(|(_, c)| Arc::clone(c))
            .collect();
        let tail_used = g.used;
        let audio_names = g.audio_tracks.clone();
        let pauses = g
            .pauses
            .iter()
            .copied()
            .filter(|&(a, b)| b > shown_start_pts && a < end_pts)
            .collect();
        let frame = freq * 1024 / 48000;
        let count = end_i - key_i + 1;
        let duration = (end_pts - shown_start_pts).max(0);
        let mut video = Vec::with_capacity(count.min((duration / period + 2) as usize));
        // A newly added stem can have seconds of packets in a multi-hour
        // buffer. Bound the total reservation even with many sparse tracks.
        let per_track = (duration / frame + 2) as usize;
        let reserve = per_track.min(count / tracks.max(1) + 32);
        let mut audio: Vec<Vec<SnapRec>> =
            (0..tracks).map(|_| Vec::with_capacity(reserve)).collect();
        for (i, e) in g.entries.range(scan_from..).enumerate() {
            if e.hdr.stream == STREAM_VIDEO {
                if (key_i..=end_i).contains(&(scan_from + i)) {
                    video.push(*e);
                }
            } else {
                let t = e.hdr.stream as usize - 1;
                if t < tracks && e.hdr.pts + frame > shown_start_pts && e.hdr.pts < end_pts {
                    audio[t].push(*e);
                }
            }
        }
        drop(g);
        let start_pts = start_t.unwrap_or(shown_start_pts);
        let skip = video
            .partition_point(|e| e.hdr.pts <= start_pts + period / 2)
            .saturating_sub(1);
        if video.is_empty() {
            return None;
        }
        Some(Snapshot {
            params,
            video,
            skip_frames: skip as u32,
            audio,
            audio_names,
            pauses,
            chunks,
            first_chunk,
            tail_used,
            end_pts,
            start_pts,
        })
    }
}

/// Adds a span with nothing recorded, joined with the ones it touches so none is counted twice.
fn add_gap(g: &mut Inner, mut from: i64, mut to: i64) {
    if to <= from {
        return;
    }
    while let Some(&(a, b)) = g.pauses.back()
        && b >= from
    {
        from = from.min(a);
        to = to.max(b);
        g.pauses.pop_back();
    }
    g.pauses.push_back((from, to));
}

/// Notices time that was never recorded, when a video frame arrives after it.
fn note_gap(g: &mut Inner, hdr: &RecHdr) {
    // Frames still being encoded when capture stopped belong before the gap.
    let stopped = g.stopped.take_if(|at| hdr.pts > *at);
    if hdr.seg != g.cur_seg || g.cur_seg_first_pts.is_none() {
        return;
    }
    if let Some(at) = stopped {
        add_gap(g, at, hdr.pts);
        return;
    }
    // A still picture is repeated every second, so a much longer hole in the video with no sound in it either
    // means the PC slept. With sound, only the encoder was held up: that time stays in.
    let from = g
        .last_video_pts
        .max(g.audio_until.first().copied().unwrap_or(0));
    let paused: i64 = g
        .pauses
        .iter()
        .rev()
        .take_while(|p| p.1 > from)
        .map(|p| p.1 - p.0.max(from))
        .sum();
    if hdr.pts - from - paused > crate::util::qpc_freq() * 5 / 2 {
        add_gap(g, from, hdr.pts);
    }
}

// A fixed amount of recorded time can span a longer wall-clock interval.
fn recorded_start(g: &Inner, end: i64, length: i64) -> i64 {
    let mut start = end.saturating_sub(length);
    for &(a, b) in g.pauses.iter().rev() {
        if b <= start {
            break;
        }
        if a < end {
            start = start.saturating_sub(b.min(end) - a);
        }
    }
    start
}

fn trim_history(g: &mut Inner) -> Vec<Arc<Chunk>> {
    let mut retired = Vec::new();
    // On the first keyframe of a new target, complete chunks belonging
    // exclusively to the previous, now unsaveable segment can be retired.
    if g.history_secs == 0 && g.keys.front().is_none_or(|k| k.hdr.seg == g.cur_seg) {
        return retired;
    }
    let cutoff = recorded_start(
        g,
        g.last_video_pts,
        crate::util::secs_to_qpc(g.history_secs as f64),
    );
    // Keep the preceding keyframe for decoding and a margin for asynchronously arriving audio.
    let first = g.keys.partition_point(|k| k.hdr.seg < g.cur_seg);
    let after = g
        .keys
        .partition_point(|k| k.hdr.seg < g.cur_seg || k.hdr.pts <= cutoff);
    if let Some(key) = g.keys.get(after.saturating_sub(1).max(first)) {
        let keep = key
            .chunk
            .saturating_sub(u64::from(!g.audio_tracks.is_empty()));
        while g.chunks.front().is_some_and(|(seq, _)| *seq < keep) {
            retired.push(evict_oldest(g));
        }
    }
    retired
}

// Large reductions to the RAM limit or retained history should release
// metadata as well as payload pages. Ordinary rollovers keep their capacity.
fn shrink_index(g: &mut Inner) {
    for index in [&mut g.entries, &mut g.keys] {
        let target = (index.len() * 2).max(4096);
        if index.capacity() > 2 * target {
            index.shrink_to(target);
        }
    }
}

fn max_records(limit: usize) -> usize {
    limit / (8 * size_of::<SnapRec>())
}

fn recycle(g: &mut Inner, chunk: Arc<Chunk>) {
    if g.spare.is_none() && chunk.cap == CHUNK_SIZE && Arc::strong_count(&chunk) == 1 {
        g.spare = Some(chunk);
    }
}

fn retire(chunks: Vec<Arc<Chunk>>) {
    // Unlocking gigabytes on a game switch can stall the encoder. Large
    // retirements happen on a short-lived worker, outside the capture lock.
    if chunks.len() > 4 {
        let _ = std::thread::Builder::new()
            .name("ir-release".into())
            .spawn(move || drop(chunks));
    }
}

fn evict_oldest(g: &mut Inner) -> Arc<Chunk> {
    let (seq, chunk) = g.chunks.pop_front().unwrap();
    g.allocated -= chunk.cap;
    if g.chunks.is_empty() {
        g.used = 0;
    }
    let n = g.entries.partition_point(|e| e.chunk <= seq);
    g.entries.drain(..n);
    while g.keys.front().is_some_and(|k| k.chunk <= seq) {
        g.keys.pop_front();
    }
    let first = g.keys.partition_point(|k| k.hdr.seg < g.cur_seg);
    g.cur_seg_first_pts = g.keys.get(first).map(|k| k.hdr.pts);
    // Previous segments without any remaining keyframe can no longer be decoded.
    let oldest_seg = g.keys.front().map_or(g.cur_seg, |k| k.hdr.seg);
    while g.segments.len() > 1 && g.segments[0].0 < oldest_seg {
        g.segments.pop_front();
    }
    while g
        .pauses
        .front()
        .is_some_and(|p| g.keys.front().is_none_or(|k| p.1 <= k.hdr.pts))
    {
        g.pauses.pop_front();
    }
    chunk
}

#[test]
fn time_with_the_recorder_off_is_not_buffered() {
    let r = Ring::new(16);
    let f = crate::util::qpc_freq();
    let p = VideoParams {
        codec: Codec::H264,
        width: 640,
        height: 360,
        fps: 10,
    };
    let push = |seg, stream, pts| {
        r.push(
            RecHdr {
                stream,
                seg,
                key: true,
                pts,
                size: 1,
            },
            &[1],
        )
    };
    let secs = |s: f64| (s * f as f64) as i64;
    let seg = r.begin_segment(p.clone());
    r.set_audio_tracks(vec!["Mix".into()]);
    for i in 0..=20 {
        push(seg, 0, i * f / 10);
        push(0, 1, i * f / 10);
    }
    // Rebuilt after a failure. A frame still in the encoder arrives after the stop.
    r.mark_stopped(secs(2.05));
    push(seg, 0, secs(2.04));
    assert!(r.inner.lock().unwrap().pauses.is_empty());
    assert_eq!(r.begin_segment(p.clone()), seg);
    push(seg, 0, secs(60.));
    assert_eq!(r.inner.lock().unwrap().pauses, [(secs(2.05), secs(60.))]);
    assert!((r.stats().buffered_secs - 2.15).abs() < 0.01);
    // A pause during a rebuild joins the gap instead of being counted twice.
    r.mark_pause(true, secs(60.5));
    r.mark_stopped(secs(61.));
    r.mark_pause(false, secs(70.));
    push(seg, 0, secs(71.));
    assert_eq!(
        r.inner.lock().unwrap().pauses.back(),
        Some(&(secs(60.5), secs(71.)))
    );
    // Asleep: neither stream has anything. An encoder held up while the sound goes on is not a gap.
    push(0, 1, secs(71.));
    push(seg, 0, secs(4000.));
    assert_eq!(r.inner.lock().unwrap().pauses.len(), 3);
    push(0, 1, secs(4009.8));
    push(seg, 0, secs(4010.));
    assert_eq!(r.inner.lock().unwrap().pauses.len(), 3);
    assert!((r.stats().buffered_secs - 12.67).abs() < 0.02);
    // A timed clip reaches back across the sleep.
    let snap = r.snapshot(secs(4010.), Some(10.3)).unwrap();
    assert_eq!(snap.video[0].hdr.pts, secs(60.));
    // Another target starts clean. Until then a clip ends where recording did.
    r.mark_stopped(secs(4010.5));
    let snap = r.snapshot(secs(4015.), None).unwrap();
    assert_eq!(snap.end_pts, secs(4010.5));
    r.split_on_next_frame();
    let next = r.begin_segment(p);
    push(next, 0, secs(4020.));
    let g = r.inner.lock().unwrap();
    assert!(g.stopped.is_none());
    assert_eq!(g.pauses.back().unwrap().1, secs(4000.));
}

#[test]
fn a_closed_app_keeps_its_buffered_track() {
    let r = Ring::new(16);
    let f = crate::util::qpc_freq();
    let seg = r.begin_segment(VideoParams {
        codec: Codec::H264,
        width: 640,
        height: 360,
        fps: 30,
    });
    let push = |stream, pts, b| {
        r.push(
            RecHdr {
                stream,
                seg: if stream == 0 { seg } else { 0 },
                key: true,
                pts,
                size: 1,
            },
            &[b],
        )
    };
    let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    r.set_audio_tracks(names(&["Mix", "Game", "Chat", "Mic"]));
    push(0, 0, 0);
    for t in 1..=4 {
        push(t, 0, t);
    }
    r.set_audio_tracks(names(&["Mix", "Game", "Mic"]));
    push(3, f / 2, 14);
    let snap = r.snapshot(f, None).unwrap();
    assert_eq!(snap.audio_names, names(&["Mix", "Game", "Mic", "Chat"]));
    assert_eq!(snap.audio[2].len(), 2);
    assert_eq!(snap.data(&snap.audio[3][0]), &[3]);
    // Saves wait for live tracks only.
    assert_eq!(r.inner.lock().unwrap().audio_until.len(), 3);
    // Back again: the old packets join the live track. Tracks that never held any are dropped.
    r.set_audio_tracks(names(&["Mix", "Chat", "Game", "Mic", "Extra"]));
    r.set_audio_tracks(names(&["Mix", "Chat", "Game", "Mic"]));
    let snap = r.snapshot(f, None).unwrap();
    assert_eq!(snap.audio_names, names(&["Mix", "Chat", "Game", "Mic"]));
    assert_eq!(snap.data(&snap.audio[1][0]), &[3]);
}

#[test]
fn eviction_preserves_snapshots_and_skips_partial_gops() {
    let r = Ring::new(8);
    let seg = r.begin_segment(VideoParams {
        codec: Codec::H264,
        width: 640,
        height: 360,
        fps: 30,
    });
    let push = |pts, key| {
        r.push(
            RecHdr {
                stream: 0,
                seg,
                key,
                pts,
                size: 1,
            },
            &[pts as u8],
        )
    };
    push(1, true);
    let saved = r.snapshot(1, None).unwrap();
    // Force rollover without manufacturing hundreds of MB of packet data.
    r.inner.lock().unwrap().used = CHUNK_SIZE;
    push(2, false);
    push(3, true);
    r.inner.lock().unwrap().used = CHUNK_SIZE;
    push(4, false);
    assert_eq!(saved.data(&saved.video[0]), &[1]);
    let current = r.snapshot(4, None).unwrap();
    assert_eq!(current.video.len(), 2);
    assert_eq!(current.video[0].hdr.pts, 3);
}

#[test]
fn repeated_audio_keeps_independent_timestamps_and_survives_recycling() {
    let r = Ring::new(8);
    let f = crate::util::qpc_freq();
    let seg = r.begin_segment(VideoParams {
        codec: Codec::Av1,
        width: 640,
        height: 360,
        fps: 30,
    });
    r.set_audio_tracks(vec!["Mix".into(), "Game".into()]);
    let packet = |pts, stream, b| {
        r.push(
            RecHdr {
                pts,
                stream,
                key: true,
                seg: if stream == 0 { seg } else { 0 },
                size: 512,
            },
            &[b; 512],
        )
    };
    packet(0, 0, 10);
    packet(0, 1, 1);
    packet(0, 2, 2);
    packet(f, 0, 11);
    packet(f, 1, 2);
    packet(f, 2, 1);
    packet(f + f / 50, 1, 1);
    assert_eq!(r.stats().bytes_used, 4 * 512);
    let saved = r.snapshot(2 * f, Some(1.)).unwrap();
    assert_eq!(saved.video[0].hdr.pts, f);
    assert_eq!(saved.audio[0].len(), 2);
    assert_eq!(saved.audio[0][1].hdr.pts, f + f / 50);
    for i in 2..9 {
        r.inner.lock().unwrap().used = CHUNK_SIZE;
        packet(i * f, 0, i as u8);
        packet(i * f, 1, 1);
    }
    assert_eq!(saved.data(&saved.audio[0][0]), &[2; 512]);
    assert_eq!(saved.data(&saved.audio[1][0]), &[1; 512]);
    let latest = r.snapshot(9 * f, None).unwrap();
    assert_eq!(latest.video.len(), 2);
    assert_eq!(latest.data(&latest.audio[0][1]), &[1; 512]);
}

#[test]
fn silent_packets_cannot_grow_the_index_forever() {
    let r = Ring::new(8);
    for i in 0..60_000 {
        r.push(
            RecHdr {
                pts: i,
                stream: 1,
                key: true,
                seg: 0,
                size: 512,
            },
            &[1; 512],
        );
    }
    let g = r.inner.lock().unwrap();
    assert!(g.entries.len() <= max_records(g.limit));
    assert!(g.allocated <= g.limit);
}

#[test]
fn switching_target_releases_old_chunks_after_the_first_new_key() {
    let r = Ring::new(16);
    let p = VideoParams {
        codec: Codec::Av1,
        width: 640,
        height: 360,
        fps: 30,
    };
    let old = r.begin_segment(p.clone());
    let push = |seg, pts| {
        r.push(
            RecHdr {
                pts,
                stream: 0,
                key: true,
                seg,
                size: 1,
            },
            &[seg as u8],
        )
    };
    push(old, 0);
    r.inner.lock().unwrap().used = CHUNK_SIZE;
    push(old, 1);
    r.split_on_next_frame();
    let new = r.begin_segment(p);
    let saved = r.snapshot(1, None).unwrap();
    r.inner.lock().unwrap().used = CHUNK_SIZE;
    push(new, 2);
    assert_eq!(r.inner.lock().unwrap().chunks.len(), 1);
    assert_eq!(saved.data(&saved.video[0]), &[old as u8]);
    assert_eq!(r.snapshot(2, None).unwrap().video.len(), 1);
}

#[test]
fn only_compatible_headers_extend_the_advertised_buffer() {
    let r = Ring::new(16);
    let p = VideoParams {
        codec: Codec::H264,
        width: 1920,
        height: 1080,
        fps: 60,
    };
    let old = r.begin_segment(p.clone());
    let push = |seg, pts| {
        r.push(
            RecHdr {
                pts,
                stream: 0,
                key: true,
                seg,
                size: 1,
            },
            &[1],
        )
    };
    let second = crate::util::qpc_freq();
    push(r.check_headers(old, b"sps", b"pps"), second);
    let next = r.begin_segment(p);
    push(r.check_headers(next, b"sps", b"pps"), 2 * second);
    assert!(r.stats().buffered_secs > 1.);
    let prev = r.snapshot(2 * second, None).unwrap();
    let new = r.check_headers(next, b"sps", b"changed");
    assert_ne!(new, old);
    push(new, 3 * second);
    assert!(r.stats().buffered_secs < 0.02);
    assert_eq!(r.snapshot(3 * second, None).unwrap().video.len(), 1);
    assert_eq!(prev.video.len(), 2);
}

#[test]
fn media_wait_tracks_each_stem_and_clamps_at_pause() {
    use crate::util::{qpc_freq, qpc_now};
    let r = Ring::new(16);
    let seg = r.begin_segment(VideoParams {
        codec: Codec::Av1,
        width: 640,
        height: 360,
        fps: 30,
    });
    let end = qpc_now();
    r.mark_pause(true, end);
    r.set_audio_tracks(vec!["mix".into(), "mic".into()]);
    let push = |stream, pts| {
        r.push(
            RecHdr {
                pts,
                stream,
                key: true,
                seg,
                size: 1,
            },
            &[1],
        )
    };
    push(0, end);
    push(1, end - qpc_freq() / 50);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            push(2, end - qpc_freq() / 50);
        });
        r.wait_for_media(end + qpc_freq(), 30, true);
        assert!(r.inner.lock().unwrap().audio_until[1] >= end);
    });
}
