//! Topmost egui overlay with optional activation and keyboard/mouse hooks while open.

pub mod nav;
pub mod painter;
pub mod ui;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use egui::{Color32, Event, Id, Modifiers, PointerButton, Pos2, Rect, pos2, vec2};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::*;

use crate::config::{Hotkey, Settings};
use crate::engine::Status;
use crate::library::{self, Thumbnailer};
use crate::player::Player;
use nav::{Dir, Nav, NavInput};
use painter::Painter;
pub use ui::Action;
use ui::{Screen, UiState};

// ------------------------------------------------------------------------------------------------ hooks

#[derive(Clone, Copy, Debug)]
enum HookEv {
    /// `repeat`: Windows' auto-repeat of a key that is still held.
    Key {
        vk: u32,
        mods: u32,
        repeat: bool,
    },
    Move,
    Leave,
    YieldInput,
    Dismiss,
    Button {
        btn: u8,
        down: bool,
        outside: bool,
    },
    Wheel(f32),
}

#[derive(Default)]
struct HookState {
    open: bool,
    /// Let everything through (a system dialog is up).
    passive: bool,
    binding: bool,
    events: Vec<(HookEv, (f64, f64))>,
    /// Windows pointer position in screen pixels.
    pointer: (f64, f64),
    bounds: RECT,
    outside: bool,
    captured_buttons: u8,
    /// The overlay window (as an integer, HWND isn't Send): poked when an event is queued so the UI thread wakes.
    wake_hwnd: isize,
    /// Keys seen going down and not yet up (the low-level hook doesn't say which key-downs are auto-repeats).
    held: [u64; 4],
    /// The user's keys belong to another app: they clicked on another monitor (into a chat window, say) after
    /// the overlay opened. Their keys pass through untouched until they click on the overlay's monitor again.
    /// (1.9.0's first try keyed this to the process in front when the overlay opened, which was the very app the
    /// user went on typing in whenever the overlay was opened from it: space still saved a clip.)
    elsewhere: bool,
    /// Only this foreground window and the overlay may route keys here.
    fg_ref: isize,
    /// The overlay's monitor.
    mon: isize,
}

// Shared between the hook thread (writes events) and the UI thread (drains them). Neither holds it for long.
static HOOK: Mutex<HookState> = Mutex::new(HookState {
    open: false,
    passive: false,
    binding: false,
    events: Vec::new(),
    pointer: (0.0, 0.0),
    bounds: RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    },
    outside: false,
    captured_buttons: 0,
    wake_hwnd: 0,
    held: [0; 4],
    elsewhere: false,
    fg_ref: 0,
    mon: 0,
});

fn hook() -> MutexGuard<'static, HookState> {
    HOOK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Posted to the overlay window when the hook thread queues an event (just wakes the UI thread's wait).
const WM_APP_HOOK: u32 = WM_APP + 32;

impl HookState {
    /// Whether a point is on another monitor. The low-level hook reports where the mouse is heading before Windows
    /// stops it at the screen's edge, so a point just past an edge with no monitor behind it is still ours (it
    /// used to count as leaving: pushing the mouse against the edge hid the player's controls).
    fn is_outside(&self, pt: POINT) -> bool {
        let b = self.bounds;
        let inside = pt.x >= b.left && pt.x < b.right && pt.y >= b.top && pt.y < b.bottom;
        !inside && unsafe { MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST) }.0 as isize != self.mon
    }

    fn point_at(&mut self, pt: POINT) {
        let b = self.bounds;
        self.pointer = (
            pt.x.clamp(b.left, b.right - 1) as f64,
            pt.y.clamp(b.top, b.bottom - 1) as f64,
        );
    }

    fn side_button(&mut self, data: u32, down: bool) -> bool {
        let mask = match data >> 16 {
            1 => 8,
            2 => 16,
            _ => return false,
        };
        if down {
            self.captured_buttons |= mask;
            true
        } else {
            let captured = self.captured_buttons & mask != 0;
            self.captured_buttons &= !mask;
            captured
        }
    }

    fn owns_foreground(&self, fg: HWND) -> bool {
        !fg.is_invalid() && (fg.0 as isize == self.fg_ref || fg.0 as isize == self.wake_hwnd)
    }

    fn push(&mut self, e: HookEv) {
        // Movement uses the latest pointer position. Don't enqueue thousands
        // of identical events for high polling rate mice between presents.
        if matches!(e, HookEv::Move)
            && let Some((HookEv::Move, pos)) = self.events.last_mut()
        {
            *pos = self.pointer;
            return;
        }
        let was_empty = self.events.is_empty();
        self.events.push((e, self.pointer));
        // One wake per batch: the UI thread drains them all at once.
        if was_empty && self.wake_hwnd != 0 {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(self.wake_hwnd as *mut _)),
                    WM_APP_HOOK,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

/// The low-level hooks run on a thread of their own that does nothing but pump messages.
///
/// Windows holds every mouse move (and the cursor itself) until a WH_MOUSE_LL hook returns. On the UI thread the
/// hook waited behind painting and Present (which blocks until vblank), so the Windows cursor only moved between
/// overlay frames: a frame late on some refreshes and on time on others, which reads as a second cursor trailing
/// the real one. Here the hook answers within microseconds whatever the overlay is drawing.
struct HookThread {
    tid: u32,
    join: Option<std::thread::JoinHandle<()>>,
}

impl HookThread {
    fn start() -> Option<HookThread> {
        let (tx, rx) = std::sync::mpsc::channel::<u32>();
        let join = std::thread::Builder::new()
            .name("overlay-hooks".into())
            .spawn(move || unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                let mut msg = MSG::default();
                // Create the message queue before the UI thread can post WM_QUIT to it.
                let _ = PeekMessageW(&mut msg, None, WM_USER, WM_USER, PM_NOREMOVE);
                let hinst: Option<HINSTANCE> = GetModuleHandleW(None).ok().map(|h| h.into());
                let kb =
                    SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook), hinst, 0).unwrap_or_default();
                let mouse =
                    SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), hinst, 0).unwrap_or_default();
                if kb.is_invalid() || mouse.is_invalid() {
                    log!(
                        "overlay: hook install failed (kb {}, mouse {})",
                        !kb.is_invalid(),
                        !mouse.is_invalid()
                    );
                    if !kb.is_invalid() {
                        let _ = UnhookWindowsHookEx(kb);
                    }
                    if !mouse.is_invalid() {
                        let _ = UnhookWindowsHookEx(mouse);
                    }
                    return;
                }
                let _ = tx.send(GetCurrentThreadId());
                // 0 = WM_QUIT, -1 = error: stop on both.
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
                if !kb.is_invalid() {
                    let _ = UnhookWindowsHookEx(kb);
                }
                if !mouse.is_invalid() {
                    let _ = UnhookWindowsHookEx(mouse);
                }
            })
            .ok()?;
        match rx.recv() {
            Ok(tid) => Some(HookThread {
                tid,
                join: Some(join),
            }),
            Err(_) => {
                log!("overlay: hook thread did not start");
                None
            }
        }
    }
}

impl Drop for HookThread {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn mods_now() -> u32 {
    let down = |vk: VIRTUAL_KEY| unsafe { GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000 != 0 };
    let mut m = 0;
    if down(VK_MENU) {
        m |= 1;
    }
    if down(VK_CONTROL) {
        m |= 2;
    }
    if down(VK_SHIFT) {
        m |= 4;
    }
    if down(VK_LWIN) || down(VK_RWIN) {
        m |= 8;
    }
    m
}

fn system_key(key: VIRTUAL_KEY, mods: u32) -> bool {
    mods & 8 != 0
        || matches!(
            key,
            VK_VOLUME_MUTE
                | VK_VOLUME_DOWN
                | VK_VOLUME_UP
                | VK_MEDIA_NEXT_TRACK
                | VK_MEDIA_PREV_TRACK
                | VK_MEDIA_PLAY_PAUSE
                | VK_MEDIA_STOP
                | VK_SNAPSHOT
                | VK_NUMLOCK
                | VK_CAPITAL
                | VK_SCROLL
                | VK_SLEEP
        )
        || (mods & 1 != 0 && matches!(key, VK_TAB | VK_ESCAPE | VK_SPACE | VK_F4))
        || (mods & 2 != 0 && key == VK_ESCAPE)
}

unsafe extern "system" fn kb_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let k = &*(l.0 as *const KBDLLHOOKSTRUCT);
            let down = w.0 as u32 == WM_KEYDOWN || w.0 as u32 == WM_SYSKEYDOWN;
            let injected = k.flags.0 & LLKHF_INJECTED.0 != 0 && !crate::util::test_mode();
            let vk = k.vkCode;
            let swallow = (|| {
                let mut h = hook();
                let (word, bit) = ((vk as usize >> 6) & 3, 1u64 << (vk & 63));
                let repeat = down && h.held[word] & bit != 0;
                if down {
                    h.held[word] |= bit;
                } else {
                    h.held[word] &= !bit;
                }
                if !h.open || h.passive || injected || !down {
                    return false; // key-ups always reach the game so nothing sticks
                }
                if h.elsewhere {
                    return false; // typing in another app
                }
                let fg = GetForegroundWindow();
                if !h.owns_foreground(fg) {
                    return false;
                }
                let mods = mods_now();
                // Never block the system's own shortcuts.
                let is_mod = matches!(
                    VIRTUAL_KEY(vk as u16),
                    VK_LWIN
                        | VK_RWIN
                        | VK_MENU
                        | VK_LMENU
                        | VK_RMENU
                        | VK_CONTROL
                        | VK_LCONTROL
                        | VK_RCONTROL
                        | VK_SHIFT
                        | VK_LSHIFT
                        | VK_RSHIFT
                );
                if mods == 1 && vk == VK_F4.0 as u32 {
                    h.push(HookEv::Dismiss);
                    return true;
                }
                let binding_system_key = h.binding
                    && mods & 8 == 0
                    && matches!(VIRTUAL_KEY(vk as u16), VK_SNAPSHOT | VK_SCROLL);
                if is_mod || (!binding_system_key && system_key(VIRTUAL_KEY(vk as u16), mods)) {
                    return false;
                }
                h.push(HookEv::Key { vk, mods, repeat });
                true
            })();
            if swallow {
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, w, l)
    }
}

unsafe extern "system" fn mouse_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let m = &*(l.0 as *const MSLLHOOKSTRUCT);
            let injected = m.flags & (LLMHF_INJECTED | LLMHF_LOWER_IL_INJECTED) != 0
                && !crate::util::test_mode();
            let msg = w.0 as u32;
            let swallow = (|| {
                let mut h = hook();
                if !h.open || h.passive || injected {
                    return false;
                }
                // Pair side-button releases with presses we actually consumed.
                // A press that began in the game must still get its release.
                if msg == WM_XBUTTONUP {
                    return h.side_button(m.mouseData, false);
                }
                if msg != WM_MOUSEMOVE && !h.elsewhere {
                    let fg = GetForegroundWindow();
                    if !h.owns_foreground(fg)
                        && (fg.is_invalid()
                            || MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST).0 as isize == h.mon)
                    {
                        return false;
                    }
                }
                // A click decides where the keyboard goes: outside the overlay's monitor, to that app; on it, back
                // to the overlay.
                if matches!(
                    msg,
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN
                ) {
                    let out = h.is_outside(m.pt);
                    if out && !h.elsewhere {
                        h.push(HookEv::YieldInput);
                    }
                    h.elsewhere = out;
                    if out && !h.outside {
                        h.push(HookEv::Leave);
                    }
                    h.outside = out;
                    if !h.elsewhere {
                        h.fg_ref = GetForegroundWindow().0 as isize;
                    }
                }
                // A drag started here may end on another monitor. Forward that
                // release exactly once, without consuming it from Windows.
                if matches!(msg, WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP) {
                    let btn = if msg == WM_LBUTTONUP {
                        0
                    } else if msg == WM_RBUTTONUP {
                        1
                    } else {
                        2
                    };
                    if h.captured_buttons & (1 << btn) != 0 {
                        h.captured_buttons &= !(1 << btn);
                        let outside = h.outside;
                        h.push(HookEv::Button {
                            btn,
                            down: false,
                            outside,
                        });
                        if h.outside {
                            h.push(HookEv::Leave);
                        }
                    }
                    return false;
                }
                // On another monitor the mouse is just the mouse: clicks go to whatever is there.
                if h.outside && msg != WM_MOUSEMOVE {
                    return false;
                }
                match msg {
                    WM_MOUSEMOVE => {
                        let previous = h.pointer;
                        let was_outside = h.outside;
                        h.outside = h.is_outside(m.pt);
                        if h.outside {
                            if !was_outside {
                                h.push(HookEv::Leave);
                            }
                            return false;
                        }
                        h.point_at(m.pt);
                        if was_outside || previous != h.pointer {
                            h.push(HookEv::Move);
                        }
                        false
                    }
                    WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                        let btn = if msg == WM_LBUTTONDOWN {
                            0
                        } else if msg == WM_RBUTTONDOWN {
                            1
                        } else {
                            2
                        };
                        h.captured_buttons |= 1 << btn;
                        // A game or driver may have moved the cursor since the last move we saw.
                        h.point_at(m.pt);
                        h.push(HookEv::Button {
                            btn,
                            down: true,
                            outside: false,
                        });
                        true
                    }
                    WM_XBUTTONDOWN => h.side_button(m.mouseData, true),
                    WM_MOUSEWHEEL => {
                        let d = ((m.mouseData >> 16) as i16) as f32 / 120.0;
                        h.point_at(m.pt);
                        h.push(HookEv::Wheel(d));
                        true
                    }
                    WM_MOUSEHWHEEL => true, // the overlay has no use for it, but the game shouldn't get it either
                    _ => false,
                }
            })();
            if swallow {
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, w, l)
    }
}

/// Run `f` (a modal system dialog) with the hooks letting everything through.
pub fn with_hooks_passive<T>(f: impl FnOnce() -> T) -> T {
    hook().passive = true;
    let r = f();
    hook().passive = false;
    r
}

// ------------------------------------------------------------------------------------------------ window

const CLASS: PCWSTR = w!("InstantReplayOverlay");

thread_local! {
    static DISMISS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// Until construction succeeds, every failure must unwind the native window.
struct OpeningWindow(HWND);
impl Drop for OpeningWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.0);
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_CLOSE | WM_DISPLAYCHANGE | WM_DPICHANGED => {
                DISMISS.set(true);
                LRESULT(0)
            }
            WM_MOUSEACTIVATE
                if GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0 != 0 =>
            {
                LRESULT(MA_NOACTIVATE as isize)
            }
            WM_NCHITTEST => LRESULT(HTCLIENT as isize),
            WM_SETCURSOR => {
                SetCursor(LoadCursorW(None, IDC_ARROW).ok());
                LRESULT(1)
            }
            WM_ERASEBKGND => LRESULT(1),
            WM_APP_HOOK => LRESULT(0), // only here to wake the message loop
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

fn overlay_style(takes_focus: bool) -> WINDOW_EX_STYLE {
    let mut style = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP;
    if !takes_focus {
        style |= WS_EX_NOACTIVATE;
    }
    style
}

#[test]
fn overlay_mouse_activation_matches_open_mode() -> Result<()> {
    register_class();
    unsafe {
        for focus in [false, true] {
            let hwnd = CreateWindowExW(
                overlay_style(focus),
                CLASS,
                w!("Focus test"),
                WS_POPUP,
                0,
                0,
                16,
                16,
                None,
                None,
                Some(GetModuleHandleW(None)?.into()),
                None,
            )?;
            let result = SendMessageW(
                hwnd,
                WM_MOUSEACTIVATE,
                Some(WPARAM(hwnd.0 as usize)),
                Some(LPARAM(((WM_LBUTTONDOWN << 16) | HTCLIENT) as isize)),
            );
            DestroyWindow(hwnd)?;
            assert_eq!(
                result.0,
                if focus { MA_ACTIVATE } else { MA_NOACTIVATE } as isize
            );
        }
    }
    Ok(())
}

fn register_class() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassExW(&wc);
    });
}

// ------------------------------------------------------------------------------------------------ fonts

/// The first of these Windows fonts that exists.
///
/// Fonts are mapped read-only, once per run, instead of read into a fresh heap copy on every overlay open (about
/// 6 MB for the four faces). The mapping shares the pages Windows' font cache already holds, so it costs no
/// private memory while the overlay is hidden, and egui borrows the bytes without copying them.
fn load_font(names: &[&'static str]) -> Option<egui::FontData> {
    use std::collections::HashMap;
    type Mapped = HashMap<&'static str, Option<&'static [u8]>>;
    static MAPPED: Mutex<Option<Mapped>> = Mutex::new(None);
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    for &n in names {
        let path = format!("{dir}\\Fonts\\{n}");
        let mapped = *MAPPED
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(HashMap::new)
            .entry(n)
            .or_insert_with(|| map_file(&path));
        if let Some(b) = mapped {
            return Some(egui::FontData::from_static(b));
        }
        // Mapping failed (it shouldn't): fall back to reading the file.
        if let Ok(b) = std::fs::read(&path) {
            return Some(egui::FontData::from_owned(b));
        }
    }
    None
}

/// A read-only view of a whole file that lives for the rest of the run.
fn map_file(path: &str) -> Option<&'static [u8]> {
    use windows::Win32::Storage::FileSystem::*;
    use windows::Win32::System::Memory::*;
    unsafe {
        // Share delete too, so the file can still be replaced by rename (as updates do) while mapped.
        let h = CreateFileW(
            &HSTRING::from(path),
            FILE_GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .ok()?;
        let mut size = 0i64;
        let sized = GetFileSizeEx(h, &mut size).is_ok() && size > 0;
        let m = if sized {
            CreateFileMappingW(h, None, PAGE_READONLY, 0, 0, None).ok()
        } else {
            None
        };
        let _ = CloseHandle(h);
        let m = m?;
        let view = MapViewOfFile(m, FILE_MAP_READ, 0, 0, 0);
        // The view keeps the section alive.
        let _ = CloseHandle(m);
        if view.Value.is_null() {
            return None;
        }
        Some(std::slice::from_raw_parts(
            view.Value as *const u8,
            size as usize,
        ))
    }
}

fn setup_egui(ctx: &egui::Context) {
    ctx.options_mut(|o| o.input_options.max_double_click_delay = ui::CLICK_WINDOW.as_secs_f64());
    use egui::{FontDefinitions, FontFamily};
    use std::sync::Arc;
    let mut fonts = FontDefinitions::default();
    if let Some(f) = load_font(&["segoeui.ttf"]) {
        fonts.font_data.insert("segoe".into(), Arc::new(f));
        fonts
            .families
            .get_mut(&FontFamily::Proportional)
            .unwrap()
            .insert(0, "segoe".into());
    }
    let mut semi = vec![];
    if let Some(f) = load_font(&["seguisb.ttf", "segoeuib.ttf"]) {
        fonts.font_data.insert("segoe-semibold".into(), Arc::new(f));
        semi.push("segoe-semibold".to_string());
    }
    // Symbols (Ⓐ, ◀) not in Segoe UI come from Segoe UI Symbol, then egui's own fonts.
    if let Some(f) = load_font(&["seguisym.ttf"]) {
        fonts.font_data.insert("segoe-sym".into(), Arc::new(f));
        fonts
            .families
            .get_mut(&FontFamily::Proportional)
            .unwrap()
            .insert(1, "segoe-sym".into());
        semi.push("segoe-sym".into());
    }
    semi.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
    fonts
        .families
        .insert(FontFamily::Name("semibold".into()), semi);
    let mut ic = vec![];
    if let Some(f) = load_font(&["SegoeIcons.ttf", "segmdl2.ttf"]) {
        fonts.font_data.insert("icons".into(), Arc::new(f));
        ic.push("icons".to_string());
    }
    ic.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
    fonts.families.insert(FontFamily::Name("icons".into()), ic);
    // egui's bundled fonts are no longer compiled in (they were only fallbacks behind Segoe UI and Segoe UI
    // Symbol, which cover everything they did): anything asking for monospace gets the same faces.
    let prop = fonts.families[&FontFamily::Proportional].clone();
    fonts.families.insert(FontFamily::Monospace, prop);
    ctx.set_fonts(fonts);
    let mut v = egui::Visuals::dark();
    v.panel_fill = Color32::TRANSPARENT;
    v.window_fill = Color32::TRANSPARENT;
    ctx.set_visuals(v);
}

// ------------------------------------------------------------------------------------------------ overlay

pub struct Overlay {
    pub hwnd: HWND,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    swap: IDXGISwapChain1,
    dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    visual: IDCompositionVisual,
    /// The visual's clip (pixels), None = not set (whole surface).
    clip: Option<RECT>,
    /// What the previous frame drew (pixels).
    prev_bounds: Option<RECT>,
    rtv: ID3D11RenderTargetView,
    width: u32,
    height: u32,
    origin: (i32, i32),
    ppp: f32,
    egui: egui::Context,
    painter: Painter,
    nav: Nav,
    pub ui: UiState,
    pending: NavInput,
    events: Vec<Event>,
    hooks: Option<HookThread>,
    start: Instant,
    next_frame: Option<Instant>,
    last_status: Instant,
    /// The buffered second last drawn: a frame is due when it changes.
    shown_sec: u64,
    /// When the last frame was presented (pointer moves are coalesced against it).
    last_paint: Instant,
    /// When to look for a new video frame (player screen only). Polling is cheap; painting is not, so a frame is
    /// only drawn when the clip actually has a new picture.
    player_poll: Option<Instant>,
    rate_changed: Option<Instant>,
    /// Muting carries over to the next clip (each clip gets a new player).
    muted: bool,
    dead_key: Option<(u32, [u8; 256], usize)>,
    player: Option<Player>,
    image_job: Option<(PathBuf, std::thread::JoinHandle<Result<library::Thumb>>)>,
    image_wanted: Option<PathBuf>,
    /// Started the first time the library needs a thumbnail.
    thumbs: Option<Thumbnailer>,
    scan: Option<std::sync::mpsc::Receiver<library::Scan>>,
    /// Thumbnails asked for (done or not), so each clip is asked for once.
    thumb_requested: std::collections::HashSet<PathBuf>,
    thumb_tex: HashMap<PathBuf, (ID3D11Texture2D, u64)>,
    next_user_id: u64,
    prev_foreground: HWND,
    // The only window allowed to stay in front while we read gamepad input.
    pad_background: HWND,
    block_pad_repeat: bool,
    x_press: Option<PlayerX>,
    frames: u64,
}

enum PlayerX {
    OpenTrim,
    Replace(Instant),
}

// Consume X in the editor on release only. A direction cancels the tap,
// including when the press and chord arrive in different render passes.
fn player_shortcut(
    press: &mut Option<PlayerX>,
    input: &mut NavInput,
    code: u32,
    modified: bool,
    player: bool,
    can_trim: bool,
    trimming: bool,
) -> bool {
    let previous = press.take();
    if modified && player && matches!(code, PAD_LEFT | PAD_RIGHT) {
        if !trimming {
            input.frame_step += if code == PAD_LEFT { -1 } else { 1 };
        }
        return true;
    }
    match code {
        PAD_X if trimming => *press = Some(PlayerX::Replace(Instant::now())),
        PAD_X if can_trim => *press = Some(PlayerX::OpenTrim),
        PAD_X_TAP => match previous {
            Some(PlayerX::OpenTrim) if can_trim => input.trim = true,
            Some(PlayerX::Replace(at)) if trimming && at.elapsed() < Duration::from_millis(600) => {
                input.replace = true
            }
            _ => {}
        },
        PAD_LB => input.page -= 1,
        PAD_RB => input.page += 1,
        _ => return false,
    }
    true
}

#[test]
fn editor_shoulders_and_frame_chords_are_independent_of_replace() {
    let mut press = None;
    for editing in [false, true] {
        let mut send = |input: &mut NavInput, code, modified| {
            assert!(player_shortcut(
                &mut press, input, code, modified, true, !editing, editing
            ));
        };
        for (dir, shoulder, step) in [(PAD_LEFT, PAD_LB, -1), (PAD_RIGHT, PAD_RB, 1)] {
            let mut input = NavInput::default();
            send(&mut input, shoulder, false);
            assert_eq!((input.page, input.frame_step), (step, 0));
            let mut input = NavInput::default();
            send(&mut input, PAD_X, false);
            assert!(!input.replace && !input.trim && !input.pad_x);
            send(&mut input, dir, true);
            send(&mut input, PAD_X_TAP, false);
            assert_eq!(
                (input.page, input.frame_step),
                (0, if editing { 0 } else { step })
            );
            assert!(!input.replace && !input.trim && !input.pad_x);
        }
        let mut input = NavInput::default();
        send(&mut input, PAD_X, false);
        send(&mut input, PAD_X_TAP, false);
        assert_eq!((input.trim, input.replace), (!editing, editing));
    }
}

const PLAYER_TEX: u64 = 1;

/// Shortest gap between frames drawn only for pointer moves.
const MOVE_GAP: Duration = Duration::from_millis(8);

/// Whether a new engine status changes what the overlay shows. The buffered time and memory figures tick
/// constantly while recording; the UI repaints for those once a second on its own.
fn status_visible_change(a: &Status, b: &Status) -> bool {
    a.saving != b.saving
        || a.recording != b.recording
        || a.paused != b.paused
        || a.user_paused != b.user_paused
        || a.target != b.target
        || a.error != b.error
        || a.encoder != b.encoder
        || a.codec != b.codec
        || a.size != b.size
        || a.fps != b.fps
        || a.ram_limit != b.ram_limit
}

// Do not take focus from a game just because it is on another display.
// Explorer and known desktop apps can act on the same controller input.
fn desktop_pad_target(exe: &str, other_monitor: bool) -> bool {
    exe.eq_ignore_ascii_case("explorer.exe") || (other_monitor && crate::detect::is_shell(exe))
}

fn needs_pad_focus(fg: HWND, monitor: HMONITOR) -> bool {
    let other = unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) != monitor };
    crate::detect::window_info(fg).is_some_and(|w| desktop_pad_target(&w.exe, other))
}

fn clicked_background(clicked: HWND, current: HWND) -> HWND {
    if clicked == current {
        clicked
    } else {
        HWND::default()
    }
}

fn accepts_pad(overlay: HWND, background: HWND, foreground: HWND, elsewhere: bool) -> bool {
    !elsewhere && !foreground.is_invalid() && (foreground == overlay || foreground == background)
}

#[test]
fn controller_follows_desktop_focus_without_claiming_games() {
    assert!(desktop_pad_target("Explorer.EXE", true));
    assert!(desktop_pad_target("explorer.exe", false));
    assert!(desktop_pad_target("chrome.exe", true));
    assert!(!desktop_pad_target("game.exe", true));
    assert!(!desktop_pad_target("game.exe", false));
    let overlay = HWND(1usize as _);
    let explorer = HWND(2usize as _);
    let game = HWND(3usize as _);
    let none = HWND::default();
    // Opening from Explorer: Windows can grant or decline the request.
    assert!(accepts_pad(overlay, none, overlay, false));
    assert!(!accepts_pad(overlay, none, explorer, false));
    let fallback = clicked_background(explorer, explorer);
    assert!(accepts_pad(overlay, fallback, explorer, false));
    assert!(!accepts_pad(overlay, fallback, explorer, true));
    assert!(!accepts_pad(overlay, fallback, game, false));
    assert!(!accepts_pad(
        overlay,
        clicked_background(explorer, overlay),
        explorer,
        false
    ));
    // A click on a second monitor precedes the foreground change.
    assert!(!accepts_pad(overlay, none, overlay, true));
    assert!(!accepts_pad(overlay, game, game, true));
    assert!(!accepts_pad(overlay, game, explorer, true));
    // Alt+Tab, an in-progress switch and a return to the original game.
    assert!(!accepts_pad(overlay, game, explorer, false));
    assert!(!accepts_pad(overlay, game, none, false));
    assert!(accepts_pad(overlay, game, game, false));
    assert!(accepts_pad(overlay, game, overlay, false));
}

impl Overlay {
    pub fn open(
        monitor: HMONITOR,
        settings: &Settings,
        status: Status,
        pad_connected: bool,
    ) -> Result<Overlay> {
        register_class();
        unsafe {
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if !GetMonitorInfoW(monitor, &mut mi).as_bool() {
                return Err(Error::from(E_INVALIDARG));
            }
            let rc = mi.rcMonitor;
            let (w, h) = ((rc.right - rc.left) as u32, (rc.bottom - rc.top) as u32);
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            // Scale with the display but keep the layout comfortable on small and 4K screens alike.
            // (Height alone would make a portrait screen far too narrow, so the width caps it.)
            let ppp = (dx as f32 / 96.0)
                .max((h as f32 / 1200.0).min(w as f32 / 1920.0))
                .clamp(0.75, 3.0)
                .min(w as f32 / 1024.0)
                .min(h as f32 / 720.0);

            log!(
                "overlay: {}x{} at ({}, {}), scale {:.2}",
                w,
                h,
                rc.left,
                rc.top,
                ppp
            );
            DISMISS.set(false);
            let prev_foreground = GetForegroundWindow();
            let fullscreen = fullscreen_front(prev_foreground);
            let takes_focus = settings.overlay_takes_focus && !fullscreen;
            let ex = overlay_style(takes_focus);
            let hinst = GetModuleHandleW(None)?;
            let hwnd = CreateWindowExW(
                ex,
                CLASS,
                w!("RBSR - Rolling Buffer Screen Recorder"),
                WS_POPUP,
                rc.left,
                rc.top,
                w as i32,
                h as i32,
                None,
                None,
                Some(hinst.into()),
                None,
            )?;
            let opening = OpeningWindow(hwnd);
            if !crate::util::test_mode() && !settings.overlay_in_recordings {
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
            }

            let adapter = crate::d3d::adapter_for_monitor(monitor)?;
            let d = crate::d3d::create_device(&adapter, true)?;
            let (dev, ctx) = (d.device.clone(), d.context.clone());
            let dxgi_dev: IDXGIDevice = dev.cast()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                ..Default::default()
            };
            let swap = factory.CreateSwapChainForComposition(&dev, &desc, None)?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi_dev)?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;
            let rtv = make_rtv(&dev, &swap)?;
            let painter = Painter::new(&dev, &ctx)?;

            let egui = egui::Context::default();
            setup_egui(&egui);

            let hooks = HookThread::start()
                .ok_or_else(|| Error::new(E_FAIL, "Overlay input unavailable"))?;
            let desktop = !fullscreen && needs_pad_focus(prev_foreground, monitor);
            if GetForegroundWindow() != prev_foreground {
                return Err(Error::new(
                    E_ABORT,
                    "Foreground changed while opening overlay",
                ));
            }
            let activate = takes_focus || (pad_connected && desktop);
            let _ = ShowWindow(
                hwnd,
                if takes_focus {
                    SW_SHOW
                } else {
                    SW_SHOWNOACTIVATE
                },
            );
            if activate {
                let _ = SetForegroundWindow(hwnd);
            }

            let mut cur = POINT::default();
            let _ = GetCursorPos(&mut cur);
            let mut held = [0u64; 4];
            for vk in 1..256u32 {
                if GetAsyncKeyState(vk as i32) as u16 & 0x8000 != 0 {
                    held[(vk as usize >> 6) & 3] |= 1u64 << (vk & 63);
                }
            }
            {
                let mut hs = hook();
                hs.open = true;
                hs.passive = false;
                hs.binding = false;
                hs.events.clear();
                hs.bounds = rc;
                hs.pointer = (
                    (cur.x.clamp(rc.left, rc.right - 1)) as f64,
                    (cur.y.clamp(rc.top, rc.bottom - 1)) as f64,
                );
                hs.captured_buttons = 0;
                hs.outside =
                    !(cur.x >= rc.left && cur.x < rc.right && cur.y >= rc.top && cur.y < rc.bottom);
                hs.wake_hwnd = hwnd.0 as isize;
                // Keys already down (W while walking, the hotkey itself) count as held: their auto-repeats are
                // repeats, not fresh presses. Key-ups while the overlay was closed weren't seen, so start over.
                hs.held = held;
                hs.elsewhere = false;
                hs.fg_ref = GetForegroundWindow().0 as isize;
                hs.mon = monitor.0 as isize;
            }
            std::mem::forget(opening);

            let mut ui = UiState::new(settings.clone(), status);
            ui.native = (w, h);
            ui.pad_connected = pad_connected;
            ui.pad_sony = crate::pad::sony();
            ui.monitors = crate::d3d::monitors().len();
            let mut nav = Nav::new();
            nav.reset(Some(ui::home_focus(&ui)));
            Ok(Overlay {
                hwnd,
                dev,
                ctx,
                swap,
                dcomp,
                _target: target,
                visual,
                clip: None,
                prev_bounds: None,
                rtv,
                width: w,
                height: h,
                origin: (rc.left, rc.top),
                ppp,
                egui,
                painter,
                nav,
                ui,
                pending: NavInput::default(),
                events: Vec::new(),
                hooks: Some(hooks),
                start: Instant::now(),
                next_frame: Some(Instant::now()),
                last_status: Instant::now(),
                shown_sec: 0,
                last_paint: Instant::now(),
                player_poll: None,
                rate_changed: None,
                muted: false,
                dead_key: None,
                player: None,
                image_job: None,
                image_wanted: None,
                thumbs: None,
                scan: None,
                thumb_requested: Default::default(),
                thumb_tex: HashMap::new(),
                next_user_id: 100,
                pad_background: if desktop || GetForegroundWindow() == hwnd {
                    HWND::default()
                } else {
                    prev_foreground
                },
                block_pad_repeat: false,
                x_press: None,
                prev_foreground: if activate {
                    prev_foreground
                } else {
                    HWND::default()
                },
                frames: 0,
            })
        }
    }

    // ---------------------------------------------------------------- input

    fn pad_allowed(&self) -> bool {
        let elsewhere = {
            let h = hook();
            h.elsewhere || h.passive
        };
        accepts_pad(
            self.hwnd,
            self.pad_background,
            unsafe { GetForegroundWindow() },
            elsewhere,
        )
    }

    fn suspend_pad(&mut self) {
        self.pending = NavInput::default();
        self.nav.deferred = None;
        self.block_pad_repeat = true;
        self.x_press = None;
        self.ui.suspend_pad();
        self.wake();
    }

    fn sync_pad_focus(&mut self) -> bool {
        let allowed = self.pad_allowed();
        if allowed && self.ui.pad_suspended {
            self.ui.pad_suspended = false;
            self.wake();
        } else if !allowed && !self.ui.pad_suspended {
            self.suspend_pad();
        }
        allowed
    }

    // Mouse clicks are swallowed by the hook, so Windows cannot activate this
    // window for us. Request focus once on a deliberate return, never on a poll.
    fn reclaim_pad(&mut self) {
        let fg = unsafe { GetForegroundWindow() };
        if fg == self.hwnd || fg.is_invalid() {
            return;
        }
        let (elsewhere, monitor) = {
            let h = hook();
            (h.elsewhere || h.passive, HMONITOR(h.mon as _))
        };
        if elsewhere {
            return;
        }
        let explicit =
            unsafe { GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32 & WS_EX_NOACTIVATE.0 == 0 };
        if !fullscreen_front(fg)
            && (explicit || (self.ui.pad_connected && needs_pad_focus(fg, monitor)))
        {
            self.prev_foreground = fg;
            unsafe {
                let _ = SetForegroundWindow(self.hwnd);
            }
        }
        // A deliberate click routes the controller back even if Windows
        // refuses activation. Never extend this exception to a new window.
        let current = unsafe { GetForegroundWindow() };
        self.pad_background = clicked_background(fg, current);
        hook().fg_ref = current.0 as isize;
    }

    /// Controller input forwarded from the pad thread. `repeat`: an auto-repeat of a held direction.
    pub fn pad(&mut self, code: u32, repeat: bool, frame_modifier: bool) {
        if !self.sync_pad_focus() || (repeat && self.block_pad_repeat) {
            return;
        }
        if code >= PAD_PRESSURE {
            if self.ui.uses_pressure() {
                self.ui.pressure = ((code - PAD_PRESSURE) as f64 - 31.) / 31.;
                self.wake();
            }
            return;
        }
        if !repeat
            && matches!(
                code,
                PAD_LEFT | PAD_RIGHT | PAD_UP | PAD_DOWN | PAD_STICK_LEFT | PAD_STICK_RIGHT
            )
        {
            self.block_pad_repeat = false;
        }
        let p = &mut self.pending;
        if player_shortcut(
            &mut self.x_press,
            p,
            code,
            frame_modifier,
            self.ui.screen == Screen::Player,
            self.ui.can_trim(),
            self.ui.trimming(),
        ) {
            self.nav.keyboard_mode = true;
            self.wake();
            return;
        }
        let stick = matches!(code, PAD_STICK_LEFT | PAD_STICK_RIGHT);
        let code = match code {
            PAD_STICK_LEFT => PAD_LEFT,
            PAD_STICK_RIGHT => PAD_RIGHT,
            _ => code,
        };
        if matches!(code, PAD_UP | PAD_DOWN | PAD_LEFT | PAD_RIGHT) {
            p.stick = stick;
            // Several directions before the next frame: a fresh press among them wins.
            p.repeat = if p.dir.is_some() {
                p.repeat && repeat
            } else {
                repeat
            };
        }
        match code {
            PAD_UP => p.dir = Some(Dir::Up),
            PAD_DOWN => p.dir = Some(Dir::Down),
            PAD_LEFT => p.dir = Some(Dir::Left),
            PAD_RIGHT => p.dir = Some(Dir::Right),
            PAD_A => p.activate = true,
            PAD_B => p.back = true,
            PAD_X => {
                p.alt = true;
                p.pad_x = true;
            }
            PAD_Y => p.alt2 = true,
            PAD_MENU => p.menu = true,
            PAD_LT_ON | PAD_LT_OFF => self.ui.pad_lt = !self.ui.trimming() && code == PAD_LT_ON,
            PAD_RT_ON | PAD_RT_OFF => self.ui.pad_rt = !self.ui.trimming() && code == PAD_RT_ON,
            _ => {}
        }
        self.nav.keyboard_mode = true;
        self.wake();
    }

    pub fn set_pad_connected(&mut self, connected: bool, sony: bool, devices_changed: bool) {
        if devices_changed {
            self.x_press = None;
            self.ui.clear_pad_input();
            self.pending = NavInput::default();
            self.block_pad_repeat = true;
        }
        self.ui.pad_connected = connected;
        self.ui.pad_sony = sony;
        self.wake();
    }

    /// Draw a new frame as soon as possible (something the overlay shows has changed).
    pub fn wake(&mut self) {
        self.next_frame = Some(Instant::now());
    }

    /// Clips the composition visual to what is drawn, so Windows only blends that part of the monitor-sized
    /// surface over the game: on the home screen the bar and its fade (under half the screen) instead of the
    /// whole, mostly transparent, surface on every composed frame.
    ///
    /// The clip covers this frame and the previous one, and is set before Present: growing takes effect with the
    /// frame that needs it, shrinking only once the larger frame has been replaced. Returns true while the clip is
    /// still larger than this frame needs (one more frame will narrow it).
    fn update_clip(&mut self) -> bool {
        // Snap outwards to 64 px so small changes don't recommit every frame.
        let snap = |r: RECT| RECT {
            left: (r.left & !63).max(0),
            top: (r.top & !63).max(0),
            right: ((r.right + 63) & !63).min(self.width as i32),
            bottom: ((r.bottom + 63) & !63).min(self.height as i32),
        };
        let union = |a: Option<RECT>, b: Option<RECT>| match (a, b) {
            (Some(a), Some(b)) => Some(RECT {
                left: a.left.min(b.left),
                top: a.top.min(b.top),
                right: a.right.max(b.right),
                bottom: a.bottom.max(b.bottom),
            }),
            (a, b) => a.or(b),
        };
        let cur = self.painter.bounds.map(snap);
        let want = union(cur, self.prev_bounds).unwrap_or_default();
        self.prev_bounds = cur;
        if self.clip != Some(want) {
            let r = windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F {
                left: want.left as f32,
                top: want.top as f32,
                right: want.right as f32,
                bottom: want.bottom as f32,
            };
            unsafe {
                if self.visual.SetClip2(&r).is_ok() && self.dcomp.Commit().is_ok() {
                    self.clip = Some(want);
                } else {
                    self.clip = None;
                }
            }
        }
        Some(want) != cur.or(Some(RECT::default()))
    }

    fn rename_key(&mut self, vk: u32, mods: u32, repeat: bool) {
        let key = match VIRTUAL_KEY(vk as u16) {
            VK_BACK => Some(egui::Key::Backspace),
            VK_DELETE => Some(egui::Key::Delete),
            VK_LEFT => Some(egui::Key::ArrowLeft),
            VK_RIGHT => Some(egui::Key::ArrowRight),
            VK_HOME => Some(egui::Key::Home),
            VK_END => Some(egui::Key::End),
            VK_A if mods & 3 == 2 => Some(egui::Key::A),
            _ => None,
        };
        if let Some(key) = key {
            if self.dead_key.take().is_some() && key == egui::Key::Backspace {
                return;
            }
            let modifiers = Modifiers {
                shift: mods & 4 != 0,
                ctrl: mods & 2 != 0,
                command: mods & 2 != 0,
                ..Default::default()
            };
            for pressed in [true, false] {
                self.events.push(Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: pressed && repeat,
                    modifiers,
                });
            }
        } else if mods & 3 == 0 || mods & 3 == 3 {
            unsafe {
                let mut state = [0u8; 256];
                state[VK_SHIFT.0 as usize] = if mods & 4 != 0 { 128 } else { 0 };
                state[VK_CAPITAL.0 as usize] = (GetKeyState(VK_CAPITAL.0 as i32) & 1) as u8;
                if mods & 3 == 3 {
                    state[VK_CONTROL.0 as usize] = 128;
                    state[VK_MENU.0 as usize] = 128;
                }
                let layout =
                    GetKeyboardLayout(GetWindowThreadProcessId(GetForegroundWindow(), None));
                let id = layout.0 as usize;
                let current = (vk, state, id);
                let mut buf = [0u16; 8];
                let mut n = translate_key(&current, &mut buf, 4);
                if n < 0 && self.dead_key.is_none() {
                    self.dead_key = Some(current);
                    return;
                }
                if n != 0
                    && let Some(prev) = self.dead_key.take()
                    && prev.2 == id
                {
                    // Replay just this pair in a private Windows input queue.
                    // Never leave a dead accent pending in the foreground game.
                    if let Ok(worker) = std::thread::Builder::new().spawn(move || {
                        let mut text = [0u16; 8];
                        translate_key(&prev, &mut text, 0);
                        (translate_key(&current, &mut text, 0), text)
                    }) && let Ok((count, text)) = worker.join()
                    {
                        n = count;
                        buf = text;
                        if n < 0 {
                            self.dead_key = Some(current);
                        }
                    }
                }
                if n > 0 {
                    let text = String::from_utf16_lossy(&buf[..n as usize]);
                    if !text.chars().any(char::is_control) {
                        self.events.push(Event::Text(text));
                    }
                }
            }
        }
    }

    /// Pulls hook events. Returns actions that the hotkeys map to (close, save).
    fn drain_hooks(&mut self, hotkey_overlay: Hotkey, hotkey_save: Hotkey, out: &mut Vec<Action>) {
        let evs = {
            let mut h = hook();
            std::mem::take(&mut h.events)
        };
        if evs.is_empty() {
            return;
        }
        for (e, ptr) in evs {
            let pos = pos2(
                (ptr.0 as f32 - self.origin.0 as f32) / self.ppp,
                (ptr.1 as f32 - self.origin.1 as f32) / self.ppp,
            );
            match e {
                HookEv::Key { vk, mods, repeat } => {
                    if self.ui.rename.is_some() {
                        match VIRTUAL_KEY(vk as u16) {
                            VK_ESCAPE => self.pending.back = true,
                            VK_RETURN => self.pending.activate |= !repeat,
                            _ => self.rename_key(vk, mods, repeat),
                        }
                        continue;
                    }
                    if self.ui.capturing_hotkey.is_some() {
                        if vk == VK_ESCAPE.0 as u32 && mods == 0 {
                            self.ui.capturing_hotkey = None;
                        } else if (Hotkey { mods, vk }).bindable() {
                            self.ui.captured_key = Some(Hotkey { mods, vk });
                        }
                        // A plain letter or digit would be taken from every app (and the game): keep waiting.
                        continue;
                    }
                    let is_dir = matches!(
                        VIRTUAL_KEY(vk as u16),
                        VK_UP | VK_W | VK_DOWN | VK_S | VK_LEFT | VK_A | VK_RIGHT | VK_D | VK_TAB
                    );
                    let step_key = self.ui.screen == Screen::Player
                        && matches!(VIRTUAL_KEY(vk as u16), VK_OEM_COMMA | VK_OEM_PERIOD);
                    if repeat && !is_dir && !step_key {
                        // A held key acts once: holding the overlay hotkey a moment too long used to open the
                        // overlay and close it again, and holding Enter or Esc fired in a burst.
                        continue;
                    }
                    if hotkey_overlay.vk == vk && hotkey_overlay.mods == mods {
                        out.push(Action::Close);
                        continue;
                    }
                    if self.ui.settings.hotkey_screenshot == (Hotkey { vk, mods }) {
                        out.push(Action::Screenshot);
                        continue;
                    }
                    if hotkey_save.vk == vk && hotkey_save.mods == mods {
                        out.push(Action::QuickSave);
                        continue;
                    }
                    let p = &mut self.pending;
                    let had_dir = p.dir.is_some();
                    match VIRTUAL_KEY(vk as u16) {
                        VK_UP | VK_W => p.dir = Some(Dir::Up),
                        VK_DOWN | VK_S => p.dir = Some(Dir::Down),
                        VK_LEFT | VK_A => p.dir = Some(Dir::Left),
                        VK_RIGHT | VK_D => p.dir = Some(Dir::Right),
                        VK_RETURN | VK_SPACE => p.activate = true,
                        VK_ESCAPE | VK_BACK => p.back = true,
                        VK_PRIOR | VK_Q => p.page -= 1,
                        VK_NEXT | VK_E => p.page += 1,
                        VK_OEM_COMMA if step_key => p.frame_step = -1,
                        VK_OEM_PERIOD if step_key => p.frame_step = 1,
                        VK_V if self.ui.screen == Screen::Player => p.menu = true,
                        VK_T => p.trim = true,
                        VK_F2 => p.rename = true,
                        VK_DELETE => p.alt = true,
                        VK_F if self.ui.trimming() => p.menu = true,
                        VK_X if self.ui.trimming() => p.replace = true,
                        VK_F | VK_Y => p.alt2 = true,
                        VK_TAB => p.dir = Some(if mods & 4 != 0 { Dir::Up } else { Dir::Down }),
                        _ => {}
                    }
                    if is_dir {
                        p.stick = false;
                        // A fresh press in the same frame as a repeat counts as fresh.
                        p.repeat = if had_dir { p.repeat && repeat } else { repeat };
                    }
                    self.nav.keyboard_mode = true;
                }
                HookEv::Leave => {
                    self.ui.pointer_left();
                    self.events.push(Event::PointerGone);
                }
                HookEv::Move => {
                    self.ui.reveal_mouse_controls();
                    self.nav.mouse_used();
                    self.events.push(Event::PointerMoved(pos));
                }
                // Both clicks may already be queued when switching away and
                // back quickly. Still discard any intervening held input.
                HookEv::YieldInput => {
                    self.dead_key = None;
                    self.suspend_pad();
                }
                HookEv::Dismiss => {
                    out.push(Action::Close);
                    return;
                }
                HookEv::Button { btn, down, outside } => {
                    let pos = if outside { pos2(-1., -1.) } else { pos };
                    if down
                        && (self.ui.pad_suspended || (self.ui.pad_connected && !self.pad_allowed()))
                    {
                        self.reclaim_pad();
                        self.sync_pad_focus();
                    }
                    let button = match btn {
                        0 => PointerButton::Primary,
                        1 => PointerButton::Secondary,
                        _ => PointerButton::Middle,
                    };
                    let on_video = self.ui.right_zone.is_some_and(|r| r.contains(pos));
                    if btn == 1 && down && !on_video {
                        self.pending.back = true; // right click = back (the video handles its own)
                    }
                    self.events.push(Event::PointerButton {
                        pos,
                        button,
                        pressed: down,
                        modifiers: Modifiers::NONE,
                    });
                }
                HookEv::Wheel(d) => {
                    self.events.push(Event::PointerMoved(pos));
                    self.nav.mouse_used();
                    self.events.push(Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Line,
                        delta: vec2(0.0, d),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: Modifiers::NONE,
                    });
                }
            }
        }
        self.wake();
    }

    /// When the next frame is due (None = wait for input).
    pub fn deadline(&self) -> Option<Instant> {
        if DISMISS.get() {
            return Some(Instant::now());
        }
        {
            let h = hook();
            if !h.events.is_empty() {
                // Pointer moves alone while Windows draws the cursor only change hover highlights: one frame per
                // MOVE_GAP is plenty, instead of one per refresh (240 full-monitor frames a second on a 240 Hz
                // display while the mouse moves). Keys and clicks stay immediate.
                if h.events.iter().all(|(e, _)| matches!(e, HookEv::Move)) {
                    return Some(self.last_paint + MOVE_GAP);
                }
                return Some(Instant::now());
            }
        }
        let status = self.last_status + Duration::from_millis(250);
        let mut d = self.next_frame.map(|n| n.min(status)).unwrap_or(status);
        if let Some(p) = self.player_poll {
            d = d.min(p);
        }
        Some(d)
    }

    // ---------------------------------------------------------------- frame

    /// Draws a frame if one is due. Returns the actions the app must carry out.
    pub fn frame(&mut self, status: Option<Status>) -> Vec<Action> {
        if DISMISS.get() {
            return vec![Action::Close];
        }
        let fg = unsafe { GetForegroundWindow() };
        let switched = {
            let h = hook();
            !h.passive
                && !h.elsewhere
                && !fg.is_invalid()
                && !h.owns_foreground(fg)
                && unsafe { MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST) }.0 as isize == h.mon
        };
        if switched {
            return vec![Action::Close];
        }
        let mut out = Vec::new();
        let (hk_o, hk_s) = (
            self.ui.settings.hotkey_overlay,
            self.ui.settings.hotkey_save,
        );
        // An outside click or task switch can race a queued pad press.
        // Check before merging the independent keyboard/mouse events.
        if self.ui.pad_connected
            && (self.next_frame.is_some_and(|t| t <= Instant::now())
                || self.ui.pad_lt
                || self.ui.pad_rt
                || self.last_status.elapsed() >= Duration::from_millis(250))
        {
            self.sync_pad_focus();
        }
        self.drain_hooks(hk_o, hk_s, &mut out);
        let now = Instant::now();
        // Input, an egui repaint request or a wake() made a frame due. The 250 ms status poll alone does not: it
        // only paints when something on screen would change (and when the buffered time shown reaches a new
        // second), instead of redrawing the whole monitor-sized overlay 4 times a second.
        let mut repaint = self.next_frame.is_some_and(|n| n <= now);
        if let Some(s) = status {
            if status_visible_change(&self.ui.status, &s)
                || s.buffered_now() as u64 != self.shown_sec
            {
                repaint = true;
            }
            self.ui.status = s;
            self.last_status = now;
        }
        if !out.is_empty() {
            return out;
        }
        for _ in 0..512 {
            let Some(rx) = &self.scan else { break };
            use library::Scan;
            use std::sync::mpsc::TryRecvError;
            match rx.try_recv() {
                Ok(Scan::Listing(clips)) => {
                    self.ui.replace_listing(&mut self.nav, clips);
                    self.ui.loading = false;
                    self.ui.scan_failed = false;
                }
                Ok(Scan::Duration(i, path, d)) => {
                    if let Some(c) = self.ui.clips.get_mut(i).filter(|c| c.path == path) {
                        c.secs = d;
                    } else if let Some(c) = self
                        .ui
                        .clips
                        .iter_mut()
                        .take(i)
                        .rev()
                        .find(|c| c.path == path)
                    {
                        c.secs = d;
                    }
                }
                Ok(Scan::Done) => self.scan = None,
                Err(TryRecvError::Empty) => break,
                _ => {
                    self.scan = None;
                    self.ui.loading = false;
                    self.ui.scan_failed = true;
                    self.ui.notice("Could not read the clips folder");
                }
            }
            repaint = true;
        }
        // Thumbnails that finished.
        while let Some(Ok(t)) = self.thumbs.as_ref().map(|t| t.rx.try_recv()) {
            repaint = true;
            if !self.thumb_requested.contains(&t.path) || self.ui.thumbs.contains_key(&t.path) {
                continue;
            }
            if let Ok(srv_tex) = Self::upload_bgra(&self.dev, &t.pixels, t.w, t.h) {
                let id = self.next_user_id;
                self.next_user_id += 1;
                self.painter.user.insert(id, srv_tex.1);
                self.ui.thumbs.insert(t.path.clone(), (id, t.w, t.h));
                self.thumb_tex.insert(t.path, (srv_tex.0, id));
            }
        }
        // Some unsupported or damaged clips fail asynchronously after SetSource succeeded.
        if self.player.as_ref().is_some_and(Player::failed) {
            self.player = None;
            self.ui.player = None;
            self.painter.user.remove(&PLAYER_TEX);
            self.ui.return_to_library(&mut self.nav);
            self.ui
                .notice("Could not decode this clip. Check the file and codec.");
            repaint = true;
        }
        // Player frame.
        if let Some(p) = &mut self.player {
            let new_picture = p.update();
            repaint |= new_picture;
            let playing = p.playing();
            let seeking = p.seeking();
            let duration = p.duration();
            if self.ui.screen == Screen::Player {
                // Looking twice per 60 fps picture keeps them evenly spaced; a paused clip only needs to notice
                // seeks (more often just after a speed change, which can restart it).
                let switching = self
                    .rate_changed
                    .is_some_and(|at| at.elapsed() < Duration::from_millis(160));
                let gap = if playing || switching {
                    8
                } else if seeking {
                    16
                } else {
                    50
                };
                self.player_poll = Some(now + Duration::from_millis(gap));
            } else {
                self.player_poll = None;
            }
            if let Some((_, srv, w, h)) = &p.texture {
                self.painter.user.insert(PLAYER_TEX, srv.clone());
                let pv = self.ui.player.get_or_insert(ui::PlayerView {
                    seeking,
                    tex: None,
                    time: 0.0,
                    duration: 0.0,
                    playing: true,
                    muted: false,
                });
                pv.tex = Some((PLAYER_TEX, *w, *h));
            }
            // Some containers report the last sample timestamp at EOF,
            // slightly before the actual duration. Use the logical end in the editor.
            let time = if self.ui.trimming() && !playing && !seeking && p.ended() {
                duration
            } else {
                p.time()
            };
            // The clock moves on every look, so on its own it only repaints when no picture has for a while (a still
            // scene is one long-held picture). The trim editor watches the clock to stop at the end marker.
            let stale = Duration::from_millis(if self.ui.trimming() { 20 } else { 40 });
            let clock_due = !playing || now - self.last_paint >= stale;
            if let Some(pv) = &mut self.ui.player {
                repaint |= pv.playing != playing
                    || (pv.time != time && clock_due)
                    || pv.seeking != seeking
                    || pv.duration != duration;
                pv.time = time;
                pv.seeking = seeking;
                pv.duration = duration;
                pv.playing = playing;
                pv.muted = p.muted();
            } else {
                self.ui.player = Some(ui::PlayerView {
                    seeking,
                    tex: None,
                    time,
                    duration,
                    playing,
                    muted: p.muted(),
                });
            }
        } else {
            self.player_poll = None;
        }
        if self
            .image_job
            .as_ref()
            .is_some_and(|(_, job)| job.is_finished())
        {
            let (path, job) = self.image_job.take().unwrap();
            let result = job.join();
            if self.image_wanted.as_ref() == Some(&path) {
                self.image_wanted = None;
                let image = result.ok().and_then(Result::ok).and_then(|img| {
                    let (_, srv) = Self::upload_bgra(&self.dev, &img.pixels, img.w, img.h).ok()?;
                    self.painter.user.insert(PLAYER_TEX, srv);
                    Some(ui::PlayerView {
                        tex: Some((PLAYER_TEX, img.w, img.h)),
                        time: 0.,
                        duration: 0.,
                        playing: false,
                        seeking: false,
                        muted: false,
                    })
                });
                self.ui.player = image;
                if self.ui.player.is_none() {
                    self.ui.return_to_library(&mut self.nav);
                    self.ui.notice("Could not open this screenshot.");
                }
                repaint = true;
            }
        }
        // Decode at most one PNG at a time. Rapid next/previous presses
        // replace the pending path rather than queuing full-size images.
        if self.image_job.is_none()
            && let Some(path) = self.image_wanted.clone()
        {
            let src = path.clone();
            match std::thread::Builder::new()
                .name("ir-photo".into())
                .spawn(move || crate::screenshot::load(src))
            {
                Ok(job) => self.image_job = Some((path, job)),
                Err(_) => {
                    self.image_wanted = None;
                    self.ui.return_to_library(&mut self.nav);
                    self.ui.notice("Could not load screenshot.");
                    repaint = true;
                }
            }
        }
        if self.image_job.is_some() {
            let due = now + Duration::from_millis(16);
            self.player_poll = Some(self.player_poll.map_or(due, |t| t.min(due)));
        }
        if !repaint {
            return out;
        }

        let input = std::mem::take(&mut self.pending);
        self.nav.begin(input);

        let screen = Rect::from_min_size(
            Pos2::ZERO,
            vec2(self.width as f32 / self.ppp, self.height as f32 / self.ppp),
        );
        let mut raw = egui::RawInput {
            screen_rect: Some(screen),
            time: Some(self.start.elapsed().as_secs_f64()),
            focused: true,
            events: std::mem::take(&mut self.events),
            ..Default::default()
        };
        raw.viewports
            .entry(egui::ViewportId::ROOT)
            .or_default()
            .native_pixels_per_point = Some(self.ppp);
        raw.max_texture_side = Some(8192);

        let prior_rate = self.ui.rate;
        let mut view = self.ui.view_key();
        self.nav.take_reset();
        let mut full = self.pass(raw);
        // The screen changed during the pass (a panel opened or closed, a tab or the player switched): what was
        // drawn is the old screen cut short, often just an empty card. Draw the new one now, in this same frame.
        // Before, the half-drawn frame stayed up until the next input or the next buffered second (about a second
        // with a controller, which sends nothing while idle).
        for _ in 0..3 {
            let reset = self.nav.take_reset();
            let now_view = self.ui.view_key();
            if !reset && now_view == view {
                break;
            }
            view = now_view;
            // Start the library worker before drawing the loading state.
            if self
                .ui
                .actions
                .iter()
                .any(|a| matches!(a, Action::RefreshLibrary))
            {
                self.ui
                    .actions
                    .retain(|a| !matches!(a, Action::RefreshLibrary));
                self.refresh_library();
            }
            self.nav.begin(NavInput::default());
            let mut raw = egui::RawInput {
                screen_rect: Some(screen),
                time: Some(self.start.elapsed().as_secs_f64()),
                focused: true,
                ..Default::default()
            };
            raw.viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .native_pixels_per_point = Some(self.ppp);
            raw.max_texture_side = Some(8192);
            let mut next = self.pass(raw);
            // Keep the first pass's texture uploads (font glyphs it laid out), in order.
            let mut td = std::mem::take(&mut full.textures_delta);
            td.append(std::mem::take(&mut next.textures_delta));
            next.textures_delta = td;
            full = next;
        }
        hook().binding = self.ui.capturing_hotkey.is_some();
        if self.ui.rename.is_none() {
            self.dead_key = None;
        }
        // Start the decoder transition before painting and waiting for vblank.
        if self.ui.screen != Screen::Player {
            self.ui.rate = 1.;
        }
        let rate_changed = prior_rate != self.ui.rate;
        if rate_changed && let Some(p) = &self.player {
            let start = hold_starts_playback(prior_rate, self.ui.rate, p.playing());
            p.set_rate(self.ui.rate);
            if start {
                p.resume();
            }
            self.rate_changed = Some(Instant::now());
        }
        let prims = self
            .egui
            .tessellate(std::mem::take(&mut full.shapes), full.pixels_per_point);
        let shrink_pending;
        unsafe {
            if let Err(e) = self.painter.paint(
                &self.rtv,
                self.width,
                self.height,
                self.ppp,
                &prims,
                &full.textures_delta,
            ) {
                log!("overlay paint failed: {e}");
            }
            full.textures_delta.clear();
            shrink_pending = self.update_clip();
            let hr = self.swap.Present(1, DXGI_PRESENT(0));
            if self.frames < 3 || hr.is_err() {
                log!(
                    "overlay frame {} present {:?}, {} prims",
                    self.frames,
                    hr,
                    prims.len()
                );
            }
            self.frames += 1;
            if hr.is_err() {
                return vec![Action::Close];
            }
            self.last_paint = now;
            self.shown_sec = self.ui.status.buffered_now() as u64;
        }
        let delay = full
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|v| v.repaint_delay)
            .unwrap_or(Duration::MAX);
        self.next_frame = if delay < Duration::from_secs(5) {
            Some(now + delay.max(Duration::from_millis(8)))
        } else {
            None
        };
        if self.scan.is_some() && self.ui.screen == Screen::Library {
            let due = now + Duration::from_millis(24);
            self.next_frame = Some(self.next_frame.map_or(due, |at| at.min(due)));
        }
        if self.nav.deferred.is_some() {
            self.next_frame = Some(now);
        }
        if shrink_pending {
            // Narrow the clip to this frame's content shortly (a frame later, so the bigger previous frame is never
            // cut off while it may still be on screen).
            let soon = now + Duration::from_millis(100);
            self.next_frame = Some(self.next_frame.map_or(soon, |n| n.min(soon)));
        }

        // Actions the overlay handles itself.
        let mut player_changed = rate_changed;
        let mut handled = false;
        for a in std::mem::take(&mut self.ui.actions) {
            // Everything but `other` below changes what the overlay shows (a library listing, a removed clip, the
            // app picker): draw again for it instead of waiting for the next input.
            handled |= !matches!(
                a,
                Action::Save(_)
                    | Action::SaveFull
                    | Action::Close
                    | Action::ApplySettings
                    | Action::ChooseFolder
                    | Action::PauseRecording(_)
            );
            if matches!(
                a,
                Action::Play(_)
                    | Action::ScrubPause(_)
                    | Action::TogglePlay
                    | Action::Step(_)
                    | Action::Seek(_)
                    | Action::Volume(_)
                    | Action::ToggleMute
            ) {
                player_changed = true;
            }
            match a {
                Action::RefreshLibrary => self.refresh_library(),
                Action::Play(p) => {
                    self.rate_changed = None;
                    self.ui.rate = 1.;
                    self.player = None;
                    self.ui.player = None;
                    self.painter.user.remove(&PLAYER_TEX);
                    self.image_wanted = None;
                    if library::is_image(&p) {
                        self.image_wanted = Some(p);
                        continue;
                    }
                    match Player::open_with_playback(&self.dev, &p, self.ui.review.is_none()) {
                        Ok(pl) => {
                            pl.set_volume(self.ui.settings.player_volume);
                            pl.set_muted(self.muted);
                            self.player = Some(pl);
                        }
                        Err(e) => {
                            log!("player: {e}");
                            self.ui
                                .notice("Could not play this clip. Check the file and codec.");
                            self.ui.return_to_library(&mut self.nav);
                        }
                    }
                }
                Action::Trim(_, _, _, Some(_), _) => {
                    // Release Media Foundation's read lock, retaining the last
                    // rendered frame until the replacement finishes.
                    self.player = None;
                    out.push(a);
                }
                Action::StopPlayer => {
                    self.image_wanted = None;
                    self.player = None;
                    self.ui.player = None;
                    self.painter.user.remove(&PLAYER_TEX);
                }
                Action::ScrubPause(paused) => {
                    if let Some(p) = &self.player {
                        if paused {
                            p.pause();
                        } else {
                            p.resume();
                        }
                    }
                }
                Action::TogglePlay => {
                    if let Some(p) = &self.player {
                        p.toggle();
                    }
                }
                Action::Step(forward) => {
                    if let Some(p) = &self.player
                        && let Err(e) = p.step(forward)
                    {
                        log!("player: frame step failed: {e}");
                    }
                }
                Action::Seek(t) => {
                    if let Some(p) = &self.player {
                        p.seek(t.clamp(0.0, p.duration().max(0.0)));
                    }
                }
                Action::Volume(v) => {
                    if let Some(p) = &self.player {
                        p.set_volume(v);
                        if v > 0.0 && p.muted() {
                            self.muted = false;
                            p.set_muted(false);
                        }
                    }
                }
                Action::ToggleMute => {
                    if let Some(p) = &self.player {
                        self.muted = !p.muted();
                        p.set_muted(self.muted);
                    }
                }
                Action::Rename(path, name) => {
                    match library::rename(&path, &name) {
                        Ok(dest) => {
                            self.ui.rename = None;
                            if self.ui.settings.favourites.remove(&path) {
                                self.ui.settings.favourites.insert(dest.clone());
                                out.push(Action::Favourites);
                            }
                            if let Some(c) = self.ui.clips.iter_mut().find(|c| c.path == path) {
                                c.path = dest;
                                c.name = name;
                            }
                            if let Some((_, id)) = self.thumb_tex.remove(&path) {
                                self.painter.user.remove(&id);
                            }
                            self.thumb_requested.remove(&path);
                            self.ui.thumbs.remove(&path);
                            self.refresh_library();
                        }
                        Err(msg) => {
                            if let Some(edit) = self.ui.rename.as_mut() {
                                edit.error = Some(msg.into());
                            }
                        }
                    }
                    self.wake();
                }
                Action::Delete(p) => {
                    if library::delete_to_recycle_bin(&p) {
                        if self.ui.settings.favourites.remove(&p) {
                            out.push(Action::Favourites);
                        }
                        self.ui
                            .update_listing(&mut self.nav, |clips| clips.retain(|c| c.path != p));
                        // A pending directory snapshot can still contain the deleted file.
                        if self.ui.loading {
                            self.refresh_library();
                        }
                        // Free its thumbnail's texture now rather than when the overlay closes.
                        if let Some((_, id)) = self.thumb_tex.remove(&p) {
                            self.painter.user.remove(&id);
                        }
                        self.ui.thumbs.remove(&p);
                        self.thumb_requested.remove(&p);
                        self.ui.notice("File removed");
                    } else {
                        self.ui.notice(
                            "Could not delete the file. Check permissions or close other players.",
                        );
                    }
                }

                Action::OpenFolder => library::open_folder(&self.ui.settings.save_dir),
                Action::RequestApps => {
                    let mut list = crate::detect::audio_app_candidates();
                    list.retain(|(exe, _)| {
                        !self
                            .ui
                            .settings
                            .extra_apps
                            .iter()
                            .any(|a| a.eq_ignore_ascii_case(exe))
                    });
                    self.ui.app_picker = Some(list);
                    self.nav.reset(Some(Id::unique(("pick", 0usize))));
                }
                other => out.push(other),
            }
        }
        self.request_thumbs();
        if handled {
            let soon = now + Duration::from_millis(8);
            self.next_frame = Some(self.next_frame.map_or(soon, |n| n.min(soon)));
        }
        if player_changed {
            // Show the new play / mute state (the clip may have no new picture to trigger a frame), and look for
            // the frame a seek or play brings straight away.
            let soon = now + Duration::from_millis(16);
            self.next_frame = Some(self.next_frame.map_or(soon, |n| n.min(soon)));
            if self.player.is_some() {
                self.player_poll = Some(now);
            }
        }
        out
    }

    /// One egui pass over the current screen.
    fn pass(&mut self, raw: egui::RawInput) -> egui::FullOutput {
        let (ui_state, nav) = (&mut self.ui, &mut self.nav);
        self.egui.run_pass(raw, |ctx| ui::draw(ctx, ui_state, nav))
    }

    pub fn invalidate_thumbnail(&mut self, path: &std::path::Path) {
        if let Some((_, id)) = self.thumb_tex.remove(path) {
            self.painter.user.remove(&id);
        }
        self.ui.thumbs.remove(path);
        self.thumb_requested.remove(path);
    }

    pub fn refresh_library(&mut self) {
        if !matches!(self.ui.screen, Screen::Library | Screen::Player) {
            return;
        }
        self.ui.loading = true;
        self.ui.scan_failed = false;
        self.scan = Some(library::scan(self.ui.settings.save_dir.clone()));
        self.wake();
    }

    fn request_thumbs(&mut self) {
        // Bound GPU texture use even when scrolling through thousands of clips.
        if self.ui.screen == Screen::Library && self.thumb_tex.len() > 96 {
            let near: std::collections::HashSet<_> = self.ui.want_thumbs.iter().collect();
            self.thumb_tex.retain(|p, (_, id)| {
                if near.contains(p) {
                    return true;
                }
                self.painter.user.remove(id);
                self.ui.thumbs.remove(p);
                self.thumb_requested.remove(p);
                false
            });
        }
        let want = std::mem::take(&mut self.ui.want_thumbs);
        if want.is_empty() && self.thumb_requested.is_empty() {
            return;
        }
        let near: std::collections::HashSet<_> = want.iter().cloned().collect();
        self.thumb_requested.retain(|p| near.contains(p));
        let added: Vec<_> = want
            .into_iter()
            .filter(|p| !self.ui.thumbs.contains_key(p) && self.thumb_requested.insert(p.clone()))
            .collect();
        if self.thumbs.is_some() || !added.is_empty() {
            self.thumbs
                .get_or_insert_with(Thumbnailer::new)
                .request(&near, added);
        }
    }

    fn upload_bgra(
        dev: &ID3D11Device,
        px: &[u8],
        w: u32,
        h: u32,
    ) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
        // CreateTexture2D reads w * h * 4 bytes from px.
        if w == 0 || h == 0 || px.len() < w as usize * h as usize * 4 {
            return Err(Error::from(E_INVALIDARG));
        }
        unsafe {
            let d = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: px.as_ptr() as *const _,
                SysMemPitch: w * 4,
                SysMemSlicePitch: 0,
            };
            let mut tex = None;
            dev.CreateTexture2D(&d, Some(&init), Some(&mut tex))?;
            let tex = tex.unwrap();
            let mut srv = None;
            dev.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
            Ok((tex, srv.unwrap()))
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            {
                let mut h = hook();
                h.open = false;
                h.events.clear();
                h.wake_hwnd = 0;
            }
            // Stops the hook thread and unhooks (waits for it, which takes a message round trip).
            self.hooks = None;
            self.player = None;
            // The preference may have changed since opening. Never steal focus
            // back from another app the user switched to while we were open.
            if GetForegroundWindow() == self.hwnd
                && !self.prev_foreground.is_invalid()
                && IsWindow(Some(self.prev_foreground)).as_bool()
            {
                let _ = SetForegroundWindow(self.prev_foreground);
            }
            let _ = DestroyWindow(self.hwnd);
            self.ctx.ClearState();
            self.ctx.Flush();
        }
    }
}

fn make_rtv(dev: &ID3D11Device, swap: &IDXGISwapChain1) -> Result<ID3D11RenderTargetView> {
    unsafe {
        let bb: ID3D11Texture2D = swap.GetBuffer(0)?;
        let mut rtv = None;
        dev.CreateRenderTargetView(&bb, None, Some(&mut rtv))?;
        Ok(rtv.unwrap())
    }
}

// Pad codes posted by the controller thread (wParam of WM_APP_PAD).
pub const PAD_UP: u32 = 1;
pub const PAD_DOWN: u32 = 2;
pub const PAD_LEFT: u32 = 3;
pub const PAD_RIGHT: u32 = 4;
pub const PAD_A: u32 = 5;
pub const PAD_B: u32 = 6;
pub const PAD_X: u32 = 7;
pub const PAD_Y: u32 = 8;
pub const PAD_LB: u32 = 9;
pub const PAD_RB: u32 = 10;
pub const PAD_MENU: u32 = 11;
pub const PAD_LT_ON: u32 = 12;
pub const PAD_LT_OFF: u32 = 13;
pub const PAD_RT_ON: u32 = 14;
pub const PAD_RT_OFF: u32 = 15;
pub const PAD_STICK_LEFT: u32 = 16;
pub const PAD_STICK_RIGHT: u32 = 17;
pub const PAD_X_TAP: u32 = 18;
pub const PAD_PRESSURE: u32 = 32;

/// Holding for 2x or 0.5x on a paused clip starts it. Letting go only returns to normal speed: the clip keeps
/// playing (asked for on purpose, so don't "restore" the pause here).
fn hold_starts_playback(from: f64, to: f64, playing: bool) -> bool {
    from == 1. && to != 1. && !playing
}

#[test]
fn speed_hold_starts_a_paused_clip_and_leaves_it_playing() {
    assert!(hold_starts_playback(1., 2., false));
    assert!(hold_starts_playback(1., 0.5, false));
    assert!(!hold_starts_playback(1., 2., true));
    // Swapping triggers, and letting go.
    assert!(!hold_starts_playback(2., 0.5, true));
    assert!(!hold_starts_playback(2., 1., true));
    assert!(!hold_starts_playback(2., 1., false));
}

/// Translate with the active layout, including its layout-specific scan codes.
fn translate_key(key: &(u32, [u8; 256], usize), buf: &mut [u16; 8], flags: u32) -> i32 {
    unsafe {
        let layout = HKL(key.2 as *mut _);
        ToUnicodeEx(
            key.0,
            MapVirtualKeyExW(key.0, MAPVK_VK_TO_VSC, Some(layout)),
            &key.1,
            buf,
            flags,
            Some(layout),
        )
    }
}

/// True when the window covers its whole monitor (a fullscreen game rather than the desktop).
fn fullscreen_front(w: HWND) -> bool {
    unsafe {
        if w.0.is_null() || w == GetShellWindow() || w == GetDesktopWindow() {
            return false;
        }
        let mut wr = RECT::default();
        if GetWindowRect(w, &mut wr).is_err() {
            return false;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(MonitorFromWindow(w, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() {
            return false;
        }
        let m = mi.rcMonitor;
        wr.left <= m.left && wr.top <= m.top && wr.right >= m.right && wr.bottom >= m.bottom
    }
}

#[cfg(test)]
mod visual;

#[test]
fn mouse_bursts_preserve_click_location() {
    let mut h = HookState {
        fg_ref: 1,
        ..Default::default()
    };
    assert!(h.owns_foreground(HWND(1usize as _)));
    assert!(!h.owns_foreground(HWND(2usize as _)));
    assert!(!h.owns_foreground(HWND::default()));
    for i in 0..8000 {
        h.pointer = (i as f64, 20.);
        h.push(HookEv::Move);
    }
    h.push(HookEv::Button {
        btn: 0,
        down: true,
        outside: false,
    });
    h.pointer = (10., 10.);
    h.push(HookEv::Move);
    assert_eq!(h.events.len(), 3);
    assert_eq!(h.events[1].1, (7999., 20.));
}

#[test]
#[ignore = "briefly opens the overlay on an interactive Windows desktop"]
fn overlay_desktop_roundtrip() {
    use windows::Win32::System::Com::*;
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
        let fg = GetForegroundWindow();
        let monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST);
        let mut before = RECT::default();
        GetClipCursor(&mut before).unwrap();
        for msg in [WM_DISPLAYCHANGE, WM_DPICHANGED, WM_CLOSE] {
            let mut overlay =
                Overlay::open(monitor, &Settings::default(), Status::default(), false).unwrap();
            assert!(overlay.frame(Some(Status::default())).is_empty());
            overlay.set_pad_connected(true, true, true);
            assert!(overlay.ui.pad_connected && overlay.ui.pad_sony);
            overlay.ui.pad_rt = true;
            overlay.ui.pressure = 1.;
            overlay.set_pad_connected(true, false, true);
            assert!(!overlay.ui.pad_sony && !overlay.ui.pad_rt && overlay.ui.pressure == 0.);
            overlay.set_pad_connected(false, false, true);
            assert!(!overlay.ui.pad_connected);
            assert_eq!(GetForegroundWindow(), fg);
            let hwnd = overlay.hwnd;
            SendMessageW(hwnd, msg, None, None);
            assert!(matches!(overlay.frame(None).as_slice(), [Action::Close]));
            drop(overlay);
            assert!(!IsWindow(Some(hwnd)).as_bool());
            assert!(!hook().open);
            let mut after = RECT::default();
            GetClipCursor(&mut after).unwrap();
            assert_eq!(before, after);
        }
        CoUninitialize();
    }
}

#[test]
fn keyboard_routes_windows_shortcuts_and_overlay_keys() {
    for (key, mods) in [
        (VK_ESCAPE, 2),
        (VK_ESCAPE, 6),
        (VK_TAB, 1),
        (VK_SPACE, 1),
        (VK_G, 8),
        (VK_B, 9),
        (VK_VOLUME_UP, 0),
        (VK_SNAPSHOT, 0),
    ] {
        assert!(system_key(key, mods));
    }
    for (key, mods) in [
        (VK_ESCAPE, 0),
        (VK_TAB, 4),
        (VK_SPACE, 0),
        (VK_F8, 1),
        (VK_F9, 1),
        (VK_F10, 1),
    ] {
        assert!(!system_key(key, mods));
    }
}

#[test]
fn pushing_against_a_screen_edge_does_not_leave_the_overlay() {
    let mut h = HookState {
        bounds: RECT {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        },
        ..Default::default()
    };
    let past = POINT { x: 40, y: 104 };
    assert!(!h.is_outside(POINT { x: 99, y: 0 }));
    // Another monitor is there.
    assert!(h.is_outside(past));
    // Nothing there: the nearest monitor is the overlay's own.
    h.mon = unsafe { MonitorFromPoint(past, MONITOR_DEFAULTTONEAREST) }.0 as isize;
    assert!(!h.is_outside(past));
    h.point_at(past);
    assert_eq!(h.pointer, (40., 99.));
}

#[test]
fn side_buttons_only_consume_their_own_releases() {
    let mut h = HookState::default();
    assert!(!h.side_button(1 << 16, false));
    assert!(h.side_button(1 << 16, true));
    assert!(!h.side_button(2 << 16, false));
    assert!(h.side_button(1 << 16, false));
    assert!(!h.side_button(1 << 16, false));
}
