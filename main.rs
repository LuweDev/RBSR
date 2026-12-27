#![windows_subsystem = "windows"]
// SPDX-License-Identifier: GPL-3.0-or-later

#[macro_use]
mod util;
mod audio;
mod config;
mod convert;
mod d3d;
mod detect;
mod encoder;
mod engine;
mod feedback;
mod ffi;
mod library;
mod mp4;
mod overlay;
mod pad;
#[cfg(test)]
mod perf;
mod player;
mod preview;
#[cfg(test)]
mod regression;
mod ring;
mod save;
mod screenshot;
mod selftest;
mod updater;
mod video;

use std::cell::RefCell;
use std::time::Instant;

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::Com::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Recovery::RegisterApplicationRestart;
use windows::Win32::System::Registry::*;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateMutexW, CreateWaitableTimerExW, INFINITE,
    SetWaitableTimer, TIMER_ALL_ACCESS, WaitForSingleObject,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

use config::Settings;
use engine::{Cmd, EngineHandle, Event, WM_ENGINE_EVENT};
use overlay::{Action, Overlay};
use util::{WStr, qpc_now};

const WM_APP_TRAY: u32 = WM_APP + 1;
const WM_APP_SHOW: u32 = WM_APP + 2;
pub const WM_APP_PAD: u32 = WM_APP + 3;
pub const WM_APP_PADCMD: u32 = WM_APP + 4;
pub const WM_APP_PADCONN: u32 = WM_APP + 6;
const MAIN_CLASS: PCWSTR = w!("InstantReplayMain");
const HK_SAVE: i32 = 1;
const HK_OVERLAY: i32 = 2;
const HK_SCREENSHOT: i32 = 3;

const ID_OPEN: u32 = 1;
const ID_SAVE: u32 = 2;
const ID_PAUSE: u32 = 3;
const ID_FOLDER: u32 = 4;
const ID_QUIT: u32 = 5;
const ID_DIAGNOSTICS: u32 = 6;
const WM_STORAGE: u32 = WM_APP + 12;
pub const WM_UPDATED: u32 = WM_APP + 13;
const WM_SETTINGS_FAILED: u32 = WM_APP + 14;
const WM_MICS: u32 = WM_APP + 15;
const NIN_KEYSELECT_U32: u32 = NIN_SELECT | 1; // NIN_KEYSELECT (not exported as a constant here)

struct App {
    hwnd: HWND,
    settings: Settings,
    settings_writable: bool,
    writer: config::Writer,
    write_errors: std::sync::mpsc::Receiver<String>,
    rejected_keys: [Option<config::Hotkey>; 3],
    engine: EngineHandle,
    overlay: Option<Overlay>,
    /// QPC when the overlay opened: an overlay save ends here.
    opened_qpc: i64,
    pad: pad::PadThread,
    tip: String,
    taskbar_created: u32,
    keys: [Option<(i32, config::Hotkey)>; 3],
    storage: Option<std::sync::mpsc::Receiver<String>>,
    mics: Vec<audio::Endpoint>,
    mics_rx: Option<std::sync::mpsc::Receiver<Vec<audio::Endpoint>>>,
    warning: String,
    pending_warning: bool,
    restart: bool,
}

thread_local! {
    // A nested Windows message loop can dispatch save completion while App
    // is borrowed. Drain on the outer loop before it can sleep again.
    static ENGINE_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static ENGINE_TX: RefCell<Option<std::sync::mpsc::Sender<Cmd>>> = const { RefCell::new(None) };
}

fn with_app<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.as_mut().map(f)))
}

static INSTANCE: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Lets a freshly installed update start while this copy exits.
pub fn release_instance_lock() {
    let h = INSTANCE.swap(0, std::sync::atomic::Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = windows::Win32::System::Threading::ReleaseMutex(HANDLE(h as *mut _));
            let _ = CloseHandle(HANDLE(h as *mut _));
        }
    }
}

/// What a second launch does: shows the running copy, or takes over from one that is on its way out.
/// Returns true if this process should run.
unsafe fn take_over(mutex: &Result<HANDLE>, tray_only: bool) -> bool {
    unsafe {
        let Ok(m) = *mutex else {
            // The running copy is elevated and this one is not.
            show_running(tray_only);
            return false;
        };
        // No window: the running copy is starting, or finishing its last saves after Quit (up to two minutes).
        for _ in 0..520 {
            if show_running(tray_only) {
                return false;
            }
            if matches!(WaitForSingleObject(m, 250), WAIT_OBJECT_0 | WAIT_ABANDONED) {
                return true;
            }
        }
        false
    }
}

/// False if there is no window to show.
unsafe fn show_running(tray_only: bool) -> bool {
    unsafe {
        let Ok(h) = FindWindowW(MAIN_CLASS, None) else {
            return false;
        };
        // At sign-in Windows can start the app twice: from the Run key and by restarting what was open before.
        if !tray_only {
            let _ = PostMessageW(Some(h), WM_APP_SHOW, WPARAM(0), LPARAM(0));
        }
        true
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let tray_only = args.iter().any(|a| a == "--tray");
    // Command line tools log to their own file: the running app's log must survive them.
    if args.iter().any(|a| {
        a == "--verify"
            || a == "--check-update"
            || a == "--selftest"
            || a == "--seektest"
            || a == "--playloop"
    }) {
        util::init_log("instant-replay-tools");
        log!(
            "Instant Replay {} {:?}",
            env!("CARGO_PKG_VERSION"),
            &args[1..]
        );
    }
    if let Some(i) = args.iter().position(|a| a == "--verify") {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let ok = args
            .get(i + 1)
            .map(|p| selftest::verify(std::path::Path::new(p)))
            .unwrap_or(false);
        std::process::exit(if ok { 0 } else { 1 });
    }
    if let Some(i) = args.iter().position(|a| a == "--playloop") {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let n = args.get(i + 2).and_then(|s| s.parse().ok()).unwrap_or(20);
        let ok = args
            .get(i + 1)
            .map(|p| player::play_loop(std::path::Path::new(p), n))
            .unwrap_or(false);
        std::process::exit(if ok { 0 } else { 1 });
    }
    if let Some(i) = args.iter().position(|a| a == "--seektest") {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let ok = args
            .get(i + 1)
            .map(|p| player::seek_test(std::path::Path::new(p)))
            .unwrap_or(false);
        std::process::exit(if ok { 0 } else { 1 });
    }
    if let Some(i) = args.iter().position(|a| a == "--check-update") {
        std::process::exit(if updater::cli_check(args.get(i + 1).map(|s| s.as_str())) {
            0
        } else {
            1
        });
    }
    if let Some(i) = args.iter().position(|a| a == "--selftest") {
        let secs = args.get(i + 1).and_then(|s| s.parse().ok()).unwrap_or(12);
        let dir = args.get(i + 2).cloned().unwrap_or_else(|| {
            util::data_dir()
                .join("selftest")
                .to_string_lossy()
                .to_string()
        });
        let ok = selftest::run(secs, &dir, args.get(i + 3..).unwrap_or(&[]));
        std::process::exit(if ok { 0 } else { 1 });
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let mutex = CreateMutexW(None, true, w!("Local\\InstantReplay.SingleInstance"));
        let running = match &mutex {
            Ok(_) => GetLastError() == ERROR_ALREADY_EXISTS,
            Err(e) => e.code() == ERROR_ACCESS_DENIED.to_hresult(),
        };
        if running && !take_over(&mutex, tray_only) {
            return;
        }
        if let Ok(m) = &mutex {
            INSTANCE.store(m.0 as isize, std::sync::atomic::Ordering::Relaxed);
        }
        // Only the copy that runs starts a log (a second launch used to wipe the running copy's log).
        util::init_log("instant-replay");
        log!(
            "Instant Replay {} starting, {}",
            env!("CARGO_PKG_VERSION"),
            save::local_stamp()
        );
        let first_run = !util::data_dir().join("settings.json").exists();
        let (settings, settings_writable) = Settings::load_checked();
        updater::cleanup();
        if !util::test_mode() {
            let _ = RegisterApplicationRestart(w!("--tray"), Default::default());
        }

        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(main_proc),
            hInstance: hinst.into(),
            lpszClassName: MAIN_CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            MAIN_CLASS,
            w!("RBSR - Rolling Buffer Screen Recorder"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            log!("cannot create main window");
            return;
        };
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        // Run as administrator, Windows would drop these from Explorer and from a normal second launch.
        for msg in [taskbar_created, WM_APP_SHOW] {
            let _ = ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, None);
        }

        let engine = engine::start(settings.clone(), hwnd);
        ENGINE_TX.with(|t| *t.borrow_mut() = Some(engine.tx.clone()));
        let pad = pad::PadThread::start(hwnd, &settings);
        let (error_tx, write_errors) = std::sync::mpsc::channel();
        let raw = hwnd.0 as usize;
        let writer = Settings::writer(move |e| {
            let _ = error_tx.send(e);
            post(raw, WM_SETTINGS_FAILED);
        });
        let app = App {
            hwnd,
            writer,
            write_errors,
            mics: Vec::new(),
            mics_rx: None,
            settings,
            engine,
            overlay: None,
            opened_qpc: 0,
            pad,
            tip: String::new(),
            taskbar_created,
            keys: [None; 3],
            rejected_keys: [None; 3],
            settings_writable,
            storage: None,
            warning: String::new(),
            pending_warning: false,
            restart: false,
        };
        APP.with(|a| *a.borrow_mut() = Some(app));

        with_app(|a| {
            a.add_tray();
            a.update_tip();
            a.register_hotkeys();
            if settings_writable {
                a.apply_startup();
            } else {
                a.warn("Settings unavailable. Changes are temporary until you restart RBSR.");
            }
            if first_run {
                a.persist();
            }
            a.check_storage(true);
            a.list_mics();
            updater::set_window(hwnd);
            if settings_writable
                && a.settings.auto_update != config::UpdateMode::Manual
                && !util::test_mode()
            {
                updater::check_at_start(a.settings.auto_update == config::UpdateMode::Install);
            }
        });
        let foreground = SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        if foreground.is_invalid() {
            log!("cannot watch the foreground window: games will not be detected");
        }
        with_app(|a| a.engine.send(Cmd::Foreground(GetForegroundWindow())));
        if first_run {
            with_app(|a| {
                if !a.warning.is_empty() {
                    return;
                }
                let hk = a.settings.hotkey_overlay.label();
                a.balloon(
                    "RBSR is running",
                    &format!("Press {hk} or hold Share on your controller."),
                );
            });
        }
        if !tray_only {
            with_app(|a| a.open_overlay());
        }

        run_loop();

        let app = APP.with(|a| a.borrow_mut().take());
        if let Some(mut app) = app {
            app.overlay = None;
            app.remove_tray();
            // The last saves can take a while. Without the window the shortcuts are free again at once (a
            // restarted copy registers the same ones), and a new launch knows to wait for this one.
            let _ = DestroyWindow(hwnd);
            app.writer.finish();
            app.pad.stop();
            app.engine.shutdown();
            if app.restart {
                release_instance_lock();
                if let Err(e) = std::env::current_exe()
                    .and_then(|exe| std::process::Command::new(exe).arg("--tray").spawn())
                {
                    log!("Update installed but restart failed: {e}");
                    let _ = MessageBoxW(
                        None,
                        w!("Update installed. Please reopen RBSR."),
                        w!("RBSR"),
                        MB_OK | MB_ICONWARNING,
                    );
                }
            }
        }
        log!("exit");
    }
}

/// Posts a bare message to the main window from another thread.
fn post(hwnd: usize, msg: u32) {
    unsafe {
        let _ = PostMessageW(Some(HWND(hwnd as *mut _)), msg, WPARAM(0), LPARAM(0));
    }
}

fn run_loop() {
    unsafe {
        // Plain timeouts are rounded to Windows' 15.6 ms ticks, which is up to a frame late, and the last
        // fraction of a millisecond before a frame was spent spinning.
        let timer = CreateWaitableTimerExW(
            None,
            None,
            CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
            TIMER_ALL_ACCESS.0,
        )
        .ok();
        let mut msg = MSG::default();
        loop {
            while ENGINE_PENDING.replace(false) {
                with_app(|a| {
                    a.on_engine_events();
                    a.update_tip();
                });
            }
            let wait = with_app(|a| a.overlay.as_ref().and_then(|o| o.deadline()))
                .flatten()
                .map(|d| d.saturating_duration_since(Instant::now()));
            // Negative: relative, in 100 ns units.
            let armed = timer.filter(|&t| {
                wait.is_some_and(|w| {
                    let due = -(w.as_nanos().div_ceil(100) as i64);
                    due < 0 && SetWaitableTimer(t, &due, 0, None, None, false).is_ok()
                })
            });
            let timeout = match wait {
                Some(w) if armed.is_none() => w.as_micros().div_ceil(1000) as u32,
                _ => INFINITE,
            };
            if timeout > 0 {
                let handles = armed.map(|t| [t]);
                MsgWaitForMultipleObjectsEx(
                    handles.as_ref().map(|h| h.as_slice()),
                    timeout,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                );
            }
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            tick();
        }
    }
}

/// Draws the overlay when due and carries out what it asked for.
fn tick() {
    let actions = with_app(|a| {
        let due = a
            .overlay
            .as_ref()
            .and_then(|o| o.deadline())
            .map(|d| d <= Instant::now())
            .unwrap_or(false);
        if !due {
            return Vec::new();
        }
        let st = a.engine.status();
        let Some(o) = a.overlay.as_mut() else {
            return Vec::new();
        };
        let mut actions = o.frame(Some(st));
        if actions.is_empty() && o.ui.take_auto_review() {
            actions.push(Action::Review);
        }
        actions
    })
    .unwrap_or_default();
    for act in actions {
        handle_action(act);
    }
}

fn handle_action(act: Action) {
    match act {
        Action::ChooseFolder => {
            // Modal dialog: run it without holding the app borrow (it pumps messages).
            let (owner, cur) = with_app(|a| {
                (
                    a.overlay.as_ref().map(|o| o.hwnd).unwrap_or(a.hwnd),
                    a.settings.save_dir.clone(),
                )
            })
            .unwrap_or_default();
            let picked = overlay::with_hooks_passive(|| pick_folder(owner, &cur));
            if let Some(p) = picked {
                with_app(|a| {
                    if let Some(o) = &mut a.overlay {
                        o.ui.settings.save_dir = p.clone();
                    }
                    a.settings.save_dir = p;
                    a.check_storage(false);
                    a.apply_settings();
                });
            }
        }
        other => {
            with_app(|a| a.overlay_action(other));
        }
    }
}

impl App {
    fn overlay_action(&mut self, act: Action) {
        match act {
            Action::Close => self.close_overlay(),
            Action::Trim(p, start, end, original, done) => self
                .engine
                .send(Cmd::Trim(p, start, end, original, done, None)),
            Action::Review => self.review(),
            Action::SaveReview(file, start, end, done) => self.engine.send(Cmd::Trim(
                file.0.path.clone(),
                start,
                end,
                None,
                done,
                Some(file),
            )),
            Action::Screenshot => {
                self.close_overlay();
                self.engine.send(Cmd::Screenshot);
            }
            Action::Save(secs) => {
                let end_qpc = if self.settings.pause_while_overlay {
                    self.opened_qpc
                } else {
                    qpc_now()
                };
                self.engine.send(Cmd::Save {
                    secs: Some(secs),
                    end_qpc,
                });
                let d = secs.round() as u32;
                if d != self.settings.last_duration_secs {
                    self.settings.last_duration_secs = d;
                    self.persist();
                }
                self.close_overlay();
            }
            Action::QuickSave => {
                self.quick_save();
                self.close_overlay();
            }
            Action::SaveFull => {
                // Everything in the buffer, ending where a timed save would. Not remembered as the last length:
                // it isn't one, and the overlay should still open on the length used before.
                let end_qpc = if self.settings.pause_while_overlay {
                    self.opened_qpc
                } else {
                    qpc_now()
                };
                self.engine.send(Cmd::Save {
                    secs: None,
                    end_qpc,
                });
                self.close_overlay();
            }
            Action::Favourites => {
                if let Some(o) = &mut self.overlay {
                    self.settings
                        .favourites
                        .clone_from(&o.ui.settings.favourites);
                    o.wake();
                    self.persist();
                }
            }
            Action::ApplySettings => {
                if let Some(o) = &self.overlay {
                    let mut s = o.ui.settings.clone();
                    s.last_duration_secs = self.settings.last_duration_secs;
                    let startup_changed = self.settings.start_with_windows != s.start_with_windows;
                    if !self.settings.pause_while_overlay && s.pause_while_overlay {
                        self.opened_qpc = qpc_now();
                        if let Some(o) = &mut self.overlay {
                            o.ui.open_buffered = o.ui.status.buffered_now();
                        }
                    }
                    self.settings = s;
                    if startup_changed && self.settings_writable {
                        self.apply_startup();
                    }
                }
                self.apply_settings();
            }
            Action::PauseRecording(p) => self.engine.send(Cmd::UserPause(p)),
            _ => {}
        }
    }

    fn apply_settings(&mut self) {
        self.settings.sanitize();
        self.register_hotkeys();
        self.persist();
        self.engine
            .send(Cmd::Settings(Box::new(self.settings.clone())));
        self.pad.configure(&self.settings);
        if let Some(o) = &mut self.overlay {
            o.ui.settings = self.settings.clone();
            // Show it (a newly picked folder, say) now rather than at the next input.
            o.wake();
        }
    }

    fn review(&mut self) {
        if let Some(o) = &mut self.overlay {
            let (tx, rx) = std::sync::mpsc::channel();
            let owner = std::sync::Arc::new(());
            self.engine.send(Cmd::Review(
                o.ui.review_cutoff(self.opened_qpc, qpc_now()),
                tx,
                std::sync::Arc::downgrade(&owner),
            ));
            o.ui.preparing = Some((rx, owner));
            o.wake();
        }
    }

    fn open_overlay(&mut self) {
        if self.overlay.is_some() {
            return;
        }
        self.opened_qpc = qpc_now();
        // Games mode: open where the game is (the window in front). Everything mode: on the recorded monitor.
        let front = unsafe { MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTONEAREST) };
        let mon = match self.settings.mode {
            config::CaptureMode::Everything => crate::d3d::monitors()
                .get(self.settings.monitor as usize)
                .copied()
                .unwrap_or(front),
            config::CaptureMode::Games => front,
        };
        self.engine.send(Cmd::Overlay(true));
        match Overlay::open(
            mon,
            &self.settings,
            self.engine.status(),
            self.pad.connected(),
        ) {
            Ok(mut o) => {
                o.ui.mics.clone_from(&self.mics);
                if self.pending_warning {
                    o.ui.notice(&self.warning);
                    self.pending_warning = false;
                }
                let auto_review = o.ui.take_auto_review();
                self.overlay = Some(o);
                self.pad.set_overlay_open(true);
                self.list_mics();
                if auto_review {
                    self.review();
                }
            }
            Err(e) => {
                self.warn(&format!("Could not open overlay. {e}"));
                self.engine.send(Cmd::Overlay(false));
            }
        }
    }

    fn close_overlay(&mut self) {
        if self.overlay.take().is_some() {
            self.pad.set_overlay_open(false);
            self.engine.send(Cmd::Overlay(false));
        }
    }

    fn toggle_overlay(&mut self) {
        if self.overlay.is_some() {
            self.close_overlay()
        } else {
            self.open_overlay()
        }
    }

    fn quick_save(&mut self) {
        let secs = self.settings.quick_length() as f64;
        self.engine.send(Cmd::Save {
            secs: Some(secs),
            end_qpc: if self.overlay.is_some() && self.settings.pause_while_overlay {
                self.opened_qpc
            } else {
                qpc_now()
            },
        });
    }

    fn warn(&mut self, message: &str) {
        log!("{}", message);
        self.warning = message.into();
        self.pending_warning = self.overlay.is_none();
        if let Some(o) = &mut self.overlay {
            o.ui.notice(message);
            o.wake();
        } else {
            self.balloon("RBSR", message);
        }
    }

    fn persist(&mut self) {
        if !self.settings_writable {
            return;
        }
        if let Err(e) = self.writer.save(&self.settings) {
            self.warn(&format!("Settings could not be saved. {e}"));
        }
    }

    /// Asking Windows for the microphones takes a while, so the overlay opens with the last list and this
    /// updates it.
    fn list_mics(&mut self) {
        let hwnd = self.hwnd.0 as usize;
        let (tx, rx) = std::sync::mpsc::channel();
        self.mics_rx = Some(rx);
        let _ = std::thread::Builder::new()
            .name("ir-mics".into())
            .spawn(move || unsafe {
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_err() {
                    return;
                }
                let _ = tx.send(audio::list_mics());
                post(hwnd, WM_MICS);
                CoUninitialize();
            });
    }

    fn mics_listed(&mut self) {
        let Some(mics) = self.mics_rx.as_ref().and_then(|rx| rx.try_recv().ok()) else {
            return;
        };
        self.mics_rx = None;
        let same = |(a, b): (&audio::Endpoint, &audio::Endpoint)| a.id == b.id && a.name == b.name;
        if mics.len() == self.mics.len() && mics.iter().zip(&self.mics).all(same) {
            return;
        }
        self.mics = mics;
        if let Some(o) = &mut self.overlay {
            o.ui.mics.clone_from(&self.mics);
            o.wake();
        }
    }

    fn check_storage(&mut self, cleanup: bool) {
        let started = std::time::SystemTime::now();
        let dir = self.settings.save_dir.clone();
        let limit = self.settings.ram_limit_mb as u64 * 1024 * 1024;
        let hwnd = self.hwnd.0 as usize;
        let (tx, rx) = std::sync::mpsc::channel();
        self.storage = Some(rx);
        let _ = std::thread::Builder::new()
            .name("ir-storage".into())
            .spawn(move || {
                use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
                let mut free = 0u64;
                let msg = if std::fs::create_dir_all(&dir).is_err()
                    || unsafe {
                        GetDiskFreeSpaceExW(&HSTRING::from(&dir), Some(&mut free), None, None)
                    }
                    .is_err()
                {
                    Some(
                        "Library folder unavailable. Check the drive or choose another folder."
                            .into(),
                    )
                } else if free < limit {
                    Some(format!(
                        "Only {} free. A full buffer may not fit.",
                        util::fmt_bytes(free)
                    ))
                } else {
                    None
                };
                if let Some(m) = msg {
                    if tx.send(m).is_ok() {
                        post(hwnd, WM_STORAGE);
                    }
                }
                if cleanup {
                    save::clean_parts(&dir, started);
                }
            });
    }

    fn register_hotkeys(&mut self) {
        for (i, key) in self.settings.hotkeys().into_iter().enumerate() {
            // Taken by another app earlier: it may be free by now, but one warning is enough.
            let warned = self.rejected_keys[i].take() == Some(key);
            let prev = self.keys[i];
            if prev.is_some_and(|(_, old)| old == key) {
                continue;
            }
            // Alternate IDs so a conflict cannot remove an existing working shortcut.
            let base = [HK_SAVE, HK_OVERLAY, HK_SCREENSHOT][i];
            let id = if prev.is_some_and(|(id, _)| id == base) {
                base + self.keys.len() as i32
            } else {
                base
            };
            if key.vk != 0
                && unsafe {
                    RegisterHotKey(
                        Some(self.hwnd),
                        id,
                        HOT_KEY_MODIFIERS(key.mods) | MOD_NOREPEAT,
                        key.vk,
                    )
                }
                .is_err()
            {
                if let Some((_, old)) = prev {
                    self.settings.set_hotkey(i, old);
                } else {
                    self.rejected_keys[i] = Some(key);
                }
                if !warned {
                    self.warn(&format!(
                        "{} is unavailable. Choose a different shortcut.",
                        key.label()
                    ));
                }
                continue;
            }
            if let Some((old, _)) = prev {
                unsafe {
                    let _ = UnregisterHotKey(Some(self.hwnd), old);
                }
            }
            self.keys[i] = (key.vk != 0).then_some((id, key));
        }
    }

    fn apply_startup(&mut self) {
        if util::test_mode() {
            return;
        }
        unsafe {
            let key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
            let result = if self.settings.start_with_windows {
                let exe = std::env::current_exe()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let v = WStr::new(&format!("\"{exe}\" --tray"));
                RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key,
                    w!("InstantReplay"),
                    REG_SZ.0,
                    Some(v.0.as_ptr() as *const _),
                    (v.0.len() * 2) as u32,
                )
            } else {
                RegDeleteKeyValueW(HKEY_CURRENT_USER, key, w!("InstantReplay"))
            };
            if result != ERROR_SUCCESS
                && (self.settings.start_with_windows || result != ERROR_FILE_NOT_FOUND)
            {
                self.warn(&format!(
                    "Could not change Start with Windows (error {})",
                    result.0
                ));
            }
        }
    }

    // ---------------------------------------------------------------- tray

    fn icon_data(&self) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: 1,
            ..Default::default()
        };
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = app_icon(false);
        copy_w(
            &mut nid.szTip,
            if self.tip.is_empty() {
                "RBSR - Rolling Buffer Screen Recorder"
            } else {
                &self.tip
            },
        );
        nid
    }

    fn add_tray(&self) {
        unsafe {
            let mut nid = self.icon_data();
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
            nid.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let _ = Shell_NotifyIconW(NIM_SETVERSION, &nid);
        }
    }

    fn remove_tray(&self) {
        unsafe {
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: 1,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
        }
    }

    fn update_tip(&mut self) {
        let s = self.engine.status();
        let tip = if !s.error.is_empty() {
            format!("RBSR: {}", s.error)
        } else if s.saving > 0 {
            format!("RBSR: saving {} clip(s)", s.saving)
        } else if s.user_paused {
            "RBSR: paused".into()
        } else if !s.recording && self.settings.mode == config::CaptureMode::Everything {
            "RBSR: starting desktop capture".into()
        } else if !s.recording {
            "RBSR: waiting for a game".to_string()
        } else if s.paused {
            format!("RBSR: paused ({})", s.target)
        } else {
            format!("RBSR: recording {}", s.target)
        };
        if tip != self.tip {
            self.tip = tip;
            let mut nid = self.icon_data();
            nid.uFlags = NIF_TIP | NIF_SHOWTIP;
            unsafe {
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }
        }
    }

    fn balloon(&self, title: &str, text: &str) {
        let mut nid = self.icon_data();
        nid.uFlags = NIF_INFO;
        copy_w(&mut nid.szInfoTitle, title);
        copy_w(&mut nid.szInfo, text);
        nid.dwInfoFlags = NIIF_USER | NIIF_NOSOUND | NIIF_LARGE_ICON;
        nid.hBalloonIcon = app_icon(true);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn on_engine_events(&mut self) {
        let mut saved = false;
        for e in self.engine.take_events() {
            match e {
                Event::Saved { path, .. } => {
                    if let Some(o) = &mut self.overlay {
                        o.invalidate_thumbnail(&path);
                    }
                    saved = true;
                    if self.settings.feedback_sound {
                        feedback::chime(true);
                    }
                    if self.settings.feedback_rumble {
                        pad::rumble();
                    }
                }
                Event::SaveFailed(msg) => {
                    if self.settings.feedback_sound {
                        feedback::chime(false);
                    }
                    log!("Save failed: {msg}");
                    self.warning = format!("Save failed. {msg}");
                    self.pending_warning = self.overlay.is_none();
                    if let Some(o) = &mut self.overlay {
                        o.ui.notice(&self.warning);
                        o.wake();
                    } else if !self.settings.feedback_sound {
                        // Without the sound nothing else would tell them the clip is lost.
                        self.balloon("RBSR", &self.warning);
                    }
                }
            }
        }
        if saved && let Some(o) = &mut self.overlay {
            o.refresh_library();
            o.wake();
        }
    }
}

/// The app's icon at tray or notification size, each loaded once. NIIF_LARGE_ICON needs the large one.
fn app_icon(large: bool) -> HICON {
    static ICONS: [std::sync::OnceLock<isize>; 2] = [const { std::sync::OnceLock::new() }; 2];
    let h = *ICONS[large as usize].get_or_init(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let (cx, cy) = if large {
            (SM_CXICON, SM_CYICON)
        } else {
            (SM_CXSMICON, SM_CYSMICON)
        };
        LoadImageW(
            Some(hinst.into()),
            PCWSTR(1 as _),
            IMAGE_ICON,
            GetSystemMetrics(cx),
            GetSystemMetrics(cy),
            LR_DEFAULTCOLOR,
        )
        .map(|h| h.0 as isize)
        .unwrap_or(0)
    });
    HICON(h as *mut _)
}

fn copy_w(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

fn tray_menu(hwnd: HWND) {
    let (paused, quick) = with_app(|a| (a.engine.status().user_paused, a.settings.quick_length()))
        .unwrap_or((false, 60));
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let item = |id: u32, text: &str| {
            let t = WStr::new(text);
            let _ = AppendMenuW(m, MF_STRING, id as usize, t.pcwstr());
        };
        item(ID_OPEN, "Open");
        item(
            ID_SAVE,
            &format!("Save last {}", util::fmt_short(quick as f64)),
        );
        item(
            ID_PAUSE,
            if paused {
                "Resume recording"
            } else {
                "Pause recording"
            },
        );
        item(ID_FOLDER, "Library folder");
        item(ID_DIAGNOSTICS, "Copy diagnostics");
        let _ = AppendMenuW(m, MF_SEPARATOR, 0, None);
        item(ID_QUIT, "Quit");
        let _ = SetMenuDefaultItem(m, ID_OPEN, 0);
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            m,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        )
        .0 as u32;
        let _ = DestroyMenu(m);
        // Documented TrackPopupMenu quirk: without this the menu can fail to close when clicking elsewhere next time.
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        match cmd {
            ID_OPEN => {
                with_app(|a| a.open_overlay());
            }
            ID_SAVE => {
                with_app(|a| a.quick_save());
            }
            ID_PAUSE => {
                with_app(|a| a.engine.send(Cmd::UserPause(!paused)));
            }
            ID_FOLDER => {
                if let Some(d) = with_app(|a| a.settings.save_dir.clone()) {
                    library::open_folder(&d);
                }
            }
            ID_DIAGNOSTICS => {
                with_app(|a| {
                    let s = a.engine.status();
                    let info = format!(
                        "RBSR {}\r\n{}\r\n{} {} {}x{} @ {} fps\r\nBuffered {:.1}s, {} / {}\r\nEngine error: {}\r\nLast warning: {}",
                        env!("CARGO_PKG_VERSION"),
                        a.tip,
                        s.encoder,
                        s.codec,
                        s.size.0,
                        s.size.1,
                        s.fps,
                        s.buffered_now(),
                        util::fmt_bytes(s.ram_used),
                        util::fmt_bytes(s.ram_limit),
                        s.error,
                        a.warning
                    );
                    if copy_diagnostics(hwnd, &info).is_ok() {
                        a.balloon("RBSR", "Diagnostics copied");
                    } else {
                        a.warn("Could not copy diagnostics. Try again.");
                    }
                });
            }
            ID_QUIT => PostQuitMessage(0),
            _ => {}
        }
    }
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_HOTKEY => {
                with_app(|a| {
                    match a
                        .keys
                        .iter()
                        .position(|k| k.is_some_and(|(id, _)| id == w.0 as i32))
                    {
                        Some(0) => a.quick_save(),
                        Some(1) => a.toggle_overlay(),
                        Some(2) => a.overlay_action(Action::Screenshot),
                        _ => {}
                    }
                });
                LRESULT(0)
            }
            WM_UPDATED => {
                if with_app(|a| a.restart = true).is_some() {
                    PostQuitMessage(0);
                } else {
                    let _ = PostMessageW(Some(hwnd), WM_UPDATED, w, l);
                }
                LRESULT(0)
            }
            WM_STORAGE => {
                with_app(|a| {
                    if let Some(m) = a.storage.as_ref().and_then(|rx| rx.try_recv().ok()) {
                        a.warn(&m);
                    }
                });
                LRESULT(0)
            }
            WM_SETTINGS_FAILED => {
                with_app(|a| {
                    if let Some(e) = a.write_errors.try_iter().last() {
                        a.warn(&format!("Settings could not be saved. {e}"));
                    }
                });
                LRESULT(0)
            }
            WM_MICS => {
                with_app(|a| a.mics_listed());
                LRESULT(0)
            }
            WM_APP_TRAY => {
                match (l.0 & 0xFFFF) as u32 {
                    // NOTIFYICON_VERSION_4 sends the raw button messages and then NIN_SELECT / WM_CONTEXTMENU for the
                    // same click: answer only the latter, or a click toggles the overlay twice (open, then shut) and a
                    // right click shows the menu twice.
                    NIN_SELECT | NIN_KEYSELECT_U32 => {
                        with_app(|a| a.toggle_overlay());
                    }
                    WM_CONTEXTMENU => tray_menu(hwnd),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_APP_SHOW => {
                with_app(|a| a.open_overlay());
                LRESULT(0)
            }
            WM_APP_PAD => {
                with_app(|a| {
                    if let Some(o) = &mut a.overlay {
                        o.pad(w.0 as u32, l.0 & 1 != 0, l.0 & 2 != 0);
                    }
                });
                LRESULT(0)
            }
            WM_APP_PADCONN => {
                with_app(|a| {
                    if let Some(o) = &mut a.overlay {
                        o.set_pad_connected(w.0 != 0, l.0 & 1 != 0, l.0 & 2 != 0);
                    }
                });
                LRESULT(0)
            }
            WM_APP_PADCMD => {
                with_app(|a| match w.0 {
                    pad::CMD_TOGGLE => a.toggle_overlay(),
                    pad::CMD_QUICK_SAVE => a.quick_save(),
                    _ => {}
                });
                LRESULT(0)
            }
            WM_DISPLAYCHANGE => {
                to_engine(Cmd::DisplayChanged(false));
                LRESULT(0)
            }
            WM_POWERBROADCAST if w.0 == 18 => {
                // PBT_APMRESUMEAUTOMATIC
                to_engine(Cmd::DisplayChanged(true));
                LRESULT(1)
            }
            WM_ENGINE_EVENT => {
                ENGINE_PENDING.set(true);
                LRESULT(0)
            }
            WM_CLOSE => {
                // From taskkill and the like. The default would leave the app running without its window.
                PostQuitMessage(0);
                LRESULT(0)
            }
            WM_QUERYENDSESSION => {
                with_app(|a| a.engine.ending_session = true);
                LRESULT(1)
            }
            WM_ENDSESSION => {
                if w.0 != 0 {
                    let app = APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.take()));
                    if let Some(mut app) = app {
                        app.overlay = None;
                        app.remove_tray();
                        app.writer.finish();
                        app.engine.end_session();
                    }
                    // An installer closing apps (Restart Manager) sends this too and waits for the exit.
                    PostQuitMessage(0);
                } else {
                    with_app(|a| a.engine.ending_session = false);
                }
                LRESULT(0)
            }
            _ => {
                let tc = with_app(|a| a.taskbar_created).unwrap_or(0);
                if tc != 0 && msg == tc {
                    with_app(|a| a.add_tray());
                    return LRESULT(0);
                }
                DefWindowProcW(hwnd, msg, w, l)
            }
        }
    }
}

unsafe extern "system" fn on_foreground(
    _h: HWINEVENTHOOK,
    _ev: u32,
    hwnd: HWND,
    id_object: i32,
    _child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != OBJID_WINDOW.0 {
        return;
    }
    to_engine(Cmd::Foreground(hwnd));
}

/// Reaches the engine even while the app is borrowed: missing one of these would leave the wrong target recording.
fn to_engine(cmd: Cmd) {
    ENGINE_TX.with(|t| {
        if let Some(tx) = &*t.borrow() {
            let _ = tx.send(cmd);
        }
    });
}

fn pick_folder(owner: HWND, current: &str) -> Option<String> {
    unsafe {
        let dlg: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
        let opts = dlg.GetOptions().ok()?;
        dlg.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
            .ok()?;
        if let Ok(item) =
            SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(current), None)
        {
            let _ = dlg.SetFolder(&item);
        }
        let _ = dlg.SetTitle(w!("Save clips to"));
        dlg.Show(Some(owner)).ok()?;
        let item = dlg.GetResult().ok()?;
        let p = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn copy_diagnostics(hwnd: HWND, text: &str) -> Result<()> {
    use windows::Win32::System::{DataExchange::*, Memory::*};
    let data = util::wide(text);
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2)?;
        let ptr = GlobalLock(h);
        if ptr.is_null() {
            let _ = GlobalFree(Some(h));
            return Err(Error::from_thread());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), ptr.cast(), data.len());
        let _ = GlobalUnlock(h);
        let result = OpenClipboard(Some(hwnd)).and_then(|_| {
            let r = EmptyClipboard().and_then(|_| SetClipboardData(13, Some(HANDLE(h.0))));
            let _ = CloseClipboard();
            r
        });
        if result.is_err() {
            let _ = GlobalFree(Some(h));
        }
        result.map(|_| ())
    }
}
