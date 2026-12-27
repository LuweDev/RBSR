//! Mouse timeline previews. The decoder owns its own clock and never selects audio.
use egui::{Color32, ColorImage};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{Receiver, SyncSender, sync_channel},
};
use std::time::{Duration, Instant};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, StructuredStorage::PROPVARIANT,
};
use windows::core::{GUID, Interface, Result};

const VIDEO: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

pub struct Worker {
    tx: SyncSender<f64>,
    pub rx: Receiver<Option<ColorImage>>,
    stop: Arc<AtomicBool>,
}

impl Worker {
    pub fn start(path: PathBuf) -> Option<Self> {
        let (tx, requests) = sync_channel::<f64>(1);
        let (results, rx) = sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let cancelled = stop.clone();
        std::thread::Builder::new()
            .name("ir-preview".into())
            .spawn(move || unsafe {
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                    return;
                }
                if MFStartup(MF_VERSION, MFSTARTUP_FULL).is_ok() {
                    if let Ok(mut decoder) = Decoder::open(&path) {
                        while let Ok(time) = requests.recv() {
                            if cancelled.load(Ordering::Relaxed) {
                                break;
                            }
                            let image = decoder.frame(time, &cancelled).ok().flatten();
                            if results.send(image).is_err() {
                                break;
                            }
                        }
                    }
                    let _ = MFShutdown();
                }
                CoUninitialize();
            })
            .ok()?;
        Some(Self { tx, rx, stop })
    }

    pub fn request(&self, time: f64) -> bool {
        self.tx.try_send(time).is_ok()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Decoder {
    reader: IMFSourceReader,
    next: Option<i64>,
    /// The request that ran out of time while decoding up to its frame.
    unfinished: Option<i64>,
    lead: f64,
    size: [usize; 2],
}

impl Decoder {
    fn open(path: &Path) -> Result<Self> {
        let lead = crate::player::edit_lead_in(path).unwrap_or_default();
        let (stream, _) = crate::player::preview_stream(path, lead)
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
        unsafe {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2)?;
            let attrs = attrs.unwrap();
            attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromByteStream(&stream, &attrs)?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(VIDEO, true)?;
            let native = reader
                .GetNativeMediaType(VIDEO, 0)?
                .GetUINT64(&MF_MT_FRAME_SIZE)?;
            let (w, h) = ((native >> 32) as u32, native as u32);
            let scale = (224. / w.max(1) as f64).min(128. / h.max(1) as f64).min(1.);
            let dim = |v: u32| ((v as f64 * scale / 2.).round() as u32).max(1) * 2;
            let (w, h) = (dim(w), dim(h));
            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            out.SetUINT64(&MF_MT_FRAME_SIZE, ((w as u64) << 32) | h as u64)?;
            reader.SetCurrentMediaType(VIDEO, None, &out)?;
            Ok(Self {
                reader,
                next: None,
                unfinished: None,
                lead,
                size: [w as usize, h as usize],
            })
        }
    }

    fn frame(&mut self, time: f64, cancel: &AtomicBool) -> Result<Option<ColorImage>> {
        let target = ((self.lead + time) * 1e7).round() as i64;
        let start = Instant::now();
        unsafe {
            // Adjacent forward previews share decoder state instead of
            // repeatedly decoding the entire group of pictures.
            // The same goes for a request that ran out of time: carry on from
            // there, or a slow decoder would redo that work and never arrive.
            const NEAR: i64 = 2_500_000;
            let unfinished = self.unfinished.take();
            if !self.next.take().is_some_and(|next| {
                target >= next
                    && (target - next <= NEAR
                        || unfinished.is_some_and(|t| (target - t).abs() <= NEAR))
            }) {
                self.reader
                    .SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(target))?;
            }
            let mut chosen = None;
            let mut reached = None;
            // Seek may land on the previous keyframe. Stop at the sample
            // covering the requested position, or yield on slow decoders.
            for _ in 0..180 {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let (mut flags, mut ts, mut sample) = (0, 0, None);
                self.reader.ReadSample(
                    VIDEO,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )?;
                if flags & (MF_SOURCE_READERF_ERROR.0 | MF_SOURCE_READERF_ENDOFSTREAM.0) as u32 != 0
                {
                    reached = None;
                    break;
                }
                if let Some(sample) = sample {
                    let end = ts.saturating_add(sample.GetSampleDuration().unwrap_or(1));
                    if ts > target && chosen.is_some() {
                        reached = None;
                        break;
                    }
                    // A timed-out seek may still be decoding pre-roll from
                    // before a trim. Prefer the timestamp over an unrelated frame.
                    if end > (self.lead * 1e7).round() as i64
                        && end >= target.saturating_sub(500_000)
                        && ts <= target.saturating_add(500_000)
                    {
                        chosen = Some(sample);
                    }
                    if end > target {
                        self.next = Some(end);
                        reached = None;
                        break;
                    }
                    reached = Some(end);
                }
                if start.elapsed() > Duration::from_millis(180) {
                    break;
                }
            }
            if reached.is_some() {
                self.next = reached;
                self.unfinished = Some(target);
            }
            let Some(sample) = chosen else {
                return Ok(None);
            };
            let mt = self.reader.GetCurrentMediaType(VIDEO)?;
            let [w, h] = self.size;
            if mt.GetGUID(&MF_MT_SUBTYPE)? != MFVideoFormat_RGB32
                || mt.GetUINT64(&MF_MT_FRAME_SIZE)? != ((w as u64) << 32) | h as u64
            {
                return Ok(None);
            }
            let buffer = sample.ConvertToContiguousBuffer()?;
            let mut pixels = Vec::with_capacity(w * h);
            let mut row = |bytes: &[u8]| {
                pixels.extend(
                    bytes
                        .chunks_exact(4)
                        .map(|p| Color32::from_rgb(p[2], p[1], p[0])),
                )
            };
            if let Ok(two) = buffer.cast::<IMF2DBuffer2>() {
                let (mut top, mut pitch, mut data, mut len) =
                    (std::ptr::null_mut(), 0, std::ptr::null_mut(), 0);
                two.Lock2DSize(
                    MF2DBuffer_LockFlags_Read,
                    &mut top,
                    &mut pitch,
                    &mut data,
                    &mut len,
                )?;
                if !data.is_null() && !top.is_null() {
                    let bytes = std::slice::from_raw_parts(data, len as usize);
                    for y in 0..h {
                        let offset = (top as i64 - data as i64) + y as i64 * pitch as i64;
                        if offset < 0 || offset as usize + w * 4 > bytes.len() {
                            break;
                        }
                        row(&bytes[offset as usize..offset as usize + w * 4]);
                    }
                }
                two.Unlock2D()?;
            } else {
                let stride = mt
                    .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                    .unwrap_or((w * 4) as u32) as i32;
                let (mut data, mut len) = (std::ptr::null_mut(), 0);
                buffer.Lock(&mut data, None, Some(&mut len))?;
                let pitch = stride.unsigned_abs() as usize;
                if !data.is_null() && pitch >= w * 4 && pitch * h <= len as usize {
                    let bytes = std::slice::from_raw_parts(data, len as usize);
                    for y in 0..h {
                        let off = if stride < 0 { h - 1 - y } else { y } * pitch;
                        row(&bytes[off..off + w * 4]);
                    }
                }
                buffer.Unlock()?;
            }
            Ok((pixels.len() == w * h).then(|| ColorImage::new(self.size, pixels)))
        }
    }
}
