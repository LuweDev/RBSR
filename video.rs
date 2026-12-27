//! Video pipeline: Windows Graphics Capture, NV12 conversion, hardware encoder, ring.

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
use windows::Win32::UI::WindowsAndMessaging::IsIconic;
use windows::core::*;

use crate::convert::Converter;
use crate::d3d::{self, Device};
use crate::encoder::{EncParams, Encoder};
use crate::ring::{Codec, RecHdr, Ring, STREAM_VIDEO, VideoParams};
use crate::util::{hns_to_qpc, qpc_freq, qpc_now};

const BATCH: usize = 4;
#[cfg(test)]
#[path = "cadence.rs"]
mod cadence;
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

#[derive(Clone, Copy, Default)]
struct Job {
    generation: u64,
    slot: usize,
    idx: i64,
    fence: u64,
}

struct Held {
    generation: u64,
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
    /// Newest frame delivered while paused: what is on screen if nothing changes after resuming.
    parked: Option<Direct3D11CaptureFrame>,
    stopped: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Capture,
    Encoder,
}

pub struct Shared {
    #[cfg(test)]
    probe_batch: std::sync::atomic::AtomicUsize,
    cap: Mutex<CapState>,
    free: Mutex<Vec<usize>>,
    tx: Mutex<Option<Sender<Job>>>,
    pub counters: Counters,
    pub paused: AtomicBool,
    pub pause_gen: AtomicU64,
    /// QPC time of the last resume.
    resumed_at: AtomicI64,
    pub failed: AtomicBool,
    pub fail_reason: Mutex<(Failure, String)>,
    pub source_size: AtomicU64,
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
    target: Target,
}

pub(crate) fn capture_format(hdr: bool) -> DirectXPixelFormat {
    // On an SDR display the composed image is 8-bit anyway: FP16 would only double the copy the compositor makes for
    // every delivered frame and the bandwidth the converter reads.
    if hdr {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    }
}

pub(crate) fn monitor_of(t: Target) -> HMONITOR {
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

pub(crate) fn create_item(t: Target) -> Result<GraphicsCaptureItem> {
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
            pipeline: true,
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
                let mut last_pts = i64::MIN;
                Box::new(move |data: &[u8], key: bool, idx: u64| {
                    // Keyframes are read from the data itself: replays may only start on real ones, and the encoder's
                    // flag is not always exact (Intel AV1 in particular).
                    let mut data = data;
                    let key = match codec {
                        Codec::Av1 => {
                            let (is_key, header) = crate::mp4::av1_frame_info(data);
                            let key = is_key.unwrap_or(key);
                            if let Some(h) = header {
                                if seq.as_deref() != Some(h) {
                                    seq = Some(h.to_vec());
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
                    if key && let Some((a, b)) = crate::save::stream_headers(codec, data) {
                        *s = ring.check_headers(*s, a, b);
                    }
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
                    // The latency estimate can jump by more than a frame between two batches. The replay index is
                    // searched by time, so it must never run backwards.
                    let pts = pts.max(last_pts.saturating_add(1));
                    last_pts = pts;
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
        crate::log!(
            "video: encoder {} {:?} pipeline {}",
            encoder_name,
            codec,
            encoder.pipelined
        );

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
            #[cfg(test)]
            probe_batch: std::sync::atomic::AtomicUsize::new(BATCH),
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
                parked: None,
                stopped: false,
            }),
            free: Mutex::new((0..POOL).collect()),
            tx: Mutex::new(Some(tx)),
            counters: Counters::default(),
            paused: AtomicBool::new(false),
            pause_gen: AtomicU64::new(0),
            resumed_at: AtomicI64::new(0),
            failed: AtomicBool::new(false),
            fail_reason: Mutex::new((Failure::Capture, String::new())),
            source_size: AtomicU64::new((size.Width as u64) << 32 | size.Height as u64),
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

        // Own the worker before fallible registrations so Drop tears it down on startup failure.
        let pipeline = VideoPipeline {
            shared: shared.clone(),
            enc_thread: Some(enc_thread),
            codec,
            encoder_name,
            out_w: cfg.out_w,
            out_h: cfg.out_h,
            fps: cfg.fps,
            target,
        };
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

        Ok(pipeline)
    }

    pub fn set_paused(&self, p: bool) {
        if p {
            if !self.shared.paused.swap(true, SeqCst) {
                self.shared.pause_gen.fetch_add(1, SeqCst);
            }
        } else if self.shared.paused.load(SeqCst) {
            // Before the flag: whoever sees the recording running also sees since when.
            self.shared.resumed_at.store(qpc_now(), SeqCst);
            self.shared.paused.store(false, SeqCst);
        }
    }

    pub fn refresh_hdr(&self) {
        // A game window can move to another display. A minimised one is on none, and keeps what it had.
        if let Target::Window(h) = self.target
            && unsafe { IsIconic(h).as_bool() }
        {
            return;
        }
        let (hdr, white, peak) = d3d::hdr_info(monitor_of(self.target));
        if let Ok(mut c) = self.shared.cap.lock() {
            c.conv.set_hdr(hdr, white, peak);
            // HDR switched on or off: capture in the matching format from the next frame on.
            let want = capture_format(hdr);
            if want != c.pixel_format && !c.stopped {
                let (dev, size) = (c.winrt_dev.clone(), c.pool_size);
                if let Some(p) = &c.pool {
                    if let Err(e) = p.Recreate(&dev, want, WGC_BUFFERS, size) {
                        fail(&self.shared, format!("HDR capture format: {e}"));
                        return;
                    }
                    c.pixel_format = want;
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
        let (held, parked, session, pool, item) = {
            let mut c = self.shared.cap.lock().unwrap();
            c.stopped = true;
            (
                std::mem::take(&mut c.batch),
                c.parked.take(),
                c.session.take(),
                c.pool.take(),
                c.item.take(),
            )
        };
        for f in held.into_iter().map(|h| h.frame).chain(parked) {
            let _ = f.Close();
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
    record_failure(sh, Failure::Capture, why);
}
fn record_failure(sh: &Shared, kind: Failure, why: String) {
    let mut reason = sh.fail_reason.lock().unwrap();
    if !sh.failed.load(SeqCst) {
        crate::log!("video pipeline failed: {why}");
        *reason = (kind, why);
        sh.failed.store(true, SeqCst);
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

    // A partial conversion batch can straddle a pause. Stamp each frame
    // at capture so a queued pre-pause job cannot take the resume keyframe.
    let generation = sh.pause_gen.load(SeqCst);
    if sh.paused.load(SeqCst) {
        if let Some(old) = c.parked.replace(frame) {
            let _ = old.Close();
        }
        c.last_slot = -1;
        c.anchor = 0;
        return;
    }
    if let Some(old) = c.parked.take() {
        let _ = old.Close();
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
            let dev = c.winrt_dev.clone();
            let fmt = c.pixel_format;
            if let Some(p) = &c.pool {
                if let Err(e) = p.Recreate(&dev, fmt, WGC_BUFFERS, cs) {
                    fail(sh, format!("capture resize: {e}"));
                    let _ = frame.Close();
                    return;
                }
                c.pool_size = cs;
                sh.source_size
                    .store((cs.Width as u64) << 32 | cs.Height as u64, Relaxed);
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
        generation,
        frame,
        slot_idx: slot,
    });
    #[cfg(test)]
    let batch = sh.probe_batch.load(Relaxed);
    #[cfg(not(test))]
    let batch = BATCH;
    if c.batch.len() >= batch {
        process_batch(sh, &mut c);
    }
}

/// Converts the held frames into pool textures, signals the fence once and hands them to the encoder.
fn process_batch(sh: &Shared, c: &mut CapState) {
    if c.batch.is_empty() {
        return;
    }
    sh.batch_since.store(0, Relaxed);
    let mut jobs = [Job::default(); BATCH];
    let mut n = 0;
    for h in &c.batch {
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
            Ok(t) => c.conv.convert(&t, &c.pool_tex[slot]),
            Err(e) => Err(e),
        };
        match r {
            Ok(()) => {
                jobs[n] = Job {
                    generation: h.generation,
                    slot,
                    idx: h.slot_idx,
                    fence: 0,
                };
                n += 1;
            }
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
    if n > 0 {
        c.fence_value += 1;
        unsafe {
            if let Err(e) = c.ctx4.Signal(&c.fence, c.fence_value) {
                fail(sh, format!("GPU fence signal failed: {e}"));
            }
            c.dev.context.Flush();
            if let Err(e) = c.dev.device.GetDeviceRemovedReason() {
                fail(sh, format!("GPU device removed: {e}"));
            }
        }
    }
    for h in c.batch.drain(..) {
        let _ = h.frame.Close();
    }
    let jobs = &jobs[..n];
    if let Some(tx) = sh.tx.lock().unwrap().as_ref() {
        for &job in jobs {
            let _ = tx.send(Job {
                fence: c.fence_value,
                ..job
            });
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

/// First output slot whose stamp (slot time less the capture latency) is at or after `t`.
fn slot_from(t: i64, anchor: i64, latency: i64, period: i64) -> i64 {
    ((t + latency - anchor).max(0) + period - 1) / period
}

/// Resumed, and nothing has changed on screen since: records the newest frame delivered during the pause as the
/// first one after it. False when there was none, and the last recorded picture is still the current one.
fn resume_parked(sh: &Shared, generation: u64, since: i64) -> bool {
    let mut c = sh.cap.lock().unwrap();
    if c.stopped || !c.batch.is_empty() {
        return true; // a real frame has just arrived
    }
    let Some(frame) = c.parked.take() else {
        return false;
    };
    let latency = sh.latency.load(Relaxed);
    let mut anchor = sh.pts_anchor.load(Relaxed);
    if anchor == 0 {
        anchor = since + latency;
        sh.pts_anchor.store(anchor, Relaxed);
    }
    let slot = slot_from(since, anchor, latency, c.period);
    c.anchor = anchor;
    c.last_slot = slot;
    sh.counters.captured.fetch_add(1, Relaxed);
    c.batch.push(Held {
        generation,
        frame,
        slot_idx: slot,
    });
    process_batch(sh, &mut c);
    true
}

#[test]
fn resumed_stills_start_after_the_pause() {
    let (anchor, latency, period) = (1_000, 40, 100);
    for since in [1_000, 1_001, 1_060, 1_061, 5_555] {
        let stamp = |slot| anchor + slot * period - latency;
        let slot = slot_from(since, anchor, latency, period);
        assert!(stamp(slot) >= since && (slot == 0 || stamp(slot - 1) < since));
    }
    assert_eq!(slot_from(900, anchor, latency, period), 0);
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
    // MP4 sample durations hold the picture between updates on both codecs. Submit one
    // real repeat each second to bound the tail. No synthetic AV1 show-existing frames:
    // Windows hardware playback can fail to seek through them.
    let second = fps.max(1) as i64;
    let mut forced_at: i64 = i64::MIN / 2;
    let key_age = |idx: i64, forced_at: i64| idx - sh.last_key_idx.load(Relaxed).max(forced_at);
    let mut pending = None;
    let mut completed = 0;
    let mut pgen = 0; // a pause that started before this thread did still counts

    let release = |slot: usize| sh.free.lock().unwrap().push(slot);
    let do_encode = |slot: usize, idx: i64, key: bool, more: bool, enc: &mut Encoder| -> bool {
        match enc.encode(slot, idx as u64, key, more) {
            Ok(()) => true,
            Err(e) => {
                record_failure(&sh, Failure::Encoder, format!("encode: {e}"));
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
            if !sh.paused.load(Relaxed) && sh.pause_gen.load(SeqCst) == pgen && anchor != 0 {
                let due = anchor + (li + second) * period + hold;
                let ms = ((due - now) * 1000 / qpc_freq()).max(1) as u64;
                wait = wait.min(Duration::from_millis(ms));
            }
        }
        let got = if let Some(j) = pending.take() {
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
                let g = j.generation;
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
                if last.is_some_and(|(_, li)| j.idx <= li) {
                    release(j.slot); // late: a repeat already filled this slot
                    continue;
                }
                // The conversion must have finished on the capture device's GPU queue.
                // All jobs from one batch share a fence value.
                if completed < j.fence {
                    unsafe {
                        let done = fence.GetCompletedValue();
                        if done == u64::MAX
                            || (done < j.fence
                                && (fence.SetEventOnCompletion(j.fence, event).is_err()
                                    || WaitForSingleObject(event, 2000) != WAIT_OBJECT_0
                                    || !matches!(fence.GetCompletedValue(), x if x >= j.fence && x != u64::MAX)))
                        {
                            // Two seconds without the conversion finishing: a hung or reset GPU. Encoding the
                            // half-written texture would only put garbage in the buffer; rebuild instead.
                            fail(&sh, "GPU conversion timed out".into());
                            release(j.slot);
                            continue;
                        }
                        completed = done.max(j.fence);
                    }
                }
                // Only overlap jobs already queued behind the very same completed GPU
                // fence. Never wait for another capture or pipeline a still repeat.
                let mut job = j;
                loop {
                    if enc.pipelined {
                        pending = rx.try_recv().ok();
                    }
                    let more = pending.as_ref().is_some_and(|next| {
                        next.generation == job.generation
                            && next.fence == job.fence
                            && next.idx > job.idx
                    });
                    force_key |= key_age(job.idx, forced_at) >= second;
                    if force_key {
                        forced_at = job.idx;
                    }
                    if !do_encode(job.slot, job.idx, force_key, more, &mut enc) {
                        // The failed session owns outstanding textures until teardown.
                        break;
                    }
                    sh.counters.encoded.fetch_add(1, Relaxed);
                    force_key = false;
                    // NVENC has now finished reading the previous input, even if
                    // it is still working on the current one.
                    if let Some((ls, _)) = last.replace((job.slot, job.idx))
                        && ls != job.slot
                    {
                        release(ls);
                    }
                    if !more {
                        break;
                    }
                    job = pending.take().unwrap();
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                flush_partial(&sh, batch_age);
                // Resumed onto a picture that isn't changing: no frame is coming to start the recording again, so
                // without this everything up to the next change on screen would be missing.
                let gen_now = sh.pause_gen.load(SeqCst);
                if gen_now != pgen && !sh.paused.load(SeqCst) {
                    let since = sh.resumed_at.load(SeqCst);
                    if sh.batch_since.load(Relaxed) != 0
                        || qpc_now() - since < hold
                        || resume_parked(&sh, gen_now, since)
                    {
                        continue;
                    }
                    // Real frames always win here too.
                    if let Ok(j) = rx.try_recv() {
                        pending = Some(j);
                        continue;
                    }
                    if let Some((ls, li)) = last {
                        let (anchor, latency) =
                            (sh.pts_anchor.load(Relaxed), sh.latency.load(Relaxed));
                        let idx = slot_from(since, anchor, latency, period).max(li + 1);
                        forced_at = idx;
                        if do_encode(ls, idx, true, false, &mut enc) {
                            pgen = gen_now;
                            force_key = false;
                            sh.counters.repeated.fetch_add(1, Relaxed);
                            last = Some((ls, idx));
                        }
                    }
                    continue;
                }
                // A still picture: repeat the last frame once a second.
                if let Some((ls, li)) = last {
                    if sh.paused.load(Relaxed) || sh.pause_gen.load(SeqCst) != pgen {
                        continue;
                    }
                    let anchor = sh.pts_anchor.load(Relaxed);
                    let now = qpc_now();
                    let idx = (now - hold - anchor) / period;
                    if idx >= li + second {
                        // A real frame from the partial batch always wins.
                        if let Ok(j) = rx.try_recv() {
                            pending = Some(j);
                            continue;
                        }
                        // A still needs very few frames to decode. Allow up to three seconds
                        // between IDRs here, returning to one second on the next real frame.
                        let key = key_age(idx, forced_at) >= 3 * second;
                        if key {
                            forced_at = idx;
                        }
                        if !do_encode(ls, idx, key, false, &mut enc) {
                            continue;
                        }
                        sh.counters.repeated.fetch_add(1, Relaxed);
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
