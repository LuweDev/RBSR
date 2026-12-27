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

static SONY: AtomicBool = AtomicBool::new(false);
pub fn sony() -> bool {
    SONY.load(Relaxed)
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

const DPAD: [(u32, u32); 4] = [
    (ffi::PAD_UP, o::PAD_UP),
    (ffi::PAD_DOWN, o::PAD_DOWN),
    (ffi::PAD_LEFT, o::PAD_LEFT),
    (ffi::PAD_RIGHT, o::PAD_RIGHT),
];

/// Stick to direction. Engages past 0.55 along the stronger axis (a stick pushed mostly right but a little up is
/// "right"; the old fixed order made it "up" whenever up passed the threshold too), and lets go only below 0.35,
/// so a stick resting near the threshold doesn't flicker between pressed and released (each flicker was a fresh
/// press: a step, then a new repeat delay).
fn stick_dir(lx: f32, ly: f32, cur: u32) -> u32 {
    let along = |d: u32| match d {
        o::PAD_UP => ly,
        o::PAD_DOWN => -ly,
        o::PAD_LEFT => -lx,
        o::PAD_RIGHT => lx,
        _ => 0.0,
    };
    let (ax, ay) = (lx.abs(), ly.abs());
    if cur != 0 && along(cur) > 0.35 && along(cur) >= ax.max(ay) * 0.75 {
        return cur;
    }
    if ax.max(ay) < 0.55 {
        return 0;
    }
    if ay >= ax {
        if ly > 0.0 { o::PAD_UP } else { o::PAD_DOWN }
    } else if lx < 0.0 {
        o::PAD_LEFT
    } else {
        o::PAD_RIGHT
    }
}

/// The controller events only report the stick crossing half way, while `stick_dir` engages a little above that
/// and lets go well below. A push read at 0.52, or a release read at 0.45, was therefore not followed up until the
/// next timer (up to a quarter second late, and a second quick flick was lost). While the stick is off centre with
/// the overlay open, its position is read every few milliseconds instead.
fn stick_in_play(lx: f32, ly: f32) -> bool {
    lx.abs().max(ly.abs()) > 0.3
}

#[test]
fn stick_is_followed_through_the_gap_between_events_and_thresholds() {
    // Crossed the event threshold, not yet far enough to count.
    assert!(stick_dir(0.52, 0., 0) == 0 && stick_in_play(0.52, 0.));
    assert_eq!(stick_dir(0.6, 0., 0), o::PAD_RIGHT);
    // Let go past the event threshold, still counted as held.
    assert!(stick_dir(0.45, 0., o::PAD_RIGHT) == o::PAD_RIGHT && stick_in_play(0.45, 0.));
    assert_eq!(stick_dir(0.3, 0., o::PAD_RIGHT), 0);
    assert!(!stick_in_play(0.1, -0.2));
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
    let mut frame_modifier = false;
    let mut x_tap = false;
    let mut rep: Option<(u32, Instant, Instant)> = None; // dir code, next repeat, first press
    let mut last_pad = (0, false);
    let mut swallow_until_release = 0u32;
    let mut was_open = false;
    // A direction already held when the overlay opens (walking in the game, say) waits for the stick or d-pad to
    // be let go, instead of running through the bar the moment it appears.
    let mut dir_block = false;
    // The stick's direction, kept through small wobbles (see `stick_dir`).
    let mut stick = 0u32;
    // Triggers (held: playback speed in the clip player): sent as pressed / released, with hysteresis. A trigger
    // already held when the overlay opens counts only after it is let go.
    let mut trig = [false; 2];
    let mut pressure = 0i32;
    let mut trig_block = [false; 2];

    while !sh.stop.load(Relaxed) {
        let open = sh.open.load(Relaxed);
        let mut s = IrPadState::default();
        unsafe { ffi::ir_pad_poll(&mut s, open as u32) };
        let connected = s.connected > 0;
        let pad = (s.generation, s.sony != 0);
        if pad != last_pad {
            let changed = s.generation != last_pad.0;
            if changed {
                // A disconnect must not complete a pending X tap or Share chord.
                share_at = None;
                last_tap = None;
                frame_modifier = false;
                x_tap = false;
                rep = None;
                stick = 0;
                pressure = 0;
                trig = [false; 2];
                trig_block = [s.lt > 0.1, s.rt > 0.1];
                dir_block = true;
                prev = s.buttons;
            }
            last_pad = pad;
            SONY.store(pad.1, Relaxed);
            sh.connected.store(connected, Relaxed);
            post(
                hwnd,
                crate::WM_APP_PADCONN,
                connected as usize,
                pad.1 as isize | ((changed as isize) << 1),
            );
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
        if open && !was_open {
            dir_block = true;
            rep = None;
            trig_block = [s.lt > 0.1, s.rt > 0.1];
            trig = [false; 2];
        }
        if open {
            for (k, (v, on_code, off_code)) in [
                (s.lt, o::PAD_LT_ON, o::PAD_LT_OFF),
                (s.rt, o::PAD_RT_ON, o::PAD_RT_OFF),
            ]
            .into_iter()
            .enumerate()
            {
                if trig_block[k] {
                    trig_block[k] = v > 0.1;
                    continue;
                }
                let now_on = if trig[k] { v > 0.3 } else { v > 0.55 };
                if now_on != trig[k] {
                    trig[k] = now_on;
                    post(
                        hwnd,
                        crate::WM_APP_PAD,
                        (if now_on { on_code } else { off_code }) as usize,
                        0,
                    );
                }
            }
            let axis = |k: usize, v: f32| {
                if trig_block[k] || v <= 0.1 {
                    0
                } else {
                    (v.clamp(0., 1.) * 31.).round() as i32
                }
            };
            let next = axis(1, s.rt) - axis(0, s.lt);
            if pressure != next {
                pressure = next;
                post(
                    hwnd,
                    crate::WM_APP_PAD,
                    (o::PAD_PRESSURE + (31 + next) as u32) as usize,
                    0,
                );
            }
        } else {
            pressure = 0;
            trig = [false; 2];
        }
        was_open = open;
        stick = stick_dir(s.lx, s.ly, stick);
        if open && !share {
            let edges = pressed & !swallow_until_release;
            // A tap opens trim. A chord with the D-pad remains frame step.
            if edges & ffi::PAD_X != 0 {
                x_tap = true;
            }
            if b & ffi::PAD_X == 0 && x_tap {
                if connected {
                    post(hwnd, crate::WM_APP_PAD, o::PAD_X_TAP as usize, 0);
                }
                x_tap = false;
            }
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
            // The d-pad wins over the stick. On a d-pad diagonal the direction already held carries on (rolling
            // from right to down-right doesn't jump to "down" and back); otherwise the newest press counts.
            let held_now = rep.map(|r| r.0).unwrap_or(0);
            let first_of = |mask: u32| {
                DPAD.iter()
                    .find(|(bit, _)| mask & bit != 0)
                    .map(|(_, d)| *d)
            };
            let still_held = DPAD.iter().any(|&(bit, d)| b & bit != 0 && d == held_now);
            let mut dir = if let Some(d) = first_of(pressed) {
                d
            } else if still_held {
                held_now
            } else if let Some(d) = first_of(b) {
                d
            } else {
                match stick {
                    o::PAD_LEFT => o::PAD_STICK_LEFT,
                    o::PAD_RIGHT => o::PAD_STICK_RIGHT,
                    _ => stick,
                }
            };
            if dir_block {
                if dir == 0 {
                    dir_block = false;
                }
                dir = 0;
            }
            match rep {
                Some((d, next, first)) if d == dir => {
                    if now >= next {
                        // Do not turn a frame-step into a five-second skip if X is released first.
                        if !frame_modifier || b & ffi::PAD_X != 0 {
                            post(
                                hwnd,
                                crate::WM_APP_PAD,
                                dir as usize,
                                1 | ((frame_modifier as isize) << 1),
                            );
                        }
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
                        frame_modifier = matches!(dir, o::PAD_LEFT | o::PAD_RIGHT)
                            && b & ffi::PAD_X & !swallow_until_release != 0;
                        if frame_modifier {
                            x_tap = false;
                        }
                        post(
                            hwnd,
                            crate::WM_APP_PAD,
                            dir as usize,
                            (frame_modifier as isize) << 1,
                        );
                        rep = Some((dir, now + Duration::from_millis(380), now));
                    } else {
                        rep = None;
                    }
                }
            }
        } else {
            rep = None;
            x_tap = false;
        }
        prev = b;
        let wait = if events {
            let due = |at: Instant| {
                at.saturating_duration_since(now)
                    .max(Duration::from_millis(1))
            };
            // The 500 ms only matters to the hold shortcut: with any other one, a held Share button left this due
            // in the past and the thread woke every millisecond until it was let go.
            let holding = shortcut == PadShortcut::HoldShare && !share_used && !hold_fired;
            let next = if let Some((_, next, _)) = rep {
                due(next)
            } else if let (Some(t), true) = (share_at, holding) {
                due(t + Duration::from_millis(500))
            } else if open {
                Duration::from_millis(250)
            } else {
                // Every change that matters (buttons, sticks, controllers arriving or leaving) signals the event;
                // this is only a safety net, so it need not wake the thread every second or two.
                Duration::from_millis(5000)
            };
            if open && stick_in_play(s.lx, s.ly) {
                next.min(Duration::from_millis(8))
            } else {
                next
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
