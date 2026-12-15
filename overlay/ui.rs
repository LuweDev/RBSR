//! Overlay screens: save bar, settings, clips and player.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use egui::{
    Align2, Color32, CornerRadius, FontFamily, FontId, Id, Pos2, Rect, Sense, Stroke, StrokeKind,
    Ui, Vec2, pos2, vec2,
};

use super::nav::{Kind, Nav};
use crate::config::*;
use crate::engine::Status;
use crate::library::Clip;
use crate::util::{fmt_bytes, fmt_duration, fmt_short};

// ------------------------------------------------------------------------------------------------ look

pub const ACCENT: Color32 = Color32::from_rgb(238, 239, 242);
const ACCENT_DIM: Color32 = Color32::from_rgb(158, 161, 168);
/// Text on light (selected) surfaces.
const INK: Color32 = Color32::from_rgb(18, 19, 22);
const CARD: Color32 = Color32::from_rgba_premultiplied(16, 16, 18, 255);
const PANEL: Color32 = Color32::from_rgba_premultiplied(40, 41, 45, 255);
const PANEL_HI: Color32 = Color32::from_rgba_premultiplied(62, 63, 68, 255);
const TEXT: Color32 = Color32::from_rgb(240, 242, 247);
const TEXT_DIM: Color32 = Color32::from_rgb(160, 162, 168);
const TEXT_OFF: Color32 = Color32::from_rgb(92, 94, 100);
const REC: Color32 = Color32::from_rgb(255, 72, 88);

pub mod icon {
    pub const SETTINGS: &str = "\u{E713}";
    pub const LIBRARY: &str = "\u{E8B9}";
    pub const CLOSE: &str = "\u{E711}";
    pub const PLAY: &str = "\u{E768}";
    pub const PAUSE: &str = "\u{E769}";
    pub const VIDEO: &str = "\u{E714}";
    pub const AUDIO: &str = "\u{E767}";
    pub const PAD: &str = "\u{E7FC}";
    pub const GENERAL: &str = "\u{E770}";
    pub const FOLDER: &str = "\u{E838}";
    pub const DELETE: &str = "\u{E74D}";
    pub const ADD: &str = "\u{E710}";
    pub const MIC: &str = "\u{E720}";
    pub const CHECK: &str = "\u{E73E}";
    pub const LEFT: &str = "\u{E76B}";
    pub const RIGHT: &str = "\u{E76C}";
    pub const MUTE: &str = "\u{E74F}";
    pub const KEYBOARD: &str = "\u{E765}";
    pub const OPEN: &str = "\u{E8A7}";
    pub const FULLSCREEN: &str = "\u{E740}";
    pub const WINDOWED: &str = "\u{E73F}";
}

pub fn font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}
pub fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("semibold".into()))
}
pub fn icons(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("icons".into()))
}

// ------------------------------------------------------------------------------------------------ state

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Video,
    Audio,
    Controls,
    General,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Screen {
    Main,
    Settings(Tab),
    Library,
    Player,
}

pub enum Action {
    Save(f64),
    /// Everything in the buffer (the "Full video" tile).
    SaveFull,
    Close,
    ApplySettings,
    ChooseFolder,
    OpenFolder,
    Play(PathBuf),
    StopPlayer,
    TogglePlay,
    Seek(f64),
    ToggleMute,
    Volume(f32),
    Delete(PathBuf),
    Reveal(PathBuf),
    RefreshLibrary,
    PauseRecording(bool),
    RequestApps,
}

pub struct PlayerView {
    pub tex: Option<(u64, u32, u32)>,
    pub time: f64,
    pub duration: f64,
    pub playing: bool,
    pub muted: bool,
}

pub struct UiState {
    pub screen: Screen,
    pub dur: f64,
    pub settings: Settings,
    pub status: Status,
    pub clips: Vec<Clip>,
    pub thumbs: HashMap<PathBuf, (u64, u32, u32)>,
    /// Clips on or near the screen that have no thumbnail yet (the overlay requests them after the frame).
    pub want_thumbs: Vec<PathBuf>,
    pub player: Option<PlayerView>,
    pub player_clip: Option<Clip>,
    pub mics: Vec<crate::audio::Endpoint>,
    pub monitors: usize,
    pub app_picker: Option<Vec<(String, String)>>,
    pub capturing_hotkey: Option<u8>,
    pub captured_key: Option<Hotkey>,
    delete_armed: Option<(PathBuf, Instant)>,
    pub actions: Vec<Action>,
    /// Settings changed while a slider is being dragged: applied on release, not every frame.
    settings_dirty: bool,
    pub pad_connected: bool,
    scroll: f32,
    pub open_buffered: f64,
    pub player_full: bool,
    /// Where the player's scrub bar is being dragged to.
    scrub: Option<f64>,
    /// The overlay screen's size in pixels (for the length estimate).
    pub native: (u32, u32),
}

const CHIPS: [f64; 7] = [15.0, 30.0, 60.0, 120.0, 300.0, 900.0, 1800.0];
/// The fixed lengths plus the "Full video" tile at the end of the row.
const TILES: usize = CHIPS.len() + 1;

impl UiState {
    pub fn new(settings: Settings, status: Status) -> UiState {
        let dur = settings.last_duration_secs as f64;
        let open_buffered = status.buffered_now();
        UiState {
            screen: Screen::Main,
            dur,
            settings,
            status,
            clips: Vec::new(),
            thumbs: HashMap::new(),
            want_thumbs: Vec::new(),
            player: None,
            player_clip: None,
            mics: Vec::new(),
            monitors: 1,
            app_picker: None,
            capturing_hotkey: None,
            captured_key: None,
            delete_armed: None,
            actions: Vec::new(),
            settings_dirty: false,
            pad_connected: false,
            scroll: 0.0,
            open_buffered,
            player_full: false,
            scrub: None,
            native: (1920, 1080),
        }
    }

    /// What an overlay save can cover: the buffer as it was when the overlay opened (the clip ends there).
    fn buffered(&self) -> f64 {
        // While recording carries on with the overlay open, the live buffer counts (the clip ends at the save).
        if self.settings.pause_while_overlay {
            self.open_buffered
        } else {
            self.status.buffered_now().max(self.open_buffered)
        }
    }

    fn change(&mut self) {
        self.actions.push(Action::ApplySettings);
    }
}

// ------------------------------------------------------------------------------------------------ helpers

fn galley_w(ui: &Ui, text: &str, f: FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_string(), f, TEXT)
        .size()
        .x
}

fn ring(ui: &Ui, nav: &Nav, r: Rect, focused: bool, radius: f32) {
    if focused && nav.show_ring() {
        ui.painter().rect_stroke(
            r.expand(3.0),
            CornerRadius::same((radius + 3.0) as u8),
            Stroke::new(2.5, TEXT),
            StrokeKind::Outside,
        );
    }
}

/// A pill button: icon and/or label. Returns true when clicked or activated.
fn button(
    ui: &mut Ui,
    nav: &mut Nav,
    id: Id,
    r: Rect,
    icon_s: Option<&str>,
    label: &str,
    primary: bool,
    enabled: bool,
) -> bool {
    button_k(
        ui,
        nav,
        id,
        r,
        icon_s,
        label,
        primary,
        enabled,
        Kind::Button,
    )
}

fn button_k(
    ui: &mut Ui,
    nav: &mut Nav,
    id: Id,
    r: Rect,
    icon_s: Option<&str>,
    label: &str,
    primary: bool,
    enabled: bool,
    kind: Kind,
) -> bool {
    let resp = ui.interact(r, id, Sense::click());
    let (focused, act) = nav.item(id, r, kind);
    if resp.hovered() && ui.input(|i| i.pointer.delta() != Vec2::ZERO) {
        nav.mouse_used();
    }
    let hot = resp.hovered() || (focused && nav.show_ring());
    let bg = if primary {
        if !enabled {
            PANEL
        } else if hot {
            Color32::WHITE
        } else {
            Color32::from_rgb(215, 217, 221)
        }
    } else if hot {
        PANEL_HI
    } else {
        PANEL
    };
    let radius = (r.height() / 2.0).min(255.0);
    ui.painter()
        .rect_filled(r, CornerRadius::same(radius as u8), bg);
    ring(ui, nav, r, focused, radius);
    let col = if !enabled {
        TEXT_OFF
    } else if primary {
        INK
    } else {
        TEXT
    };
    let fsize = (r.height() * 0.42).clamp(13.0, 22.0);
    let iw = icon_s.map(|s| galley_w(ui, s, icons(fsize))).unwrap_or(0.0);
    let lw = if label.is_empty() {
        0.0
    } else {
        galley_w(ui, label, bold(fsize))
    };
    let gap = if iw > 0.0 && lw > 0.0 { 10.0 } else { 0.0 };
    let mut x = r.center().x - (iw + gap + lw) / 2.0;
    if let Some(s) = icon_s {
        ui.painter().text(
            pos2(x, r.center().y),
            Align2::LEFT_CENTER,
            s,
            icons(fsize),
            col,
        );
        x += iw + gap;
    }
    if !label.is_empty() {
        ui.painter().text(
            pos2(x, r.center().y),
            Align2::LEFT_CENTER,
            label,
            bold(fsize),
            col,
        );
    }
    enabled && (resp.clicked() || act)
}

/// Segmented choice. Left/right while focused changes the value. Returns the new index if changed.
fn segmented(
    ui: &mut Ui,
    nav: &mut Nav,
    id: Id,
    r: Rect,
    labels: &[&str],
    cur: usize,
    enabled: &[bool],
) -> Option<usize> {
    let (focused, _) = nav.item(id, r, Kind::Adjust);
    ui.painter()
        .rect_filled(r, CornerRadius::same((r.height() / 2.0) as u8), PANEL);
    ring(ui, nav, r, focused, r.height() / 2.0);
    let n = labels.len().max(1);
    let w = r.width() / n as f32;
    let mut out = None;
    for (i, l) in labels.iter().enumerate() {
        let cr = Rect::from_min_size(pos2(r.min.x + w * i as f32, r.min.y), vec2(w, r.height()))
            .shrink(3.0);
        let en = enabled.get(i).copied().unwrap_or(true);
        let resp = ui.interact(cr, id.with(i), Sense::click());
        if i == cur {
            ui.painter().rect_filled(
                cr,
                CornerRadius::same((cr.height() / 2.0) as u8),
                if focused && nav.show_ring() {
                    ACCENT
                } else {
                    Color32::from_rgb(200, 202, 207)
                },
            );
        } else if resp.hovered() && en {
            ui.painter()
                .rect_filled(cr, CornerRadius::same((cr.height() / 2.0) as u8), PANEL_HI);
        }
        ui.painter().text(
            cr.center(),
            Align2::CENTER_CENTER,
            *l,
            bold(15.0),
            if !en {
                TEXT_OFF
            } else if i == cur {
                INK
            } else {
                TEXT_DIM
            },
        );
        if resp.clicked() && en && i != cur {
            out = Some(i);
            nav.set_focus(id);
        }
    }
    if focused && nav.adjust != 0 {
        let mut j = cur as i32;
        loop {
            j += nav.adjust;
            if j < 0 || j >= n as i32 {
                break;
            }
            if enabled.get(j as usize).copied().unwrap_or(true) {
                out = Some(j as usize);
                break;
            }
        }
    }
    out
}

fn toggle(ui: &mut Ui, nav: &mut Nav, id: Id, r: Rect, on: bool) -> bool {
    let resp = ui.interact(r, id, Sense::click());
    let (focused, act) = nav.item(id, r, Kind::Adjust);
    let t = ui.ctx().animate_bool_with_time(id, on, 0.12);
    let lerp = |a: f32, b: f32| (a + (b - a) * t) as u8;
    let bg = Color32::from_rgb(lerp(62.0, 232.0), lerp(63.0, 233.0), lerp(68.0, 236.0));
    ui.painter()
        .rect_filled(r, CornerRadius::same((r.height() / 2.0) as u8), bg);
    ring(ui, nav, r, focused, r.height() / 2.0);
    let knob = r.height() - 8.0;
    let x = r.min.x + 4.0 + knob / 2.0 + (r.width() - 8.0 - knob) * t;
    ui.painter().circle_filled(
        pos2(x, r.center().y),
        knob / 2.0,
        Color32::from_rgb(lerp(236.0, 24.0), lerp(237.0, 25.0), lerp(240.0, 28.0)),
    );
    let adj = focused && ((nav.adjust > 0 && !on) || (nav.adjust < 0 && on));
    resp.clicked() || act || adj
}

/// "◀ value ▶" selector for lists. Returns -1/+1 to step.
fn stepper(ui: &mut Ui, nav: &mut Nav, id: Id, r: Rect, text: &str) -> i32 {
    let (focused, _) = nav.item(id, r, Kind::Adjust);
    ui.painter()
        .rect_filled(r, CornerRadius::same((r.height() / 2.0) as u8), PANEL);
    ring(ui, nav, r, focused, r.height() / 2.0);
    let a = Rect::from_min_size(r.min, vec2(r.height(), r.height()));
    let b = Rect::from_min_size(
        pos2(r.max.x - r.height(), r.min.y),
        vec2(r.height(), r.height()),
    );
    let ra = ui.interact(a, id.with("l"), Sense::click());
    let rb = ui.interact(b, id.with("r"), Sense::click());
    ui.painter().text(
        a.center(),
        Align2::CENTER_CENTER,
        icon::LEFT,
        icons(12.0),
        if ra.hovered() { TEXT } else { TEXT_DIM },
    );
    ui.painter().text(
        b.center(),
        Align2::CENTER_CENTER,
        icon::RIGHT,
        icons(12.0),
        if rb.hovered() { TEXT } else { TEXT_DIM },
    );
    let tr = Rect::from_min_max(pos2(a.max.x, r.min.y), pos2(b.min.x, r.max.y));
    let g = ui
        .painter()
        .layout_no_wrap(text.to_string(), bold(15.0), TEXT);
    let clip = ui.painter().with_clip_rect(tr);
    clip.galley(
        pos2(
            tr.center().x - g.size().x.min(tr.width()) / 2.0,
            tr.center().y - g.size().y / 2.0,
        ),
        g,
        TEXT,
    );
    if ra.clicked() {
        nav.set_focus(id);
        return -1;
    }
    if rb.clicked() {
        nav.set_focus(id);
        return 1;
    }
    if focused { nav.adjust } else { 0 }
}

fn row_label(ui: &Ui, x: f32, y: f32, h: f32, text: &str) {
    ui.painter().text(
        pos2(x, y + h / 2.0),
        Align2::LEFT_CENTER,
        text,
        font(17.0),
        TEXT,
    );
}

// ------------------------------------------------------------------------------------------------ home bar layout

const TILE_H: f32 = 64.0;
const TILE_GAP: f32 = 12.0;
const TILE_MIN_W: f32 = 128.0;
const TILE_MAX_W: f32 = 176.0;

struct BarLayout {
    bar: Rect,
    inner: Rect,
    per_row: usize,
    tile_w: f32,
    /// Buffer meter on its own line (narrow screens).
    meter_row: bool,
}

fn bar_layout(screen: Rect, n_tiles: usize) -> BarLayout {
    let w = (screen.width() - 64.0).min(1480.0).max(200.0);
    let per_row =
        (((w + TILE_GAP) / (TILE_MIN_W + TILE_GAP)).floor() as usize).clamp(1, n_tiles.max(1));
    let rows = n_tiles.max(1).div_ceil(per_row);
    let tile_w = ((w - TILE_GAP * (per_row as f32 - 1.0)) / per_row as f32).min(TILE_MAX_W);
    let meter_row = w < 980.0;
    let h =
        22.0 + 44.0 + if meter_row { 34.0 } else { 0.0 } + 16.0 + rows as f32 * (TILE_H + TILE_GAP)
            - TILE_GAP
            + 44.0;
    let bar = Rect::from_min_max(pos2(screen.min.x, screen.max.y - h), screen.max);
    let inner = Rect::from_min_max(
        pos2(bar.center().x - w / 2.0, bar.min.y + 22.0),
        pos2(bar.center().x + w / 2.0, bar.max.y - 14.0),
    );
    BarLayout {
        bar,
        inner,
        per_row,
        tile_w,
        meter_row,
    }
}

/// The home screen's starting focus: the last length used, if it can be saved now.
pub fn home_focus(st: &UiState) -> Id {
    let i = CHIPS
        .iter()
        .position(|c| (c - st.dur).abs() < 0.5 && *c <= st.buffered() + 0.5)
        .unwrap_or(0);
    Id::unique(("tile", i))
}

/// The space above the save bar, where settings, clips and the player open.
fn upper_area(screen: Rect, bar_h: f32) -> Rect {
    let m = (screen.width() * 0.025).clamp(12.0, 40.0);
    // Panels sit clear of the bar's dark fade (which starts well above the bar and made them look lower than
    // they are), giving way on short screens.
    let lift = (screen.height() * 0.04).clamp(12.0, 44.0);
    Rect::from_min_max(
        pos2(screen.min.x + m, screen.min.y + m),
        pos2(screen.max.x - m, screen.max.y - bar_h - 12.0 - lift),
    )
}

/// A panel sitting on top of the save bar, centred.
fn panel_rect(area: Rect, w: f32, h: f32) -> Rect {
    let w = w.min(area.width());
    let h = h.min(area.height());
    Rect::from_min_size(pos2(area.center().x - w / 2.0, area.max.y - h), vec2(w, h))
}

/// Dark fade behind the bar so it reads over any game without dimming the rest of the screen.
fn bottom_shade(ui: &Ui, screen: Rect, bar_top: f32) {
    // Strips rather than a vertex-coloured mesh: raw meshes can't rely on the font atlas's white texel.
    // One-pixel rows with ordered dithering between alpha steps, so there are no visible bands.
    let fade = 160.0_f32;
    let ppp = ui.ctx().pixels_per_point();
    let rows = (fade * ppp).ceil() as i32;
    let h = 1.0 / ppp;
    let top = bar_top - fade;
    const BAYER: [f32; 4] = [0.0, 0.5, 0.25, 0.75];
    for i in 0..rows {
        let t = (i as f32 + 0.5) / rows as f32;
        let a = 235.0 * t.powf(1.6);
        let a = (a.floor()
            + if a.fract() > BAYER[(i & 3) as usize] {
                1.0
            } else {
                0.0
            })
        .min(255.0) as u8;
        let y0 = top + i as f32 * h;
        ui.painter().rect_filled(
            Rect::from_min_max(pos2(screen.min.x, y0), pos2(screen.max.x, y0 + h)),
            CornerRadius::ZERO,
            Color32::from_black_alpha(a),
        );
    }
    ui.painter().rect_filled(
        Rect::from_min_max(pos2(screen.min.x, bar_top), screen.max),
        CornerRadius::ZERO,
        Color32::from_black_alpha(246),
    );
}

/// Soft white glow and outline around a hovered or focused tile (t = 0..1 animation).
fn glow(ui: &Ui, r: Rect, radius: f32, t: f32) {
    if t <= 0.01 {
        return;
    }
    let p = ui.painter();
    for i in 1..=5 {
        let a = ((26 - i * 4) as f32 * t) as u8;
        p.rect_stroke(
            r.expand(i as f32 * 2.0),
            CornerRadius::same((radius + i as f32 * 2.0) as u8),
            Stroke::new(2.0, Color32::from_white_alpha(a)),
            StrokeKind::Outside,
        );
    }
    p.rect_stroke(
        r,
        CornerRadius::same(radius as u8),
        Stroke::new(2.0, Color32::from_white_alpha((235.0 * t) as u8)),
        StrokeKind::Inside,
    );
}

pub fn draw(ctx: &egui::Context, st: &mut UiState, nav: &mut Nav) {
    let screen = ctx.content_rect();
    let lay = bar_layout(screen, TILES);
    egui::Area::new(Id::unique("root"))
        .fixed_pos(Pos2::ZERO)
        .order(egui::Order::Background)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            let full_player = st.screen == Screen::Player && st.player_full;
            if full_player {
                ui.painter()
                    .rect_filled(screen, CornerRadius::ZERO, Color32::BLACK);
            } else {
                if st.screen != Screen::Main {
                    ui.painter().rect_filled(
                        Rect::from_min_max(screen.min, pos2(screen.max.x, lay.bar.min.y)),
                        CornerRadius::ZERO,
                        Color32::from_black_alpha(120),
                    );
                }
                bottom_shade(ui, screen, lay.bar.min.y);
            }
            // A click on empty space closes whatever is open: the overlay itself on the home screen.
            let bg = ui.interact(screen, Id::unique("scrim"), Sense::click());
            let click_pos = if bg.clicked() {
                ui.input(|i| i.pointer.interact_pos())
            } else {
                None
            };
            if st.screen == Screen::Main {
                let open = main_bar(
                    ui,
                    st,
                    nav,
                    &lay,
                    true,
                    click_pos.is_some_and(|p| !lay.bar.contains(p)),
                );
                if let Some(target) = open {
                    bar_open(st, nav, target);
                }
                return;
            }
            let mut bar_req = None;
            if !full_player {
                // The bar stays fully drawn and usable with the mouse beside an open panel (save, switch between
                // clips and settings, close). The controller and keyboard stay in the panel: B / Esc backs out.
                let mut idle = Nav::new();
                idle.keyboard_mode = false;
                bar_req = main_bar(ui, st, &mut idle, &lay, false, false);
            }
            let area = if full_player {
                screen
            } else {
                upper_area(screen, lay.bar.height())
            };
            let panel = match st.screen {
                Screen::Settings(t) => settings_screen(ui, st, nav, area, t),
                Screen::Library => library_screen(ui, st, nav, area),
                Screen::Player => player_screen(ui, st, nav, area),
                Screen::Main => None,
            };
            // One click outside both the panel and the bar hides the overlay (the panel's X only closes the panel).
            if let (Some(p), Some(panel)) = (click_pos, panel) {
                if !panel.contains(p) && !lay.bar.contains(p) && !full_player {
                    st.actions.push(Action::Close);
                }
            }
            if let Some(target) = bar_req {
                bar_open(st, nav, target);
            }
        });
}

/// The bar's clips or settings button: opens that panel, or closes it if it is the one open.
fn bar_open(st: &mut UiState, nav: &mut Nav, target: Screen) {
    let same = match target {
        Screen::Library => st.screen == Screen::Library,
        Screen::Settings(_) => matches!(st.screen, Screen::Settings(_)),
        _ => false,
    };
    if same {
        close_screen(st, nav);
        return;
    }
    st.app_picker = None;
    st.capturing_hotkey = None;
    st.delete_armed = None;
    if st.screen == Screen::Player {
        // Leaving the player for another panel: stop it (it would keep playing, unseen).
        st.actions.push(Action::StopPlayer);
        st.player_full = false;
    }
    match target {
        Screen::Library => open_library(st, nav),
        Screen::Settings(_) => open_settings(st, nav),
        _ => {}
    }
}

/// Leaves the open screen: the player goes back to the clips, everything else home.
fn close_screen(st: &mut UiState, nav: &mut Nav) {
    st.app_picker = None;
    st.capturing_hotkey = None;
    st.delete_armed = None;
    if st.screen == Screen::Player {
        st.actions.push(Action::StopPlayer);
        st.player_full = false;
        st.screen = Screen::Library;
        // Back on the clip that was playing (the list keeps its scroll), not the first one.
        let i = st
            .player_clip
            .as_ref()
            .and_then(|c| st.clips.iter().position(|x| x.path == c.path))
            .unwrap_or(0);
        nav.reset(Some(Id::unique(("clip", i))));
    } else {
        st.screen = Screen::Main;
        nav.reset(Some(home_focus(st)));
    }
}

fn card(ui: &Ui, r: Rect) {
    let p = ui.painter();
    for i in 1..=6 {
        let a = 22 - i * 3;
        p.rect_filled(
            r.expand(i as f32 * 3.0).translate(vec2(0.0, 6.0)),
            CornerRadius::same((22 + i * 3) as u8),
            Color32::from_black_alpha(a as u8),
        );
    }
    p.rect_filled(r, CornerRadius::same(22), CARD);
    p.rect_stroke(
        r,
        CornerRadius::same(22),
        Stroke::new(1.0, Color32::from_white_alpha(16)),
        StrokeKind::Inside,
    );
}

/// Header of a panel: title on the left, X on the right. Returns true when the X was pressed.
fn panel_header(ui: &mut Ui, nav: &mut Nav, inner: Rect, title: &str) -> bool {
    ui.painter().text(
        pos2(inner.min.x + 4.0, inner.min.y + 22.0),
        Align2::LEFT_CENTER,
        title,
        bold(26.0),
        TEXT,
    );
    let x = Rect::from_min_size(pos2(inner.max.x - 44.0, inner.min.y), vec2(44.0, 44.0));
    button(
        ui,
        nav,
        Id::unique("panelx"),
        x,
        Some(icon::CLOSE),
        "",
        false,
        true,
    )
}

fn mic_name(st: &UiState) -> Option<String> {
    if st.settings.mic_device.is_empty() {
        return None;
    }
    let n = st
        .mics
        .iter()
        .find(|m| m.id == st.settings.mic_device)
        .map(|m| m.name.clone())
        .unwrap_or_else(|| "Microphone".into());
    // "Microphone (USB Audio Device)" -> keep it short.
    let n: String = n.chars().take(34).collect();
    Some(n)
}

/// Recording state, source and mic. Returns the right edge.
fn status_line(ui: &Ui, st: &UiState, pos: Pos2, max_w: f32) -> f32 {
    let s = &st.status;
    let p = ui.painter();
    let (dot, label) = if !s.recording {
        (TEXT_OFF, "Not recording".to_string())
    } else if s.paused {
        (
            Color32::from_rgb(255, 190, 60),
            format!("{}  ·  Paused", s.target),
        )
    } else {
        (REC, s.target.clone())
    };
    p.circle_filled(pos2(pos.x + 6.0, pos.y), 6.0, dot);
    let clip = p.with_clip_rect(Rect::from_min_max(
        pos2(pos.x, pos.y - 20.0),
        pos2(pos.x + max_w, pos.y + 20.0),
    ));
    let g = p.layout_no_wrap(label, bold(17.0), TEXT);
    let mut x = pos.x + 20.0 + g.size().x;
    clip.galley(pos2(pos.x + 20.0, pos.y - g.size().y / 2.0), g, TEXT);
    if let Some(m) = mic_name(st) {
        x += 18.0;
        clip.text(
            pos2(x, pos.y),
            Align2::LEFT_CENTER,
            icon::MIC,
            icons(15.0),
            TEXT_DIM,
        );
        let g = p.layout_no_wrap(m, font(15.0), TEXT_DIM);
        let w = g.size().x;
        clip.galley(pos2(x + 22.0, pos.y - g.size().y / 2.0), g, TEXT_DIM);
        x += 22.0 + w;
    }
    // The buffered length is kept current by the overlay itself: it repaints when the shown second changes.
    x.min(pos.x + max_w)
}

/// The buffered length as "1h 02m 05s", leaving out leading units that are zero ("2m 05s", "7s").
pub fn fmt_buffered(secs: f64) -> String {
    let b = secs.max(0.0) as u64;
    let (h, m, s) = (b / 3600, (b / 60) % 60, b % 60);
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Live buffer: time held, and how full the memory limit is.
fn buffer_meter(ui: &Ui, st: &UiState, r: Rect) {
    let s = &st.status;
    let p = ui.painter();
    let label = format!("{} buffered", fmt_buffered(s.buffered_now()));
    let g = p.layout_no_wrap(label, bold(15.0), TEXT);
    let tw = g.size().x;
    p.galley(pos2(r.min.x, r.center().y - g.size().y / 2.0), g, TEXT);
    let mem = format!("{} / {}", fmt_bytes(s.ram_used), fmt_bytes(s.ram_limit));
    let mg = p.layout_no_wrap(mem, font(13.0), TEXT_DIM);
    let mw = mg.size().x;
    p.galley(
        pos2(r.max.x - mw, r.center().y - mg.size().y / 2.0),
        mg,
        TEXT_DIM,
    );
    let track = Rect::from_min_max(
        pos2(r.min.x + tw + 14.0, r.center().y - 3.0),
        pos2(r.max.x - mw - 14.0, r.center().y + 3.0),
    );
    if track.width() > 20.0 {
        p.rect_filled(track, CornerRadius::same(3), PANEL_HI);
        let f = if s.ram_limit > 0 {
            (s.ram_used as f64 / s.ram_limit as f64).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };
        p.rect_filled(
            Rect::from_min_max(
                track.min,
                pos2(track.min.x + track.width() * f, track.max.y),
            ),
            CornerRadius::same(3),
            ACCENT_DIM,
        );
    }
}

/// The save bar along the bottom of the screen. `live` is false while another screen is open above it.
/// Returns the panel its clips / settings button asked for (opened by the caller, with the real navigation).
fn main_bar(
    ui: &mut Ui,
    st: &mut UiState,
    nav: &mut Nav,
    lay: &BarLayout,
    live: bool,
    outside_clicked: bool,
) -> Option<Screen> {
    let mut open = None;
    if live && outside_clicked {
        st.actions.push(Action::Close);
    }
    let inner = lay.inner;
    let buffered = st.buffered();

    // Header: status on the left, buffer meter, then clips / settings / close.
    let ya = inner.min.y + 22.0;
    let ib = 44.0;
    let close_r = Rect::from_min_size(pos2(inner.max.x - ib, ya - ib / 2.0), vec2(ib, ib));
    let set_r = close_r.translate(vec2(-(ib + 10.0), 0.0));
    let lib_r = set_r.translate(vec2(-(ib + 10.0), 0.0));
    let meter_w = 360.0;
    let status_max = if lay.meter_row {
        lib_r.min.x - inner.min.x - 16.0
    } else {
        lib_r.min.x - inner.min.x - meter_w - 40.0
    };
    status_line(ui, st, pos2(inner.min.x, ya), status_max);
    let meter = if lay.meter_row {
        Rect::from_min_size(
            pos2(inner.min.x, ya + 26.0),
            vec2(inner.width().min(520.0), 24.0),
        )
    } else {
        Rect::from_min_size(
            pos2(lib_r.min.x - 24.0 - meter_w, ya - 12.0),
            vec2(meter_w, 24.0),
        )
    };
    buffer_meter(ui, st, meter);
    if button(
        ui,
        nav,
        Id::unique("lib"),
        lib_r,
        Some(icon::LIBRARY),
        "",
        false,
        true,
    ) {
        open = Some(Screen::Library);
    }
    if button(
        ui,
        nav,
        Id::unique("settings"),
        set_r,
        Some(icon::SETTINGS),
        "",
        false,
        true,
    ) {
        open = Some(Screen::Settings(Tab::Video));
    }
    if button(
        ui,
        nav,
        Id::unique("close"),
        close_r,
        Some(icon::CLOSE),
        "",
        false,
        true,
    ) {
        st.actions.push(Action::Close);
    }

    // Tiles: each saves that much on click; the last one saves the whole buffer.
    let top = ya + 22.0 + if lay.meter_row { 34.0 } else { 0.0 } + 16.0;
    let rows_n = TILES.div_ceil(lay.per_row);
    for i in 0..TILES {
        let full = i == CHIPS.len();
        let secs = if full { buffered } else { CHIPS[i] };
        let (row, col) = (i / lay.per_row, i % lay.per_row);
        let in_row = if row + 1 == rows_n {
            TILES - row * lay.per_row
        } else {
            lay.per_row
        };
        let row_w = in_row as f32 * lay.tile_w + (in_row as f32 - 1.0) * TILE_GAP;
        let x0 = inner.center().x - row_w / 2.0;
        let r = Rect::from_min_size(
            pos2(
                x0 + col as f32 * (lay.tile_w + TILE_GAP),
                top + row as f32 * (TILE_H + TILE_GAP),
            ),
            vec2(lay.tile_w, TILE_H),
        );
        let enabled = secs <= buffered + 0.5 && buffered >= 1.0;
        let id = Id::unique(("tile", i));
        let resp = ui.interact(r, id, Sense::click());
        let (focused, act) = nav.item(id, r, Kind::Button);
        if resp.hovered() && ui.input(|i| i.pointer.delta() != Vec2::ZERO) {
            nav.mouse_used();
        }
        let hot = enabled && (resp.hovered() || (focused && nav.show_ring()));
        let t = ui.ctx().animate_bool_with_time(id.with("glow"), hot, 0.12);
        let bg = if hot { PANEL_HI } else { PANEL };
        ui.painter().rect_filled(r, CornerRadius::same(16), bg);
        glow(ui, r, 16.0, t);
        if focused && nav.show_ring() && !enabled {
            ring(ui, nav, r, true, 16.0);
        }
        let col_main = if enabled { TEXT } else { TEXT_OFF };
        if full {
            // How much that is right now (a little more may be recorded by the time it saves; the start can
            // also move up to one key frame later, to the first frame that can be decoded).
            ui.painter().text(
                r.center(),
                Align2::CENTER_CENTER,
                "Full video",
                bold(19.0),
                col_main,
            );
        } else {
            ui.painter().text(
                r.center(),
                Align2::CENTER_CENTER,
                format!("Last {}", fmt_short(secs)),
                bold(19.0),
                col_main,
            );
        }
        if enabled && (resp.clicked() || act) {
            if full {
                st.actions.push(Action::SaveFull);
            } else {
                st.dur = secs;
                st.actions.push(Action::Save(secs));
            }
        }
    }
    if !live {
        return open;
    }
    if nav.input.alt2 {
        open = Some(Screen::Library);
    }
    if nav.input.menu {
        open = Some(Screen::Settings(Tab::Video));
    }
    if nav.input.back {
        st.actions.push(Action::Close);
    }
    // Hint line.
    let hy = inner.max.y - 8.0;
    let msg = if buffered < 1.0 {
        if st.status.recording {
            String::new()
        } else {
            "Nothing recorded yet".to_string()
        }
    } else if st.pad_connected {
        "Ⓐ  save    Ⓨ  clips    ☰  settings    Ⓑ  close".to_string()
    } else {
        String::new()
    };
    if !st.status.error.is_empty() {
        ui.painter().text(
            pos2(inner.center().x, hy),
            Align2::CENTER_CENTER,
            &st.status.error,
            font(14.0),
            Color32::from_rgb(255, 150, 120),
        );
    } else {
        ui.painter().text(
            pos2(inner.center().x, hy),
            Align2::CENTER_CENTER,
            msg,
            font(13.0),
            TEXT_OFF,
        );
    }
    open
}

fn open_library(st: &mut UiState, nav: &mut Nav) {
    st.screen = Screen::Library;
    st.scroll = 0.0;
    st.actions.push(Action::RefreshLibrary);
    nav.reset(Some(Id::unique(("clip", 0usize))));
}

fn open_settings(st: &mut UiState, nav: &mut Nav) {
    st.screen = Screen::Settings(Tab::Video);
    nav.reset(Some(Id::unique(("tab", 0))));
}

// ------------------------------------------------------------------------------------------------ settings

fn settings_screen(
    ui: &mut Ui,
    st: &mut UiState,
    nav: &mut Nav,
    area: Rect,
    tab: Tab,
) -> Option<Rect> {
    let r = panel_rect(area, 1080.0, 700.0);
    card(ui, r);
    let inner = r.shrink(if r.width() < 700.0 { 18.0 } else { 28.0 });
    let tab_ids: Vec<Id> = (0..TABS.len()).map(|i| Id::unique(("tab", i))).collect();
    let on_tab = nav.focus.map(|f| tab_ids.contains(&f)).unwrap_or(false);
    let clicked_x = panel_header(ui, nav, inner, "Settings");
    if clicked_x || nav.input.back {
        let cur_tab = TABS.iter().position(|t| t.0 == tab).unwrap_or(0);
        if clicked_x {
            close_screen(st, nav);
            return None;
        } else if st.capturing_hotkey.is_some() {
            st.capturing_hotkey = None;
        } else if st.app_picker.is_some() {
            st.app_picker = None;
        } else if !on_tab && nav.focus != Some(Id::unique("panelx")) {
            // Back from the page goes to its tab first, then out.
            nav.set_focus(tab_ids[cur_tab]);
        } else {
            close_screen(st, nav);
            return None;
        }
    }

    // Tabs: names beside icons when there is room, icons only when narrow.
    let narrow = inner.width() < 820.0;
    let tw = if narrow { 56.0 } else { 200.0 };
    let tx = inner.min.x;
    let mut ty = inner.min.y + 72.0;
    for (i, (t, ic, label)) in TABS.iter().enumerate() {
        let tr = Rect::from_min_size(pos2(tx, ty), vec2(tw, 50.0));
        let id = tab_ids[i];
        let resp = ui.interact(tr, id, Sense::click());
        let (focused, act) = nav.item(id, tr, Kind::Button);
        let sel = *t == tab;
        if sel {
            ui.painter()
                .rect_filled(tr, CornerRadius::same(14), PANEL_HI);
            ui.painter().rect_filled(
                Rect::from_min_size(pos2(tr.min.x, tr.min.y + 12.0), vec2(4.0, 26.0)),
                CornerRadius::same(2),
                ACCENT,
            );
        } else if resp.hovered() {
            ui.painter().rect_filled(tr, CornerRadius::same(14), PANEL);
        }
        ring(ui, nav, tr, focused, 14.0);
        let col = if sel { TEXT } else { TEXT_DIM };
        if narrow {
            ui.painter()
                .text(tr.center(), Align2::CENTER_CENTER, *ic, icons(19.0), col);
        } else {
            ui.painter().text(
                pos2(tr.min.x + 22.0, tr.center().y),
                Align2::LEFT_CENTER,
                *ic,
                icons(18.0),
                col,
            );
            ui.painter().text(
                pos2(tr.min.x + 56.0, tr.center().y),
                Align2::LEFT_CENTER,
                *label,
                bold(17.0),
                col,
            );
        }
        if (resp.clicked() || act || (focused && nav.show_ring() && nav.input.dir.is_some()))
            && !sel
        {
            st.screen = Screen::Settings(*t);
            st.app_picker = None;
            st.capturing_hotkey = None;
        }
        ty += 58.0;
    }
    if nav.input.page != 0 {
        let i = TABS.iter().position(|t| t.0 == tab).unwrap_or(0) as i32;
        let j = (i + nav.input.page).rem_euclid(TABS.len() as i32) as usize;
        st.screen = Screen::Settings(TABS[j].0);
        nav.set_focus(tab_ids[j]);
    }

    let content = Rect::from_min_max(
        pos2(
            inner.min.x + tw + if narrow { 24.0 } else { 36.0 },
            inner.min.y + 72.0,
        ),
        inner.max,
    );
    ui.painter().line_segment(
        [
            pos2(content.min.x - 14.0, content.min.y),
            pos2(content.min.x - 14.0, content.max.y),
        ],
        Stroke::new(1.0, Color32::from_white_alpha(14)),
    );
    let before = st.settings.clone();
    let first_item = nav.item_count();
    match tab {
        Tab::Video => video_tab(ui, st, nav, content),
        Tab::Audio => audio_tab(ui, st, nav, content),
        Tab::Controls => controls_tab(ui, st, nav, content),
        Tab::General => general_tab(ui, st, nav, content),
    }
    // Right from a tab enters its page at the top, not at whatever row happens to line up.
    let from_tab = nav
        .prev_focus
        .map(|f| tab_ids.contains(&f))
        .unwrap_or(false);
    if from_tab
        && nav.input.dir == Some(super::nav::Dir::Right)
        && !nav.focus.map(|f| tab_ids.contains(&f)).unwrap_or(false)
    {
        if let Some(id) = nav.item_at(first_item) {
            nav.set_focus(id);
            ui.ctx().request_repaint();
        }
    }
    if before != st.settings {
        st.settings_dirty = true;
    }
    if st.settings_dirty && !ui.input(|i| i.pointer.any_down()) {
        st.settings_dirty = false;
        st.change();
    }
    Some(r)
}

const TABS: [(Tab, &str, &str); 4] = [
    (Tab::Video, icon::VIDEO, "Video"),
    (Tab::Audio, icon::AUDIO, "Audio"),
    (Tab::Controls, icon::PAD, "Controls"),
    (Tab::General, icon::GENERAL, "General"),
];

struct Rows {
    x: f32,
    y: f32,
    label_w: f32,
    w: f32,
    h: f32,
}
impl Rows {
    fn next(&mut self, ui: &Ui, label: &str) -> Rect {
        row_label(ui, self.x, self.y, self.h, label);
        let r = Rect::from_min_size(
            pos2(self.x + self.label_w, self.y),
            vec2(self.w - self.label_w, self.h),
        );
        self.y += self.h + 14.0;
        r
    }
}

fn rows(c: Rect) -> Rows {
    let label_w = if c.width() < 600.0 { 150.0 } else { 210.0 };
    Rows {
        x: c.min.x,
        y: c.min.y,
        label_w,
        w: c.width(),
        h: 44.0,
    }
}

/// A rough, deliberately pessimistic guess at how long the buffer holds with these settings (busy scenes).
fn length_estimate(st: &UiState) -> String {
    let s = &st.settings;
    let (ow, oh) = s.output_size(st.native.0.max(640), st.native.1.max(360));
    let av1 = match s.codec {
        CodecPref::Av1 => true,
        CodecPref::H264 => false,
        CodecPref::Auto => !st.status.codec.contains("264"),
    };
    let tracks = if s.all_desktop_audio {
        1
    } else {
        1 + s.extra_apps.len().min(4)
    } + (!s.mic_device.is_empty()) as usize;
    let tracks = if tracks > 1 { tracks + 1 } else { 1 };
    let kbps = s.video_kbps(av1, ow, oh) as f64 * 1.15 + s.audio_kbps as f64 * tracks as f64 + 30.0;
    let mins = s.ram_limit_mb as f64 * 1024.0 * 1024.0 * 8.0 / 1000.0 / kbps / 60.0 * 0.95;
    let m = if mins >= 30.0 {
        (mins / 5.0).floor() * 5.0
    } else if mins >= 2.0 {
        (mins / 2.0).floor() * 2.0
    } else {
        1.0
    };
    if mins < 2.0 {
        "About 1 min".into()
    } else if m >= 120.0 {
        format!("About {}h {}m", m as u64 / 60, m as u64 % 60)
    } else {
        format!("About {} min", m as u64)
    }
}

fn video_tab(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, c: Rect) {
    let mut rw = rows(c);
    let s = &mut st.settings;
    let res = [
        Resolution::Native,
        Resolution::P1440,
        Resolution::P1080,
        Resolution::P720,
    ];
    let r = rw.next(ui, "Resolution");
    if let Some(i) = segmented(
        ui,
        nav,
        Id::unique("res"),
        r,
        &["Native", "1440p", "1080p", "720p"],
        res.iter().position(|x| *x == s.resolution).unwrap_or(1),
        &[],
    ) {
        s.resolution = res[i];
    }
    let r = rw.next(ui, "Frame rate");
    if let Some(i) = segmented(
        ui,
        nav,
        Id::unique("fps"),
        r,
        &["30", "60"],
        if s.fps == 30 { 0 } else { 1 },
        &[],
    ) {
        s.fps = if i == 0 { 30 } else { 60 };
    }
    let q = [Quality::Low, Quality::Medium, Quality::High, Quality::Max];
    let r = rw.next(ui, "Quality");
    if let Some(i) = segmented(
        ui,
        nav,
        Id::unique("q"),
        r,
        &["Low", "Medium", "High", "Max"],
        q.iter().position(|x| *x == s.quality).unwrap_or(2),
        &[],
    ) {
        s.quality = q[i];
    }
    let codecs = [CodecPref::Auto, CodecPref::Av1, CodecPref::H264];
    let r = rw.next(ui, "Codec");
    if let Some(i) = segmented(
        ui,
        nav,
        Id::unique("codec"),
        r,
        &["Auto", "AV1", "H.264"],
        codecs.iter().position(|x| *x == s.codec).unwrap_or(0),
        &[],
    ) {
        s.codec = codecs[i];
    }
    let encs = [
        EncoderPref::Auto,
        EncoderPref::Nvidia,
        EncoderPref::Amd,
        EncoderPref::Intel,
    ];
    let r = rw.next(ui, "Encoder");
    if let Some(i) = segmented(
        ui,
        nav,
        Id::unique("enc"),
        r,
        &["Auto", "NVIDIA", "AMD", "Intel"],
        encs.iter().position(|x| *x == s.encoder).unwrap_or(0),
        &[],
    ) {
        s.encoder = encs[i];
    }
    let r = rw.next(ui, "Record cursor");
    if toggle(
        ui,
        nav,
        Id::unique("cursor"),
        Rect::from_min_size(r.min, vec2(64.0, 36.0)).translate(vec2(0.0, 4.0)),
        s.capture_cursor,
    ) {
        s.capture_cursor = !s.capture_cursor;
    }

    // Memory: how much RAM the replay may use, and roughly how long that holds with the settings above.
    let r = rw.next(ui, "Memory");
    let total_mb = total_ram_mb() as f64;
    let max_gb = ((total_mb * 0.75) / 1024.0).floor().max(1.0);
    let gb = st.settings.ram_limit_mb as f64 / 1024.0;
    let id = Id::unique("ram");
    let resp = ui.interact(r, id, Sense::click_and_drag());
    let (focused, _) = nav.item(id, r, Kind::Adjust);
    let vw = 92.0;
    let track = Rect::from_min_max(
        pos2(r.min.x + 12.0, r.center().y - 5.0),
        pos2(r.max.x - vw - 16.0, r.center().y + 5.0),
    );
    let p = ui.painter();
    p.rect_filled(track, CornerRadius::same(5), PANEL);
    let f = ((gb - 0.25) / (max_gb - 0.25)).clamp(0.0, 1.0) as f32;
    p.rect_filled(
        Rect::from_min_max(
            track.min,
            pos2(track.min.x + track.width() * f, track.max.y),
        ),
        CornerRadius::same(5),
        ACCENT,
    );
    p.circle_filled(
        pos2(track.min.x + track.width() * f, track.center().y),
        12.0,
        TEXT,
    );
    ring(ui, nav, r, focused, 22.0);
    p.text(
        pos2(r.max.x - 4.0, r.center().y),
        Align2::RIGHT_CENTER,
        format!("{} GB", fmt_gb(gb)),
        bold(17.0),
        TEXT,
    );
    let set_gb = |st: &mut UiState, g: f64| {
        st.settings.ram_limit_mb = ((g.clamp(0.25, max_gb) * 4.0).round() / 4.0 * 1024.0) as u32;
    };
    if let Some(pos) = resp.interact_pointer_pos() {
        if resp.dragged() || resp.clicked() {
            let f = ((pos.x - track.min.x) / track.width()).clamp(0.0, 1.0) as f64;
            set_gb(st, 0.25 + f * (max_gb - 0.25));
            nav.set_focus(id);
        }
    }
    if focused && nav.adjust != 0 {
        set_gb(
            st,
            gb + nav.adjust as f64 * if gb < 2.0 { 0.25 } else { 0.5 },
        );
    }
    let r = rw.next(ui, "Replay length");
    let est = length_estimate(st);
    ui.painter().text(
        pos2(r.min.x, r.center().y),
        Align2::LEFT_CENTER,
        est,
        bold(19.0),
        TEXT,
    );

    if st.status.recording {
        let info = format!(
            "Now: {}  ·  {}×{}  ·  {} fps  ·  {}",
            st.status.codec, st.status.size.0, st.status.size.1, st.status.fps, st.status.encoder
        );
        ui.painter().text(
            pos2(c.min.x, c.max.y - 4.0),
            Align2::LEFT_BOTTOM,
            info,
            font(13.0),
            TEXT_OFF,
        );
    }
}

fn audio_tab(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, c: Rect) {
    if let Some(list) = st.app_picker.clone() {
        app_picker(ui, st, nav, c, &list);
        return;
    }
    let mut rw = rows(c);
    let r = rw.next(ui, "All desktop audio");
    if toggle(
        ui,
        nav,
        Id::unique("alldesk"),
        Rect::from_min_size(r.min, vec2(64.0, 36.0)).translate(vec2(0.0, 4.0)),
        st.settings.all_desktop_audio,
    ) {
        st.settings.all_desktop_audio = !st.settings.all_desktop_audio;
    }
    // Apps on their own tracks.
    let r = rw.next(ui, "Also record");
    let enabled = !st.settings.all_desktop_audio;
    let mut x = r.min.x;
    let mut remove = None;
    for (i, app) in st.settings.extra_apps.iter().enumerate() {
        let name = app.trim_end_matches(".exe").trim_end_matches(".EXE");
        let w = galley_w(ui, name, bold(15.0)) + 64.0;
        let cr = Rect::from_min_size(pos2(x, r.min.y), vec2(w, r.height()));
        if button(
            ui,
            nav,
            Id::unique(("app", i)),
            cr,
            Some(icon::CLOSE),
            name,
            false,
            enabled,
        ) {
            remove = Some(i);
        }
        x += w + 10.0;
    }
    if let Some(i) = remove {
        st.settings.extra_apps.remove(i);
    }
    if enabled && st.settings.extra_apps.len() < 4 {
        let ar = Rect::from_min_size(pos2(x, r.min.y), vec2(120.0, r.height()));
        if button(
            ui,
            nav,
            Id::unique("addapp"),
            ar,
            Some(icon::ADD),
            "App",
            false,
            true,
        ) {
            st.actions.push(Action::RequestApps);
        }
    }
    if !enabled {
        ui.painter().text(
            pos2(r.max.x, r.center().y),
            Align2::RIGHT_CENTER,
            "Off with all desktop audio",
            font(13.0),
            TEXT_OFF,
        );
    }
    // Mic.
    let r = rw.next(ui, "Microphone");
    let mut names: Vec<String> = vec!["None".into()];
    let mut ids: Vec<String> = vec![String::new()];
    for m in &st.mics {
        names.push(m.name.clone());
        ids.push(m.id.clone());
    }
    let cur = ids
        .iter()
        .position(|i| *i == st.settings.mic_device)
        .unwrap_or(0);
    let step = stepper(ui, nav, Id::unique("mic"), r, &names[cur]);
    if step != 0 {
        let j = (cur as i32 + step).rem_euclid(ids.len() as i32) as usize;
        st.settings.mic_device = ids[j].clone();
    }
    if !st.settings.mic_device.is_empty() {
        // Mic level in clips only; the Windows level is left alone.
        let r = rw.next(ui, "Mic volume");
        let id = Id::unique("micgain");
        let resp = ui.interact(r, id, Sense::click_and_drag());
        let (focused, _) = nav.item(id, r, Kind::Adjust);
        let vw = 92.0;
        let track = Rect::from_min_max(
            pos2(r.min.x + 12.0, r.center().y - 5.0),
            pos2(r.max.x - vw - 16.0, r.center().y + 5.0),
        );
        let f = (st.settings.mic_gain / 2.0).clamp(0.0, 1.0);
        let p = ui.painter();
        p.rect_filled(track, CornerRadius::same(5), PANEL);
        p.rect_filled(
            Rect::from_min_max(
                track.min,
                pos2(track.min.x + track.width() * f, track.max.y),
            ),
            CornerRadius::same(5),
            ACCENT,
        );
        p.circle_filled(
            pos2(track.min.x + track.width() * f, track.center().y),
            12.0,
            TEXT,
        );
        ring(ui, nav, r, focused, 22.0);
        p.text(
            pos2(r.max.x - 4.0, r.center().y),
            Align2::RIGHT_CENTER,
            format!("{}%", (st.settings.mic_gain * 100.0).round() as i32),
            bold(17.0),
            TEXT,
        );
        if let Some(pos) = resp.interact_pointer_pos() {
            if resp.dragged() || resp.clicked() {
                let f = ((pos.x - track.min.x) / track.width()).clamp(0.0, 1.0);
                st.settings.mic_gain = (f * 40.0).round() / 20.0;
                nav.set_focus(id);
            }
        }
        if focused && nav.adjust != 0 {
            st.settings.mic_gain =
                (st.settings.mic_gain + nav.adjust as f32 * 0.05).clamp(0.0, 2.0);
        }
    }
    let r = rw.next(ui, "Bitrate");
    let rates = [128u32, 160, 192];
    if let Some(i) = segmented(
        ui,
        nav,
        Id::unique("abr"),
        r,
        &["128k", "160k", "192k"],
        rates
            .iter()
            .position(|x| *x == st.settings.audio_kbps)
            .unwrap_or(2),
        &[],
    ) {
        st.settings.audio_kbps = rates[i];
    }
    let tracks = if st.settings.all_desktop_audio {
        1
    } else {
        1 + st.settings.extra_apps.len()
    } + (!st.settings.mic_device.is_empty()) as usize;
    let note = if tracks > 1 {
        format!("{} sources: one mixed track plus one track each", tracks)
    } else if st.settings.all_desktop_audio {
        "Desktop audio".to_string()
    } else {
        "Game only".to_string()
    };
    ui.painter().text(
        pos2(c.min.x, c.max.y - 8.0),
        Align2::LEFT_BOTTOM,
        note,
        font(14.0),
        TEXT_DIM,
    );
}

fn app_picker(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, c: Rect, list: &[(String, String)]) {
    ui.painter().text(
        pos2(c.min.x, c.min.y + 14.0),
        Align2::LEFT_CENTER,
        "Pick an app",
        bold(19.0),
        TEXT,
    );
    let mut y = c.min.y + 44.0 - st.scroll;
    let clip = ui.painter().clip_rect();
    ui.set_clip_rect(Rect::from_min_max(
        pos2(c.min.x - 8.0, c.min.y + 36.0),
        c.max,
    ));
    let mut picked = None;
    for (i, (exe, title)) in list.iter().enumerate() {
        let r = Rect::from_min_size(pos2(c.min.x, y), vec2(c.width(), 48.0));
        let id = Id::unique(("pick", i));
        let resp = ui.interact(r, id, Sense::click());
        let (focused, act) = nav.item(id, r, Kind::Button);
        if focused && nav.show_ring() {
            // Keep the focused row visible.
            if r.max.y > c.max.y {
                st.scroll += r.max.y - c.max.y;
            } else if r.min.y < c.min.y + 44.0 {
                st.scroll = (st.scroll - (c.min.y + 44.0 - r.min.y)).max(0.0);
            }
        }
        ui.painter().rect_filled(
            r,
            CornerRadius::same(12),
            if resp.hovered() || (focused && nav.show_ring()) {
                PANEL_HI
            } else {
                PANEL
            },
        );
        ring(ui, nav, r, focused, 12.0);
        ui.painter().text(
            pos2(r.min.x + 16.0, r.center().y),
            Align2::LEFT_CENTER,
            exe.trim_end_matches(".exe"),
            bold(16.0),
            TEXT,
        );
        let t: String = title.chars().take(60).collect();
        ui.painter().text(
            pos2(r.min.x + 260.0, r.center().y),
            Align2::LEFT_CENTER,
            t,
            font(14.0),
            TEXT_DIM,
        );
        if resp.clicked() || act {
            picked = Some(exe.clone());
        }
        y += 56.0;
    }
    if resp_scroll(ui, c) != 0.0 {
        st.scroll = (st.scroll - resp_scroll(ui, c))
            .clamp(0.0, (list.len() as f32 * 56.0 - c.height() + 60.0).max(0.0));
    }
    ui.set_clip_rect(clip);
    if let Some(exe) = picked {
        if !st
            .settings
            .extra_apps
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&exe))
        {
            st.settings.extra_apps.push(exe);
        }
        st.app_picker = None;
        st.scroll = 0.0;
        nav.reset(Some(Id::unique("addapp")));
    }
}

fn resp_scroll(ui: &Ui, area: Rect) -> f32 {
    ui.input(|i| {
        if i.pointer
            .hover_pos()
            .map(|p| area.contains(p))
            .unwrap_or(false)
        {
            wheel_lines(i) * 50.0
        } else {
            0.0
        }
    })
}

fn hotkey_row(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, r: Rect, which: u8) {
    let id = Id::unique(("hk", which));
    let hk = if which == 0 {
        st.settings.hotkey_save
    } else {
        st.settings.hotkey_overlay
    };
    let capturing = st.capturing_hotkey == Some(which);
    let label = if capturing {
        "Press keys…".to_string()
    } else {
        hk.label()
    };
    if button(
        ui,
        nav,
        id,
        Rect::from_min_size(r.min, vec2(220.0, r.height())),
        Some(icon::KEYBOARD),
        &label,
        capturing,
        true,
    ) {
        st.capturing_hotkey = if capturing { None } else { Some(which) };
        st.captured_key = None;
    }
    if capturing {
        if let Some(k) = st.captured_key.take() {
            // The other action's key can't be reused (only one of them could be registered).
            let other = if which == 0 {
                st.settings.hotkey_overlay
            } else {
                st.settings.hotkey_save
            };
            if k != other {
                if which == 0 {
                    st.settings.hotkey_save = k;
                } else {
                    st.settings.hotkey_overlay = k;
                }
                st.capturing_hotkey = None;
            }
        }
    }
    let clear = Rect::from_min_size(pos2(r.min.x + 232.0, r.min.y), vec2(r.height(), r.height()));
    if hk.vk != 0
        && button(
            ui,
            nav,
            id.with("clr"),
            clear,
            Some(icon::DELETE),
            "",
            false,
            true,
        )
    {
        if which == 0 {
            st.settings.hotkey_save = Hotkey { mods: 0, vk: 0 };
        } else {
            st.settings.hotkey_overlay = Hotkey { mods: 0, vk: 0 };
        }
    }
}

fn controls_tab(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, c: Rect) {
    let mut rw = rows(c);
    let r = rw.next(ui, "Open overlay");
    hotkey_row(ui, st, nav, r, 1);
    let r = rw.next(ui, "Quick save");
    hotkey_row(ui, st, nav, r, 0);
    let r = rw.next(ui, "Quick save length");
    let lens = [15u32, 30, 60, 120, 300, 600];
    let cur = lens
        .iter()
        .position(|x| *x == st.settings.quick_save_secs)
        .unwrap_or(2);
    let labels: Vec<String> = lens.iter().map(|l| fmt_short(*l as f64)).collect();
    let lr: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
    if let Some(i) = segmented(ui, nav, Id::unique("qslen"), r, &lr, cur, &[]) {
        st.settings.quick_save_secs = lens[i];
    }
    let r = rw.next(ui, "Controller: overlay");
    let cur = PadShortcut::ALL
        .iter()
        .position(|x| *x == st.settings.pad_shortcut)
        .unwrap_or(0);
    let s = stepper(
        ui,
        nav,
        Id::unique("padsc"),
        r,
        PadShortcut::ALL[cur].label(),
    );
    if s != 0 {
        st.settings.pad_shortcut =
            PadShortcut::ALL[(cur as i32 + s).rem_euclid(PadShortcut::ALL.len() as i32) as usize];
    }
    let r = rw.next(ui, "Controller: quick save");
    let cur = PadQuickSave::ALL
        .iter()
        .position(|x| *x == st.settings.pad_quick_save)
        .unwrap_or(0);
    let s = stepper(
        ui,
        nav,
        Id::unique("padqs"),
        r,
        PadQuickSave::ALL[cur].label(),
    );
    if s != 0 {
        st.settings.pad_quick_save =
            PadQuickSave::ALL[(cur as i32 + s).rem_euclid(PadQuickSave::ALL.len() as i32) as usize];
    }
    let r = rw.next(ui, "On save");
    let fb = [
        ("Sound", st.settings.feedback_sound),
        ("Rumble", st.settings.feedback_rumble),
    ];
    let mut x = r.min.x;
    for (i, (name, on)) in fb.iter().enumerate() {
        let br = Rect::from_min_size(pos2(x, r.min.y), vec2(130.0, r.height()));
        if button(
            ui,
            nav,
            Id::unique(("fb", i)),
            br,
            Some(if *on { icon::CHECK } else { icon::CLOSE }),
            name,
            *on,
            true,
        ) {
            match i {
                0 => st.settings.feedback_sound = !st.settings.feedback_sound,
                _ => st.settings.feedback_rumble = !st.settings.feedback_rumble,
            }
        }
        x += 140.0;
    }
    ui.painter().text(
        pos2(c.min.x, c.max.y - 8.0),
        Align2::LEFT_BOTTOM,
        if st.pad_connected {
            "Controller connected"
        } else {
            "No controller connected"
        },
        font(14.0),
        TEXT_DIM,
    );
}

fn general_tab(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, c: Rect) {
    let mut rw = rows(c);
    let r = rw.next(ui, "Record");
    if let Some(i) = segmented(
        ui,
        nav,
        Id::unique("mode"),
        r,
        &["Games", "Everything"],
        if st.settings.mode == CaptureMode::Games {
            0
        } else {
            1
        },
        &[],
    ) {
        st.settings.mode = if i == 0 {
            CaptureMode::Games
        } else {
            CaptureMode::Everything
        };
    }
    if st.settings.mode == CaptureMode::Games {
        let r = rw.next(ui, "Desktop when no game");
        if toggle(
            ui,
            nav,
            Id::unique("desk"),
            Rect::from_min_size(r.min, vec2(64.0, 36.0)).translate(vec2(0.0, 4.0)),
            st.settings.record_desktop,
        ) {
            st.settings.record_desktop = !st.settings.record_desktop;
        }
    }
    if st.monitors > 1 {
        let r = rw.next(ui, "Monitor");
        let s = stepper(
            ui,
            nav,
            Id::unique("mon"),
            Rect::from_min_size(r.min, vec2(260.0, r.height())),
            &format!("Display {}", st.settings.monitor + 1),
        );
        if s != 0 {
            st.settings.monitor =
                (st.settings.monitor as i32 + s).rem_euclid(st.monitors as i32) as u32;
        }
    }
    let r = rw.next(ui, "Save to");
    let b1 = Rect::from_min_size(pos2(r.min.x, r.min.y), vec2(120.0, r.height()));
    let b2 = Rect::from_min_size(pos2(r.min.x + 130.0, r.min.y), vec2(120.0, r.height()));
    let room = ((r.width() - 270.0) / 7.5).max(0.0) as usize;
    if room > 8 {
        let p = &st.settings.save_dir;
        let path = if p.chars().count() > room {
            format!(
                "…{}",
                p.chars()
                    .rev()
                    .take(room - 1)
                    .collect::<String>()
                    .chars()
                    .rev()
                    .collect::<String>()
            )
        } else {
            p.clone()
        };
        ui.painter().text(
            pos2(r.min.x + 268.0, r.center().y),
            Align2::LEFT_CENTER,
            path,
            font(14.0),
            TEXT_DIM,
        );
    }
    if button(
        ui,
        nav,
        Id::unique("folderchg"),
        b1,
        Some(icon::FOLDER),
        "Change",
        false,
        true,
    ) {
        st.actions.push(Action::ChooseFolder);
    }
    if button(
        ui,
        nav,
        Id::unique("folderopen"),
        b2,
        Some(icon::OPEN),
        "Open",
        false,
        true,
    ) {
        st.actions.push(Action::OpenFolder);
    }
    let r = rw.next(ui, "Start with Windows");
    if toggle(
        ui,
        nav,
        Id::unique("startup"),
        Rect::from_min_size(r.min, vec2(64.0, 36.0)).translate(vec2(0.0, 4.0)),
        st.settings.start_with_windows,
    ) {
        st.settings.start_with_windows = !st.settings.start_with_windows;
    }
    let r = rw.next(ui, "Pause while open");
    if toggle(
        ui,
        nav,
        Id::unique("pauseopen"),
        Rect::from_min_size(r.min, vec2(64.0, 36.0)).translate(vec2(0.0, 4.0)),
        st.settings.pause_while_overlay,
    ) {
        st.settings.pause_while_overlay = !st.settings.pause_while_overlay;
    }
    let r = rw.next(ui, "Recording");
    let paused = st.status.user_paused;
    if button(
        ui,
        nav,
        Id::unique("userpause"),
        Rect::from_min_size(r.min, vec2(170.0, r.height())),
        Some(if paused { icon::PLAY } else { icon::PAUSE }),
        if paused { "Resume" } else { "Pause" },
        false,
        true,
    ) {
        st.actions.push(Action::PauseRecording(!paused));
    }
    let r = rw.next(ui, "Updates");
    let ust = crate::updater::state();
    let avail = matches!(ust, crate::updater::State::Available { .. });
    let (label, enabled) = match &ust {
        crate::updater::State::Available { version, .. } => (format!("Install {version}"), true),
        crate::updater::State::Checking => ("Checking…".to_string(), false),
        crate::updater::State::Installing => ("Installing…".to_string(), false),
        _ => ("Check".to_string(), true),
    };
    if button(
        ui,
        nav,
        Id::unique("updcheck"),
        Rect::from_min_size(r.min, vec2(170.0, r.height())),
        None,
        &label,
        avail,
        enabled,
    ) {
        if avail {
            crate::updater::install()
        } else {
            crate::updater::check(false)
        }
    }
    let note = match &ust {
        crate::updater::State::UpToDate => "Up to date".to_string(),
        crate::updater::State::Failed(e) => e.clone(),
        _ => String::new(),
    };
    ui.painter().text(
        pos2(r.min.x + 186.0, r.center().y),
        Align2::LEFT_CENTER,
        note,
        font(14.0),
        TEXT_DIM,
    );
    let tg = Rect::from_min_size(pos2(r.max.x - 64.0, r.min.y + 4.0), vec2(64.0, 36.0));
    ui.painter().text(
        pos2(tg.min.x - 12.0, r.center().y),
        Align2::RIGHT_CENTER,
        "Auto",
        font(15.0),
        TEXT,
    );
    if toggle(ui, nav, Id::unique("autoupd"), tg, st.settings.auto_update) {
        st.settings.auto_update = !st.settings.auto_update;
    }
    if matches!(
        ust,
        crate::updater::State::Checking | crate::updater::State::Installing
    ) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(200));
    }
    let r = rw.next(ui, "Overlay takes focus");
    if toggle(
        ui,
        nav,
        Id::unique("takesfocus"),
        Rect::from_min_size(r.min, vec2(64.0, 36.0)).translate(vec2(0.0, 4.0)),
        st.settings.overlay_takes_focus,
    ) {
        st.settings.overlay_takes_focus = !st.settings.overlay_takes_focus;
    }
    let r = rw.next(ui, "Show overlay in clips");
    if toggle(
        ui,
        nav,
        Id::unique("ovrec"),
        Rect::from_min_size(r.min, vec2(64.0, 36.0)).translate(vec2(0.0, 4.0)),
        st.settings.overlay_in_recordings,
    ) {
        st.settings.overlay_in_recordings = !st.settings.overlay_in_recordings;
    }
    ui.painter().text(
        pos2(c.min.x, c.max.y - 4.0),
        Align2::LEFT_BOTTOM,
        concat!("RBSR - Rolling Buffer Screen Recorder ", env!("CARGO_PKG_VERSION"), "  ·  GPL-3.0"),
        font(13.0),
        TEXT_OFF,
    );
}

// ------------------------------------------------------------------------------------------------ library

/// Thumbnails round their top corners to match the card.
const THUMB_CORNERS: CornerRadius = CornerRadius {
    nw: 16,
    ne: 16,
    sw: 0,
    se: 0,
};

fn library_screen(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, area: Rect) -> Option<Rect> {
    let r = panel_rect(area, 1180.0, 760.0);
    card(ui, r);
    let inner = r.shrink(if r.width() < 700.0 { 18.0 } else { 28.0 });
    if panel_header(ui, nav, inner, "Clips") || nav.input.back {
        close_screen(st, nav);
        return None;
    }
    let fr = Rect::from_min_size(
        pos2(inner.max.x - 44.0 - 10.0 - 120.0, inner.min.y),
        vec2(120.0, 44.0),
    );
    if button(
        ui,
        nav,
        Id::unique("libfolder"),
        fr,
        Some(icon::FOLDER),
        "Folder",
        false,
        true,
    ) {
        st.actions.push(Action::OpenFolder);
    }
    // The grid sits inside `area` with room for the focus outline; drawing is clipped to `view`.
    let view = Rect::from_min_max(
        pos2(inner.min.x - 6.0, inner.min.y + 56.0),
        pos2(inner.max.x + 6.0, inner.max.y - 18.0),
    );
    let area = view.shrink(8.0);
    if st.clips.is_empty() {
        ui.painter().text(
            area.center(),
            Align2::CENTER_CENTER,
            "No clips yet",
            bold(22.0),
            TEXT_DIM,
        );
        return Some(r);
    }
    let gap = 18.0;
    let cols = (((area.width() + gap) / (250.0 + gap)).floor() as usize).clamp(1, 4);
    let cw = (area.width() - gap * (cols as f32 - 1.0)) / cols as f32;
    let th = cw * 9.0 / 16.0;
    let ch = th + 58.0;
    let old_clip = ui.clip_rect();
    ui.set_clip_rect(view);
    let wheel = resp_scroll(ui, area);
    let rows_n = st.clips.len().div_ceil(cols);
    let max_scroll = (rows_n as f32 * (ch + gap) - area.height()).max(0.0);
    st.scroll = (st.scroll - wheel).clamp(0.0, max_scroll);
    let hover = ui.input(|i| i.pointer.hover_pos());
    let mut play = None;
    let mut delete = None;
    let mut reveal = None;
    let mut want = Vec::new();
    for (i, clip) in st.clips.iter().enumerate() {
        let (row, col) = (i / cols, i % cols);
        let cr = Rect::from_min_size(
            pos2(
                area.min.x + col as f32 * (cw + gap),
                area.min.y + row as f32 * (ch + gap) - st.scroll,
            ),
            vec2(cw, ch),
        );
        let id = Id::unique(("clip", i));
        let (focused, act) = nav.item(id, cr, Kind::Button);
        if focused && nav.show_ring() {
            let before = st.scroll;
            if cr.max.y > area.max.y {
                st.scroll = (st.scroll + cr.max.y - area.max.y).min(max_scroll);
            } else if cr.min.y < area.min.y {
                st.scroll = (st.scroll - (area.min.y - cr.min.y)).max(0.0);
            }
            if st.scroll != before {
                // Cards before this one were placed at the old scroll: draw again at once, or the torn grid
                // stays up until the next input (the overlay only redraws when asked).
                ui.ctx().request_repaint();
            }
        }
        // Thumbnails for what's on screen and a screen's worth either side (ready before a scroll reaches them).
        if cr.max.y > area.min.y - area.height()
            && cr.min.y < area.max.y + area.height()
            && !st.thumbs.contains_key(&clip.path)
        {
            want.push(clip.path.clone());
        }
        if cr.max.y < area.min.y - 10.0 || cr.min.y > area.max.y + 10.0 {
            continue;
        }
        let vis = cr.intersect(view);
        let resp = ui.interact(vis, id, Sense::click());
        // Hover by position, so the delete button on top doesn't make the card flicker.
        let over = hover.is_some_and(|p| vis.contains(p)) && ui.is_enabled();
        let hot = over || (focused && nav.show_ring());
        ui.painter().rect_filled(
            cr,
            CornerRadius::same(16),
            if hot { PANEL_HI } else { PANEL },
        );
        ring(ui, nav, cr, focused, 16.0);
        let tr = Rect::from_min_size(cr.min, vec2(cw, th));
        if let Some((tex, tw, thh)) = st.thumbs.get(&clip.path).copied() {
            // Fit the thumbnail (cover) in 16:9.
            let ta = tw as f32 / thh.max(1) as f32;
            let (u0, v0, u1, v1) = if ta > 16.0 / 9.0 {
                let u = (1.0 - (16.0 / 9.0) / ta) / 2.0;
                (u, 0.0, 1.0 - u, 1.0)
            } else {
                let v = (1.0 - ta / (16.0 / 9.0)) / 2.0;
                (0.0, v, 1.0, 1.0 - v)
            };
            let img = egui::epaint::RectShape::filled(tr, THUMB_CORNERS, Color32::WHITE)
                .with_texture(
                    egui::TextureId::User(tex),
                    Rect::from_min_max(pos2(u0, v0), pos2(u1, v1)),
                );
            ui.painter().with_clip_rect(view).add(img);
        } else {
            ui.painter().rect_filled(
                tr,
                CornerRadius {
                    nw: 16,
                    ne: 16,
                    sw: 0,
                    se: 0,
                },
                Color32::from_rgb(28, 30, 34),
            );
            ui.painter().text(
                tr.center(),
                Align2::CENTER_CENTER,
                icon::VIDEO,
                icons(30.0),
                TEXT_OFF,
            );
        }
        // Duration badge.
        let d = fmt_duration(clip.secs);
        let dw = galley_w(ui, &d, bold(13.0)) + 14.0;
        let db = Rect::from_min_size(pos2(tr.max.x - dw - 8.0, tr.max.y - 30.0), vec2(dw, 22.0));
        ui.painter()
            .rect_filled(db, CornerRadius::same(11), Color32::from_black_alpha(190));
        ui.painter()
            .text(db.center(), Align2::CENTER_CENTER, d, bold(13.0), TEXT);
        let title: String = clip.game.chars().take(28).collect();
        ui.painter().with_clip_rect(vis).text(
            pos2(cr.min.x + 14.0, tr.max.y + 18.0),
            Align2::LEFT_CENTER,
            title,
            bold(15.0),
            TEXT,
        );
        let date = clip.name.split(' ').rev().nth(1).unwrap_or("").to_string();
        let time = clip
            .name
            .split(' ')
            .next_back()
            .unwrap_or("")
            .replace('-', ":");
        ui.painter().with_clip_rect(vis).text(
            pos2(cr.min.x + 14.0, tr.max.y + 40.0),
            Align2::LEFT_CENTER,
            format!("{date}  {time}  ·  {}", fmt_bytes(clip.bytes)),
            font(13.0),
            TEXT_DIM,
        );
        let armed = st
            .delete_armed
            .as_ref()
            .map(|(p, t)| p == &clip.path && t.elapsed().as_secs_f32() < 3.0)
            .unwrap_or(false);
        let mut on_del = false;
        let shade = ui
            .ctx()
            .animate_bool_with_time(id.with("delshade"), armed, 0.18);
        if shade > 0.0 {
            ui.painter().with_clip_rect(view).rect_filled(
                tr,
                THUMB_CORNERS,
                Color32::from_black_alpha((200.0 * shade) as u8),
            );
        }
        if hot || armed {
            // Delete control on the card.
            let del = Rect::from_min_size(pos2(tr.max.x - 42.0, tr.min.y + 10.0), vec2(32.0, 32.0));
            let dr = ui.interact(del, id.with("del"), Sense::click());
            on_del = hover.is_some_and(|p| del.contains(p));
            ui.painter().circle_filled(
                del.center(),
                16.0,
                if armed {
                    REC
                } else if on_del {
                    Color32::from_black_alpha(235)
                } else {
                    Color32::from_black_alpha(170)
                },
            );
            ui.painter().text(
                del.center(),
                Align2::CENTER_CENTER,
                icon::DELETE,
                icons(14.0),
                TEXT,
            );
            if dr.clicked() {
                delete = Some((clip.path.clone(), armed, i));
            }
        }
        if resp.clicked() && !on_del {
            play = Some(clip.clone());
        }
        if armed {
            ui.painter().text(
                tr.center(),
                Align2::CENTER_CENTER,
                "Press again to delete",
                bold(15.0),
                TEXT,
            );
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(250));
        }
        if act {
            play = Some(clip.clone());
        }
        if focused && nav.input.alt {
            delete = Some((clip.path.clone(), armed, i));
        }
        if focused && nav.input.alt2 {
            reveal = Some(clip.path.clone());
        }
    }
    ui.set_clip_rect(old_clip);
    st.want_thumbs = want;
    let hint = if st.pad_connected {
        "Ⓐ play    Ⓧ delete    Ⓨ show in folder    Ⓑ close"
    } else {
        "Enter play    Del delete    Esc close"
    };
    ui.painter().text(
        pos2(inner.center().x, inner.max.y),
        Align2::CENTER_BOTTOM,
        hint,
        font(13.0),
        TEXT_OFF,
    );
    if let Some((p, armed, i)) = delete {
        if armed {
            st.actions.push(Action::Delete(p));
            st.delete_armed = None;
            // The focus stays on the same slot (the next clip moves up into it); the last clip hands it back.
            if nav.focus == Some(Id::unique(("clip", i))) && i + 1 == st.clips.len() && i > 0 {
                nav.set_focus(Id::unique(("clip", i - 1)));
            }
        } else {
            st.delete_armed = Some((p, Instant::now()));
        }
    }
    if let Some(p) = reveal {
        st.actions.push(Action::Reveal(p));
    }
    if let Some(c) = play {
        st.player_clip = Some(c.clone());
        st.screen = Screen::Player;
        st.player_full = false;
        st.actions.push(Action::Play(c.path));
        nav.reset(Some(Id::unique("pp")));
    }
    Some(r)
}

// ------------------------------------------------------------------------------------------------ player

/// The clip player: a floating window above the bar, or the whole screen.
fn player_screen(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, area: Rect) -> Option<Rect> {
    let full = st.player_full;
    let aspect = st
        .player
        .as_ref()
        .and_then(|p| p.tex)
        .map(|(_, w, h)| w as f32 / h.max(1) as f32)
        .unwrap_or(16.0 / 9.0);
    let (head_h, ctrl_h, pad) = (60.0, 76.0, if full { 0.0 } else { 20.0 });
    // Window size: as big as fits, keeping the video's shape.
    let r = if full {
        area
    } else {
        let max_w = area.width().min(1500.0);
        let mut vw = max_w - pad * 2.0;
        let mut vh = vw / aspect;
        let room = area.height() - head_h - ctrl_h - pad;
        if vh > room {
            vh = room.max(80.0);
            vw = vh * aspect;
        }
        let w = (vw + pad * 2.0).max(560.0_f32.min(area.width()));
        let h = head_h + vh + ctrl_h + pad;
        Rect::from_center_size(pos2(area.center().x, area.max.y - h / 2.0), vec2(w, h))
    };
    if !full {
        card(ui, r);
    }
    let inner = if full {
        r.shrink(24.0)
    } else {
        r.shrink2(vec2(pad, 0.0))
    };
    let head = Rect::from_min_size(
        pos2(inner.min.x, r.min.y + if full { 20.0 } else { 8.0 }),
        vec2(inner.width(), 44.0),
    );
    let ctrl = Rect::from_min_max(
        pos2(inner.min.x, r.max.y - ctrl_h),
        pos2(inner.max.x, r.max.y),
    );
    let video_area = Rect::from_min_max(
        pos2(r.min.x + if full { 0.0 } else { pad }, head.max.y + 8.0),
        pos2(r.max.x - if full { 0.0 } else { pad }, ctrl.min.y),
    );

    // Video.
    if let Some(pv) = &st.player {
        if let Some((tex, w, h)) = pv.tex {
            let a = w as f32 / h.max(1) as f32;
            let (vw, vh) = if video_area.width() / video_area.height() > a {
                (video_area.height() * a, video_area.height())
            } else {
                (video_area.width(), video_area.width() / a)
            };
            let vr = Rect::from_center_size(video_area.center(), vec2(vw, vh));
            ui.painter().rect_filled(
                vr,
                CornerRadius::same(if full { 0 } else { 10 }),
                Color32::BLACK,
            );
            let mut mesh = egui::Mesh::with_texture(egui::TextureId::User(tex));
            mesh.add_rect_with_uv(
                vr,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            ui.painter().add(mesh);
            let click = ui.interact(vr, Id::unique("vclick"), Sense::click());
            if click.double_clicked() {
                // The first click of the pair already toggled play: undo that, so a double click only changes
                // the size (it used to pause the clip as well).
                st.player_full = !st.player_full;
                st.actions.push(Action::TogglePlay);
            } else if click.clicked() {
                st.actions.push(Action::TogglePlay);
            }
        }
    }
    // Fullscreen: dark strips so the controls read over any picture.
    if full {
        ui.painter().rect_filled(
            Rect::from_min_max(r.min, pos2(r.max.x, head.max.y + 16.0)),
            CornerRadius::ZERO,
            Color32::from_black_alpha(150),
        );
        ui.painter().rect_filled(
            Rect::from_min_max(pos2(r.min.x, ctrl.min.y - 8.0), r.max),
            CornerRadius::ZERO,
            Color32::from_black_alpha(170),
        );
    }

    // Header: title, X.
    if let Some(c) = &st.player_clip {
        let t: String = c.game.chars().take(40).collect();
        ui.painter().text(
            pos2(head.min.x + 4.0, head.center().y),
            Align2::LEFT_CENTER,
            t,
            bold(20.0),
            TEXT,
        );
    }
    let xr = Rect::from_min_size(pos2(head.max.x - 44.0, head.min.y), vec2(44.0, 44.0));
    if button(
        ui,
        nav,
        Id::unique("pback"),
        xr,
        Some(if full { icon::WINDOWED } else { icon::CLOSE }),
        "",
        false,
        true,
    ) || nav.input.back
    {
        if st.player_full {
            st.player_full = false;
        } else {
            close_screen(st, nav);
            return None;
        }
    }
    if nav.input.alt2 {
        st.player_full = !st.player_full;
    }
    let Some(pv) = &st.player else { return Some(r) };

    // Controls: play, scrub bar, time, mute, fullscreen.
    let cy = ctrl.center().y;
    let pp = Rect::from_center_size(pos2(ctrl.min.x + 26.0, cy), vec2(52.0, 52.0));
    if button(
        ui,
        nav,
        Id::unique("pp"),
        pp,
        Some(if pv.playing { icon::PAUSE } else { icon::PLAY }),
        "",
        true,
        true,
    ) {
        st.actions.push(Action::TogglePlay);
    }
    let fs = Rect::from_center_size(pos2(ctrl.max.x - 22.0, cy), vec2(44.0, 44.0));
    if button(
        ui,
        nav,
        Id::unique("pfull"),
        fs,
        Some(if full {
            icon::WINDOWED
        } else {
            icon::FULLSCREEN
        }),
        "",
        false,
        true,
    ) {
        st.player_full = !st.player_full;
    }
    let mute = fs.translate(vec2(-54.0, 0.0));
    if button(
        ui,
        nav,
        Id::unique("mute"),
        mute,
        Some(if pv.muted { icon::MUTE } else { icon::AUDIO }),
        "",
        false,
        true,
    ) {
        st.actions.push(Action::ToggleMute);
    }
    // Volume, remembered between clips.
    let vbar = Rect::from_min_max(
        pos2(mute.min.x - 112.0, cy - 22.0),
        pos2(mute.min.x - 8.0, cy + 22.0),
    );
    let vid = Id::unique("vol");
    let vresp = ui.interact(vbar, vid, Sense::click_and_drag());
    let (vfocus, _) = nav.item(vid, vbar, Kind::Adjust);
    let vtrack = Rect::from_min_max(pos2(vbar.min.x, cy - 3.0), pos2(vbar.max.x, cy + 3.0));
    let vol = if pv.muted {
        0.0
    } else {
        st.settings.player_volume
    };
    ui.painter()
        .rect_filled(vtrack, CornerRadius::same(3), PANEL_HI);
    ui.painter().rect_filled(
        Rect::from_min_max(
            vtrack.min,
            pos2(vtrack.min.x + vtrack.width() * vol, vtrack.max.y),
        ),
        CornerRadius::same(3),
        TEXT,
    );
    let vk = if vresp.hovered() || vresp.dragged() || vfocus {
        8.0
    } else {
        6.0
    };
    ui.painter().circle_filled(
        pos2(vtrack.min.x + vtrack.width() * vol, cy),
        vk,
        Color32::WHITE,
    );
    ring(ui, nav, vtrack.expand(10.0), vfocus, 10.0);
    let mut nv = None;
    if let Some(pos) = vresp.interact_pointer_pos() {
        if vresp.dragged() || vresp.clicked() {
            nv = Some(((pos.x - vtrack.min.x) / vtrack.width()).clamp(0.0, 1.0));
        }
    }
    if vfocus && nav.adjust != 0 {
        nv = Some((st.settings.player_volume + nav.adjust as f32 * 0.05).clamp(0.0, 1.0));
    }
    if let Some(v) = nv {
        st.settings.player_volume = v;
        st.actions.push(Action::Volume(v));
    }
    if vresp.drag_stopped() || vresp.clicked() || (vfocus && nav.adjust != 0) {
        st.actions.push(Action::ApplySettings);
    }
    // While the scrub bar is dragged the knob and time follow the pointer, not the player catching up.
    let shown_t = st.scrub.unwrap_or(pv.time);
    let time = format!(
        "{} / {}",
        fmt_elapsed(shown_t, pv.duration),
        fmt_duration(pv.duration)
    );
    let time_w = galley_w(ui, &time, bold(15.0));
    let bar = Rect::from_min_max(
        pos2(pp.max.x + 20.0, cy - 22.0),
        pos2(vbar.min.x - time_w - 34.0, cy + 22.0),
    );
    let id = Id::unique("scrub");
    let resp = ui.interact(bar, id, Sense::click_and_drag());
    let (focused, _) = nav.item(id, bar, Kind::Adjust);
    let track = Rect::from_min_max(
        pos2(bar.min.x, bar.center().y - 3.0),
        pos2(bar.max.x, bar.center().y + 3.0),
    );
    ui.painter()
        .rect_filled(track, CornerRadius::same(3), PANEL_HI);
    let f = if pv.duration > 0.0 {
        (shown_t / pv.duration).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    ui.painter().rect_filled(
        Rect::from_min_max(
            track.min,
            pos2(track.min.x + track.width() * f, track.max.y),
        ),
        CornerRadius::same(3),
        ACCENT,
    );
    let knob = if resp.hovered() || resp.dragged() || focused {
        9.0
    } else {
        7.0
    };
    ui.painter().circle_filled(
        pos2(track.min.x + track.width() * f, track.center().y),
        knob,
        Color32::WHITE,
    );
    ring(ui, nav, track.expand(10.0), focused, 10.0);
    ui.painter().text(
        pos2(bar.max.x + 16.0, cy),
        Align2::LEFT_CENTER,
        time,
        bold(15.0),
        TEXT,
    );
    let mut scrub = None;
    if let Some(pos) = resp.interact_pointer_pos() {
        if resp.dragged() || resp.clicked() {
            let f = ((pos.x - track.min.x) / track.width()).clamp(0.0, 1.0) as f64;
            let t = f * pv.duration;
            // Seek only when the pointer actually moved along the bar (dragging used to seek every frame).
            if st.scrub != Some(t) {
                st.actions.push(Action::Seek(t));
            }
            if resp.dragged() {
                scrub = Some(t);
            }
        }
    }
    if focused && nav.adjust != 0 {
        st.actions
            .push(Action::Seek(pv.time + nav.adjust as f64 * 5.0));
    }
    if nav.input.page != 0 {
        st.actions
            .push(Action::Seek(pv.time + nav.input.page as f64 * 30.0));
    }
    // New video frames are drawn as they arrive (the overlay polls the player and paints only when the picture
    // changed), so this only keeps the time label moving through long-held frames. A paused clip asks for nothing.
    if pv.playing {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(250));
    }
    st.scrub = scrub;
    Some(r)
}

/// Elapsed time for the player: whole seconds counted down (so 29.6 s still reads 0:29 while it plays), and the
/// clip's length itself once it reaches the end, so the two figures always agree at the finish.
fn fmt_elapsed(t: f64, duration: f64) -> String {
    if duration > 0.0 && t >= duration - 0.05 {
        fmt_duration(duration)
    } else {
        fmt_duration(t.floor())
    }
}

/// Mouse wheel notches this frame (positive = up).
fn wheel_lines(i: &egui::InputState) -> f32 {
    i.raw
        .events
        .iter()
        .map(|e| match e {
            egui::Event::MouseWheel { delta, .. } => delta.y,
            _ => 0.0,
        })
        .sum()
}

fn fmt_gb(gb: f64) -> String {
    let q = (gb * 4.0).round() / 4.0;
    if (q - q.round()).abs() < 0.01 {
        format!("{:.0}", q)
    } else if (q * 2.0 - (q * 2.0).round()).abs() < 0.01 {
        format!("{:.1}", q)
    } else {
        format!("{:.2}", q)
    }
}
