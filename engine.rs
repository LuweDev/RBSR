//! Recording engine thread: picks the target, runs video, audio, the ring and saves.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering::*};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, IsIconic, IsWindow, PostMessageW,
};

use crate::audio::{Audio, AudioConfig, SourceKind, SourceSpec};
use crate::config::{CaptureMode, CodecPref, EncoderPref, Settings};
use crate::detect::{self, Verdict, WindowInfo};
use crate::ring::{Codec, Ring};
use crate::video::{Target, VideoConfig, VideoPipeline};

pub enum Cmd {
    Foreground(HWND),
    /// Save the last `secs` seconds ending at `end_qpc` (`None`: everything in the buffer).
    Save {
        secs: Option<f64>,
        end_qpc: i64,
    },
    Settings(Box<Settings>),
    /// Overlay opened (true) or closed: pauses recording when the user asked for that.
    Overlay(bool),
    /// Manual pause from the tray / overlay.
    UserPause(bool),
    /// Self-test only: simulate an encoder failure.
    TestFail,
    Quit,
}
unsafe impl Send for Cmd {}

#[derive(Clone, Default, Debug)]
pub struct Status {
    pub recording: bool,
    pub paused: bool,
    pub user_paused: bool,
    pub target: String,
    /// Buffered length as of the last frame; use `buffered_now()` for the live figure.
    pub buffered_secs: f64,
    /// QPC time `buffered_secs` runs to, and how far past it the buffer still grows with the clock while the
    /// picture is still (0 when it doesn't).
    pub buffered_end: i64,
    pub buffered_slack: f64,
    pub ram_used: u64,
    pub ram_limit: u64,
    pub kbps: f64,
    pub encoder: String,
    pub codec: String,
    pub size: (u32, u32),
    pub fps: u32,
    pub error: String,
}

impl Status {
    /// What a save would cover right now. Between the once-a-second frames of a still picture the buffer
    /// still grows with the clock (a save runs to the moment it's asked for), so this doesn't stall.
    pub fn buffered_now(&self) -> f64 {
        let past = crate::util::qpc_to_secs(crate::util::qpc_now() - self.buffered_end);
        self.buffered_secs + past.clamp(0.0, self.buffered_slack)
    }
}

#[derive(Clone, Debug)]
pub enum Event {
    Saved { path: std::path::PathBuf, secs: f64 },
    SaveFailed(String),
}

pub struct EngineHandle {
    pub tx: Sender<Cmd>,
    pub status: Arc<Mutex<Status>>,
    pub events: Arc<Mutex<Vec<Event>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EngineHandle {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }
    pub fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }
    pub fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

pub const WM_ENGINE_EVENT: u32 = 0x8000 + 10;

pub fn start(settings: Settings, notify: HWND) -> EngineHandle {
    let (tx, rx) = channel();
    let status = Arc::new(Mutex::new(Status::default()));
    let events = Arc::new(Mutex::new(Vec::new()));
    let (st, ev) = (status.clone(), events.clone());
    let notify_raw = notify.0 as usize;
    let thread = std::thread::Builder::new()
        .name("ir-engine".into())
        .spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(
                    None,
                    windows::Win32::System::Com::COINIT_MULTITHREADED,
                );
            }
            let mut e = Engine::new(settings, st, ev, notify_raw);
            e.run(rx);
        })
        .ok();
    EngineHandle {
        tx,
        status,
        events,
        thread,
    }
}

/// How long a window's GPU use is sampled before deciding it is a game.
const GPU_SAMPLE: Duration = Duration::from_millis(1500);

#[derive(Clone, PartialEq)]
struct Want {
    target: Target,
    name: String,
    pid: u32,
}

struct Engine {
    s: Settings,
    ring: Arc<Ring>,
    video: Option<VideoPipeline>,
    audio: Option<Audio>,
    audio_specs: Vec<SourceSpec>,
    cur: Option<Want>,
    /// Name of the last thing recorded: a save after the game has closed still goes in its folder.
    last_name: String,
    status: Arc<Mutex<Status>>,
    events: Arc<Mutex<Vec<Event>>>,
    notify: usize,
    known: HashSet<String>,
    fg: Option<WindowInfo>,
    fg_recheck: Option<Instant>,
    /// GPU use sample running for the window in front.
    probe: Option<detect::GpuProbe>,
    overlay_open: bool,
    user_paused: bool,
    saving: Arc<AtomicU32>,
    restart_at: Option<Instant>,
    last_error: String,
    last_hdr_check: Instant,
    last_apps_scan: Instant,
    force_h264: bool,
}

impl Engine {
    fn new(
        s: Settings,
        status: Arc<Mutex<Status>>,
        events: Arc<Mutex<Vec<Event>>>,
        notify: usize,
    ) -> Engine {
        crate::audio::set_mic_gain(s.mic_gain);
        let ring = Arc::new(Ring::new(s.ram_limit_mb));
        Engine {
            ring,
            video: None,
            audio: None,
            audio_specs: Vec::new(),
            cur: None,
            last_name: String::new(),
            status,
            events,
            notify,
            known: detect::known_games(),
            fg: None,
            fg_recheck: None,
            probe: None,
            overlay_open: false,
            user_paused: false,
            saving: Arc::new(AtomicU32::new(0)),
            restart_at: None,
            last_error: String::new(),
            last_hdr_check: Instant::now(),
            last_apps_scan: Instant::now(),
            force_h264: false,
            s,
        }
    }

    fn run(&mut self, rx: Receiver<Cmd>) {
        // Ask once for borderless capture; harmless if already granted.
        crate::video::request_borderless();
        let fg = unsafe { GetForegroundWindow() };
        self.on_foreground(fg);
        self.evaluate();
        loop {
            let busy = self.cur.is_some()
                || self.fg_recheck.is_some()
                || self.restart_at.is_some()
                || self.video.is_some();
            let got = if busy {
                rx.recv_timeout(Duration::from_millis(500))
            } else {
                // Nothing recorded and nothing to look at again: tick() has no work, so sleep until a command
                // (a foreground change, a setting, a save) instead of waking every 2 s for nothing.
                rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
            };
            match got {
                Ok(Cmd::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(c) => self.handle(c),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.tick();
        }
        self.stop_recording();
        // Let saves in progress finish (they hold their own chunk references). A long clip on a slow disk can take
        // well over ten seconds at background I/O priority, and quitting mid-write loses the clip.
        for i in 0..1200 {
            if self.saving.load(SeqCst) == 0 {
                break;
            }
            if i == 100 {
                crate::log!("quit: waiting for a save to finish");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if self.saving.load(SeqCst) != 0 {
            crate::log!("quit: a save was still running after 2 minutes; it is lost");
        }
    }

    fn handle(&mut self, c: Cmd) {
        match c {
            Cmd::TestFail => {
                if let Some(v) = &self.video {
                    v.simulate_failure();
                }
            }
            Cmd::Foreground(h) => {
                self.on_foreground(h);
                self.evaluate();
            }
            Cmd::Save { secs, end_qpc } => self.save(secs, end_qpc),
            Cmd::Settings(ns) => self.apply_settings(*ns),
            Cmd::Overlay(open) => {
                self.overlay_open = open;
                self.update_pause();
            }
            Cmd::UserPause(p) => {
                self.user_paused = p;
                self.update_pause();
            }
            Cmd::Quit => {}
        }
    }

    fn on_foreground(&mut self, h: HWND) {
        let info = detect::window_info(h);
        // Our own overlay, the shell's task switcher etc. do not change the target.
        if let Some(i) = &info {
            if detect::is_shell(&i.exe) && self.cur.is_some() {
                self.fg = info;
                return;
            }
        }
        self.fg = info;
        self.fg_recheck = None;
    }

    /// Decides what should be recorded now.
    fn evaluate(&mut self) {
        let want: Option<Want> = match self.s.mode {
            CaptureMode::Everything => Some(self.desktop_want()),
            CaptureMode::Games => {
                let mut w = None;
                if let Some(fg) = self.fg.clone() {
                    // Still the same game: keep it.
                    if let Some(c) = &self.cur {
                        if c.pid == fg.pid && matches!(c.target, Target::Window(_)) {
                            w = Some(c.clone());
                        }
                    }
                    if w.is_none() {
                        // A finished sample for this window (one for another window is dropped).
                        let probe = self.probe.take().filter(|p| p.pid == fg.pid);
                        let gpu = match &probe {
                            Some(p) if p.started.elapsed() >= GPU_SAMPLE => Some(p.read()),
                            _ => None,
                        };
                        match detect::judge(
                            &fg,
                            &self.s.include_apps,
                            &self.s.exclude_apps,
                            &self.known,
                            gpu,
                        ) {
                            Verdict::Game => {
                                w = Some(Want {
                                    target: Target::Window(fg.hwnd),
                                    name: detect::display_name(&fg),
                                    pid: fg.pid,
                                })
                            }
                            Verdict::Maybe => {
                                self.fg_recheck = Some(Instant::now() + Duration::from_secs(3))
                            }
                            Verdict::NeedGpu => {
                                // Sample in the background and look again when it is due.
                                self.probe = probe.or_else(|| detect::GpuProbe::start(fg.pid));
                                let due = self
                                    .probe
                                    .as_ref()
                                    .map(|p| p.started + GPU_SAMPLE)
                                    .unwrap_or_else(|| Instant::now() + Duration::from_secs(3));
                                self.fg_recheck = Some(due);
                            }
                            Verdict::NotGame => {}
                        }
                    }
                }
                // A game that went to the background keeps recording while its window exists.
                if w.is_none() {
                    if let Some(c) = &self.cur {
                        if let Target::Window(h) = c.target {
                            if unsafe { IsWindow(Some(h)).as_bool() } {
                                w = Some(c.clone());
                            }
                        }
                    }
                }
                if w.is_none() && self.s.record_desktop {
                    w = Some(self.desktop_want());
                }
                w
            }
        };
        if want != self.cur {
            self.stop_recording();
            if let Some(w) = want {
                self.start_recording(w);
            }
        }
        self.update_pause();
    }

    fn desktop_want(&self) -> Want {
        let mons = crate::d3d::monitors();
        let m = mons
            .get(self.s.monitor as usize)
            .or(mons.first())
            .copied()
            .unwrap_or_default();
        Want {
            target: Target::Monitor(m),
            name: "Desktop".into(),
            pid: 0,
        }
    }

    fn video_config(&self, w: u32, h: u32) -> VideoConfig {
        let (ow, oh) = self.s.output_size(w, h);
        VideoConfig {
            fps: self.s.fps,
            out_w: ow,
            out_h: oh,
            kbps_av1: self.s.video_kbps(true, ow, oh),
            kbps_h264: self.s.video_kbps(false, ow, oh),
            quality: self.s.quality_preset(),
            prefer_av1: self.s.codec != CodecPref::H264,
            force_h264: self.s.codec == CodecPref::H264 || self.force_h264,
            vendor_pref: match self.s.encoder {
                EncoderPref::Auto => 0,
                EncoderPref::Nvidia => 1,
                EncoderPref::Amd => 2,
                EncoderPref::Intel => 3,
            },
            cursor: self.s.capture_cursor,
        }
    }

    fn start_recording(&mut self, w: Want) {
        let (sw, sh) = match crate::video::capture_size(w.target) {
            Ok(s) => s,
            Err(e) => {
                self.last_error = format!("Can't capture {}: {}", w.name, e.message());
                crate::log!("{}", self.last_error);
                return;
            }
        };
        let cfg = self.video_config(sw, sh);
        crate::log!(
            "recording {} ({}x{} -> {}x{})",
            w.name,
            sw,
            sh,
            cfg.out_w,
            cfg.out_h
        );
        match VideoPipeline::start(w.target, &cfg, self.ring.clone()) {
            Ok(v) => {
                self.video = Some(v);
                self.last_error.clear();
            }
            Err(e) => {
                self.last_error = format!("Video start failed: {}", e.message());
                crate::log!("{}", self.last_error);
                self.restart_at = Some(Instant::now() + Duration::from_secs(5));
                self.cur = Some(w);
                return;
            }
        }
        let specs = self.audio_sources(&w);
        self.audio_specs = specs.clone();
        self.audio = Some(Audio::start(
            AudioConfig {
                sources: specs,
                kbps: self.s.audio_kbps,
            },
            self.ring.clone(),
        ));
        self.last_name = w.name.clone();
        self.cur = Some(w);
        self.restart_at = None;
    }

    fn stop_recording(&mut self) {
        if let Some(mut v) = self.video.take() {
            v.stop();
        }
        self.audio = None;
        self.cur = None;
    }

    fn audio_sources(&self, w: &Want) -> Vec<SourceSpec> {
        let mut v = Vec::new();
        let desktop = self.s.all_desktop_audio || w.pid == 0;
        if desktop {
            v.push(SourceSpec {
                kind: SourceKind::System,
                name: "Desktop".into(),
                beside_desktop: false,
            });
        } else {
            v.push(SourceSpec {
                kind: SourceKind::Process(w.pid),
                name: w.name.clone(),
                beside_desktop: false,
            });
        }
        // Chosen apps get their own tracks in both modes. Next to the desktop they matter most when the app plays
        // to another device (a headset or a virtual cable), which the desktop's loopback never hears.
        for app in &self.s.extra_apps {
            // One loopback per app; the tree mode covers its child processes, so use the oldest instance.
            if let Some(&pid) = detect::pids_of(app).first() {
                if pid != w.pid {
                    v.push(SourceSpec {
                        kind: SourceKind::Process(pid),
                        name: app.trim_end_matches(".exe").to_string(),
                        beside_desktop: desktop,
                    });
                }
            }
        }
        if !self.s.mic_device.is_empty() {
            v.push(SourceSpec {
                kind: SourceKind::Mic(self.s.mic_device.clone()),
                name: "Mic".into(),
                beside_desktop: false,
            });
        }
        v
    }

    fn update_pause(&mut self) {
        let minimized = match self.cur.as_ref().map(|c| c.target) {
            Some(Target::Window(h)) => unsafe { IsIconic(h).as_bool() },
            _ => false,
        };
        let p = self.user_paused || (self.overlay_open && self.s.pause_while_overlay) || minimized;
        if let Some(v) = &self.video {
            v.set_paused(p);
        }
        if let Some(a) = &self.audio {
            a.set_paused(p);
        }
    }

    fn apply_settings(&mut self, ns: Settings) {
        crate::audio::set_mic_gain(ns.mic_gain);
        let video_changed = ns.fps != self.s.fps
            || ns.resolution != self.s.resolution
            || ns.quality != self.s.quality
            || ns.codec != self.s.codec
            || ns.encoder != self.s.encoder
            || ns.capture_cursor != self.s.capture_cursor
            || (ns.monitor != self.s.monitor
                && self.cur.as_ref().map(|c| c.pid == 0).unwrap_or(false));
        let audio_changed = ns.audio_kbps != self.s.audio_kbps
            || ns.all_desktop_audio != self.s.all_desktop_audio
            || ns.extra_apps != self.s.extra_apps
            || ns.mic_device != self.s.mic_device;
        let mode_changed = ns.mode != self.s.mode
            || ns.record_desktop != self.s.record_desktop
            || ns.include_apps != self.s.include_apps
            || ns.exclude_apps != self.s.exclude_apps;
        if ns.ram_limit_mb != self.s.ram_limit_mb {
            self.ring.set_limit(ns.ram_limit_mb);
        }
        self.s = ns;
        if video_changed {
            if let Some(w) = self.cur.clone() {
                self.stop_recording();
                self.start_recording(w);
            }
        } else if audio_changed {
            if let Some(w) = self.cur.clone() {
                let specs = self.audio_sources(&w);
                if self.audio.is_some() {
                    self.audio = None;
                    self.audio_specs = specs.clone();
                    self.audio = Some(Audio::start(
                        AudioConfig {
                            sources: specs,
                            kbps: self.s.audio_kbps,
                        },
                        self.ring.clone(),
                    ));
                }
            }
        }
        if mode_changed {
            self.evaluate();
        }
        self.update_pause();
    }

    fn tick(&mut self) {
        // A foreground window that might become a game (still loading, not fullscreen yet).
        if let Some(t) = self.fg_recheck {
            if Instant::now() >= t {
                self.fg_recheck = None;
                let fg = unsafe { GetForegroundWindow() };
                self.on_foreground(fg);
                self.evaluate();
            }
        }
        // Game window closed.
        if let Some(Want {
            target: Target::Window(h),
            ..
        }) = self.cur.as_ref()
        {
            if !unsafe { IsWindow(Some(*h)).as_bool() } {
                crate::log!("game window closed");
                self.stop_recording();
                let fg = unsafe { GetForegroundWindow() };
                self.on_foreground(fg);
                self.evaluate();
            }
        }
        // GPU reset / encoder failure: rebuild with the same settings, keep the ring.
        if let Some(v) = &self.video {
            if v.failed() {
                let why = v.shared.fail_reason.lock().unwrap().clone();
                self.last_error = "Recovering from a GPU error".into();
                crate::log!("rebuilding video after failure: {why}");
                if why.contains("encode")
                    && self
                        .video
                        .as_ref()
                        .map(|v| v.codec == Codec::Av1)
                        .unwrap_or(false)
                    && why.contains("Init")
                {
                    self.force_h264 = true;
                }
                if let Some(w) = self.cur.clone() {
                    self.stop_recording();
                    self.cur = Some(w);
                    self.restart_at = Some(Instant::now() + Duration::from_millis(500));
                }
            }
        }
        if let Some(t) = self.restart_at {
            if Instant::now() >= t {
                self.restart_at = None;
                if let Some(w) = self.cur.take() {
                    self.start_recording(w);
                    self.update_pause();
                }
            }
        }
        // Minimised game -> paused; restored -> resumed.
        self.update_pause();
        // HDR / SDR white level changes.
        if self.last_hdr_check.elapsed() > Duration::from_secs(5) {
            self.last_hdr_check = Instant::now();
            if let Some(v) = &self.video {
                v.refresh_hdr();
            }
        }
        // Chosen apps started after the game: add their audio.
        if self.last_apps_scan.elapsed() > Duration::from_secs(5) && !self.s.extra_apps.is_empty() {
            self.last_apps_scan = Instant::now();
            if let (Some(w), Some(a)) = (self.cur.clone(), &self.audio) {
                let specs = self.audio_sources(&w);
                if specs != self.audio_specs {
                    a.set_sources(specs.clone());
                    self.audio_specs = specs;
                }
            }
        }
        self.publish();
    }

    fn save(&mut self, secs: Option<f64>, end_qpc: i64) {
        let asked = secs;
        // Frames reach the buffer a little after they're captured (they're converted and encoded in small
        // batches): give the newest ones up to a quarter second, so the clip doesn't end early or on a held frame.
        if let Some(v) = &self.video {
            let frame = crate::util::qpc_freq() / v.fps.max(1) as i64;
            let t = Instant::now();
            while self.ring.last_video_pts() < end_qpc - frame
                && t.elapsed() < Duration::from_millis(250)
                && !v.failed()
            {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let ts = Instant::now();
        let Some(snap) = self.ring.snapshot(end_qpc, secs) else {
            crate::log!("save: nothing recorded yet");
            self.push_event(Event::SaveFailed("Nothing recorded yet".into()));
            return;
        };
        crate::log!(
            "save{}: {} video frames (skip {}), audio packets {:?}, snapshot {} us",
            if secs.is_none() { " (full video)" } else { "" },
            snap.video.len(),
            snap.skip_frames,
            snap.audio.iter().map(|a| a.len()).collect::<Vec<_>>(),
            ts.elapsed().as_micros()
        );
        let name = match &self.cur {
            Some(c) => c.name.clone(),
            None if !self.last_name.is_empty() => self.last_name.clone(),
            None => "Clip".into(),
        };
        let dir = self.s.save_dir.clone();
        let kbps = self.s.audio_kbps;
        let saving = self.saving.clone();
        let events = self.events.clone();
        let notify = self.notify;
        saving.fetch_add(1, SeqCst);
        let _ = std::thread::Builder::new().name("ir-save".into()).spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Threading::SetThreadPriority(
                    windows::Win32::System::Threading::GetCurrentThread(),
                    windows::Win32::System::Threading::THREAD_MODE_BACKGROUND_BEGIN,
                );
            }
            let path = crate::save::clip_path(&dir, &name);
            let t = Instant::now();
            let ev = match crate::save::write_clip(snap, &path, kbps) {
                Ok(r) => {
                    crate::log!("saved {} ({:.1} s, {} bytes) in {} ms", r.path.display(), r.secs, r.bytes, t.elapsed().as_millis());
                    if let Some(asked) = asked.filter(|a| r.secs < a - 0.5) {
                        crate::log!("save: clip is shorter than the {asked:.1} s asked for (the buffer didn't reach back that far)");
                    }
                    Event::Saved { path: r.path, secs: r.secs }
                }
                Err(e) => {
                    crate::log!("save failed: {e}");
                    Event::SaveFailed(e)
                }
            };
            events.lock().unwrap().push(ev);
            saving.fetch_sub(1, SeqCst);
            unsafe {
                let _ = PostMessageW(Some(HWND(notify as *mut _)), WM_ENGINE_EVENT, Default::default(), Default::default());
            }
        });
    }

    fn push_event(&self, e: Event) {
        self.events.lock().unwrap().push(e);
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.notify as *mut _)),
                WM_ENGINE_EVENT,
                Default::default(),
                Default::default(),
            );
        }
    }

    fn publish(&mut self) {
        let rs = self.ring.stats();
        let mut st = self.status.lock().unwrap();
        let before = (
            st.recording,
            st.paused,
            st.user_paused,
            st.target.clone(),
            st.error.clone(),
        );
        st.recording = self.video.is_some();
        st.paused = self
            .video
            .as_ref()
            .map(|v| v.shared.paused.load(Relaxed))
            .unwrap_or(false);
        st.user_paused = self.user_paused;
        st.target = self
            .cur
            .as_ref()
            .map(|c| c.name.clone())
            .unwrap_or_default();
        st.buffered_secs = rs.buffered_secs;
        st.buffered_end = rs.last_frame_end;
        st.buffered_slack = if rs.grows_while_still && st.recording && !st.paused {
            1.0
        } else {
            0.0
        };
        st.ram_used = rs.bytes_used;
        st.ram_limit = rs.limit_bytes;
        st.kbps = rs.video_kbps;
        st.error = self.last_error.clone();
        if let Some(v) = &self.video {
            st.encoder = v.encoder_name.to_string();
            st.codec = if v.codec == Codec::Av1 {
                "AV1".into()
            } else {
                "H.264".into()
            };
            st.size = (v.out_w, v.out_h);
            st.fps = v.fps;
        }
        // The tray tooltip follows these: tell the UI thread when one changes rather than having it poll.
        let changed = before.0 != st.recording
            || before.1 != st.paused
            || before.2 != st.user_paused
            || before.3 != st.target
            || before.4 != st.error;
        drop(st);
        if changed {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.notify as *mut _)),
                    WM_ENGINE_EVENT,
                    Default::default(),
                    Default::default(),
                );
            }
        }
    }
}
