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

/// RBSR's own players that are open (clips and Review).
static OWN_SOUND: AtomicU32 = AtomicU32::new(0);

/// Held by a player for as long as it's open, so a desktop recording can leave its sound out.
pub struct OwnSound(());
impl OwnSound {
    pub fn begin() -> OwnSound {
        OWN_SOUND.fetch_add(1, Relaxed);
        OwnSound(())
    }
}
impl Drop for OwnSound {
    fn drop(&mut self) {
        OWN_SOUND.fetch_sub(1, Relaxed);
    }
}

const LATENCY_SAMPLES: i64 = 4800; // the mixer runs 100 ms behind real time
/// Self-test hook: seconds to hold the audio thread up once.
pub static TEST_STALL_SECS: AtomicU32 = AtomicU32::new(0);
const RESYNC: i64 = 2400; // 50 ms: beyond this a source is re-placed instead of resampled
const DRIFT: f64 = 240.0; // 5 ms: below this it is left alone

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
        if let Some(tx) = self.tx.lock().unwrap().take()
            && let Err(e) = tx.send(r.map(|c| c.into_raw() as usize))
            && let Ok(p) = e.0
        {
            // Nobody is waiting any more (the activation timed out): release the client.
            drop(unsafe { IAudioClient::from_raw(p as *mut std::ffi::c_void) });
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
    /// The desktop without RBSR's own sound (see `Capture::open_without_us`).
    without_us: bool,
}

fn open_process(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<IAudioClient> {
    // Shared with the asynchronous activation, which may outlive this call when it times out.
    let params = Box::into_raw(Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: mode,
            },
        },
    }));
    // Never dropped: clearing it would hand our blob to CoTaskMemFree, on every early return below as well.
    let mut pv = std::mem::ManuallyDrop::new(PROPVARIANT::default());
    unsafe {
        let inner = &mut pv.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: params.cast(),
        };
    }
    let (tx, rx) = channel();
    let handler: IActivateAudioInterfaceCompletionHandler = ActivateHandler {
        tx: Mutex::new(Some(tx)),
    }
    .into();
    let op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*pv),
            &handler,
        )
    };
    let r = match &op {
        // On a timeout the few bytes of parameters are left behind rather than freed under Windows.
        Ok(_) => rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| Error::new(E_FAIL, "process loopback activation timed out"))?,
        Err(e) => Err(e.clone()),
    };
    drop(unsafe { Box::from_raw(params) });
    r.map(|p| unsafe { IAudioClient::from_raw(p as *mut std::ffi::c_void) })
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

fn friendly_name(d: &IMMDevice) -> Result<String> {
    unsafe {
        let pv = d
            .OpenPropertyStore(STGM_READ)?
            .GetValue(&windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName)?;
        Ok(pv.to_string())
    }
}

/// Apps (lower-case exe names without ".exe") with an audio session on the default output, and on any other output.
/// Also: each app's output device names, for the log.
/// `names` keeps the device names between calls (reading one opens the device's property store).
fn output_apps(
    en: &IMMDeviceEnumerator,
    names: &mut std::collections::HashMap<String, String>,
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
            let Some(id) = endpoint_id(&d) else { continue };
            let is_default = id == default;
            let dev_name = names
                .entry(id)
                .or_insert_with(|| friendly_name(&d).unwrap_or_default())
                .clone();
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

/// Whether another app has a running stream on an output that isn't the default one.
fn sound_elsewhere(en: &IMMDeviceEnumerator) -> Result<bool> {
    unsafe {
        let default = default_id(en, eRender, eConsole);
        let devs = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        for i in 0..devs.GetCount()? {
            let d = devs.Item(i)?;
            if endpoint_id(&d) == default {
                continue;
            }
            let sessions = d
                .Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)?
                .GetSessionEnumerator()?;
            for k in 0..sessions.GetCount()? {
                let s: IAudioSessionControl2 = sessions.GetSession(k)?.cast()?;
                if s.GetState()? == AudioSessionStateActive
                    && s.GetProcessId().unwrap_or(0) != std::process::id()
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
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
            SourceKind::Process(pid) => (
                open_process(*pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)?,
                true,
            ),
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
        Self::begin(client, loopback, follows, meter)
    }

    /// Everything playing except RBSR itself. Not used all the time: Windows then captures every output, not only
    /// the default one.
    fn open_without_us() -> Result<Capture> {
        let client = open_process(
            std::process::id(),
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        )?;
        let mut c = Self::begin(client, true, None, None)?;
        c.without_us = true;
        Ok(c)
    }

    fn begin(
        client: IAudioClient,
        loopback: bool,
        follows: Option<(EDataFlow, ERole, String)>,
        meter: Option<IAudioMeterInformation>,
    ) -> Result<Capture> {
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
                without_us: false,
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
    /// Smoothed distance between where packets belong and where they land.
    err_avg: f64,
    /// Resampling in progress: extra output frames per input frame (0: samples pass through unchanged).
    rate: f64,
    /// Another capture took over: line its first packet up exactly.
    joined: bool,
    /// The error is gone: `rate` ends at the next whole frame.
    settling: bool,
    phase: f64,
    /// The last three input frames.
    last: [[f32; 2]; 3],
    /// Added to every packet's position, for a source that can't deliver in time.
    delay: i64,
    late_at: i64,
    late_by: i64,
    late_hits: u32,
    retry_at: i64,
    fails: u32,
    in_mix: bool,
    /// When the source last delivered a packet (QPC).
    last_data: i64,
}

impl Placed {
    fn new(spec: SourceSpec, start: i64, now: i64) -> Placed {
        Placed {
            in_mix: !spec.beside_desktop,
            spec,
            cap: None,
            buf: VecDeque::new(),
            start,
            err_avg: 0.0,
            rate: 0.0,
            joined: false,
            settling: false,
            phase: 0.0,
            last: [[0.0; 2]; 3],
            delay: 0,
            late_at: i64::MIN / 2,
            late_by: 0,
            late_hits: 0,
            retry_at: now,
            fails: 0,
            last_data: now,
        }
    }

    fn end(&self) -> i64 {
        self.start + self.buf.len() as i64
    }

    /// Places a packet whose first frame was captured at output position `pos`.
    fn place(&mut self, pos: i64, mut frames: &[[f32; 2]], read_pos: i64) {
        let mut pos = pos + self.delay;
        let queued = !self.buf.is_empty() && self.end() >= read_pos;
        let err = pos - self.end();
        let restart = if queued {
            // A jump of over a second (a stalled source or a timestamp glitch), or back past everything queued:
            // start again at the packet instead of queueing that much silence.
            err > RATE as i64 || (err < -RESYNC && pos < self.start)
        } else {
            true
        };
        if restart {
            let late = read_pos - pos;
            if late > 0 {
                self.note_late(late, read_pos);
                // The mixer has already passed these.
                if late >= frames.len() as i64 {
                    return;
                }
                frames = &frames[late as usize..];
                pos = read_pos;
            }
            self.buf.clear();
            self.start = pos;
            self.realign();
        } else if err.abs() > if self.joined { 0 } else { RESYNC } {
            if err > 0 {
                // Gap (the source was silent and sent nothing): fill with silence up to the packet.
                self.buf.resize(self.buf.len() + err as usize, [0.0, 0.0]);
            } else {
                // Overlap: drop what is already placed past the packet's position.
                self.buf.truncate((pos - self.start).max(0) as usize);
            }
            self.realign();
        } else {
            self.err_avg += (err as f64 - self.err_avg) * 0.02;
        }

        self.joined = false;

        // Drift between the source's clock and ours. Resampling costs a little treble and CPU, so the samples pass
        // through untouched until they are 5 ms out, then are nudged back at a rate nobody can hear.
        if self.rate == 0.0 {
            if self.err_avg.abs() <= DRIFT {
                self.pass(frames);
                return;
            }
            self.rate = (self.err_avg / (RATE as f64 * 10.0))
                .abs()
                .clamp(0.0005, 0.002)
                .copysign(self.err_avg);
            self.settling = false;
        }
        self.settling |= self.err_avg * self.rate <= 0.0;
        self.resample(frames);
    }

    /// Takes everything the capture has delivered (thrown away unless `collect`). False: the device is gone.
    fn read(&mut self, collect: bool, read_pos: i64, t0: i64, scratch: &mut Vec<[f32; 2]>) -> bool {
        let Some(c) = self.cap.as_ref().map(|c| c.cap.clone()) else {
            return true;
        };
        loop {
            let next = match unsafe { c.GetNextPacketSize() } {
                Ok(n) => n,
                Err(_) => return false,
            };
            if next == 0 {
                return true;
            }
            let mut data = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut qpc_pos = 0u64;
            if unsafe { c.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc_pos)) }
                .is_err()
            {
                return false;
            }
            let arrived = qpc_now();
            let q = Some(hns_to_qpc(qpc_pos as i64))
                .filter(|&q| {
                    // Loopback may run a little ahead of the speakers, but not by a second.
                    qpc_pos != 0
                        && q < arrived + qpc_freq()
                        && flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 == 0
                })
                .unwrap_or_else(|| arrived - frames as i64 * qpc_freq() / RATE as i64);
            if frames > 0 {
                self.last_data = arrived;
            }
            if collect && frames > 0 {
                let pcm = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                    scratch.clear();
                    scratch.resize(frames as usize, [0.0, 0.0]);
                    &scratch[..]
                } else {
                    unsafe { std::slice::from_raw_parts(data as *const [f32; 2], frames as usize) }
                };
                let pos = (q - t0) as i128 * RATE as i128 / qpc_freq() as i128;
                self.place(pos as i64, pcm, read_pos);
            }
            unsafe {
                let _ = c.ReleaseBuffer(frames);
            }
        }
    }

    /// The next frame placed starts a new run: nothing before it to blend with.
    fn realign(&mut self) {
        self.err_avg = 0.0;
        self.rate = 0.0;
        self.phase = 0.0;
        self.last = [[0.0; 2]; 3];
    }

    /// A source whose packets keep arriving after the mixer has passed their time (a wireless microphone can take
    /// longer than the mixer waits) would only ever be heard in pieces: play it later instead. One hold-up of this
    /// thread makes many packets late, but only at a single mixer position.
    fn note_late(&mut self, late: i64, read_pos: i64) {
        if self.late_at == read_pos {
            self.late_by = self.late_by.max(late);
            return;
        }
        if read_pos - self.late_at > RATE as i64 {
            self.late_hits = 0;
            self.late_by = 0;
        }
        self.late_at = read_pos;
        self.late_by = self.late_by.max(late);
        self.late_hits += 1;
        if self.late_hits >= 5 {
            // 10 ms to spare, and never more than half a second behind.
            self.delay = (self.delay + self.late_by + 480).min(RATE as i64 / 2);
            self.late_hits = 0;
            self.late_by = 0;
            crate::log!(
                "audio: {} arrives late, delayed by {} ms",
                self.spec.name,
                self.delay * 1000 / RATE as i64
            );
        }
    }

    /// Appends frames unchanged, two behind the input like `resample` (so switching between them is seamless).
    fn pass(&mut self, frames: &[[f32; 2]]) {
        let n = frames.len();
        if n < 3 {
            self.resample(frames);
            return;
        }
        self.buf.extend(&self.last[1..]);
        self.buf.extend(&frames[..n - 2]);
        self.last.copy_from_slice(&frames[n - 3..]);
    }

    /// Resamples by `rate`, with a cubic through the two frames either side (its input is two frames ahead, so the
    /// step across packets blends too).
    fn resample(&mut self, frames: &[[f32; 2]]) {
        let n = frames.len();
        let last = self.last;
        let at = |i: usize| if i < 3 { last[i] } else { frames[i - 3] };
        let mut step = 1.0 / (1.0 + self.rate); // input frames per output frame
        let mut x = self.phase;
        while x < n as f64 {
            let near = x.round();
            if self.settling && (x - near).abs() <= self.rate.abs() {
                // Back in place and on a whole frame: carry on without resampling.
                x = near;
                step = 1.0;
                self.rate = 0.0;
                self.settling = false;
                if x >= n as f64 {
                    break;
                }
            }
            let i = x as usize;
            let t = (x - i as f64) as f32;
            let (a, b, c, d) = (at(i), at(i + 1), at(i + 2), at(i + 3));
            self.buf.push_back(std::array::from_fn(|k| {
                let (a, b, c, d) = (a[k], b[k], c[k], d[k]);
                b + 0.5
                    * t
                    * (c - a + t * (2.0 * a - 5.0 * b + 4.0 * c - d + t * (3.0 * (b - c) + d - a)))
            }));
            x += step;
        }
        self.phase = x - n as f64;
        self.last = [at(n), at(n + 1), at(n + 2)];
    }

    fn take(&mut self, read_pos: i64, n: usize, out: &mut [[f32; 2]]) {
        // A wrapped queue needs at most two contiguous copies. Only zero the
        // missing prefix and suffix, including a packet entirely in the future.
        let discard = (read_pos - self.start).clamp(0, self.buf.len() as i64) as usize;
        self.buf.drain(..discard);
        self.start += discard as i64;
        let lead = (self.start - read_pos).clamp(0, n as i64) as usize;
        let consume = (n - lead).min(self.buf.len());
        let (a, b) = self.buf.as_slices();
        let split = a.len().min(consume);
        out[..lead].fill([0.; 2]);
        out[lead..lead + split].copy_from_slice(&a[..split]);
        out[lead + split..lead + consume].copy_from_slice(&b[..consume - split]);
        out[lead + consume..n].fill([0.; 2]);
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
                out: None,
            })
        }
    }

    /// Feeds stereo frames whose first frame is at sample position `pos`; emits (sample position, AAC frame).
    fn push(&mut self, pos: i64, frames: &[[f32; 2]], out: &mut Vec<(i64, Vec<u8>)>) -> Result<()> {
        let pcm = frames.as_flattened();
        let bytes = u32::try_from(pcm.len() * size_of::<i16>())
            .map_err(|_| Error::from_hresult(E_INVALIDARG))?;
        unsafe {
            let buf = MFCreateMemoryBuffer(bytes)?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None)?;
            // Each interleaved f32 channel produces two bytes. Write directly to
            // the locked buffer without assuming alignment or initialized memory.
            for (i, &sample) in pcm.iter().enumerate() {
                p.cast::<i16>()
                    .add(i)
                    .write_unaligned((sample.clamp(-1., 1.) * 32767.) as i16);
            }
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

    fn finish_at(&mut self, pos: i64, packets: &mut Vec<(i64, Vec<u8>)>) -> Result<()> {
        self.push(pos, &[[0.; 2]; 3072], packets)?;
        // MFT timestamps are truncated to 100 ns then to whole samples.
        packets.retain(|(start, _)| *start + 1 < pos);
        Ok(())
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

#[cfg(test)]
pub(crate) fn tail_packets(samples: usize, lead_ms: usize) -> Vec<(i64, Vec<u8>)> {
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
    }
    let mut enc = Aac::new(192).unwrap();
    let mut data = vec![[0.; 2]; samples];
    for (i, pair) in data[samples - lead_ms * 48..]
        .iter_mut()
        .take(480)
        .enumerate()
    {
        *pair = [(i as f32 * 0.13).sin() * 0.5; 2];
    }
    let mut packets = Vec::new();
    for (i, buf) in data.chunks(1920).enumerate() {
        enc.push((i * 1920) as i64, buf, &mut packets).unwrap();
    }
    enc.finish_at(samples as i64, &mut packets).unwrap();
    drop(enc);
    unsafe {
        MFShutdown().unwrap();
    }
    packets
}

/// Synthetic marker for the hardware test. Only the test window and generated
/// audio are used. Encode in sequence to include real AAC boundary behavior.
#[cfg(test)]
pub(crate) fn marker_packets(count: usize, marker: usize) -> Vec<Vec<u8>> {
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
    }
    let mut packets = Vec::new();
    {
        let mut enc = Aac::new(192).unwrap();
        for n in 0..count + 12 {
            let mut pcm = [[0f32; 2]; 1024];
            if n == marker {
                for (i, pair) in pcm.iter_mut().enumerate() {
                    *pair = [(i as f32 * 0.13).sin() * 0.5; 2];
                }
            }
            enc.push((n * 1024) as i64, &pcm, &mut packets).unwrap();
        }
    }
    unsafe {
        MFShutdown().unwrap();
    }
    assert!(packets.len() >= count);
    packets.into_iter().map(|(_, data)| data).collect()
}

/// One AAC frame of silence at `kbps` (fills gaps in a saved audio track).
pub fn aac_silence(kbps: u32) -> Option<Vec<u8>> {
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
    if unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.is_err() {
        if initialized {
            unsafe {
                CoUninitialize();
            }
        }
        return None;
    }
    let r = (|| {
        let mut e = Aac::new(kbps).ok()?;
        let zeros = vec![[0.0f32; 2]; 1024];
        let mut out = Vec::new();
        for i in 0..12 {
            e.push(i * 1024, &zeros, &mut out).ok()?;
        }
        // One from the middle: past the encoder's start-up frames, a steady silent frame.
        out.get(out.len() / 2).map(|p| p.1.clone())
    })();
    unsafe {
        let _ = MFShutdown();
        if initialized {
            CoUninitialize();
        }
    }
    r
}

// ------------------------------------------------------------------------------------------------ engine

pub struct AudioConfig {
    pub sources: Vec<SourceSpec>,
    pub kbps: u32,
}

struct Shared {
    stop: AtomicBool,
    paused: AtomicBool,
    transitions: Mutex<VecDeque<(i64, bool)>>,
    pending: Mutex<Option<Vec<SourceSpec>>>,
    encoder_failed: AtomicBool,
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
            transitions: Mutex::default(),
            pending: Mutex::new(None),
            encoder_failed: AtomicBool::new(false),
        });
        let sh = shared.clone();
        let thread = std::thread::Builder::new()
            .name("ir-audio".into())
            .spawn(move || audio_thread(sh, cfg, ring))
            .map_err(|e| crate::log!("audio thread failed: {e}"))
            .ok();
        Audio { shared, thread }
    }

    pub fn failed(&self) -> bool {
        self.shared.encoder_failed.load(Relaxed)
            || self.thread.as_ref().is_none_or(|t| t.is_finished())
    }

    pub fn set_paused(&self, p: bool, at: i64) {
        if self.shared.paused.swap(p, SeqCst) != p {
            self.shared.transitions.lock().unwrap().push_back((at, p));
            self.wake();
        }
    }

    /// The thread sleeps longer while paused.
    fn wake(&self) {
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }

    /// Replaces the source set (takes effect within one tick).
    pub fn set_sources(&self, s: Vec<SourceSpec>) {
        *self.shared.pending.lock().unwrap() = Some(s);
        self.wake();
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        // Ends like a pause: the thread mixes what it still owes up to here, so a clip saved afterwards (the game
        // was closed, a setting changed) keeps its last tenth of a second of sound.
        self.set_paused(true, qpc_now());
        self.shared.stop.store(true, SeqCst);
        self.wake();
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

/// Moves one track's encoded frames into the ring.
fn store(ring: &Ring, track: usize, t0: i64, enc_pos: i64, packets: &mut Vec<(i64, Vec<u8>)>) {
    for (pos, bytes) in packets.drain(..) {
        ring.push(
            RecHdr {
                stream: (track + 1) as u8,
                key: true,
                seg: 0,
                pts: t0 + ((enc_pos + pos) as i128 * qpc_freq() as i128 / RATE as i128) as i64,
                size: bytes.len() as u32,
            },
            &bytes,
        );
    }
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
    let mut paused = false;
    let mut transitions = VecDeque::new();
    let mut want = Some(cfg.sources.clone());
    let mut packets = Vec::new();
    let mut encode_errors = 0;
    let mut scratch: Vec<[f32; 2]> = Vec::new();
    let mut mix: Vec<[f32; 2]> = Vec::new();
    let mut per: Vec<Vec<[f32; 2]>> = Vec::new();
    let mut enc_pos: i64 = 0;
    let mut next_default_check = qpc_now();
    let mut last_outputs: Vec<String> = Vec::new();
    // Made once for the periodic default-device checks below (a CoCreateInstance per source every 2 s otherwise).
    let mut devenum: Option<IMMDeviceEnumerator> = None;
    let (mut own_before, mut without_us, mut can_exclude) = (false, false, true);
    let mut dev_names = std::collections::HashMap::new();

    loop {
        // Once more round after a stop, to mix what is left.
        let stopping = sh.stop.load(SeqCst);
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
                    sources.push(Placed::new(s.clone(), read_pos, now));
                }
            }
            let new_names = track_names(&specs);
            if new_names != names || encoders.is_empty() {
                // Finish the frames the old encoders still hold, before the tracks are renumbered.
                if !was_paused && read_pos > enc_pos {
                    for (ti, e) in encoders.iter_mut().enumerate() {
                        packets.clear();
                        if let Err(err) = e.finish_at(read_pos - enc_pos, &mut packets) {
                            crate::log!("AAC track change flush: {err}");
                        }
                        store(&ring, ti, t0, enc_pos, &mut packets);
                    }
                }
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
                sh.encoder_failed.store(encoders.is_empty(), Relaxed);
                if !encoders.is_empty() {
                    ring.set_audio_tracks(names[..encoders.len()].to_vec());
                }
                // Restart the encoder timeline at the current read position.
                enc_pos = read_pos;
                crate::log!("audio tracks: {:?}", names);
            }
        }

        // Open (or reopen) sources.
        let now = qpc_now();
        for s in sources.iter_mut() {
            if s.cap.is_none() && now >= s.retry_at && !stopping {
                match Capture::open(&s.spec.kind) {
                    Ok(c) => {
                        crate::log!("audio source open: {} ({:?})", s.spec.name, s.spec.kind);
                        s.cap = Some(c);
                        s.last_data = now;
                        s.fails = 0;
                        s.delay = 0;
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

        // RBSR's own player is open. Only when nothing plays to another output, though: that capture would bring in
        // sound the desktop recording never had (a voice chat on a headset), or the same sound twice (a virtual
        // mixer).
        let own = OWN_SOUND.load(Relaxed) > 0;
        if !own {
            without_us = false;
        } else if can_exclude && (!own_before || now >= next_default_check) {
            if devenum.is_none() {
                devenum = enumerator().ok();
            }
            without_us = sources.iter().any(|s| s.spec.kind == SourceKind::System)
                && devenum
                    .as_ref()
                    .is_some_and(|en| sound_elsewhere(en).is_ok_and(|e| !e));
        }
        own_before = own;

        // Default device switched: reopen sources that follow it (every 2 s; cheap).
        if now >= next_default_check && !stopping {
            next_default_check = now + freq * 2;
            if devenum.is_none() {
                devenum = enumerator().ok();
            }
            if let Some(en) = devenum
                .as_ref()
                .filter(|_| sources.iter().any(|s| s.spec.beside_desktop))
            {
                if let Some((on_default, elsewhere, devices)) = output_apps(en, &mut dev_names) {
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
        transitions.append(&mut sh.transitions.lock().unwrap());
        // Keep collecting until the delayed mixer has reached the actual boundary.
        let collect = !paused || !transitions.is_empty() || !sh.paused.load(Relaxed);
        for s in sources.iter_mut() {
            if s.spec.kind == SourceKind::System
                && !stopping
                && s.cap.as_ref().is_some_and(|c| c.without_us != without_us)
            {
                let next = if without_us {
                    Capture::open_without_us()
                } else {
                    Capture::open(&s.spec.kind)
                };
                match next {
                    Ok(c) => {
                        // The old one up to here, then the new one from its first packet.
                        s.read(collect, read_pos, t0, &mut scratch);
                        s.cap = Some(c);
                        s.joined = true;
                        s.last_data = qpc_now();
                    }
                    Err(e) if without_us => {
                        crate::log!("audio: can't leave RBSR's own sound out of the desktop: {e}");
                        can_exclude = false;
                        without_us = false;
                    }
                    // The default output can't be opened just now: the usual retries take over.
                    Err(_) => s.cap = None,
                }
            }
            let lost = !s.read(collect, read_pos, t0, &mut scratch);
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
        let horizon = now_pos - if stopping { 0 } else { LATENCY_SAMPLES };
        transitions.append(&mut sh.transitions.lock().unwrap());
        loop {
            let boundary = transitions
                .front()
                .map(|&(q, p)| (((q - t0) as i128 * RATE as i128 / freq as i128) as i64, p))
                .filter(|&(pos, _)| pos <= horizon);
            let target = boundary.map_or(horizon, |(pos, _)| pos);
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
                    let skip = (read_pos - s.start).clamp(0, s.buf.len() as i64) as usize;
                    s.buf.drain(..skip);
                    s.start += skip as i64;
                    if s.buf.is_empty() {
                        s.start = read_pos;
                    }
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
                        //
                        // Fresh encoders, not the old ones carried on. An AAC encoder keeps up to a frame of audio
                        // from before the pause and counts its own output time from the stream it has seen, so after
                        // the timeline reset its first packets came out stamped at the wrong time. The save then found
                        // no audio gap lining up with the video's, didn't cut the pause (the picture froze for its
                        // length) and filled the stray audio gap by repeating one frame: a held note.
                        let fresh: Vec<Aac> = (0..encoders.len())
                            .filter_map(|_| Aac::new(cfg.kbps).ok())
                            .collect();
                        if fresh.len() == encoders.len() {
                            encoders = fresh;
                        } else {
                            crate::log!("audio: could not restart the AAC encoders");
                            sh.encoder_failed.store(true, Relaxed);
                            for e in encoders.iter_mut() {
                                let _ = e.drain(&mut Vec::new());
                            }
                        }
                        enc_pos = read_pos;
                    }
                    let n = (target - read_pos).min(RATE as i64) as usize;
                    // For a single included source there are no stems or limiter. Read
                    // straight into the mix instead of clearing and summing a second buffer.
                    let direct = sources.len() == 1 && sources[0].in_mix;
                    if !direct {
                        mix.clear();
                    }
                    mix.resize(n, [0.0, 0.0]);
                    per.resize_with(if direct { 0 } else { sources.len() }, Vec::new);
                    for (i, s) in sources.iter_mut().enumerate() {
                        let samples = if direct { &mut mix } else { &mut per[i] };
                        samples.resize(n, [0.0, 0.0]);
                        s.take(read_pos, n, samples);
                        if matches!(s.spec.kind, SourceKind::Mic(_)) {
                            let g = f32::from_bits(MIC_GAIN.load(Relaxed));
                            if (g - 1.0).abs() > 1e-4 {
                                for v in samples.iter_mut() {
                                    v[0] *= g;
                                    v[1] *= g;
                                }
                            }
                        }
                        // (The desktop without RBSR already has every app, whichever output it plays to.)
                        if direct || !s.in_mix || (s.spec.beside_desktop && without_us) {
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
                    let errors_before = encode_errors;
                    for (ti, e) in encoders.iter_mut().enumerate() {
                        let data = if ti == 0 {
                            &mix
                        } else {
                            per.get(ti - 1).unwrap_or(&mix)
                        };
                        packets.clear();
                        if let Err(err) = e.push(read_pos - enc_pos, data, &mut packets) {
                            // Start all tracks afresh, as after a pause. The hole this leaves is filled with
                            // silence when a clip is saved.
                            if encode_errors == 0 {
                                crate::log!("AAC encode error, restarting the encoders: {err}");
                            }
                            encode_errors += 1;
                            was_paused = true;
                            continue;
                        }
                        let until = read_pos + n as i64;
                        if boundary == Some((until, true)) {
                            // This encoder is discarded on resume. Complete a partial AAC
                            // frame and flush lookahead with zeros, never with paused audio.
                            if let Err(err) = e.finish_at(until - enc_pos, &mut packets) {
                                crate::log!("AAC pause flush: {err}");
                            }
                        }
                        store(&ring, ti, t0, enc_pos, &mut packets);
                    }
                    if encode_errors == errors_before {
                        encode_errors = 0;
                    } else if encode_errors >= 10 {
                        // Fresh encoders fail as well: the engine starts the audio again.
                        sh.encoder_failed.store(true, Relaxed);
                    }
                    read_pos += n as i64;
                }
            }
            let Some((_, state)) = boundary else {
                break;
            };
            transitions.pop_front();
            paused = state;
            if paused {
                was_paused = true;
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
        if stopping {
            break;
        }
        // Well inside the mixer's 100 ms latency (and the 1 s capture buffers): 25 wakeups a second is enough.
        // Paused, the packets only have to be thrown away in time; any change wakes the thread at once.
        if paused && transitions.is_empty() {
            std::thread::park_timeout(Duration::from_millis(250));
        } else {
            std::thread::sleep(Duration::from_millis(40));
        }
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
            let name = friendly_name(&d).unwrap_or_else(|_| "Microphone".into());
            v.push(Endpoint { id, name });
        }
    }
    v
}

#[test]
#[ignore = "performance measurement of synthetic silence, no input devices"]
fn silence_cost() {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
        MFStartup(MF_VERSION, MFSTARTUP_LITE).unwrap();
    }
    for kbps in [128, 192, 256, 320] {
        let Ok(mut aac) = Aac::new(kbps) else {
            continue;
        };
        let zeros = [[0f32; 2]; 1024];
        let mut packets = vec![];
        for i in 0..500 {
            aac.push(i * 1024, &zeros, &mut packets).unwrap();
        }
        let total: usize = packets.iter().map(|(_, b)| b.len()).sum();
        let duplicates: usize = packets
            .windows(2)
            .filter(|pair| pair[0].1 == pair[1].1)
            .map(|p| p[1].1.len())
            .sum();
        let unique: std::collections::HashSet<_> = packets.iter().map(|(_, b)| b).collect();
        let ring = Ring::new(32);
        for (t, b) in &packets {
            ring.push(
                RecHdr {
                    stream: 1,
                    seg: 0,
                    pts: *t,
                    key: true,
                    size: b.len() as u32,
                },
                b,
            );
        }
        let stored = ring.stats().bytes_used;
        assert!(stored <= total as u64);
        eprintln!(
            "PERF {kbps}kbps {} AAC silent packets, {total} bytes, {duplicates} repeated, {} unique, {stored} bytes stored",
            packets.len(),
            unique.len()
        );
    }
    unsafe {
        MFShutdown().unwrap();
        CoUninitialize();
    }
}

#[cfg(test)]
fn test_source(start: i64) -> Placed {
    Placed::new(
        SourceSpec {
            kind: SourceKind::System,
            name: "Test".into(),
            beside_desktop: false,
        },
        start,
        0,
    )
}

/// Runs a source through `place` and `take` as the mixer does: 10 ms packets, a mix every 40 ms.
/// `ppm` is how fast its clock runs, `delivery` how long after capture its packets arrive (in frames).
#[cfg(test)]
fn run_source(s: &mut Placed, secs: i64, ppm: f64, delivery: i64, hz: f64) -> Vec<f32> {
    let (mut read, mut sent, mut out) = (0i64, 0i64, Vec::new());
    let mut buf = [[0f32; 2]; 1920];
    let real = |frame: i64| (frame as f64 / (1. + ppm * 1e-6)).round() as i64;
    for tick in 0..secs * 25 {
        let now = 4800 + tick * 1920;
        while real(sent + 480) + delivery <= now {
            let packet: Vec<_> = (sent..sent + 480)
                .map(|i| [(i as f64 * hz * std::f64::consts::TAU / 48000.).sin() as f32; 2])
                .collect();
            s.place(real(sent), &packet, read);
            sent += 480;
        }
        let n = now - LATENCY_SAMPLES - read;
        s.take(read, n as usize, &mut buf);
        read += n;
        out.extend(buf[..n as usize].iter().map(|f| f[0]));
    }
    out
}

#[test]
fn steady_sources_pass_through_untouched() {
    let mut s = test_source(0);
    let out = run_source(&mut s, 5, 0., 480, 12_000.);
    // Two frames of blending history, then the input itself.
    for (i, v) in out.iter().enumerate().skip(2) {
        let want = ((i - 2) as f64 * 12_000. * std::f64::consts::TAU / 48000.).sin() as f32;
        assert_eq!(*v, want, "frame {i}");
    }
}

#[test]
fn drifting_clocks_stay_in_step_without_clicks() {
    for ppm in [-300., 80., 300.] {
        let mut s = test_source(0);
        let out = run_source(&mut s, 120, ppm, 480, 1000.);
        assert!(
            s.err_avg.abs() < 300.,
            "{ppm} ppm: {} frames out",
            s.err_avg
        );
        // The largest step a 1 kHz sine takes in one frame, with nothing dropped or repeated.
        let most = (std::f32::consts::TAU / 48.) * 1.01;
        let step = out[3..]
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0., f32::max);
        assert!(step < most, "{ppm} ppm: step {step}");
    }
}

#[test]
fn late_sources_are_delayed_instead_of_chopped_up() {
    // Packets arrive 60 ms after the mixer has passed them.
    let mut s = test_source(0);
    let out = run_source(&mut s, 4, 0., 7680, 1000.);
    assert!((2880..=4800).contains(&s.delay), "{}", s.delay);
    let silent = out[48_000..]
        .windows(8)
        .filter(|w| w.iter().all(|v| *v == 0.));
    assert_eq!(silent.count(), 0);
    // A single hold-up delays nothing: what is late is dropped and the rest lands in its place.
    let mut s = test_source(0);
    let packet = [[1f32; 2]; 480];
    for i in 0..100 {
        s.place(i * 480, &packet, 24_240);
    }
    assert_eq!((s.delay, s.start, s.end()), (0, 24_240, 48_000));
}

#[test]
fn a_replacement_capture_joins_without_overlap() {
    let mut s = test_source(0);
    s.place(0, &[[1.; 2]; 480], 0);
    s.joined = true;
    s.place(300, &[[2.; 2]; 480], 0);
    assert_eq!((s.end(), s.buf[299][0], s.buf[302][0]), (780, 1., 2.));
    s.place(780, &[[2.; 2]; 480], 0);
    assert_eq!(s.end(), 1260);
}

#[test]
fn packets_from_a_wrong_time_do_not_silence_a_source() {
    let mut s = test_source(0);
    let packet = [[1f32; 2]; 480];
    s.place(0, &packet, 0);
    s.place(1_000_000_000, &packet, 0);
    s.place(960, &packet, 0);
    assert_eq!((s.start, s.end()), (960, 1440));
}

#[test]
fn placed_reads_wrapped_samples_with_gaps_and_overlap() {
    let mut s = test_source(20);
    s.buf = VecDeque::with_capacity(8);
    for i in 1..=8 {
        s.buf.push_back([i as f32; 2]);
    }
    let mut out = [[9.; 2]; 6];
    s.take(18, 6, &mut out);
    assert_eq!(out.map(|x| x[0]), [0., 0., 1., 2., 3., 4.]);
    for i in 9..=12 {
        s.buf.push_back([i as f32; 2]);
    }
    s.take(25, 6, &mut out);
    assert_eq!(out.map(|x| x[0]), [6., 7., 8., 9., 10., 11.]);
    s.take(31, 6, &mut out);
    assert_eq!(out.map(|x| x[0]), [12., 0., 0., 0., 0., 0.]);
    assert_eq!(s.start, 37);
    assert!(s.buf.is_empty());
}

#[test]
fn live_mixer_drains_before_pause_and_resumes_at_boundary() {
    // No endpoint or microphone access. Exercise the real mixing clock and AAC MFT.
    use crate::ring::{Codec, VideoParams};
    let ring = Arc::new(Ring::new(16));
    let seg = ring.begin_segment(VideoParams {
        codec: Codec::H264,
        width: 640,
        height: 360,
        fps: 60,
    });
    let video = |pts| {
        ring.push(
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
    video(qpc_now());
    let mixer = Audio::start(
        AudioConfig {
            sources: Vec::new(),
            kbps: 192,
        },
        ring.clone(),
    );
    std::thread::sleep(Duration::from_millis(380));
    let frame = qpc_freq() * 1024 / 48000;
    let check = |at| {
        ring.wait_for_media(at, 60, true);
        let snap = ring.snapshot(at, None).unwrap();
        let last = snap.audio[0].last().unwrap().hdr.pts;
        let delta = (last + frame - at) as f64 / qpc_freq() as f64;
        assert!(
            // The last video frame is shown for its 1/60 s, and sound that starts in it belongs to the clip.
            (-0.00005..0.0385).contains(&delta),
            "AAC end relative to save {delta}s"
        );
    };
    let t = qpc_now();
    video(t);
    check(t);
    let at = qpc_now();
    video(at);
    ring.mark_pause(true, at);
    mixer.set_paused(true, at);
    check(at);
    let resume = qpc_now();
    ring.mark_pause(false, resume);
    mixer.set_paused(false, resume);
    std::thread::sleep(Duration::from_millis(260));
    let end = qpc_now();
    video(end);
    check(end);
    // Stopping mixes what is left as well.
    let stop = qpc_now();
    video(stop);
    drop(mixer);
    check(stop);
    let snap = ring.snapshot(end, None).unwrap();
    assert!(
        snap.audio[0]
            .iter()
            .all(|r| r.hdr.pts < at || r.hdr.pts >= resume - qpc_freq() / 48000)
    );
}
