//! Overlay window: topmost, never activated, drawn with egui. Input comes from low-level hooks while open.

pub mod nav;
pub mod painter;
pub mod ui;

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{
    Color32, Event, Id, LayerId, Modifiers, Order, PointerButton, Pos2, Rect, Shape, Stroke, pos2,
    vec2,
};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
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
    Key { vk: u32, mods: u32 },
    Move,
    Button { btn: u8, down: bool },
    Wheel(f32),
}

struct HookState {
    open: bool,
    /// Let everything through (a system dialog is up).
    passive: bool,
    events: Vec<HookEv>,
    /// The pointer, in screen pixels. Moves are swallowed (so the game doesn't turn) and tracked here.
    pointer: (f64, f64),
    bounds: RECT,
    /// The Windows cursor was showing when we opened: move it along with our pointer, so it is the same mouse.
    /// When a game had it hidden (mouse look), it is held still and we draw our own instead.
    follow: bool,
    /// (Follow mode) the cursor is on another monitor.
    outside: bool,
}

thread_local! {
    static HOOK: RefCell<HookState> = const { RefCell::new(HookState { open: false, passive: false, events: Vec::new(), pointer: (0.0, 0.0), bounds: RECT { left: 0, top: 0, right: 0, bottom: 0 }, follow: false, outside: false }) };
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

unsafe extern "system" fn kb_hook(code: i32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        if code == HC_ACTION as i32 {
            let k = &*(l.0 as *const KBDLLHOOKSTRUCT);
            let down = w.0 as u32 == WM_KEYDOWN || w.0 as u32 == WM_SYSKEYDOWN;
            let injected = k.flags.0 & LLKHF_INJECTED.0 != 0 && !crate::util::test_mode();
            let vk = k.vkCode;
            let swallow = HOOK
                .try_with(|h| {
                    let Ok(mut h) = h.try_borrow_mut() else {
                        return false;
                    };
                    if !h.open || h.passive || injected || !down {
                        return false; // key-ups always reach the game so nothing sticks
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
                    if is_mod
                        || mods & 8 != 0
                        || (mods & 1 != 0 && (vk == VK_TAB.0 as u32 || vk == VK_ESCAPE.0 as u32))
                        || (mods & 6 == 6 && vk == VK_ESCAPE.0 as u32)
                    {
                        return false;
                    }
                    h.events.push(HookEv::Key { vk, mods });
                    true
                })
                .unwrap_or(false);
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
            let swallow = HOOK
                .try_with(|h| {
                    let Ok(mut h) = h.try_borrow_mut() else {
                        return false;
                    };
                    if !h.open || h.passive || injected {
                        return false;
                    }
                    // On another monitor the mouse is just the mouse: clicks go to whatever is there.
                    if h.follow && h.outside && msg != WM_MOUSEMOVE {
                        return false;
                    }
                    match msg {
                        WM_MOUSEMOVE => {
                            if h.follow {
                                // The cursor was showing, so the game isn't using the mouse to look around: let
                                // Windows move its own cursor (exact feel, its own acceleration) and follow it.
                                let b = h.bounds;
                                h.outside = m.pt.x < b.left
                                    || m.pt.x >= b.right
                                    || m.pt.y < b.top
                                    || m.pt.y >= b.bottom;
                                h.pointer = (
                                    m.pt.x.clamp(b.left, b.right - 1) as f64,
                                    m.pt.y.clamp(b.top, b.bottom - 1) as f64,
                                );
                                h.events.push(HookEv::Move);
                                return false;
                            }
                            let mut cur = POINT::default();
                            let _ = GetCursorPos(&mut cur);
                            let b = h.bounds;
                            h.pointer.0 = (h.pointer.0 + (m.pt.x - cur.x) as f64)
                                .clamp(b.left as f64, (b.right - 1) as f64);
                            h.pointer.1 = (h.pointer.1 + (m.pt.y - cur.y) as f64)
                                .clamp(b.top as f64, (b.bottom - 1) as f64);
                            h.events.push(HookEv::Move);
                            true
                        }
                        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
                            h.events.push(HookEv::Button {
                                btn: if msg == WM_LBUTTONDOWN {
                                    0
                                } else if msg == WM_RBUTTONDOWN {
                                    1
                                } else {
                                    2
                                },
                                down: true,
                            });
                            true
                        }
                        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
                            // Let ups through too (the game never saw the down) except ours: harmless either way.
                            h.events.push(HookEv::Button {
                                btn: if msg == WM_LBUTTONUP {
                                    0
                                } else if msg == WM_RBUTTONUP {
                                    1
                                } else {
                                    2
                                },
                                down: false,
                            });
                            false
                        }
                        WM_MOUSEWHEEL => {
                            let d = ((m.mouseData >> 16) as i16) as f32 / 120.0;
                            h.events.push(HookEv::Wheel(d));
                            true
                        }
                        WM_XBUTTONDOWN | WM_MOUSEHWHEEL => true,
                        _ => false,
                    }
                })
                .unwrap_or(false);
            if swallow {
                return LRESULT(1);
            }
        }
        CallNextHookEx(None, code, w, l)
    }
}

/// Run `f` (a modal system dialog) with the hooks letting everything through.
pub fn with_hooks_passive<T>(f: impl FnOnce() -> T) -> T {
    HOOK.with(|h| h.borrow_mut().passive = true);
    let r = f();
    HOOK.with(|h| h.borrow_mut().passive = false);
    r
}

// ------------------------------------------------------------------------------------------------ window

const CLASS: PCWSTR = w!("InstantReplayOverlay");

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
            WM_NCHITTEST => LRESULT(HTCLIENT as isize),
            WM_SETCURSOR => {
                let follow = HOOK
                    .try_with(|h| h.try_borrow().map(|h| h.follow).unwrap_or(false))
                    .unwrap_or(false);
                SetCursor(if follow {
                    LoadCursorW(None, IDC_ARROW).ok()
                } else {
                    None
                });
                LRESULT(1)
            }
            WM_ERASEBKGND => LRESULT(1),
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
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

fn load_font(names: &[&str]) -> Option<Vec<u8>> {
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    for n in names {
        if let Ok(b) = std::fs::read(format!("{dir}\\Fonts\\{n}")) {
            return Some(b);
        }
    }
    None
}

fn setup_egui(ctx: &egui::Context) {
    use egui::{FontData, FontDefinitions, FontFamily};
    use std::sync::Arc;
    let mut fonts = FontDefinitions::default();
    if let Some(b) = load_font(&["segoeui.ttf"]) {
        fonts
            .font_data
            .insert("segoe".into(), Arc::new(FontData::from_owned(b)));
        fonts
            .families
            .get_mut(&FontFamily::Proportional)
            .unwrap()
            .insert(0, "segoe".into());
    }
    let mut semi = vec![];
    if let Some(b) = load_font(&["seguisb.ttf", "segoeuib.ttf"]) {
        fonts
            .font_data
            .insert("segoe-semibold".into(), Arc::new(FontData::from_owned(b)));
        semi.push("segoe-semibold".to_string());
    }
    // Symbols (Ⓐ, ◀) not in Segoe UI come from Segoe UI Symbol, then egui's own fonts.
    if let Some(b) = load_font(&["seguisym.ttf"]) {
        fonts
            .font_data
            .insert("segoe-sym".into(), Arc::new(FontData::from_owned(b)));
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
    if let Some(b) = load_font(&["SegoeIcons.ttf", "segmdl2.ttf"]) {
        fonts
            .font_data
            .insert("icons".into(), Arc::new(FontData::from_owned(b)));
        ic.push("icons".to_string());
    }
    ic.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
    fonts.families.insert(FontFamily::Name("icons".into()), ic);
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
    _dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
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
    pointer_seen: bool,
    kb_hook: HHOOK,
    mouse_hook: HHOOK,
    start: Instant,
    next_frame: Option<Instant>,
    last_status: Instant,
    player: Option<Player>,
    thumbs: Thumbnailer,
    thumb_tex: HashMap<PathBuf, (ID3D11Texture2D, u64)>,
    next_user_id: u64,
    prev_foreground: HWND,
    frames: u64,
    follow: bool,
    saved_clip: Option<RECT>,
}

const PLAYER_TEX: u64 = 1;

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
            let _ = GetMonitorInfoW(monitor, &mut mi);
            let rc = mi.rcMonitor;
            let (w, h) = ((rc.right - rc.left) as u32, (rc.bottom - rc.top) as u32);
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            // Scale with the display but keep the layout comfortable on small and 4K screens alike.
            // (Height alone would make a portrait screen far too narrow, so the width caps it.)
            let ppp = (dx as f32 / 96.0)
                .max((h as f32 / 1200.0).min(w as f32 / 1920.0))
                .clamp(0.75, 3.0);

            log!(
                "overlay: {}x{} at ({}, {}), scale {:.2}",
                w,
                h,
                rc.left,
                rc.top,
                ppp
            );
            let takes_focus = settings.overlay_takes_focus;
            let mut ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOREDIRECTIONBITMAP;
            if !takes_focus {
                ex |= WS_EX_NOACTIVATE;
            }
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

            let prev_foreground = GetForegroundWindow();
            let _ = ShowWindow(
                hwnd,
                if takes_focus {
                    SW_SHOW
                } else {
                    SW_SHOWNOACTIVATE
                },
            );
            if takes_focus {
                let _ = SetForegroundWindow(hwnd);
            }

            let mut cur = POINT::default();
            let _ = GetCursorPos(&mut cur);
            let mut ci = CURSORINFO {
                cbSize: std::mem::size_of::<CURSORINFO>() as u32,
                ..Default::default()
            };
            let showing = GetCursorInfo(&mut ci).is_ok() && ci.flags.0 & CURSOR_SHOWING.0 != 0;
            // Only draw our own cursor over a fullscreen app that hid its cursor (mouse-look games).
            let follow = showing || !fullscreen_front(prev_foreground);
            let mut saved_clip = None;
            if follow {
                // Free the cursor (a game may have confined it to its window) so it can reach the bar and other
                // monitors; the game's confinement comes back when the overlay closes.
                let mut clip = RECT::default();
                if GetClipCursor(&mut clip).is_ok() {
                    saved_clip = Some(clip);
                }
                let _ = ClipCursor(None);
            }
            HOOK.with(|hs| {
                let mut hs = hs.borrow_mut();
                hs.open = true;
                hs.passive = false;
                hs.events.clear();
                hs.bounds = rc;
                hs.pointer = (
                    (cur.x.clamp(rc.left, rc.right - 1)) as f64,
                    (cur.y.clamp(rc.top, rc.bottom - 1)) as f64,
                );
                hs.follow = follow;
                hs.outside =
                    !(cur.x >= rc.left && cur.x < rc.right && cur.y >= rc.top && cur.y < rc.bottom);
            });
            let kb_hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_hook), Some(hinst.into()), 0)
                .unwrap_or_default();
            let mouse_hook =
                SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), Some(hinst.into()), 0)
                    .unwrap_or_default();

            let mut ui = UiState::new(settings.clone(), status);
            ui.native = (w, h);
            ui.pad_connected = pad_connected;
            ui.monitors = crate::d3d::monitors().len();
            let mut nav = Nav::new();
            nav.reset(Some(ui::home_focus(&ui)));
            Ok(Overlay {
                hwnd,
                dev,
                ctx,
                swap,
                _dcomp: dcomp,
                _target: target,
                _visual: visual,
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
                pointer_seen: false,
                kb_hook,
                mouse_hook,
                start: Instant::now(),
                next_frame: Some(Instant::now()),
                last_status: Instant::now(),
                player: None,
                thumbs: Thumbnailer::new(),
                thumb_tex: HashMap::new(),
                next_user_id: 100,
                prev_foreground,
                frames: 0,
                follow,
                saved_clip,
            })
        }
    }

    // ---------------------------------------------------------------- input

    /// Controller input forwarded from the pad thread.
    pub fn pad(&mut self, code: u32) {
        let p = &mut self.pending;
        match code {
            PAD_UP => p.dir = Some(Dir::Up),
            PAD_DOWN => p.dir = Some(Dir::Down),
            PAD_LEFT => p.dir = Some(Dir::Left),
            PAD_RIGHT => p.dir = Some(Dir::Right),
            PAD_A => p.activate = true,
            PAD_B => p.back = true,
            PAD_X => p.alt = true,
            PAD_Y => p.alt2 = true,
            PAD_LB => p.page -= 1,
            PAD_RB => p.page += 1,
            PAD_MENU => p.menu = true,
            _ => {}
        }
        self.ui.pad_connected = true;
        self.nav.keyboard_mode = true;
        self.wake();
    }

    pub fn set_pad_connected(&mut self, c: bool) {
        if self.ui.pad_connected != c {
            self.ui.pad_connected = c;
            self.wake();
        }
    }

    fn wake(&mut self) {
        self.next_frame = Some(Instant::now());
    }

    /// Pulls hook events. Returns actions that the hotkeys map to (close, save).
    fn drain_hooks(&mut self, hotkey_overlay: Hotkey, hotkey_save: Hotkey, out: &mut Vec<Action>) {
        let (evs, ptr) = HOOK.with(|h| {
            let mut h = h.borrow_mut();
            (std::mem::take(&mut h.events), h.pointer)
        });
        if evs.is_empty() {
            return;
        }
        let pos = pos2(
            (ptr.0 as f32 - self.origin.0 as f32) / self.ppp,
            (ptr.1 as f32 - self.origin.1 as f32) / self.ppp,
        );
        for e in evs {
            match e {
                HookEv::Key { vk, mods } => {
                    if self.ui.capturing_hotkey.is_some() {
                        if vk == VK_ESCAPE.0 as u32 && mods == 0 {
                            self.ui.capturing_hotkey = None;
                        } else if mods != 0 || bare_hotkey_ok(vk) {
                            self.ui.captured_key = Some(Hotkey { mods, vk });
                        }
                        // A plain letter or digit would be taken from every app (and the game): keep waiting.
                        continue;
                    }
                    if hotkey_overlay.vk == vk && hotkey_overlay.mods == mods {
                        out.push(Action::Close);
                        continue;
                    }
                    if hotkey_save.vk == vk && hotkey_save.mods == mods {
                        out.push(Action::Save(
                            self.ui
                                .dur
                                .min(self.ui.status.buffered_secs.floor())
                                .max(1.0),
                        ));
                        continue;
                    }
                    let p = &mut self.pending;
                    match VIRTUAL_KEY(vk as u16) {
                        VK_UP | VK_W => p.dir = Some(Dir::Up),
                        VK_DOWN | VK_S => p.dir = Some(Dir::Down),
                        VK_LEFT | VK_A => p.dir = Some(Dir::Left),
                        VK_RIGHT | VK_D => p.dir = Some(Dir::Right),
                        VK_RETURN | VK_SPACE => p.activate = true,
                        VK_ESCAPE | VK_BACK => p.back = true,
                        VK_PRIOR | VK_Q => p.page -= 1,
                        VK_NEXT | VK_E => p.page += 1,
                        VK_DELETE => p.alt = true,
                        VK_F | VK_Y => p.alt2 = true,
                        VK_TAB => p.dir = Some(if mods & 4 != 0 { Dir::Up } else { Dir::Down }),
                        _ => {}
                    }
                    self.nav.keyboard_mode = true;
                }
                HookEv::Move => {
                    self.pointer_seen = true;
                    self.nav.mouse_used();
                    self.events.push(Event::PointerMoved(pos));
                }
                HookEv::Button { btn, down } => {
                    self.pointer_seen = true;
                    let button = match btn {
                        0 => PointerButton::Primary,
                        1 => PointerButton::Secondary,
                        _ => PointerButton::Middle,
                    };
                    if btn == 1 && down {
                        self.pending.back = true; // right click = back
                    }
                    self.events.push(Event::PointerButton {
                        pos,
                        button,
                        pressed: down,
                        modifiers: Modifiers::NONE,
                    });
                }
                HookEv::Wheel(d) => {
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
        let pending_hooks = HOOK.with(|h| !h.borrow().events.is_empty());
        if pending_hooks {
            return Some(Instant::now());
        }
        let status = self.last_status + Duration::from_millis(250);
        Some(self.next_frame.map(|n| n.min(status)).unwrap_or(status))
    }

    // ---------------------------------------------------------------- frame

    /// Draws a frame if one is due. Returns the actions the app must carry out.
    pub fn frame(&mut self, status: Option<Status>) -> Vec<Action> {
        let mut out = Vec::new();
        let (hk_o, hk_s) = (
            self.ui.settings.hotkey_overlay,
            self.ui.settings.hotkey_save,
        );
        self.drain_hooks(hk_o, hk_s, &mut out);
        let now = Instant::now();
        if let Some(s) = status {
            self.ui.status = s;
            self.last_status = now;
        }
        if !out.is_empty() {
            return out;
        }
        // Thumbnails that finished.
        while let Ok(t) = self.thumbs.rx.try_recv() {
            if let Ok(srv_tex) = self.upload_bgra(&t.pixels, t.w, t.h) {
                let id = self.next_user_id;
                self.next_user_id += 1;
                self.painter.user.insert(id, srv_tex.1);
                self.ui.thumbs.insert(t.path.clone(), (id, t.w, t.h));
                self.thumb_tex.insert(t.path, (srv_tex.0, id));
            }
        }
        // Player frame.
        if let Some(p) = &mut self.player {
            p.update();
            if let Some((_, srv, w, h)) = &p.texture {
                self.painter.user.insert(PLAYER_TEX, srv.clone());
                let pv = self.ui.player.get_or_insert(ui::PlayerView {
                    tex: None,
                    time: 0.0,
                    duration: 0.0,
                    playing: true,
                    muted: false,
                });
                pv.tex = Some((PLAYER_TEX, *w, *h));
            }
            if let Some(pv) = &mut self.ui.player {
                pv.time = p.time();
                pv.duration = p.duration();
                pv.playing = p.playing();
                pv.muted = p.muted();
            } else {
                self.ui.player = Some(ui::PlayerView {
                    tex: None,
                    time: p.time(),
                    duration: p.duration(),
                    playing: p.playing(),
                    muted: p.muted(),
                });
            }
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

        let (ui_state, nav) = (&mut self.ui, &mut self.nav);
        let pointer_seen = self.pointer_seen;
        let follow = self.follow;
        let ptr = HOOK.with(|h| h.borrow().pointer);
        let ptr = pos2(
            (ptr.0 as f32 - self.origin.0 as f32) / self.ppp,
            (ptr.1 as f32 - self.origin.1 as f32) / self.ppp,
        );
        let mut full = self.egui.run_pass(raw, |ctx| {
            ui::draw(ctx, ui_state, nav);
            if pointer_seen && !nav.keyboard_mode && !follow {
                draw_cursor(ctx, ptr);
            }
        });
        let prims = self
            .egui
            .tessellate(std::mem::take(&mut full.shapes), full.pixels_per_point);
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
        if self.nav.deferred.is_some() {
            self.next_frame = Some(now);
        }

        // Actions the overlay handles itself.
        for a in std::mem::take(&mut self.ui.actions) {
            match a {
                Action::RefreshLibrary => self.refresh_library(),
                Action::Play(p) => {
                    self.player = None;
                    self.ui.player = None;
                    self.painter.user.remove(&PLAYER_TEX);
                    match Player::open(&self.dev, &p) {
                        Ok(pl) => {
                            pl.set_volume(self.ui.settings.player_volume);
                            self.player = Some(pl);
                        }
                        Err(e) => {
                            log!("player: {e}");
                            self.ui.screen = Screen::Library;
                        }
                    }
                }
                Action::StopPlayer => {
                    self.player = None;
                    self.ui.player = None;
                    self.painter.user.remove(&PLAYER_TEX);
                }
                Action::TogglePlay => {
                    if let Some(p) = &self.player {
                        p.toggle();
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
                            p.set_muted(false);
                        }
                    }
                }
                Action::ToggleMute => {
                    if let Some(p) = &self.player {
                        p.set_muted(!p.muted());
                    }
                }
                Action::Delete(p) => {
                    if library::delete_to_recycle_bin(&p) {
                        self.ui.clips.retain(|c| c.path != p);
                    }
                }
                Action::Reveal(p) => library::reveal_in_explorer(&p),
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
        if self.ui.screen == Screen::Player && self.player.is_some() {
            self.next_frame = Some(now + Duration::from_millis(16));
        }
        out
    }

    fn refresh_library(&mut self) {
        self.ui.clips = library::scan(&self.ui.settings.save_dir);
        for c in &self.ui.clips {
            if !self.ui.thumbs.contains_key(&c.path) {
                self.thumbs.request(c.path.clone());
            }
        }
    }

    fn upload_bgra(
        &self,
        px: &[u8],
        w: u32,
        h: u32,
    ) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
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
            self.dev.CreateTexture2D(&d, Some(&init), Some(&mut tex))?;
            let tex = tex.unwrap();
            let mut srv = None;
            self.dev
                .CreateShaderResourceView(&tex, None, Some(&mut srv))?;
            Ok((tex, srv.unwrap()))
        }
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        unsafe {
            HOOK.with(|h| {
                let mut h = h.borrow_mut();
                h.open = false;
                h.events.clear();
                h.follow = false;
            });
            if self.follow {
                let _ = ClipCursor(self.saved_clip.as_ref().map(|r| r as *const RECT));
            }
            if !self.kb_hook.is_invalid() {
                let _ = UnhookWindowsHookEx(self.kb_hook);
            }
            if !self.mouse_hook.is_invalid() {
                let _ = UnhookWindowsHookEx(self.mouse_hook);
            }
            self.player = None;
            let _ = DestroyWindow(self.hwnd);
            if self.ui.settings.overlay_takes_focus && !self.prev_foreground.is_invalid() {
                let _ = SetForegroundWindow(self.prev_foreground);
            }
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

fn draw_cursor(ctx: &egui::Context, p: Pos2) {
    let painter = ctx.layer_painter(LayerId::new(Order::Tooltip, Id::unique("cursor")));
    let pts = vec![
        p,
        p + vec2(0.0, 17.0),
        p + vec2(4.5, 13.0),
        p + vec2(12.0, 12.0),
    ];
    painter.add(Shape::convex_polygon(
        pts.clone(),
        Color32::WHITE,
        Stroke::NONE,
    ));
    painter.add(Shape::closed_line(pts, Stroke::new(1.2, Color32::BLACK)));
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

/// Keys that may be a hotkey without a modifier: ones games and typing rarely use.
fn bare_hotkey_ok(vk: u32) -> bool {
    matches!(vk, 0x70..=0x87) // F1-F24
        || [VK_PAUSE, VK_SCROLL, VK_SNAPSHOT, VK_INSERT].iter().any(|k| k.0 as u32 == vk)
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
