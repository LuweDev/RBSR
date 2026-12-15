//! Video pipeline: Windows Graphics Capture, NV12 conversion, hardware encoder, ring.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::*};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::*;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Threading::*;
use windows::Win32::System::WinRT::Direct3D11::*;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::*;

use crate::convert::Converter;
use crate::d3d::{self, Device};
use crate::encoder::{EncParams, Encoder};
use crate::ring::{Codec, RecHdr, Ring, STREAM_VIDEO, VideoParams};
use crate::util::{hns_to_qpc, qpc_freq, qpc_now};

const BATCH: usize = 4;
const WGC_BUFFERS: i32 = 6;
const POOL: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Target {
    Window(HWND),
    Monitor(HMONITOR),
}
unsafe impl Send for Target {}

pub struct VideoConfig {
    pub fps: u32,
    pub out_w: u32,
    pub out_h: u32,
    pub kbps_av1: u32,
    pub kbps_h264: u32,
    pub quality: i32,
    pub prefer_av1: bool,
    pub force_h264: bool,
    pub vendor_pref: i32,
    pub cursor: bool,
}

#[derive(Default)]
pub struct Counters {
    pub delivered: AtomicU64,
    pub captured: AtomicU64,
    pub dropped_no_slot: AtomicU64,
    pub encoded: AtomicU64,
    pub repeated: AtomicU64,
    pub bytes: AtomicU64,
}

struct Job {
    slot: usize,
    idx: i64,
    fence: u64,
}

struct Held {
    frame: Direct3D11CaptureFrame,
    slot_idx: i64,
}

struct CapState {
    dev: Device,
    ctx4: ID3D11DeviceContext4,
    fence: ID3D11Fence,
    fence_value: u64,
    conv: Converter,
    pool_tex: Vec<ID3D11Texture2D>,
    batch: Vec<Held>,
    anchor: i64,
    last_slot: i64,
    period: i64,
    pool_size: SizeInt32,
    /// Capture format: 8-bit BGRA for an SDR display, FP16 scRGB for HDR (tone mapped by the converter).
    pixel_format: DirectXPixelFormat,
    winrt_dev: IDirect3DDevice,
    pool: Option<Direct3D11CaptureFramePool>,
    session: Option<GraphicsCaptureSession>,
    /// Kept alive for its Closed event.
    item: Option<GraphicsCaptureItem>,
    stopped: bool,
}

pub struct Shared {
    cap: Mutex<CapState>,
    free: Mutex<Vec<usize>>,
    tx: Mutex<Option<Sender<Job>>>,
    pub counters: Counters,
    pub paused: AtomicBool,
    pub pause_gen: AtomicU64,
    pub failed: AtomicBool,
    pub fail_reason: Mutex<String>,
    batch_since: AtomicI64,
    /// QPC time of slot 0's presentation (arrival anchor corrected by the measured compositor latency).
    pts_anchor: AtomicI64,
    latency: AtomicI64,
    period: i64,
    /// Slot index of the newest keyframe the encoder produced (read from its output).
    last_key_idx: AtomicI64,
}

// CapState's D3D/WinRT objects are only used under the mutex; the D3D device is multithread-protected.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

pub struct VideoPipeline {
    pub shared: Arc<Shared>,
    enc_thread: Option<std::thread::JoinHandle<()>>,
    pub codec: Codec,
    pub encoder_name: &'static str,
    pub out_w: u32,
    pub out_h: u32,
    pub fps: u32,
    pub monitor: HMONITOR,
}

fn capture_format(hdr: bool) -> DirectXPixelFormat {
    // On an SDR display the composed image is 8-bit anyway: FP16 would only double the copy the compositor makes for
    // every delivered frame and the bandwidth the converter reads.
    if hdr {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    }
}

fn monitor_of(t: Target) -> HMONITOR {
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    match t {
        Target::Window(h) => unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) },
        Target::Monitor(m) => m,
    }
}

pub fn capture_size(t: Target) -> Result<(u32, u32)> {
    let item = create_item(t)?;
    let s = item.Size()?;
    Ok((s.Width.max(2) as u32, s.Height.max(2) as u32))
}

fn create_item(t: Target) -> Result<GraphicsCaptureItem> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    unsafe {
        match t {
            Target::Window(h) => interop.CreateForWindow(h),
            Target::Monitor(m) => interop.CreateForMonitor(m),
        }
    }
}

/// Asks once for borderless capture (no yellow frame). Blocking; call off the UI thread.
pub fn request_borderless() {
    if let Ok(true) = ApiInformation::IsPropertyPresent(
        &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
        &HSTRING::from("IsBorderRequired"),
    ) {
        if let Ok(op) =
            GraphicsCaptureAccess::RequestAccessAsync(GraphicsCaptureAccessKind::Borderless)
        {
            let r = op.join();
            crate::log!("borderless capture access: {:?}", r.map(|s| s.0));
        }
    }
}

impl VideoPipeline {
    pub fn start(target: Target, cfg: &VideoConfig, ring: Arc<Ring>) -> Result<VideoPipeline> {
        let monitor = monitor_of(target);
        let adapter = d3d::adapter_for_monitor(monitor)?;
        let dev = d3d::create_device(&adapter, false)?;
        let enc_dev = d3d::create_device(&adapter, true)?;
        crate::log!(
            "video: GPU {} (vendor {:04x}), target {:?}",
            dev.adapter_name,
            dev.vendor,
            target
        );

        let item = create_item(target)?;
        let size = item.Size()?;
        let period = qpc_freq() / cfg.fps as i64;

        let mut conv = Converter::new(&dev, cfg.out_w, cfg.out_h)?;
        let (hdr, white, peak) = d3d::hdr_info(monitor);
        conv.set_hdr(hdr, white, peak);
        crate::log!(
            "video: {}x{} -> {}x{} @{} fps, HDR {} (SDR white {:.0} nits, peak {:.0})",
            size.Width,
            size.Height,
            cfg.out_w,
            cfg.out_h,
            cfg.fps,
            hdr,
            white,
            peak
        );

        // NV12 pool, shared with the encoder device.
        let mut pool_tex = Vec::new();
        let mut pool_enc = Vec::new();
        // Intel's encoder works on 16-aligned frames (1080 lines become 1088) and reads the imported texture at
        // that size: give it the room. The converter still draws out_w x out_h; the rest is cropped.
        let (tw, th) = if enc_dev.vendor == d3d::VENDOR_INTEL {
            ((cfg.out_w + 15) & !15, (cfg.out_h + 15) & !15)
        } else {
            (cfg.out_w, cfg.out_h)
        };
        for _ in 0..POOL {
            let t = d3d::create_tex(
                &dev.device,
                tw,
                th,
                DXGI_FORMAT_NV12,
                D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
                D3D11_RESOURCE_MISC_SHARED,
            )?;
            let res: IDXGIResource = t.cast()?;
            let h = unsafe { res.GetSharedHandle()? };
            let mut opened: Option<ID3D11Texture2D> = None;
            unsafe { enc_dev.device.OpenSharedResource(h, &mut opened)? };
            pool_tex.push(t);
            pool_enc.push(opened.ok_or_else(|| Error::new(E_FAIL, "OpenSharedResource"))?);
        }
        let dev5: ID3D11Device5 = dev.device.cast()?;
        let fence: ID3D11Fence = unsafe {
            let mut f: Option<ID3D11Fence> = None;
            dev5.CreateFence(0, D3D11_FENCE_FLAG_NONE, &mut f)?;
            f.unwrap()
        };
        let ctx4: ID3D11DeviceContext4 = dev.context.cast()?;

        let winrt_dev: IDirect3DDevice = unsafe {
            let dxgi: IDXGIDevice = dev.device.cast()?;
            CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?
        };

        // Encoder.
        // Set once the pipeline exists (the encoder is created first); packets before that are stamped "now".
        let shared_cell: Arc<OnceLock<Arc<Shared>>> = Arc::new(OnceLock::new());
        let ring2 = ring.clone();
        let fps = cfg.fps;
        let p = EncParams {
            width: cfg.out_w,
            height: cfg.out_h,
            fps: cfg.fps,
            kbps_av1: cfg.kbps_av1,
            kbps_h264: cfg.kbps_h264,
            gop: cfg.fps, // 1 s GOP
            quality: cfg.quality,
            prefer_av1: cfg.prefer_av1,
            force_h264: cfg.force_h264,
        };
        let sc = shared_cell.clone();
        let (w, h) = (cfg.out_w, cfg.out_h);
        let encoder = Encoder::create(
            &enc_dev.device,
            enc_dev.vendor,
            cfg.vendor_pref,
            &p,
            &pool_enc,
            move |codec| {
                let ring = ring2.clone();
                let sc = sc.clone();
                let mut seg: Option<u32> = None;
                let mut seq: Option<Vec<u8>> = None;
                let mut fixed = Vec::new();
                Box::new(move |data: &[u8], key: bool, idx: u64| {
                    // Keyframes are read from the data itself: replays may only start on real ones, and the encoder's
                    // flag is not always exact (Intel AV1 in particular).
                    let mut data = data;
                    let key = match codec {
                        Codec::Av1 => {
                            let key = crate::mp4::av1_is_key(data).unwrap_or(key);
                            if crate::mp4::av1_has_seq(data) {
                                if let Some(h) = crate::mp4::av1_seq_header(data) {
                                    seq = Some(h);
                                }
                            } else if key {
                                // A start point needs the sequence header in front of it.
                                if let Some(h) = &seq {
                                    crate::mp4::av1_with_seq(data, h, &mut fixed);
                                    data = &fixed;
                                }
                            }
                            key
                        }
                        Codec::H264 => crate::mp4::h264_is_idr(data).unwrap_or(key),
                    };
                    let s = seg.get_or_insert_with(|| {
                        ring.begin_segment(VideoParams {
                            codec,
                            width: w,
                            height: h,
                            fps,
                        })
                    });
                    let pts = match sc.get() {
                        Some(sh) => {
                            if key {
                                sh.last_key_idx.store(idx as i64, Relaxed);
                            }
                            sh.counters.bytes.fetch_add(data.len() as u64, Relaxed);
                            sh.pts_anchor.load(Relaxed) + idx as i64 * sh.period
                                - sh.latency.load(Relaxed)
                        }
                        None => qpc_now(),
                    };
                    ring.push(
                        RecHdr {
                            stream: STREAM_VIDEO,
                            key,
                            seg: *s,
                            pts,
                            size: data.len() as u32,
                        },
                        data,
                    );
                })
            },
        )
        .map_err(|e| Error::new(E_FAIL, e))?;
        let codec = encoder.codec;
        let encoder_name = encoder.vendor_name;
        crate::log!("video: encoder {} {:?}", encoder_name, codec);

        let pixel_format = capture_format(hdr);
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_dev,
            pixel_format,
            WGC_BUFFERS,
            size,
        )?;
        let session = pool.CreateCaptureSession(&item)?;
        let cls = HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession");
        if ApiInformation::IsPropertyPresent(&cls, &HSTRING::from("IsCursorCaptureEnabled"))
            .unwrap_or(false)
        {
            let _ = session.SetIsCursorCaptureEnabled(cfg.cursor);
        }
        if ApiInformation::IsPropertyPresent(&cls, &HSTRING::from("IsBorderRequired"))
            .unwrap_or(false)
        {
            let _ = session.SetIsBorderRequired(false);
        }
        let has_interval =
            ApiInformation::IsPropertyPresent(&cls, &HSTRING::from("MinUpdateInterval"))
                .unwrap_or(false);
        // Never ask for frames much faster than we record: every delivered frame is an extra full-screen copy in
        // the compositor, and on a high refresh desktop (a 240 Hz cursor) that made the desktop itself drop frames.
        let interval_ms = min_interval_ms(cfg.fps);
        if has_interval {
            let _ = session.SetMinUpdateInterval(windows::Foundation::TimeSpan {
                duration: (interval_ms * 10_000.0) as i64,
            });
        }

        let (tx, rx) = channel::<Job>();
        let shared = Arc::new(Shared {
            cap: Mutex::new(CapState {
                dev: dev.clone(),
                ctx4,
                fence,
                fence_value: 0,
                conv,
                pool_tex,
                batch: Vec::with_capacity(BATCH),
                anchor: 0,
                last_slot: -1,
                period,
                pool_size: size,
                pixel_format,
                winrt_dev,
                pool: Some(pool.clone()),
                session: Some(session.clone()),
                item: Some(item.clone()),
                stopped: false,
            }),
            free: Mutex::new((0..POOL).collect()),
            tx: Mutex::new(Some(tx)),
            counters: Counters::default(),
            paused: AtomicBool::new(false),
            pause_gen: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            fail_reason: Mutex::new(String::new()),
            batch_since: AtomicI64::new(0),
            pts_anchor: AtomicI64::new(0),
            latency: AtomicI64::new(0),
            period,
            last_key_idx: AtomicI64::new(-1),
        });
        let _ = shared_cell.set(shared.clone());

        // Encoder thread.
        let sh = shared.clone();
        let fence_enc = SendCell(shared.cap.lock().unwrap().fence.clone());
        let enc_thread = std::thread::Builder::new()
            .name("ir-encode".into())
            .spawn(move || encode_loop(sh, rx, encoder, fence_enc, fps))
            .map_err(|_| Error::new(E_FAIL, "thread"))?;

        // Frames.
        let sh = shared.clone();
        pool.FrameArrived(&TypedEventHandler::new(
            move |p: Ref<Direct3D11CaptureFramePool>, _| {
                if let Some(p) = p.as_ref() {
                    on_frame(&sh, p);
                }
                Ok(())
            },
        ))?;
        // The window closed or the monitor went away: without this the replay would just freeze.
        let sh = shared.clone();
        item.Closed(&TypedEventHandler::new(move |_, _| {
            fail(&sh, "capture target closed".into());
            Ok(())
        }))?;
        session.StartCapture()?;

        Ok(VideoPipeline {
            shared,
            enc_thread: Some(enc_thread),
            codec,
            encoder_name,
            out_w: cfg.out_w,
            out_h: cfg.out_h,
            fps: cfg.fps,
            monitor,
        })
    }

    pub fn set_paused(&self, p: bool) {
        if p && !self.shared.paused.load(SeqCst) {
            self.shared.pause_gen.fetch_add(1, SeqCst);
        }
        self.shared.paused.store(p, SeqCst);
    }

    pub fn refresh_hdr(&self) {
        let (hdr, white, peak) = d3d::hdr_info(self.monitor);
        if let Ok(mut c) = self.shared.cap.lock() {
            c.conv.set_hdr(hdr, white, peak);
            // HDR switched on or off: capture in the matching format from the next frame on.
            let want = capture_format(hdr);
            if want != c.pixel_format && !c.stopped {
                c.pixel_format = want;
                let (dev, size) = (c.winrt_dev.clone(), c.pool_size);
                if let Some(p) = &c.pool {
                    let _ = p.Recreate(&dev, want, WGC_BUFFERS, size);
                }
                c.conv.forget_sources();
                crate::log!("capture: HDR {hdr}, format {:?}", want.0);
            }
        }
    }

    pub fn failed(&self) -> bool {
        self.shared.failed.load(SeqCst)
    }

    pub fn stop(&mut self) {
        // Called by stop_recording and again on drop: only the first call does anything.
        if self.enc_thread.is_none() {
            return;
        }
        // Taken under the lock, closed after it: a frame callback waiting on the lock must not be waited on.
        let (held, session, pool, item) = {
            let mut c = self.shared.cap.lock().unwrap();
            c.stopped = true;
            (
                c.batch.drain(..).collect::<Vec<_>>(),
                c.session.take(),
                c.pool.take(),
                c.item.take(),
            )
        };
        for h in held {
            let _ = h.frame.Close();
        }
        if let Some(s) = session {
            let _ = s.Close();
        }
        if let Some(p) = pool {
            let _ = p.Close();
        }
        drop(item);
        *self.shared.tx.lock().unwrap() = None;
        if let Some(t) = self.enc_thread.take() {
            let _ = t.join();
        }
        let c = &self.shared.counters;
        crate::log!(
            "video stopped: delivered {} captured {} encoded {} repeated {} no-slot drops {} bytes {}",
            c.delivered.load(Relaxed),
            c.captured.load(Relaxed),
            c.encoded.load(Relaxed),
            c.repeated.load(Relaxed),
            c.dropped_no_slot.load(Relaxed),
            c.bytes.load(Relaxed)
        );
    }
}

impl Drop for VideoPipeline {
    fn drop(&mut self) {
        self.stop();
    }
}

impl VideoPipeline {
    /// Test hook: behave as if the encoder had failed.
    pub fn simulate_failure(&self) {
        fail(&self.shared, "simulated failure (test)".into());
    }
}

fn fail(sh: &Shared, why: String) {
    if !sh.failed.swap(true, SeqCst) {
        crate::log!("video pipeline failed: {why}");
        *sh.fail_reason.lock().unwrap() = why;
    }
}

/// Shortest gap between delivered frames: a little under one output frame, so a frame for every output slot still
/// arrives (with jitter to spare) but nothing more.
fn min_interval_ms(fps: u32) -> f64 {
    1000.0 / fps.max(1) as f64 * 0.8
}

fn on_frame(sh: &Arc<Shared>, pool: &Direct3D11CaptureFramePool) {
    let arrive = qpc_now();
    let mut c = sh.cap.lock().unwrap();
    if c.stopped {
        return;
    }
    let frame = match pool.TryGetNextFrame() {
        Ok(f) => f,
        Err(_) => return,
    };
    sh.counters.delivered.fetch_add(1, Relaxed);
    let period = c.period;
    // Failed: the engine rebuilds the pipeline shortly; converting frames nobody will encode is wasted GPU time.
    if sh.failed.load(Relaxed) {
        let _ = frame.Close();
        return;
    }

    if sh.paused.load(Relaxed) {
        let _ = frame.Close();
        c.last_slot = -1;
        c.anchor = 0;
        return;
    }

    // Pace on arrival time: one frame per output slot.
    if c.anchor == 0 {
        // Keep the slot grid continuous across pauses: slot numbers stay global, counted from the first anchor.
        let prev = sh.pts_anchor.load(Relaxed);
        if prev != 0 {
            c.last_slot = (arrive - period / 2 - prev) / period - 1;
            c.anchor = prev;
        } else {
            c.anchor = arrive - period / 2;
            sh.pts_anchor.store(c.anchor, Relaxed);
        }
    }
    let arrive_slot = (arrive - c.anchor) / period;
    let mut slot = arrive_slot;
    if arrive_slot - 1 > c.last_slot {
        slot = arrive_slot - 1;
    }
    if slot <= c.last_slot {
        let _ = frame.Close();
        return;
    }
    c.last_slot = slot;

    // Compositor latency (arrival - SystemRelativeTime), smoothed: used to stamp frames with composition time.
    if let Ok(srt) = frame.SystemRelativeTime() {
        let os = hns_to_qpc(srt.duration);
        let lat = (arrive - os).clamp(0, qpc_freq() / 10);
        let old = sh.latency.load(Relaxed);
        sh.latency.store(
            if old == 0 {
                lat
            } else {
                old + (lat - old) / 16
            },
            Relaxed,
        );
    }

    // Window resized: recreate the pool at the new size (output size stays fixed; the converter letterboxes).
    if let Ok(cs) = frame.ContentSize() {
        if (cs.Width != c.pool_size.Width || cs.Height != c.pool_size.Height)
            && cs.Width > 0
            && cs.Height > 0
        {
            c.pool_size = cs;
            let dev = c.winrt_dev.clone();
            let fmt = c.pixel_format;
            if let Some(p) = &c.pool {
                let _ = p.Recreate(&dev, fmt, WGC_BUFFERS, cs);
            }
            c.conv.forget_sources();
            crate::log!("capture: content size {}x{}", cs.Width, cs.Height);
        }
    }

    sh.counters.captured.fetch_add(1, Relaxed);
    if c.batch.is_empty() {
        sh.batch_since.store(arrive, Relaxed);
    }
    c.batch.push(Held {
        frame,
        slot_idx: slot,
    });
    if c.batch.len() >= BATCH {
        process_batch(sh, &mut c);
    }
}

/// Converts the held frames into pool textures, signals the fence once and hands them to the encoder.
fn process_batch(sh: &Shared, c: &mut CapState) {
    if c.batch.is_empty() {
        return;
    }
    let held: Vec<Held> = c.batch.drain(..).collect();
    sh.batch_since.store(0, Relaxed);
    let mut jobs = Vec::with_capacity(held.len());
    for h in &held {
        let slot = match sh.free.lock().unwrap().pop() {
            Some(s) => s,
            None => {
                sh.counters.dropped_no_slot.fetch_add(1, Relaxed);
                continue;
            }
        };
        let tex: Result<ID3D11Texture2D> = (|| {
            let surf = h.frame.Surface()?;
            let access: IDirect3DDxgiInterfaceAccess = surf.cast()?;
            unsafe { access.GetInterface::<ID3D11Texture2D>() }
        })();
        let r = match tex {
            Ok(t) => {
                let dst = c.pool_tex[slot].clone();
                c.conv.convert(&t, &dst)
            }
            Err(e) => Err(e),
        };
        match r {
            Ok(()) => jobs.push(Job {
                slot,
                idx: h.slot_idx,
                fence: 0,
            }),
            Err(e) => {
                sh.free.lock().unwrap().push(slot);
                let removed = unsafe { c.dev.device.GetDeviceRemovedReason() };
                if removed.is_err() {
                    fail(sh, format!("device removed during capture: {e}"));
                } else if !CONVERT_ERR_LOGGED.swap(true, Relaxed) {
                    crate::log!("video: frame conversion failed (frame dropped, logged once): {e}");
                }
            }
        }
    }
    c.fence_value += 1;
    let v = c.fence_value;
    unsafe {
        let _ = c.ctx4.Signal(&c.fence, v);
        c.dev.context.Flush();
        if let Err(e) = c.dev.device.GetDeviceRemovedReason() {
            fail(sh, format!("GPU device removed: {e}"));
        }
    }
    for h in held {
        let _ = h.frame.Close();
    }
    if let Some(tx) = sh.tx.lock().unwrap().as_ref() {
        for mut j in jobs {
            j.fence = v;
            let _ = tx.send(j);
        }
    } else {
        // Stopping: give the slots back rather than lose them.
        sh.free.lock().unwrap().extend(jobs.iter().map(|j| j.slot));
    }
}

static CONVERT_ERR_LOGGED: AtomicBool = AtomicBool::new(false);

/// Flushes a partial batch whose oldest frame has waited `max_age` (static content or a slow game).
fn flush_partial(sh: &Shared, max_age: i64) {
    let since = sh.batch_since.load(Relaxed);
    if since == 0 || qpc_now() - since < max_age {
        return;
    }
    let mut c = sh.cap.lock().unwrap();
    if !c.stopped {
        process_batch(sh, &mut c);
    }
}

pub struct SendCell<T>(pub T);
unsafe impl<T> Send for SendCell<T> {}

fn encode_loop(
    sh: Arc<Shared>,
    rx: Receiver<Job>,
    mut enc: Encoder,
    fence: SendCell<ID3D11Fence>,
    fps: u32,
) {
    let fence = fence.0;
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
    }
    let event = unsafe { CreateEventW(None, false, false, None).unwrap_or_default() };
    let period = sh.period;
    let batch_age = period * BATCH as i64;
    let hold = period * (BATCH as i64 + 2) + qpc_freq() / 100;
    let mut last: Option<(usize, i64)> = None; // (slot, idx) of the last encoded frame, kept for repeats
    let mut force_key = true;
    // AV1: a picture that doesn't change is not encoded again for every output slot (that cost as much encoder
    // time as real frames and most of the bitrate on a still screen); the frame just lasts longer in the clip.
    // One repeat a second keeps the clip's end bounded. H.264 repeats every slot here as before.
    // (Filling the gaps at save time with AV1 "show that frame again" frames was tried: Windows' hardware AV1
    // decoding fails on them, which broke seeking in the clip player.)
    let live_repeats = enc.codec == Codec::H264;
    let still = if live_repeats { 1 } else { fps.max(1) as i64 };
    let repeat_after = |_li: i64| -> i64 { still };
    // The encoder's GOP counts encoded frames, which with skipping can stretch to minutes on a still screen:
    // a key frame at least once a second of time keeps seeking and clip starts quick.
    let mut forced_at: i64 = i64::MIN / 2;
    let key_due = |idx: i64, forced_at: i64| {
        !live_repeats && idx - sh.last_key_idx.load(Relaxed).max(forced_at) >= fps.max(1) as i64
    };
    let mut queue: VecDeque<Job> = VecDeque::new();
    let mut pgen = sh.pause_gen.load(SeqCst);

    let release = |slot: usize| sh.free.lock().unwrap().push(slot);
    let do_encode = |slot: usize, idx: i64, key: bool, enc: &mut Encoder| -> bool {
        match enc.encode(slot, idx as u64, key) {
            Ok(()) => true,
            Err(e) => {
                fail(&sh, format!("encode: {e}"));
                false
            }
        }
    };

    loop {
        // Wake for the next job, the partial-batch flush, or the next repeat deadline.
        let now = qpc_now();
        let anchor = sh.pts_anchor.load(Relaxed);
        let mut wait = Duration::from_millis(100);
        if sh.batch_since.load(Relaxed) != 0 {
            wait = wait.min(Duration::from_millis((1000 / fps as u64).max(5)));
        }
        if let Some((_, li)) = last {
            if !sh.paused.load(Relaxed) && anchor != 0 {
                let due = anchor + (li + repeat_after(li)) * period + hold;
                let ms = ((due - now) * 1000 / qpc_freq()).max(1) as u64;
                wait = wait.min(Duration::from_millis(ms));
            }
        }
        let got = if let Some(j) = queue.pop_front() {
            Ok(j)
        } else {
            rx.recv_timeout(wait)
        };
        if sh.failed.load(Relaxed) {
            if let Ok(j) = got {
                release(j.slot);
            }
            while let Ok(j) = rx.try_recv() {
                release(j.slot);
            }
            if matches!(
                rx.recv_timeout(Duration::from_millis(200)),
                Err(RecvTimeoutError::Disconnected)
            ) {
                break;
            }
            continue;
        }
        match got {
            Ok(j) => {
                let g = sh.pause_gen.load(SeqCst);
                if g != pgen {
                    // Resumed after a pause: the pause is cut, never filled with repeats.
                    pgen = g;
                    force_key = true;
                    if let Some((ls, _)) = last.take() {
                        if ls != j.slot {
                            release(ls);
                        }
                    }
                }
                if let Some((_, li)) = last {
                    if j.idx <= li {
                        release(j.slot); // late: a repeat already filled this slot
                        continue;
                    }
                    let gap = j.idx - li - 1;
                    if gap > 0 && gap <= fps as i64 * 2 && live_repeats {
                        let (ls, _) = last.unwrap();
                        for k in 1..=gap {
                            if !do_encode(ls, li + k, false, &mut enc) {
                                break;
                            }
                            sh.counters.repeated.fetch_add(1, Relaxed);
                        }
                    } else if gap > fps as i64 * 2 {
                        force_key = true; // resumed after a pause: start a clean GOP
                    }
                }
                // The conversion must have finished on the capture device's GPU queue.
                unsafe {
                    if fence.GetCompletedValue() < j.fence
                        && fence.SetEventOnCompletion(j.fence, event).is_ok()
                        && WaitForSingleObject(event, 2000) != WAIT_OBJECT_0
                    {
                        // Two seconds without the conversion finishing: a hung or reset GPU. Encoding the
                        // half-written texture would only put garbage in the buffer; rebuild instead.
                        fail(&sh, "GPU conversion timed out".into());
                        release(j.slot);
                        continue;
                    }
                }
                if key_due(j.idx, forced_at) {
                    force_key = true;
                }
                if force_key {
                    forced_at = j.idx;
                }
                if do_encode(j.slot, j.idx, force_key, &mut enc) {
                    sh.counters.encoded.fetch_add(1, Relaxed);
                    force_key = false;
                }
                if let Some((ls, _)) = last {
                    if ls != j.slot {
                        release(ls);
                    }
                }
                last = Some((j.slot, j.idx));
            }
            Err(RecvTimeoutError::Timeout) => {
                flush_partial(&sh, batch_age);
                // A still picture: repeat the last frame once a second.
                if let Some((ls, li)) = last {
                    if sh.paused.load(Relaxed) {
                        continue;
                    }
                    let anchor = sh.pts_anchor.load(Relaxed);
                    let now = qpc_now();
                    let mut idx = li;
                    let after = repeat_after(li);
                    while anchor + (idx + after) * period + hold <= now && idx - li < fps as i64 * 2
                    {
                        // A real frame may have just been queued; take it first.
                        if let Ok(j) = rx.try_recv() {
                            queue.push_back(j);
                            break;
                        }
                        // H.264 fills every slot; AV1 repeats once, at the next slot after a key frame or else
                        // the newest slot that is due.
                        let next = if live_repeats || after == 1 {
                            idx + 1
                        } else {
                            ((now - hold - anchor) / period).max(idx + 1)
                        };
                        let key = key_due(next, forced_at);
                        if key {
                            forced_at = next;
                        }
                        if !do_encode(ls, next, key, &mut enc) {
                            break;
                        }
                        idx = next;
                        sh.counters.repeated.fetch_add(1, Relaxed);
                        if !live_repeats {
                            break;
                        }
                    }
                    if idx != li {
                        last = Some((ls, idx));
                        // Keep the capture slot grid in step so late real frames for these slots are dropped.
                        if let Ok(mut c) = sh.cap.try_lock() {
                            if c.last_slot < idx {
                                c.last_slot = idx;
                            }
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if let Some((ls, _)) = last {
        release(ls);
    }
    drop(enc);
    unsafe {
        let _ = CloseHandle(event);
    }
}
