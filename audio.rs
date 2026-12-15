//! Audio capture (WASAPI), mixing and AAC encoding into the ring.
//! Track 1 is the mix; with more than one source each source also gets its own track.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::Endpoints::IAudioMeterInformation;
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::*;
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::*;

use crate::ring::{RecHdr, Ring};
use crate::util::{hns_to_qpc, qpc_freq, qpc_now};

pub const RATE: u32 = 48000;

static MIC_GAIN: AtomicU32 = AtomicU32::new(0x3f80_0000); // 1.0

/// Microphone level applied in the mixer (0..2).
pub fn set_mic_gain(g: f32) {
    MIC_GAIN.store(g.clamp(0.0, 2.0).to_bits(), Relaxed);
}

const LATENCY_SAMPLES: i64 = 4800; // the mixer runs 100 ms behind real time
/// Self-test hook: seconds to hold the audio thread up once.
pub static TEST_STALL_SECS: AtomicU32 = AtomicU32::new(0);
const RESYNC: f64 = 2400.0; // 50 ms: beyond this a source is re-placed instead of resampled

#[derive(Clone, Debug, PartialEq)]
pub enum SourceKind {
    /// Process tree loopback.
    Process(u32),
    /// Loopback of the default render endpoint.
    System,
    /// Capture endpoint (microphone) by id.
    Mic(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SourceSpec {
    pub kind: SourceKind,
    pub name: String,
    /// An app recorded next to the whole desktop: it gets its own track, and joins the mix only while it plays
    /// to another output device (otherwise the desktop already has it and mixing it in would double it).
    pub beside_desktop: bool,
}

// ------------------------------------------------------------------------------------------------ activation

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ActivateHandler {
    tx: Mutex<Option<Sender<std::result::Result<usize, Error>>>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivateHandler_Impl {
    fn ActivateCompleted(&self, op: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let r = (|| -> Result<IAudioClient> {
            let op = op.ok()?;
            let mut hr = HRESULT(0);
            let mut unk: Option<IUnknown> = None;
            unsafe { op.GetActivateResult(&mut hr, &mut unk)? };
            hr.ok()?;
            unk.ok_or_else(|| Error::from(E_FAIL))?.cast()
        })();
        if let Some(tx) = self.tx.lock().unwrap().take() {
            let _ = tx.send(r.map(|c| c.into_raw() as usize));
        }
        Ok(())
    }
}

fn float_stereo() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: 2,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    }
}

struct Capture {
    client: IAudioClient,
    cap: IAudioCaptureClient,
    /// Opened as "the default device": (flow, role, endpoint id). When Windows switches the default (headphones
    /// plugged in, a new output picked), the old device keeps working silently, so this is checked and reopened.
    follows: Option<(EDataFlow, ERole, String)>,
    /// The output's level meter (desktop loopback only): sound playing while the loopback delivers nothing means
    /// the stream has gone dead (seen after a USB output reinitialised), so it's reopened.
    meter: Option<IAudioMeterInformation>,
}

fn open_process(pid: u32) -> Result<IAudioClient> {
    let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let mut pv = PROPVARIANT::default();
    unsafe {
        let inner = &mut pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: &mut params as *mut _ as *mut u8,
        };
    }
    let (tx, rx) = channel();
    let handler: IActivateAudioInterfaceCompletionHandler = ActivateHandler {
        tx: Mutex::new(Some(tx)),
    }
    .into();
    let _op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&pv),
            &handler,
        )?
    };
    // pv points at `params` on this stack frame: wait for completion before returning.
    let r = rx
        .recv_timeout(Duration::from_secs(5))
        .map_err(|_| Error::new(E_FAIL, "process loopback activation timed out"))?;
    let r = r.map(|p| unsafe { IAudioClient::from_raw(p as *mut std::ffi::c_void) });
    std::mem::forget(pv); // BLOB data is ours, not CoTaskMem
    r
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn endpoint_id(d: &IMMDevice) -> Option<String> {
    unsafe {
        let p = d.GetId().ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

/// Apps (lower-case exe names without ".exe") with an audio session on the default output, and on any other output.
/// Also: each app's output device names, for the log.
fn output_apps(
    en: &IMMDeviceEnumerator,
) -> Option<(
    std::collections::HashSet<String>,
    std::collections::HashSet<String>,
    std::collections::HashMap<String, Vec<String>>,
)> {
    let default = default_id(en, eRender, eConsole)?;
    let (mut on_default, mut elsewhere) = (
        std::collections::HashSet::new(),
        std::collections::HashSet::new(),
    );
    let mut devices: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    unsafe {
        let devs = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).ok()?;
        for i in 0..devs.GetCount().ok()? {
            let Ok(d) = devs.Item(i) else { continue };
            let is_default = endpoint_id(&d).is_some_and(|id| id == default);
            let dev_name = d
                .OpenPropertyStore(STGM_READ)
                .and_then(|ps| {
                    ps.GetValue(
                        &windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
                    )
                })
                .map(|pv| pv.to_string())
                .unwrap_or_default();
            let Ok(m) = d.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) else {
                continue;
            };
            let Ok(en) = m.GetSessionEnumerator() else {
                continue;
            };
            for k in 0..en.GetCount().unwrap_or(0) {
                let Ok(s) = en.GetSession(k) else { continue };
                let Ok(s2) = s.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                if s2
                    .GetState()
                    .map(|st| st == AudioSessionStateExpired)
                    .unwrap_or(true)
                {
                    continue;
                }
                let Ok(pid) = s2.GetProcessId() else { continue };
                let path = crate::detect::process_path(pid);
                let Some(stem) = std::path::Path::new(&path).file_stem() else {
                    continue;
                };
                let key = stem.to_string_lossy().to_ascii_lowercase();
                let names = devices.entry(key.clone()).or_default();
                if !names.contains(&dev_name) {
                    names.push(dev_name.clone());
                }
                if is_default {
                    on_default.insert(key)
                } else {
                    elsewhere.insert(key)
                };
            }
        }
    }
    Some((on_default, elsewhere, devices))
}

/// Id of the current default endpoint for a flow and role.
fn default_id(en: &IMMDeviceEnumerator, flow: EDataFlow, role: ERole) -> Option<String> {
    unsafe { endpoint_id(&en.GetDefaultAudioEndpoint(flow, role).ok()?) }
}

impl Capture {
    fn open(kind: &SourceKind) -> Result<Capture> {
        let mut follows = None;
        let mut meter = None;
        let (client, loopback) = match kind {
            // Process loopback follows the default output by itself.
            SourceKind::Process(pid) => (open_process(*pid)?, true),
            SourceKind::System => {
                let d = unsafe { enumerator()?.GetDefaultAudioEndpoint(eRender, eConsole)? };
                follows = endpoint_id(&d).map(|id| (eRender, eConsole, id));
                meter = unsafe { d.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None).ok() };
                (
                    unsafe { d.Activate::<IAudioClient>(CLSCTX_ALL, None)? },
                    true,
                )
            }
            SourceKind::Mic(id) => {
                let e = enumerator()?;
                let d = unsafe {
                    if id.is_empty() || id == "default" {
                        e.GetDefaultAudioEndpoint(eCapture, eCommunications)?
                    } else {
                        e.GetDevice(&HSTRING::from(id.as_str()))?
                    }
                };
                if id.is_empty() || id == "default" {
                    follows = endpoint_id(&d).map(|id| (eCapture, eCommunications, id));
                }
                (
                    unsafe { d.Activate::<IAudioClient>(CLSCTX_ALL, None)? },
                    false,
                )
            }
        };
        let wf = float_stereo();
        let mut flags =
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
        if loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        unsafe {
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 10_000_000, 0, &wf, None)?;
            let cap: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            Ok(Capture {
                client,
                cap,
                follows,
                meter,
            })
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

// ------------------------------------------------------------------------------------------------ placement

/// One source's samples on the output timeline. `buf` holds stereo frames for positions [start, start+len).
struct Placed {
    spec: SourceSpec,
    cap: Option<Capture>,
    buf: VecDeque<[f32; 2]>,
    start: i64,
    err_avg: f64,
    have_err: bool,
    phase: f64,
    last: [f32; 2],
    retry_at: i64,
    fails: u32,
    in_mix: bool,
    /// When the source last delivered a packet (QPC).
    last_data: i64,
}

impl Placed {
    fn end(&self) -> i64 {
        self.start + self.buf.len() as i64
    }

    /// Places a packet whose first frame was captured at QPC `q`.
    fn place(&mut self, pos: i64, frames: &[[f32; 2]], read_pos: i64) {
        if self.end() < read_pos || self.buf.is_empty() {
            self.buf.clear();
            self.start = read_pos.max(pos);
            if pos > self.start {
                self.start = pos;
            }
            self.have_err = false;
        }
        let err = (pos - self.end()) as f64;
        self.err_avg = if self.have_err {
            self.err_avg + (err - self.err_avg) * 0.02
        } else {
            err
        };
        self.have_err = true;
        if err > RATE as f64 {
            // A jump of over a second (a stalled source or a timestamp glitch): start again at the packet
            // instead of queueing that much silence.
            self.buf.clear();
            self.start = pos.max(read_pos);
        }
        let err = (pos - self.end()) as f64;
        if err.abs() > RESYNC {
            if err > 0.0 {
                // Gap (the source was silent and sent nothing): fill with silence up to the packet.
                for _ in 0..err as i64 {
                    self.buf.push_back([0.0, 0.0]);
                }
            } else {
                // Overlap: drop what is already placed past the packet's position.
                let keep = (pos - self.start).max(0) as usize;
                self.buf.truncate(keep);
            }
            self.err_avg = 0.0;
            self.phase = 0.0;
            for f in frames {
                self.buf.push_back(*f);
            }
            self.last = *frames.last().unwrap_or(&[0.0, 0.0]);
            return;
        }
        // Drift: resample slightly so the average placement error goes to zero over ~10 s.
        let adj = (self.err_avg / (RATE as f64 * 10.0)).clamp(-0.002, 0.002);
        let step = 1.0 / (1.0 + adj); // input frames per output frame
        let n = frames.len() as f64;
        let mut x = self.phase;
        // Linear interpolation one frame behind the input, so the step across packets blends from the previous
        // packet's last frame instead of holding the final frame of this one.
        while x < n {
            let i = x.floor() as usize;
            let t = (x - i as f64) as f32;
            let a = if i == 0 { self.last } else { frames[i - 1] };
            let b = frames[i];
            self.buf
                .push_back([a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t]);
            x += step;
        }
        self.phase = x - n;
        self.last = *frames.last().unwrap();
    }

    fn take(&mut self, read_pos: i64, n: usize, out: &mut [[f32; 2]]) {
        // Discard anything before read_pos.
        while self.start < read_pos && !self.buf.is_empty() {
            self.buf.pop_front();
            self.start += 1;
        }
        if self.buf.is_empty() {
            self.start = read_pos;
        }
        for (k, o) in out.iter_mut().enumerate().take(n) {
            let p = read_pos + k as i64;
            *o = if p >= self.start && ((p - self.start) as usize) < self.buf.len() {
                self.buf[(p - self.start) as usize]
            } else {
                [0.0, 0.0]
            };
        }
        let consume = ((read_pos + n as i64) - self.start).clamp(0, self.buf.len() as i64) as usize;
        self.buf.drain(..consume);
        self.start += consume as i64;
        // Give back memory left over from a burst (VecDeque keeps its largest size otherwise).
        if self.buf.capacity() > RATE as usize * 4 && self.buf.len() < RATE as usize {
            self.buf.shrink_to(RATE as usize);
        }
        if self.buf.is_empty() {
            self.start = read_pos + n as i64;
        }
    }
}

// ------------------------------------------------------------------------------------------------ AAC encoder

const CLSID_AAC_ENCODER: GUID = GUID::from_u128(0x93AF0C51_2275_45d2_A35B_F2BA21CAED00);

struct Aac {
    mft: IMFTransform,
    out_size: u32,
    provides: bool,
    pcm: Vec<i16>,
    /// Output sample (with its buffer) handed to the encoder on every drain, made once.
    out: Option<(IMFSample, IMFMediaBuffer)>,
}

impl Aac {
    fn new(kbps: u32) -> Result<Aac> {
        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_AAC_ENCODER, None, CLSCTX_INPROC_SERVER)?;
            let out = MFCreateMediaType()?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, kbps * 1000 / 8)?;
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            let inp = MFCreateMediaType()?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            inp.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
            inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, 2)?;
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 4)?;
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * 4)?;
            mft.SetOutputType(0, &out, 0)?;
            mft.SetInputType(0, &inp, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let info = mft.GetOutputStreamInfo(0)?;
            let provides = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                    | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32)
                != 0;
            Ok(Aac {
                mft,
                out_size: info.cbSize.max(8192),
                provides,
                pcm: Vec::new(),
                out: None,
            })
        }
    }

    /// Feeds stereo frames whose first frame is at sample position `pos`; emits (sample position, AAC frame).
    fn push(&mut self, pos: i64, frames: &[[f32; 2]], out: &mut Vec<(i64, Vec<u8>)>) -> Result<()> {
        self.pcm.clear();
        for f in frames {
            self.pcm.push((f[0].clamp(-1.0, 1.0) * 32767.0) as i16);
            self.pcm.push((f[1].clamp(-1.0, 1.0) * 32767.0) as i16);
        }
        unsafe {
            let bytes = (self.pcm.len() * 2) as u32;
            let buf = MFCreateMemoryBuffer(bytes)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            std::ptr::copy_nonoverlapping(self.pcm.as_ptr() as *const u8, p, bytes as usize);
            buf.Unlock()?;
            buf.SetCurrentLength(bytes)?;
            let s = MFCreateSample()?;
            s.AddBuffer(&buf)?;
            s.SetSampleTime(pos * 10_000_000 / RATE as i64)?;
            s.SetSampleDuration(frames.len() as i64 * 10_000_000 / RATE as i64)?;
            self.mft.ProcessInput(0, &s, 0)?;
            self.drain(out)
        }
    }

    fn drain(&mut self, out: &mut Vec<(i64, Vec<u8>)>) -> Result<()> {
        unsafe {
            loop {
                let sample = if self.provides {
                    None
                } else {
                    if self.out.is_none() {
                        let s = MFCreateSample()?;
                        let b = MFCreateMemoryBuffer(self.out_size)?;
                        s.AddBuffer(&b)?;
                        self.out = Some((s, b));
                    }
                    let (s, b) = self.out.as_ref().unwrap();
                    b.SetCurrentLength(0)?;
                    Some(s.clone())
                };
                let mut db = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(sample),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0u32;
                let r = self.mft.ProcessOutput(0, &mut db, &mut status);
                let s = std::mem::ManuallyDrop::take(&mut db[0].pSample);
                let _ = std::mem::ManuallyDrop::take(&mut db[0].pEvents);
                match r {
                    Ok(()) => {
                        if let Some(s) = s {
                            let t = s.GetSampleTime().unwrap_or(0);
                            let b = s.ConvertToContiguousBuffer()?;
                            let mut p = std::ptr::null_mut();
                            let mut len = 0u32;
                            b.Lock(&mut p, None, Some(&mut len))?;
                            let v = std::slice::from_raw_parts(p, len as usize).to_vec();
                            b.Unlock()?;
                            if !v.is_empty() {
                                out.push((t * RATE as i64 / 10_000_000, v));
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

// ------------------------------------------------------------------------------------------------ engine

pub struct AudioConfig {
    pub sources: Vec<SourceSpec>,
    pub kbps: u32,
}

struct Shared {
    stop: AtomicBool,
    paused: AtomicBool,
    pending: Mutex<Option<Vec<SourceSpec>>>,
}

pub struct Audio {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Audio {
    pub fn start(cfg: AudioConfig, ring: Arc<Ring>) -> Audio {
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            pending: Mutex::new(None),
        });
        let sh = shared.clone();
        let thread = std::thread::Builder::new()
            .name("ir-audio".into())
            .spawn(move || audio_thread(sh, cfg, ring))
            .ok();
        Audio { shared, thread }
    }

    pub fn set_paused(&self, p: bool) {
        self.shared.paused.store(p, SeqCst);
    }

    /// Replaces the source set (takes effect within one tick).
    pub fn set_sources(&self, s: Vec<SourceSpec>) {
        *self.shared.pending.lock().unwrap() = Some(s);
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        self.shared.stop.store(true, SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn track_names(sources: &[SourceSpec]) -> Vec<String> {
    let mut v = vec![if sources.len() > 1 {
        "Mix".to_string()
    } else {
        sources
            .first()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "Audio".into())
    }];
    if sources.len() > 1 {
        v.extend(sources.iter().map(|s| s.name.clone()));
    }
    v
}

fn audio_thread(sh: Arc<Shared>, cfg: AudioConfig, ring: Arc<Ring>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    }
    let mut task_idx = 0u32;
    let task = unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut task_idx).ok() };
    let freq = qpc_freq();
    let mut t0 = qpc_now();
    let mut read_pos: i64 = 0;
    let mut sources: Vec<Placed> = Vec::new();
    let mut encoders: Vec<Aac> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    let mut fade_in = 0usize;
    let mut was_paused = false;
    let mut want = Some(cfg.sources.clone());
    let mut packets = Vec::new();
    let mut scratch: Vec<[f32; 2]> = Vec::new();
    let mut mix: Vec<[f32; 2]> = Vec::new();
    let mut silence: Vec<[f32; 2]> = Vec::new();
    let mut per: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut enc_pos: i64 = 0;
    let mut next_default_check = qpc_now();
    let mut last_outputs: Vec<String> = Vec::new();
    // Made once for the periodic default-device checks below (a CoCreateInstance per source every 2 s otherwise).
    let mut devenum: Option<IMMDeviceEnumerator> = None;

    while !sh.stop.load(Relaxed) {
        if let Some(p) = sh.pending.lock().unwrap().take() {
            want = Some(p);
        }
        if let Some(specs) = want.take() {
            let now = qpc_now();
            // Keep already-open sources that are still wanted.
            let mut old: Vec<Placed> = std::mem::take(&mut sources);
            for s in &specs {
                if let Some(i) = old.iter().position(|o| &o.spec == s) {
                    sources.push(old.remove(i));
                } else {
                    sources.push(Placed {
                        spec: s.clone(),
                        cap: None,
                        buf: VecDeque::new(),
                        start: read_pos,
                        err_avg: 0.0,
                        have_err: false,
                        phase: 0.0,
                        last: [0.0; 2],
                        retry_at: now,
                        fails: 0,
                        in_mix: !s.beside_desktop,
                        last_data: now,
                    });
                }
            }
            let new_names = track_names(&specs);
            if new_names != names || encoders.is_empty() {
                names = new_names;
                encoders = names
                    .iter()
                    .filter_map(|_| {
                        Aac::new(cfg.kbps)
                            .map_err(|e| crate::log!("AAC encoder: {e}"))
                            .ok()
                    })
                    .collect();
                // Saves write one track per registered name: only register the tracks that have an encoder
                // (the encoders are all alike, so a failed one only shortens the list from the end).
                if encoders.len() < names.len() {
                    crate::log!(
                        "audio: {} of {} AAC encoders failed to start",
                        names.len() - encoders.len(),
                        names.len()
                    );
                }
                ring.set_audio_tracks(names[..encoders.len()].to_vec());
                // Restart the encoder timeline at the current read position.
                enc_pos = read_pos;
                crate::log!("audio tracks: {:?}", names);
            }
        }

        // Open (or reopen) sources.
        let now = qpc_now();
        for s in sources.iter_mut() {
            if s.cap.is_none() && now >= s.retry_at {
                match Capture::open(&s.spec.kind) {
                    Ok(c) => {
                        crate::log!("audio source open: {} ({:?})", s.spec.name, s.spec.kind);
                        s.cap = Some(c);
                        s.last_data = now;
                        s.fails = 0;
                    }
                    Err(e) => {
                        s.fails += 1;
                        if s.fails <= 3 {
                            crate::log!("audio source {} failed: {e}", s.spec.name);
                        }
                        s.retry_at = now + freq * (2 + 3 * s.fails.min(10) as i64);
                    }
                }
            }
        }

        // Default device switched: reopen sources that follow it (every 2 s; cheap).
        if now >= next_default_check {
            next_default_check = now + freq * 2;
            if devenum.is_none() {
                devenum = enumerator().ok();
            }
            if let Some(en) = devenum
                .as_ref()
                .filter(|_| sources.iter().any(|s| s.spec.beside_desktop))
            {
                if let Some((on_default, elsewhere, devices)) = output_apps(en) {
                    let seen: Vec<String> = sources
                        .iter()
                        .filter(|s| s.spec.beside_desktop)
                        .map(|s| {
                            let k = s.spec.name.to_ascii_lowercase();
                            format!(
                                "{} -> {:?}{}",
                                s.spec.name,
                                devices.get(&k).cloned().unwrap_or_default(),
                                if on_default.contains(&k) {
                                    " (default)"
                                } else {
                                    ""
                                }
                            )
                        })
                        .collect();
                    if seen != last_outputs {
                        crate::log!("audio: app outputs {:?}", seen);
                        last_outputs = seen;
                    }
                    for s in sources.iter_mut().filter(|s| s.spec.beside_desktop) {
                        let key = s.spec.name.to_ascii_lowercase();
                        let m = elsewhere.contains(&key) && !on_default.contains(&key);
                        if m != s.in_mix {
                            s.in_mix = m;
                            crate::log!(
                                "audio: {} plays to {}, {} the mix",
                                s.spec.name,
                                if m {
                                    "another device"
                                } else {
                                    "the default output"
                                },
                                if m { "added to" } else { "kept out of" }
                            );
                        }
                    }
                }
            }
            for s in sources.iter_mut() {
                let moved = s.cap.as_ref().and_then(|c| c.follows.as_ref()).is_some_and(
                    |(flow, role, id)| {
                        devenum
                            .as_ref()
                            .and_then(|en| default_id(en, *flow, *role))
                            .is_some_and(|cur| &cur != id)
                    },
                );
                let stalled = s
                    .cap
                    .as_ref()
                    .and_then(|c| c.meter.as_ref())
                    .is_some_and(|m| {
                        !sh.paused.load(Relaxed)
                            && now - s.last_data > freq * 3
                            && unsafe { m.GetPeakValue() }.is_ok_and(|p| p > 0.001)
                    });
                if stalled {
                    crate::log!(
                        "audio: {} is playing but its capture delivers nothing, reopening",
                        s.spec.name
                    );
                    s.cap = None;
                    s.retry_at = now;
                    s.last_data = now;
                } else if moved {
                    crate::log!("audio: default device changed, reopening {}", s.spec.name);
                    s.cap = None;
                    s.retry_at = now;
                }
            }
        }

        // Read every source.
        let paused = sh.paused.load(Relaxed);
        for s in sources.iter_mut() {
            let mut lost = false;
            if let Some(c) = s.cap.as_ref().map(|c| c.cap.clone()) {
                loop {
                    let next = match unsafe { c.GetNextPacketSize() } {
                        Ok(n) => n,
                        Err(_) => {
                            lost = true;
                            break;
                        }
                    };
                    if next == 0 {
                        break;
                    }
                    let mut data = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    let mut qpc_pos = 0u64;
                    if unsafe {
                        c.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc_pos))
                    }
                    .is_err()
                    {
                        lost = true;
                        break;
                    }
                    let q = if qpc_pos != 0 {
                        hns_to_qpc(qpc_pos as i64)
                    } else {
                        qpc_now() - (frames as i64 * freq / RATE as i64)
                    };
                    if frames > 0 {
                        s.last_data = qpc_now();
                    }
                    if !paused && frames > 0 {
                        scratch.clear();
                        if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                            scratch.resize(frames as usize, [0.0, 0.0]);
                        } else {
                            let sl = unsafe {
                                std::slice::from_raw_parts(data as *const [f32; 2], frames as usize)
                            };
                            scratch.extend_from_slice(sl);
                        }
                        let pos = (q - t0) as i128 * RATE as i128 / freq as i128;
                        s.place(pos as i64, &scratch, read_pos);
                    }
                    unsafe {
                        let _ = c.ReleaseBuffer(frames);
                    }
                }
            }
            if lost {
                crate::log!("audio source lost: {}", s.spec.name);
                s.cap = None;
                s.retry_at = qpc_now() + freq;
            }
        }

        // Self-test: hold this thread up once, as a sleeping PC does.
        let stall = TEST_STALL_SECS.swap(0, Relaxed);
        if stall > 0 {
            std::thread::sleep(Duration::from_secs(stall as u64));
        }
        // Mix up to (now - latency).
        let now_pos = ((qpc_now() - t0) as i128 * RATE as i128 / freq as i128) as i64;
        let target = now_pos - LATENCY_SAMPLES;
        if !paused && target - read_pos > RATE as i64 * 60 {
            // Over a minute behind: the PC slept. Catching up a second per pass while the sources kept
            // delivering queued their audio by the minute (gigabytes after a night's sleep); filling hours of
            // silence would also push the video out of the buffer. Skip to now, the way a pause is handled.
            crate::log!(
                "audio: {:.1} s behind (sleep or a stall), skipping ahead",
                (target - read_pos) as f64 / RATE as f64
            );
            read_pos = target;
            for s in sources.iter_mut() {
                s.buf.clear();
                s.buf.shrink_to(RATE as usize);
                s.start = read_pos;
            }
            was_paused = true; // restarts the encoder timeline on the next pass, as after a pause
        }
        if paused {
            was_paused = true;
            read_pos = target.max(read_pos);
            for s in sources.iter_mut() {
                s.buf.clear();
                s.start = read_pos;
            }
            enc_pos = read_pos;
        } else {
            // Normally one pass; after a hold-up, every second still owed is mixed now (one second at a time),
            // so the sources' queued audio is used up straight away instead of piling up.
            while target > read_pos {
                if was_paused {
                    was_paused = false;
                    fade_in = (RATE / 50) as usize; // 20 ms
                    // Resuming: the encoder timeline jumps with the pause (the pause is cut from clips).
                    for e in encoders.iter_mut() {
                        let _ = e.drain(&mut Vec::new());
                    }
                    enc_pos = read_pos;
                }
                let n = (target - read_pos).min(RATE as i64) as usize;
                mix.clear();
                mix.resize(n, [0.0, 0.0]);
                per.resize_with(sources.len(), Vec::new);
                for (i, s) in sources.iter_mut().enumerate() {
                    per[i].clear();
                    per[i].resize(n, [0.0, 0.0]);
                    s.take(read_pos, n, &mut per[i]);
                    if matches!(s.spec.kind, SourceKind::Mic(_)) {
                        let g = f32::from_bits(MIC_GAIN.load(Relaxed));
                        if (g - 1.0).abs() > 1e-4 {
                            for v in per[i].iter_mut() {
                                v[0] *= g;
                                v[1] *= g;
                            }
                        }
                    }
                    if !s.in_mix {
                        continue;
                    }
                    for (m, v) in mix.iter_mut().zip(per[i].iter()) {
                        m[0] += v[0];
                        m[1] += v[1];
                    }
                }
                // Soft limit the mix.
                if sources.len() > 1 {
                    for m in mix.iter_mut() {
                        for c in m.iter_mut() {
                            if c.abs() > 0.9 {
                                *c = c.signum() * (0.9 + 0.1 * ((c.abs() - 0.9) / 0.1).tanh());
                            }
                        }
                    }
                }
                if fade_in > 0 {
                    let total = (RATE / 50) as usize;
                    let tracks = std::iter::once(&mut mix).chain(per.iter_mut());
                    for t in tracks {
                        for (k, f) in t.iter_mut().enumerate().take(fade_in.min(n)) {
                            let g = (total - fade_in + k) as f32 / total as f32;
                            f[0] *= g;
                            f[1] *= g;
                        }
                    }
                    fade_in = fade_in.saturating_sub(n);
                }
                // Encode: track 0 = mix, then one per source (if several).
                for (ti, e) in encoders.iter_mut().enumerate() {
                    let data = if ti == 0 {
                        &mix
                    } else {
                        per.get(ti - 1).unwrap_or(&mix)
                    };
                    packets.clear();
                    if let Err(err) = e.push(read_pos - enc_pos, data, &mut packets) {
                        // Saves assume the AAC frames are back to back: fill the span with silence rather than
                        // leave a hole that would pull everything after it early.
                        crate::log!("AAC encode error: {err}");
                        packets.clear();
                        silence.clear();
                        silence.resize(n, [0.0, 0.0]);
                        if e.push(read_pos - enc_pos, &silence, &mut packets).is_err() {
                            continue;
                        }
                    }
                    for (spos, bytes) in packets.drain(..) {
                        let abs = enc_pos + spos;
                        let pts = t0 + (abs as i128 * freq as i128 / RATE as i128) as i64;
                        ring.push(
                            RecHdr {
                                stream: (ti + 1) as u8,
                                key: true,
                                seg: 0,
                                pts,
                                size: bytes.len() as u32,
                            },
                            &bytes,
                        );
                    }
                }
                read_pos += n as i64;
            }
        }
        // Keep t0 near now to avoid large positions over very long sessions (rebased every hour).
        if read_pos > RATE as i64 * 3600 && !paused {
            let shift = read_pos;
            t0 += (shift as i128 * freq as i128 / RATE as i128) as i64;
            read_pos -= shift;
            enc_pos -= shift;
            for s in sources.iter_mut() {
                s.start -= shift;
            }
        }
        // Well inside the mixer's 100 ms latency (and WASAPI's 2 s buffer): 25 wakeups a second is enough.
        std::thread::sleep(Duration::from_millis(40));
    }
    drop(sources);
    drop(encoders);
    drop(devenum);
    if let Some(t) = task {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(t);
        }
    }
    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
}

// ------------------------------------------------------------------------------------------------ devices

#[derive(Clone, Debug)]
pub struct Endpoint {
    pub id: String,
    pub name: String,
}

pub fn list_mics() -> Vec<Endpoint> {
    let mut v = Vec::new();
    unsafe {
        let Ok(e) = enumerator() else { return v };
        let Ok(c) = e.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return v;
        };
        let n = c.GetCount().unwrap_or(0);
        for i in 0..n {
            let Ok(d) = c.Item(i) else { continue };
            let Some(id) = endpoint_id(&d) else { continue };
            let name = d
                .OpenPropertyStore(STGM_READ)
                .and_then(|ps| {
                    ps.GetValue(
                        &windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
                    )
                })
                .map(|pv| pv.to_string())
                .unwrap_or_else(|_| "Microphone".into());
            v.push(Endpoint { id, name });
        }
    }
    v
}
