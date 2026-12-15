//! Controller thread: overlay shortcut, quick save and overlay navigation.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::config::{PadQuickSave, PadShortcut, Settings};
use crate::ffi::{self, IrPadState};
use crate::overlay as o;

pub const CMD_TOGGLE: usize = 1;
pub const CMD_QUICK_SAVE: usize = 2;

struct Shared {
    stop: AtomicBool,
    open: AtomicBool,
    connected: AtomicBool,
    /// PadShortcut index | PadQuickSave index << 8
    cfg: AtomicU32,
    /// Auto-reset event the controller thread waits on (0 if it could not be created).
    wake: usize,
}

impl Shared {
    fn signal(&self) {
        if self.wake != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.wake as *mut _));
            }
        }
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if self.wake != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.wake as *mut _));
            }
        }
    }
}

pub struct PadThread {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

static READY: AtomicBool = AtomicBool::new(false);

fn cfg_of(s: &Settings) -> u32 {
    let a = PadShortcut::ALL
        .iter()
        .position(|x| *x == s.pad_shortcut)
        .unwrap_or(0) as u32;
    let b = PadQuickSave::ALL
        .iter()
        .position(|x| *x == s.pad_quick_save)
        .unwrap_or(0) as u32;
    a | (b << 8)
}

impl PadThread {
    pub fn start(hwnd: HWND, s: &Settings) -> PadThread {
        let wake = unsafe { CreateEventW(None, false, false, None) }
            .map(|h| h.0 as usize)
            .unwrap_or(0);
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            open: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            cfg: AtomicU32::new(cfg_of(s)),
            wake,
        });
        let sh = shared.clone();
        let raw = hwnd.0 as usize;
        let thread = std::thread::Builder::new()
            .name("ir-pad".into())
            .spawn(move || run(sh, raw))
            .ok();
        PadThread { shared, thread }
    }
    pub fn configure(&self, s: &Settings) {
        self.shared.cfg.store(cfg_of(s), Relaxed);
    }
    pub fn set_overlay_open(&self, open: bool) {
        self.shared.open.store(open, Relaxed);
        self.shared.signal();
    }
    pub fn connected(&self) -> bool {
        self.shared.connected.load(Relaxed)
    }
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        self.shared.signal();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Short confirmation buzz.
pub fn rumble() {
    if !READY.load(Relaxed) {
        return;
    }
    std::thread::spawn(|| unsafe {
        ffi::ir_pad_rumble(0.45, 0.25);
        std::thread::sleep(Duration::from_millis(140));
        ffi::ir_pad_rumble(0.0, 0.0);
    });
}

fn post(raw: usize, msg: u32, w: usize, l: isize) {
    unsafe {
        let _ = PostMessageW(Some(HWND(raw as *mut _)), msg, WPARAM(w), LPARAM(l));
    }
}

fn run(sh: Arc<Shared>, hwnd: usize) {
    unsafe {
        if ffi::ir_pad_init() == 0 {
            log!("GameInput not available: controller support off");
            return;
        }
    }
    // Event mode: the thread sleeps until GameInput reports a change that matters (or a repeat / hold timer is
    // due), instead of reading the controllers dozens of times a second.
    let events = unsafe { ffi::ir_pad_start(sh.wake as *mut _) } == 2;
    log!(
        "controller input: {}",
        if events { "event driven" } else { "polling" }
    );
    READY.store(true, Relaxed);
    let mut prev = 0u32;
    let mut share_at: Option<Instant> = None;
    let mut share_used = false;
    let mut hold_fired = false;
    let mut last_tap: Option<Instant> = None;
    let mut rep: Option<(u32, Instant, Instant)> = None; // dir code, next repeat, first press
    let mut was_connected = false;
    let mut swallow_until_release = 0u32;

    while !sh.stop.load(Relaxed) {
        let open = sh.open.load(Relaxed);
        let mut s = IrPadState::default();
        unsafe { ffi::ir_pad_poll(&mut s) };
        let connected = s.connected > 0;
        if connected != was_connected {
            was_connected = connected;
            sh.connected.store(connected, Relaxed);
            post(hwnd, crate::WM_APP_PADCONN, connected as usize, 0);
        }
        let now = Instant::now();
        let b = s.buttons;
        let pressed = b & !prev;
        let cfg = sh.cfg.load(Relaxed);
        let shortcut = PadShortcut::ALL[(cfg & 0xFF) as usize % PadShortcut::ALL.len()];
        let quick = PadQuickSave::ALL[((cfg >> 8) & 0xFF) as usize % PadQuickSave::ALL.len()];

        // ---- Share chords and hold.
        let share = b & ffi::PAD_SHARE != 0;
        if pressed & ffi::PAD_SHARE != 0 {
            share_at = Some(now);
            share_used = false;
            hold_fired = false;
            if quick == PadQuickSave::DoubleTapShare
                && last_tap
                    .map(|t| now - t < Duration::from_millis(400))
                    .unwrap_or(false)
            {
                post(hwnd, crate::WM_APP_PADCMD, CMD_QUICK_SAVE, 0);
                share_used = true;
                last_tap = None;
            }
        }
        if share {
            let chord = |bit: u32| pressed & bit != 0;
            if (shortcut == PadShortcut::ShareA && chord(ffi::PAD_A))
                || (shortcut == PadShortcut::ShareMenu && chord(ffi::PAD_MENU))
            {
                post(hwnd, crate::WM_APP_PADCMD, CMD_TOGGLE, 0);
                share_used = true;
            }
            if (quick == PadQuickSave::ShareY && chord(ffi::PAD_Y))
                || (quick == PadQuickSave::ShareB && chord(ffi::PAD_B))
            {
                post(hwnd, crate::WM_APP_PADCMD, CMD_QUICK_SAVE, 0);
                share_used = true;
            }
            if pressed & !ffi::PAD_SHARE != 0 {
                share_used = true;
            }
            if shortcut == PadShortcut::HoldShare
                && !share_used
                && !hold_fired
                && share_at
                    .map(|t| now - t >= Duration::from_millis(500))
                    .unwrap_or(false)
            {
                post(hwnd, crate::WM_APP_PADCMD, CMD_TOGGLE, 0);
                hold_fired = true;
            }
        } else if let Some(t) = share_at.take() {
            if !share_used && !hold_fired && now - t < Duration::from_millis(300) {
                last_tap = Some(now);
            }
        }
        if shortcut == PadShortcut::ViewMenu
            && b & ffi::PAD_VIEW != 0
            && b & ffi::PAD_MENU != 0
            && pressed & (ffi::PAD_VIEW | ffi::PAD_MENU) != 0
        {
            post(hwnd, crate::WM_APP_PADCMD, CMD_TOGGLE, 0);
            swallow_until_release |= ffi::PAD_MENU | ffi::PAD_VIEW;
        }
        if share {
            swallow_until_release |= b & !ffi::PAD_SHARE;
        }
        swallow_until_release &= b;

        // ---- Overlay navigation.
        if open && !share {
            let edges = pressed & !swallow_until_release;
            for (bit, code) in [
                (ffi::PAD_A, o::PAD_A),
                (ffi::PAD_B, o::PAD_B),
                (ffi::PAD_X, o::PAD_X),
                (ffi::PAD_Y, o::PAD_Y),
                (ffi::PAD_LB, o::PAD_LB),
                (ffi::PAD_RB, o::PAD_RB),
                (ffi::PAD_MENU, o::PAD_MENU),
            ] {
                if edges & bit != 0 {
                    post(hwnd, crate::WM_APP_PAD, code as usize, 0);
                }
            }
            let dir = if b & ffi::PAD_UP != 0 || s.ly > 0.55 {
                o::PAD_UP
            } else if b & ffi::PAD_DOWN != 0 || s.ly < -0.55 {
                o::PAD_DOWN
            } else if b & ffi::PAD_LEFT != 0 || s.lx < -0.55 {
                o::PAD_LEFT
            } else if b & ffi::PAD_RIGHT != 0 || s.lx > 0.55 {
                o::PAD_RIGHT
            } else {
                0
            };
            match rep {
                Some((d, next, first)) if d == dir => {
                    if now >= next {
                        post(hwnd, crate::WM_APP_PAD, dir as usize, 0);
                        let held = now - first;
                        let gap = if held > Duration::from_millis(2000) {
                            35
                        } else if held > Duration::from_millis(1000) {
                            60
                        } else {
                            95
                        };
                        rep = Some((d, now + Duration::from_millis(gap), first));
                    }
                }
                _ => {
                    if dir != 0 {
                        post(hwnd, crate::WM_APP_PAD, dir as usize, 0);
                        rep = Some((dir, now + Duration::from_millis(380), now));
                    } else {
                        rep = None;
                    }
                }
            }
        } else {
            rep = None;
        }
        prev = b;
        let wait = if events {
            let due = |at: Instant| {
                at.saturating_duration_since(now)
                    .max(Duration::from_millis(1))
            };
            if let Some((_, next, _)) = rep {
                due(next)
            } else if let (Some(t), false) = (share_at, share_used || hold_fired) {
                due(t + Duration::from_millis(500))
            } else if open {
                Duration::from_millis(250)
            } else {
                // Every change that matters (buttons, sticks, controllers arriving or leaving) signals the event;
                // this is only a safety net, so it need not wake the thread every second or two.
                Duration::from_millis(5000)
            }
        } else {
            Duration::from_millis(if open {
                8
            } else if connected || share_at.is_some() {
                25
            } else {
                250
            })
        };
        if events {
            unsafe {
                WaitForSingleObject(HANDLE(sh.wake as *mut _), wait.as_millis() as u32);
            }
        } else {
            std::thread::sleep(wait);
        }
    }
    READY.store(false, Relaxed);
    unsafe { ffi::ir_pad_shutdown() };
}
