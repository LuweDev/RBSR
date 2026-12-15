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
mod player;
mod ring;
mod save;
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
use windows::Win32::System::Threading::{CreateMutexW, INFINITE};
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

const ID_OPEN: u32 = 1;
const ID_SAVE: u32 = 2;
const ID_PAUSE: u32 = 3;
const ID_FOLDER: u32 = 4;
const ID_QUIT: u32 = 5;
const NIN_KEYSELECT_U32: u32 = NIN_SELECT | 1; // NIN_KEYSELECT (not exported as a constant here)

struct App {
    hwnd: HWND,
    settings: Settings,
    engine: EngineHandle,
    overlay: Option<Overlay>,
    /// QPC when the overlay opened: an overlay save ends here.
    opened_qpc: i64,
    pad: pad::PadThread,
    tip: String,
    taskbar_created: u32,
}

thread_local! {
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
        if let Ok(m) = &mutex {
            INSTANCE.store(m.0 as isize, std::sync::atomic::Ordering::Relaxed);
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            if let Ok(h) = FindWindowW(MAIN_CLASS, None) {
                let _ = PostMessageW(Some(h), WM_APP_SHOW, WPARAM(0), LPARAM(0));
            }
            return;
        }
        // Only the copy that runs starts a log (a second launch used to wipe the running copy's log).
        util::init_log("instant-replay");
        log!("Instant Replay {} starting", env!("CARGO_PKG_VERSION"));
        let first_run = !util::data_dir().join("settings.json").exists();
        let settings = Settings::load();
        updater::cleanup();
        if settings.auto_update && !util::test_mode() {
            // Only at startup: installing restarts the app, which would empty the buffer.
            updater::check(true);
        }
        if first_run {
            settings.save();
        }
        let _ = std::fs::create_dir_all(&settings.save_dir);
        save::clean_parts(&settings.save_dir);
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

        let engine = engine::start(settings.clone(), hwnd);
        ENGINE_TX.with(|t| *t.borrow_mut() = Some(engine.tx.clone()));
        let pad = pad::PadThread::start(hwnd, &settings);
        let app = App {
            hwnd,
            settings,
            engine,
            overlay: None,
            opened_qpc: 0,
            pad,
            tip: String::new(),
            taskbar_created,
        };
        APP.with(|a| *a.borrow_mut() = Some(app));

        with_app(|a| {
            a.add_tray();
            a.update_tip();
            a.register_hotkeys();
            a.apply_startup();
        });
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        with_app(|a| a.engine.send(Cmd::Foreground(GetForegroundWindow())));
        if first_run {
            with_app(|a| {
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
            app.pad.stop();
            app.engine.shutdown();
        }
        log!("exit");
    }
}

fn run_loop() {
    unsafe {
        let mut msg = MSG::default();
        loop {
            let timeout = with_app(|a| a.overlay.as_ref().and_then(|o| o.deadline()))
                .flatten()
                .map(|d| {
                    d.saturating_duration_since(Instant::now())
                        .as_millis()
                        .min(1000) as u32
                })
                .unwrap_or(INFINITE);
            if timeout > 0 {
                MsgWaitForMultipleObjectsEx(None, timeout, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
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
        a.overlay
            .as_mut()
            .map(|o| o.frame(Some(st)))
            .unwrap_or_default()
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
                    self.settings.save();
                }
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
                self.engine.send(Cmd::Save { secs: None, end_qpc });
                self.close_overlay();
            }
            Action::ApplySettings => {
                if let Some(o) = &self.overlay {
                    let mut s = o.ui.settings.clone();
                    s.last_duration_secs = self.settings.last_duration_secs;
                    self.settings = s;
                }
                self.apply_settings();
            }
            Action::PauseRecording(p) => self.engine.send(Cmd::UserPause(p)),
            _ => {}
        }
    }

    fn apply_settings(&mut self) {
        self.settings.sanitize();
        self.settings.save();
        self.engine
            .send(Cmd::Settings(Box::new(self.settings.clone())));
        self.register_hotkeys();
        self.apply_startup();
        self.pad.configure(&self.settings);
        if let Some(o) = &mut self.overlay {
            o.ui.settings = self.settings.clone();
            // Show it (a newly picked folder, say) now rather than at the next input.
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
                o.ui.mics = audio::list_mics();
                self.overlay = Some(o);
                self.pad.set_overlay_open(true);
            }
            Err(e) => {
                log!("overlay failed: {e}");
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
        let secs = self.settings.quick_save_secs as f64;
        self.engine.send(Cmd::Save {
            secs: Some(secs),
            end_qpc: qpc_now(),
        });
    }

    fn register_hotkeys(&self) {
        unsafe {
            let _ = UnregisterHotKey(Some(self.hwnd), HK_SAVE);
            let _ = UnregisterHotKey(Some(self.hwnd), HK_OVERLAY);
            for (id, hk) in [
                (HK_SAVE, self.settings.hotkey_save),
                (HK_OVERLAY, self.settings.hotkey_overlay),
            ] {
                if hk.vk != 0
                    && RegisterHotKey(
                        Some(self.hwnd),
                        id,
                        HOT_KEY_MODIFIERS(hk.mods) | MOD_NOREPEAT,
                        hk.vk,
                    )
                    .is_err()
                {
                    log!("hotkey {} is taken by another app", hk.label());
                }
            }
        }
    }

    fn apply_startup(&self) {
        if util::test_mode() {
            return;
        }
        unsafe {
            let key = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
            if self.settings.start_with_windows {
                let exe = std::env::current_exe()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let v = WStr::new(&format!("\"{exe}\" --tray"));
                let _ = RegSetKeyValueW(
                    HKEY_CURRENT_USER,
                    key,
                    w!("InstantReplay"),
                    REG_SZ.0,
                    Some(v.0.as_ptr() as *const _),
                    (v.0.len() * 2) as u32,
                );
            } else {
                let _ = RegDeleteKeyValueW(HKEY_CURRENT_USER, key, w!("InstantReplay"));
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
        nid.hIcon = tray_icon();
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
        nid.hBalloonIcon = nid.hIcon;
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn on_engine_events(&mut self) {
        for e in self.engine.take_events() {
            match e {
                Event::Saved { path, secs } => {
                    if self.settings.feedback_sound {
                        feedback::chime(true);
                    }
                    if self.settings.feedback_rumble {
                        pad::rumble();
                    }
                    if self.settings.feedback_toast {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        self.balloon(&format!("Saved {}", util::fmt_short(secs)), &name);
                    }
                }
                Event::SaveFailed(msg) => {
                    if self.settings.feedback_sound {
                        feedback::chime(false);
                    }
                    if self.settings.feedback_toast {
                        self.balloon("Save failed", &msg);
                    }
                }
            }
        }
    }
}

/// The tray icon, loaded once (every tooltip change and balloon used to load a new copy that was never freed).
fn tray_icon() -> HICON {
    static ICON: std::sync::OnceLock<isize> = std::sync::OnceLock::new();
    let h = *ICON.get_or_init(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        LoadImageW(
            Some(hinst.into()),
            PCWSTR(1 as _),
            IMAGE_ICON,
            GetSystemMetrics(SM_CXSMICON),
            GetSystemMetrics(SM_CYSMICON),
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
    let (paused, quick) = with_app(|a| (a.engine.status().user_paused, a.settings.quick_save_secs))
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
        item(ID_FOLDER, "Clips folder");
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
            ID_QUIT => PostQuitMessage(0),
            _ => {}
        }
    }
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_HOTKEY => {
                match w.0 as i32 {
                    HK_SAVE => {
                        with_app(|a| a.quick_save());
                    }
                    HK_OVERLAY => {
                        with_app(|a| a.toggle_overlay());
                    }
                    _ => {}
                }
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
                        o.pad(w.0 as u32);
                    }
                });
                LRESULT(0)
            }
            WM_APP_PADCONN => {
                with_app(|a| {
                    if let Some(o) = &mut a.overlay {
                        o.set_pad_connected(w.0 != 0);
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
            WM_ENGINE_EVENT => {
                // Saves finished, or a status change the tray tooltip shows (the engine posts only on a change, so
                // there is no timer waking this thread every 2 s).
                with_app(|a| {
                    a.on_engine_events();
                    a.update_tip();
                });
                LRESULT(0)
            }
            WM_QUERYENDSESSION => LRESULT(1),
            WM_ENDSESSION => {
                if w.0 != 0 {
                    let app = APP.with(|a| a.try_borrow_mut().ok().and_then(|mut a| a.take()));
                    if let Some(mut app) = app {
                        app.overlay = None;
                        app.remove_tray();
                        app.engine.shutdown();
                    }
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
    ENGINE_TX.with(|t| {
        if let Some(tx) = &*t.borrow() {
            let _ = tx.send(Cmd::Foreground(hwnd));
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
