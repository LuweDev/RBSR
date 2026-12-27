//! Recording engine thread: picks the target, runs video, audio, the ring and saves.

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering::*};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, IsIconic, IsWindow, IsWindowVisible, PostMessageW,
};

use crate::audio::{Audio, AudioConfig, SourceKind, SourceSpec};
use crate::config::{CaptureMode, CodecPref, EncoderPref, Settings};
use crate::detect::{self, Verdict, WindowInfo};
use crate::ring::{Codec, Ring};
use crate::video::{Target, VideoConfig, VideoPipeline};

pub enum Cmd {
    Foreground(HWND),
    Screenshot,
    DisplayChanged(bool),
    Review(i64, Sender<crate::save::Ready>, std::sync::Weak<()>),
    Trim(
        std::path::PathBuf,
        f64,
        f64,
        Option<crate::mp4::trim::Original>,
        Sender<Result<(), String>>,
        Option<Arc<crate::save::Review>>,
    ),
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
    pub saving: u32,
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
    pub ending_session: bool,
    pub tx: Sender<Cmd>,
    pub status: Arc<Mutex<Status>>,
    pub events: Arc<Mutex<Vec<Event>>>,
    saving: Arc<AtomicU32>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EngineHandle {
    pub fn send(&self, c: Cmd) {
        if self.ending_session
            && matches!(
                c,
                Cmd::Save { .. } | Cmd::Trim(..) | Cmd::Screenshot | Cmd::Review(..)
            )
        {
            return;
        }
        let _ = self.tx.send(c);
    }
    pub fn status(&self) -> Status {
        let mut st = self.status.lock().unwrap().clone();
        st.saving = self.saving.load(SeqCst);
        st
    }
    pub fn take_events(&self) -> Vec<Event> {
        std::mem::take(&mut *self.events.lock().unwrap())
    }
    /// Windows may terminate the process at logoff. Bound even device teardown
    /// and never block the message thread on a slow driver or disk indefinitely.
    pub fn end_session(&mut self) {
        self.ending_session = true;
        let _ = self.tx.send(Cmd::Quit);
        if let Some(t) = self.thread.take() {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !t.is_finished() {
                if Instant::now() >= deadline {
                    crate::log!(
                        "Windows shutdown: recorder still draining, leaving unpublished files for cleanup"
                    );
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = t.join();
        }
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
    let saving = Arc::new(AtomicU32::new(0));
    let counter = saving.clone();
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
            e.saving = counter;
            e.run(rx);
        })
        .map_err(|e| {
            status.lock().unwrap().error = format!("Recorder could not start. {e}");
            crate::log!("engine thread failed: {e}");
        })
        .ok();
    EngineHandle {
        ending_session: false,
        saving,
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
    exe: String,
    pid: u32,
}

#[derive(Default)]
struct Watch {
    observed: Option<(Instant, u64, u64)>,
    last_restart: Option<Instant>,
}
impl Watch {
    // The encoder repeats stills once per second. An idle input alone is
    // normal for WGC, so require evidence of new input for stall recovery.
    fn stalled(&mut self, now: Instant, input: u64, output: u64, paused: bool) -> bool {
        if paused {
            self.observed = None;
            return false;
        }
        let (since, first, encoded) = *self.observed.get_or_insert((now, input, output));
        if output != encoded || input < first {
            self.observed = Some((now, input, output));
        } else if input > first
            && now.duration_since(since) >= Duration::from_secs(8)
            && self
                .last_restart
                .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(60))
        {
            self.last_restart = Some(now);
            self.observed = None;
            return true;
        }
        false
    }
}

#[derive(Default)]
struct Recovery {
    last: Option<Instant>,
    failures: u32,
    av1: u32,
}
impl Recovery {
    fn retry(&mut self, now: Instant, av1_error: bool) -> Duration {
        if self
            .last
            .is_none_or(|t| now.duration_since(t) > Duration::from_secs(30))
        {
            *self = Self::default();
        }
        self.last = Some(now);
        self.failures = self.failures.saturating_add(1);
        if av1_error {
            self.av1 = self.av1.saturating_add(1);
        }
        Duration::from_millis(500 << (self.failures - 1).min(4))
    }
}

#[derive(Default)]
struct Resize(Option<((u32, u32), Instant)>);
impl Resize {
    fn ready(&mut self, now: Instant, current: (u32, u32), desired: (u32, u32)) -> bool {
        if desired == current || desired.0 < 64 || desired.1 < 64 {
            self.0 = None;
        } else if let Some((size, since)) = self.0
            && size == desired
        {
            return now.duration_since(since) >= Duration::from_millis(1500);
        } else {
            self.0 = Some((desired, now));
        }
        false
    }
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
    last_target: Option<Target>,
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
    reviewing: Arc<AtomicU32>,
    restart_at: Option<Instant>,
    display_check: Option<(Instant, bool, u64)>,
    watch: Watch,
    last_error: String,
    last_hdr_check: Instant,
    last_apps_scan: Instant,
    audio_started: Instant,
    force_h264: bool,
    recovery: Recovery,
    resize: Resize,
}

impl Engine {
    fn new(
        s: Settings,
        status: Arc<Mutex<Status>>,
        events: Arc<Mutex<Vec<Event>>>,
        notify: usize,
    ) -> Engine {
        crate::audio::set_mic_gain(s.recording_gain());
        let ring = Arc::new(Ring::new(s.ram_limit_mb));
        ring.set_history(s.history_secs);
        Engine {
            ring,
            video: None,
            audio: None,
            audio_specs: Vec::new(),
            cur: None,
            last_name: String::new(),
            last_target: None,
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
            reviewing: Arc::new(AtomicU32::new(0)),
            restart_at: None,
            display_check: None,
            watch: Default::default(),
            last_error: String::new(),
            last_hdr_check: Instant::now(),
            last_apps_scan: Instant::now(),
            audio_started: Instant::now(),
            force_h264: false,
            recovery: Recovery::default(),
            resize: Resize::default(),
            s,
        }
    }

    fn jobs(&self) -> u32 {
        self.saving.load(SeqCst) + self.reviewing.load(SeqCst)
    }

    fn run(&mut self, rx: Receiver<Cmd>) {
        // Ask once for borderless capture; harmless if already granted.
        crate::video::request_borderless();
        let fg = unsafe { GetForegroundWindow() };
        self.on_foreground(fg);
        self.evaluate();
        self.publish();
        loop {
            let got = if self.cur.is_some() || self.video.is_some() {
                rx.recv_timeout(Duration::from_millis(500))
            } else if let Some(t) = self.fg_recheck {
                // Not recording: the next look at the window in front is all there is to do.
                rx.recv_timeout(t.saturating_duration_since(Instant::now()))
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
            if self.jobs() == 0 {
                break;
            }
            if i == 100 {
                crate::log!("quit: waiting for a save to finish");
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        if self.jobs() != 0 {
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
            Cmd::Screenshot => self.screenshot(),
            Cmd::DisplayChanged(resume) => {
                if let Some(v) = &self.video {
                    let wake = resume || self.display_check.is_some_and(|(_, wake, _)| wake);
                    self.display_check = Some((
                        Instant::now() + Duration::from_secs(2),
                        wake,
                        v.shared.counters.delivered.load(Relaxed),
                    ));
                }
            }
            Cmd::Review(end, tx, owner) => {
                if owner.strong_count() == 0 {
                    return;
                }
                if self.reviewing.load(SeqCst) >= 3 {
                    let _ = tx.send(Err("Earlier Reviews are still being prepared".into()));
                    return;
                }
                if let Some(v) = &self.video
                    && !v.failed()
                {
                    self.ring.wait_for_media(
                        end,
                        v.fps,
                        self.audio.as_ref().is_some_and(|a| !a.failed()),
                    );
                }
                let Some(snap) = self.ring.snapshot(end, Some(300.)) else {
                    let _ = tx.send(Err("Nothing recorded yet".into()));
                    return;
                };
                let dir = self.s.save_dir.clone();
                let title = self.last_name.clone();
                let kbps = self.s.audio_kbps;
                self.reviewing.fetch_add(1, SeqCst);
                let guard = SaveGuard(self.reviewing.clone());
                let _ = std::thread::Builder::new()
                    .name("ir-review".into())
                    .spawn(move || {
                        let ready = crate::save::review(snap, &dir, &title, kbps, &owner);
                        drop(guard);
                        let _ = tx.send(ready);
                    });
            }
            Cmd::Trim(path, start, end, original, done, review) => {
                self.background_save("Trim", move || {
                    let _keep_alive = review;
                    let result = crate::mp4::trim::export(&path, start, end, original)
                        .map_err(|e| e.to_string());
                    let _ = done.send(result.as_ref().map(|_| ()).map_err(Clone::clone));
                    result
                })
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
                    // (A game that opened another window and hid the one being recorded is judged again.)
                    if let Some(c) = &self.cur
                        && c.pid == fg.pid
                        && let Target::Window(h) = c.target
                        && (h == fg.hwnd || unsafe { IsWindowVisible(h).as_bool() })
                    {
                        w = Some(c.clone());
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
                                    exe: fg.exe.clone(),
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
            self.force_h264 = false;
            self.recovery = Recovery::default();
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
            exe: String::new(),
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
                self.start_failed(format!("Can't capture {}: {}", w.name, e.message()));
                self.restart_at = Some(Instant::now() + Duration::from_secs(5));
                self.cur = Some(w);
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
        if self.last_target.is_some_and(|target| target != w.target) {
            self.ring.split_on_next_frame();
        }
        match VideoPipeline::start(w.target, &cfg, self.ring.clone()) {
            Ok(v) => {
                self.video = Some(v);
                self.last_error.clear();
            }
            Err(e) => {
                self.start_failed(format!("Video start failed: {}", e.message()));
                self.restart_at = Some(Instant::now() + Duration::from_secs(5));
                self.cur = Some(w);
                return;
            }
        }
        self.start_audio(&w);
        self.last_target = Some(w.target);
        self.last_name = w.name.clone();
        self.cur = Some(w);
        self.restart_at = None;
    }

    /// Starting is tried again every 5 s: only log a new reason.
    fn start_failed(&mut self, why: String) {
        if self.last_error != why {
            crate::log!("{why}");
            self.last_error = why;
        }
    }

    fn start_audio(&mut self, w: &Want) {
        // The old one first: it still hands in its last sound.
        self.audio = None;
        self.audio_specs = self.audio_sources(w);
        self.audio_started = Instant::now();
        self.audio = Some(Audio::start(
            AudioConfig {
                sources: self.audio_specs.clone(),
                kbps: self.s.audio_kbps,
            },
            self.ring.clone(),
        ));
    }

    fn stop_recording(&mut self) {
        let at = crate::util::qpc_now();
        if let Some(a) = &self.audio {
            a.set_paused(true, at);
        }
        if let Some(mut v) = self.video.take() {
            v.stop();
            self.ring.mark_stopped(at);
        }
        self.watch.observed = None;
        self.resize = Resize::default();
        self.display_check = None;
        self.audio = None;
        self.cur = None;
        self.restart_at = None;
        self.last_error.clear();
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
        let apps = &self.s.extra_apps;
        for (app, pid) in apps.iter().zip(detect::audio_app_pids(apps)) {
            if let Some(pid) = pid
                && pid != w.pid
            {
                v.push(SourceSpec {
                    kind: SourceKind::Process(pid),
                    name: app_name(app).to_string(),
                    beside_desktop: desktop,
                });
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
        let now = crate::util::qpc_now();
        self.ring.mark_pause(p, now);
        if let Some(v) = &self.video {
            v.set_paused(p);
        }
        if let Some(a) = &self.audio {
            a.set_paused(p, now);
        }
    }

    fn apply_settings(&mut self, ns: Settings) {
        crate::audio::set_mic_gain(ns.recording_gain());
        let video_changed = ns.fps != self.s.fps
            || ns.resolution != self.s.resolution
            || ns.quality != self.s.quality
            || ns.codec != self.s.codec
            || ns.encoder != self.s.encoder
            || ns.capture_cursor != self.s.capture_cursor
            || (ns.monitor != self.s.monitor
                && self.cur.as_ref().map(|c| c.pid == 0).unwrap_or(false));
        let kbps_changed = ns.audio_kbps != self.s.audio_kbps;
        let audio_changed = kbps_changed
            || ns.all_desktop_audio != self.s.all_desktop_audio
            || ns.extra_apps != self.s.extra_apps
            || ns.mic_device != self.s.mic_device;
        let mode_changed = ns.mode != self.s.mode
            || ns.record_desktop != self.s.record_desktop
            || ns.include_apps != self.s.include_apps
            || ns.exclude_apps != self.s.exclude_apps;
        if ns.history_secs != self.s.history_secs {
            self.ring.set_history(ns.history_secs);
        }
        if ns.ram_limit_mb != self.s.ram_limit_mb {
            self.ring.set_limit(ns.ram_limit_mb);
        }
        let excluded = self.cur.as_ref().is_some_and(|w| {
            w.pid != 0
                && ns
                    .exclude_apps
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(&w.exe))
        });
        self.s = ns;
        if video_changed {
            self.recovery = Recovery::default();
            self.force_h264 = false;
        }
        if excluded
            || (mode_changed
                && self.s.mode == CaptureMode::Everything
                && self.cur.as_ref().is_some_and(|w| w.pid != 0))
        {
            self.stop_recording();
        } else if video_changed {
            if let Some(w) = self.cur.clone() {
                self.stop_recording();
                self.start_recording(if w.pid == 0 { self.desktop_want() } else { w });
            }
        } else if audio_changed {
            if let (Some(w), Some(a)) = (self.cur.clone(), &self.audio) {
                if kbps_changed {
                    self.start_audio(&w);
                } else {
                    // Sources that stay carry on without a break.
                    self.audio_specs = self.audio_sources(&w);
                    a.set_sources(self.audio_specs.clone());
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
        // Reuse the engine tick. No extra timers, game hooks or process inspection.
        if let (Some(v), Some(w)) = (&self.video, &self.cur) {
            let now = Instant::now();
            let input = v.shared.counters.delivered.load(Relaxed);
            let stalled = self.watch.stalled(
                now,
                input,
                v.shared
                    .counters
                    .encoded
                    .load(Relaxed)
                    .wrapping_add(v.shared.counters.repeated.load(Relaxed)),
                v.shared.paused.load(Relaxed),
            );
            let display = if let Some((due, wake, before)) = self.display_check
                && now >= due
            {
                self.display_check = None;
                v.refresh_hdr();
                wake || (w.pid == 0 && (before == input || self.desktop_want().target != w.target))
            } else {
                false
            };
            let packed = v.shared.source_size.load(Relaxed);
            let source = ((packed >> 32) as u32, packed as u32);
            let current = (v.out_w, v.out_h);
            let desired = if v.shared.paused.load(Relaxed) {
                current
            } else {
                self.s.output_size(source.0, source.1)
            };
            // Confirm WGC agrees before rebuilding. A transient frame or a
            // minimised window must not throw away compatible replay history.
            let resized = self.resize.ready(now, current, desired)
                && crate::video::capture_size(w.target)
                    .is_ok_and(|s| self.s.output_size(s.0, s.1) == desired);
            if !v.failed() && (stalled || display || resized) {
                crate::log!(
                    "refreshing capture: stalled={stalled}, display={display}, resized={resized}"
                );
                let w = w.clone();
                self.stop_recording();
                self.cur = Some(w);
                self.restart_at = Some(now);
            }
        }
        // GPU reset / encoder failure: rebuild with the same settings, keep the ring.
        if let Some(v) = &self.video {
            if v.failed() {
                let (kind, why) = v.shared.fail_reason.lock().unwrap().clone();
                let av1_error = kind == crate::video::Failure::Encoder && v.codec == Codec::Av1;
                let delay = self.recovery.retry(Instant::now(), av1_error);
                if av1_error && self.recovery.av1 >= 2 {
                    self.force_h264 = true;
                    crate::log!("repeated AV1 failures, switching to H.264 for this session");
                }
                crate::log!("rebuilding video in {delay:?} after failure: {why}");
                if let Some(w) = self.cur.clone() {
                    self.stop_recording();
                    self.last_error = "Recovering from a GPU error".into();
                    self.cur = Some(w);
                    self.restart_at = Some(Instant::now() + delay);
                }
            }
        }
        if let Some(t) = self.restart_at {
            if Instant::now() >= t {
                self.restart_at = None;
                if let Some(w) = self.cur.take() {
                    self.start_recording(if w.pid == 0 { self.desktop_want() } else { w });
                    self.update_pause();
                }
            }
        }
        // The audio thread or its encoders gave up: start them again, leaving the video alone.
        if self.audio.as_ref().is_some_and(Audio::failed)
            && self.audio_started.elapsed() > Duration::from_secs(30)
            && let Some(w) = self.cur.clone()
        {
            crate::log!("audio stopped working, starting it again");
            self.start_audio(&w);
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
            if let (Some(w), Some(a)) = (&self.cur, &self.audio) {
                let specs = self.audio_sources(w);
                if specs != self.audio_specs {
                    a.set_sources(specs.clone());
                    self.audio_specs = specs;
                }
            }
        }
        self.publish();
    }

    fn screenshot(&mut self) {
        let Some(c) = &self.cur else {
            self.push_event(Event::SaveFailed("No active capture target".into()));
            return;
        };
        let (target, name, dir, cursor) = (
            c.target,
            c.name.clone(),
            self.s.save_dir.clone(),
            self.s.capture_cursor,
        );
        self.background_save("Screenshot", move || {
            crate::screenshot::save(target, cursor, &dir, &name)
        });
    }

    fn background_save(
        &mut self,
        label: &'static str,
        work: impl FnOnce() -> Result<std::path::PathBuf, String> + Send + 'static,
    ) {
        if self.saving.load(SeqCst) >= 3 {
            self.push_event(Event::SaveFailed("Too many saves in progress".into()));
            return;
        }
        let events = self.events.clone();
        let notify = self.notify;
        self.saving.fetch_add(1, SeqCst);
        let guard = SaveGuard(self.saving.clone());
        if let Err(e) = std::thread::Builder::new()
            .name(format!("ir-{label}"))
            .spawn(move || {
                let result = work();
                events.lock().unwrap().push(match result {
                    Ok(path) => Event::Saved { path, secs: 0. },
                    Err(e) => Event::SaveFailed(format!("{label}: {e}")),
                });
                drop(guard);
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(notify as *mut _)),
                        WM_ENGINE_EVENT,
                        Default::default(),
                        Default::default(),
                    );
                }
            })
        {
            self.push_event(Event::SaveFailed(e.to_string()));
        }
    }

    fn save(&mut self, secs: Option<f64>, end_qpc: i64) {
        if self.saving.load(SeqCst) >= 3 {
            self.push_event(Event::SaveFailed(
                "Three clips are still saving. Try again shortly.".into(),
            ));
            return;
        }
        let asked = secs;
        // Frames reach the buffer a little after they're captured (they're converted and encoded in small
        // batches): give the newest ones up to a quarter second, so the clip doesn't end early or on a held frame.
        if let Some(v) = &self.video
            && !v.failed()
        {
            self.ring.wait_for_media(
                end_qpc,
                v.fps,
                self.audio.as_ref().is_some_and(|a| !a.failed()),
            );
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
        let guard = SaveGuard(saving);
        unsafe {
            let _ = PostMessageW(
                Some(HWND(notify as *mut _)),
                WM_ENGINE_EVENT,
                Default::default(),
                Default::default(),
            );
        }
        if let Err(e) = std::thread::Builder::new().name("ir-save".into()).spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Threading::SetThreadPriority(
                    windows::Win32::System::Threading::GetCurrentThread(),
                    // Keep CPU priority below capture without starving disk writes
                    // behind game asset streaming and Library thumbnail reads.
                    windows::Win32::System::Threading::THREAD_PRIORITY_BELOW_NORMAL,
                );
            }
            let t = Instant::now();
            let ev = match crate::save::write_clip(snap, &dir, &name, kbps) {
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
            drop(guard);
            unsafe {
                let _ = PostMessageW(Some(HWND(notify as *mut _)), WM_ENGINE_EVENT, Default::default(), Default::default());
            }
        }) {
            self.push_event(Event::SaveFailed(format!("Could not start save. {e}")));
        }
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
        st.buffered_slack = if st.recording && !st.paused {
            rs.still_slack
        } else {
            0.0
        };
        st.ram_used = rs.bytes_used;
        st.ram_limit = rs.limit_bytes;
        st.kbps = rs.video_kbps;
        st.error = if self.audio.as_ref().is_some_and(Audio::failed) {
            "Audio capture stopped. Trying again shortly.".into()
        } else {
            self.last_error.clone()
        };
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
        if self.video.is_none() {
            st.encoder.clear();
            st.codec.clear();
            st.fps = 0;
            st.size = (0, 0);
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

/// "Discord.exe" (in any case) to "Discord", as the audio thread names apps by their file stem.
fn app_name(exe: &str) -> &str {
    match exe
        .len()
        .checked_sub(4)
        .and_then(|n| exe.split_at_checked(n))
    {
        Some((stem, ext)) if ext.eq_ignore_ascii_case(".exe") => stem,
        _ => exe,
    }
}

#[test]
fn app_names_drop_the_extension_in_any_case() {
    assert_eq!(app_name("Discord.exe"), "Discord");
    assert_eq!(app_name("GAME.EXE"), "GAME");
    assert_eq!(app_name("exe"), "exe");
    assert_eq!(app_name("日本"), "日本");
}

// Capturing this guard in the closure also rolls back the count if spawning fails.
struct SaveGuard(Arc<AtomicU32>);
impl Drop for SaveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, SeqCst);
    }
}

#[test]
fn dropping_unstarted_save_releases_counter() {
    let count = Arc::new(AtomicU32::new(1));
    let guard = SaveGuard(count.clone());
    let work = move || drop(guard);
    drop(work);
    assert_eq!(count.load(SeqCst), 0);
}

#[test]
fn watchdog_ignores_pauses_stills_and_limits_restarts() {
    let mut w = Watch::default();
    let start = Instant::now();
    let mut tick = |s, i, o, p| w.stalled(start + Duration::from_secs(s), i, o, p);
    assert!(!tick(0, 0, 0, false));
    assert!(!tick(12, 0, 0, false));
    assert!(!tick(13, 1, 1, false));
    assert!(!tick(24, 22, 1, true));
    assert!(!tick(25, 23, 1, false));
    assert!(tick(34, 90, 1, false));
    assert!(!tick(35, 0, 0, false));
    assert!(!tick(46, 45, 0, false));
    assert!(!tick(96, 90, 50, false));
}

#[test]
fn resize_waits_for_stable_output() {
    let now = Instant::now();
    let mut resize = Resize::default();
    let small = (1280, 720);
    let big = (2560, 1440);
    assert!(!resize.ready(now, small, big));
    assert!(!resize.ready(now + Duration::from_secs(1), small, (1600, 900)));
    assert!(!resize.ready(now + Duration::from_secs(2), small, big));
    assert!(resize.ready(now + Duration::from_secs(4), small, big));
    assert!(!resize.ready(now + Duration::from_secs(5), big, big));
    assert!(!resize.ready(now + Duration::from_secs(6), big, (2, 2)));
}

#[test]
fn repeated_encoder_failures_back_off_and_expire() {
    let now = Instant::now();
    let mut r = Recovery::default();
    assert_eq!(r.retry(now, true), Duration::from_millis(500));
    r.retry(now, false);
    assert_eq!(r.av1, 1);
    r.retry(now, true);
    assert_eq!(r.av1, 2);
    for _ in 0..10 {
        r.retry(now, false);
    }
    assert_eq!(r.retry(now, false), Duration::from_secs(8));
    assert_eq!(
        r.retry(now + Duration::from_secs(31), false),
        Duration::from_millis(500)
    );
    assert_eq!(r.av1, 0);
}
