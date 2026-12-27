//! Overlay screens: save bar, settings, clips and player.

mod edit;
mod grid;
mod hover;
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
const TEXT_OFF: Color32 = Color32::from_rgb(126, 129, 138);
const REC: Color32 = Color32::from_rgb(255, 72, 88);

pub mod icon {
    pub const SETTINGS: &str = "\u{E713}";
    pub const LIBRARY: &str = "\u{E8B9}";
    pub const CLOSE: &str = "\u{E711}";
    pub const PLAY: &str = "\u{E768}";
    pub const PAUSE: &str = "\u{E769}";
    pub const VIDEO: &str = "\u{E714}";
    pub const AUDIO: &str = "\u{E767}";
    pub const DESKTOP: &str = "\u{E7F4}";
    pub const PAD: &str = "\u{E7FC}";
    pub const GENERAL: &str = "\u{E770}";
    pub const FOLDER: &str = "\u{E838}";
    pub const DELETE: &str = "\u{E74D}";
    pub const ADD: &str = "\u{E710}";
    pub const FIT: &str = "\u{E9A6}";
    pub const CAMERA: &str = "\u{E722}";
    pub const MIC_OFF: &str = "\u{EC54}";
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

pub(super) const CLICK_WINDOW: std::time::Duration = std::time::Duration::from_millis(240);

pub enum Action {
    Save(f64),
    /// Everything in the buffer (the "Full buffer" tile).
    SaveFull,
    Review,
    SaveReview(
        std::sync::Arc<crate::save::Review>,
        f64,
        f64,
        std::sync::mpsc::Sender<Result<(), String>>,
    ),
    Screenshot,
    Rename(PathBuf, String),
    Trim(
        PathBuf,
        f64,
        f64,
        Option<crate::mp4::trim::Original>,
        std::sync::mpsc::Sender<Result<(), String>>,
    ),
    QuickSave,
    Close,
    ApplySettings,
    Favourites,
    ChooseFolder,
    OpenFolder,
    Play(PathBuf),
    StopPlayer,
    TogglePlay,
    ScrubPause(bool),
    Step(bool),
    Seek(f64),
    ToggleMute,
    Volume(f32),
    Delete(PathBuf),

    RefreshLibrary,
    PauseRecording(bool),
    RequestApps,
}

pub struct PlayerView {
    pub seeking: bool,
    pub tex: Option<(u64, u32, u32)>,
    pub time: f64,
    pub duration: f64,
    pub playing: bool,
    pub muted: bool,
}

#[derive(Clone, Copy)]
struct Scrub {
    sent: Option<f64>,
    target: f64,
    resume: bool,
}

pub struct UiState {
    pub screen: Screen,
    pub dur: f64,
    pub settings: Settings,
    pub status: Status,
    pub clips: Vec<Clip>,
    filter: grid::Filter,
    filtered: Vec<usize>,
    pub loading: bool,
    pub scan_failed: bool,
    notice: Option<(String, Instant)>,
    pub thumbs: HashMap<PathBuf, (u64, u32, u32)>,
    /// Clips on or near the screen that have no thumbnail yet (the overlay requests them after the frame).
    pub want_thumbs: Vec<PathBuf>,
    pub player: Option<PlayerView>,
    photo: PhotoView,
    trim: Option<edit::Trim>,
    pub preparing: Option<(
        std::sync::mpsc::Receiver<crate::save::Ready>,
        std::sync::Arc<()>,
    )>,
    pub(super) review: Option<std::sync::Arc<crate::save::Review>>,
    review_opened: Option<Instant>,
    preview: hover::Preview,
    pub(super) rename: Option<edit::Rename>,
    pub player_clip: Option<Clip>,
    // Validated against the path on use so rescans and filtering cannot
    // silently switch the clip, or require a full search on every frame.
    player_index: std::cell::Cell<Option<usize>>,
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
    pub pad_sony: bool,
    pub(super) pad_suspended: bool,
    scroll: f32,
    grid: grid::Viewport,
    pub open_buffered: f64,
    auto_review_pending: bool,
    /// This Review came up by itself with the overlay ("Review on open"): it waits paused. Any other plays.
    review_paused: bool,
    pub player_full: bool,
    /// Where the player's scrub bar is being dragged to.
    scrub: Option<Scrub>,
    /// The overlay screen's size in pixels (for the length estimate).
    pub native: (u32, u32),
    controls_until: Option<Instant>,
    mode_switched: Option<Instant>,
    /// Where the home bar's focus was when a panel opened: closing the panel goes back there.
    home_return: Option<Id>,
    /// The player's volume popup is open.
    vol_open: bool,
    /// Where the last controller / keyboard seek went (the player reports the new time a little later, so quick
    /// presses add up from here instead of from the stale time).
    seek_to: Option<(f64, Instant)>,
    click_due: Option<Instant>,
    volume_feedback: Option<Instant>,
    skip_feedback: Option<(f64, Instant)>,
    /// Controller triggers held (L2 / R2): 0.5x / 2x playback in the clip player.
    pub pressure: f64,
    pub pad_lt: bool,
    pub pad_rt: bool,
    /// The speed the player was last set to (1.0 = normal).
    pub(super) rate: f64,
    /// A mouse button held on the picture: which one (0 left, 1 right), since when, and whether it became a
    /// held speed-up (then letting go doesn't toggle play or go back).
    vpress: Option<(u8, Instant, bool)>,
    /// Where a right click doesn't mean "back" (the player's picture: holding it plays at 0.5x), in points.
    pub right_zone: Option<Rect>,
    shade: Option<Shade>,
}

const CHIPS: [f64; 7] = [15.0, 30.0, 60.0, 120.0, 300.0, 900.0, 1800.0];
/// The fixed lengths plus the "Full buffer" tile at the end of the row.
const TILES: usize = CHIPS.len() + 1;

impl UiState {
    fn sony(&self) -> bool {
        match self.settings.pad_style {
            PadStyle::Auto => self.pad_sony,
            PadStyle::PlayStation => true,
            PadStyle::Xbox => false,
        }
    }

    pub fn new(settings: Settings, status: Status) -> UiState {
        let dur = settings.last_duration_secs as f64;
        let open_buffered = status.buffered_now();
        UiState {
            screen: Screen::Main,
            dur,
            auto_review_pending: settings.review_on_open,
            review_paused: false,
            settings,
            status,
            clips: Vec::new(),
            filter: grid::Filter::All,
            filtered: Vec::new(),
            loading: false,
            scan_failed: false,
            notice: None,
            thumbs: HashMap::new(),
            want_thumbs: Vec::new(),
            player: None,
            photo: Default::default(),
            trim: None,
            preparing: None,
            review: None,
            review_opened: None,
            preview: Default::default(),
            rename: None,
            player_clip: None,
            player_index: Default::default(),
            mics: Vec::new(),
            monitors: 1,
            app_picker: None,
            capturing_hotkey: None,
            captured_key: None,
            delete_armed: None,
            actions: Vec::new(),
            settings_dirty: false,
            pad_connected: false,
            pad_sony: false,
            pad_suspended: false,
            scroll: 0.0,
            grid: Default::default(),
            open_buffered,
            player_full: false,
            scrub: None,
            native: (1920, 1080),
            controls_until: None,
            mode_switched: None,
            home_return: None,
            vol_open: false,
            seek_to: None,
            click_due: None,
            volume_feedback: None,
            skip_feedback: None,
            pressure: 0.,
            pad_lt: false,
            pad_rt: false,
            rate: 1.0,
            vpress: None,
            right_zone: None,
            shade: None,
        }
    }

    // A cold start may publish its first usable buffer after the overlay
    // opens. Reuse normal status refreshes and leave the home bar usable.
    fn review_ready(&self) -> bool {
        self.open_buffered >= 1.
            || ((!self.settings.pause_while_overlay || self.status.paused)
                && self.status.buffered_now() >= 1.)
    }

    pub fn take_auto_review(&mut self) -> bool {
        if !self.auto_review_pending {
            return false;
        }
        if self.screen != Screen::Main || self.preparing.is_some() || !self.settings.review_on_open
        {
            self.auto_review_pending = false;
            return false;
        }
        if !self.review_ready() {
            return false;
        }
        self.auto_review_pending = false;
        self.review_paused = true;
        true
    }

    pub fn review_cutoff(&self, opened: i64, now: i64) -> i64 {
        // Keep the original snapshot when possible. A newly filled buffer
        // has no useful footage at the original opening timestamp.
        if self.open_buffered >= 1. || self.settings.pause_while_overlay {
            opened
        } else {
            now
        }
    }

    /// What an overlay save can cover: the buffer as it was when the overlay opened (the clip ends there).
    fn buffered(&self) -> f64 {
        // While recording carries on with the overlay open, the live buffer counts (the clip ends at the save).
        let seconds = if self.settings.pause_while_overlay {
            self.open_buffered
        } else {
            self.status.buffered_now()
        };
        // Changing the cap can shorten the available history while this overlay is open.
        if self.settings.history_secs == 0 {
            seconds
        } else {
            seconds.min(self.settings.history_secs as f64)
        }
    }

    pub(super) fn suspend_pad(&mut self) {
        self.pad_suspended = true;
        self.clear_pad_input();
    }

    pub(super) fn clear_pad_input(&mut self) {
        if let Some(t) = self.trim.as_mut() {
            t.reset_input();
        }
        self.pressure = 0.;
        self.pad_lt = false;
        self.pad_rt = false;
        self.delete_armed = None;
    }

    pub fn notice(&mut self, text: &str) {
        self.notice = Some((text.into(), Instant::now()));
    }

    fn change(&mut self) {
        self.actions.push(Action::ApplySettings);
    }

    /// What decides which screen (and which part of it) is showing. The overlay draws again at once when a pass
    /// changes it.
    pub fn view_key(&self) -> (Screen, bool, Option<u8>, bool, Option<Instant>) {
        (
            self.screen,
            self.app_picker.is_some(),
            self.capturing_hotkey,
            self.player_full,
            self.delete_armed.as_ref().map(|(_, time)| *time),
        )
    }

    /// Back to normal speed (leaving the player with a trigger or click still held).
    fn stop_speed(&mut self) {
        self.preview = Default::default();
        self.pressure = 0.;
        self.trim = None;
        self.photo = Default::default();
        self.scrub = None;
        self.seek_to = None;
        self.skip_feedback = None;
        self.rate = 1.0;
        self.vpress = None;
        self.click_due = None;
        self.volume_feedback = None;
    }

    #[cfg(test)]
    pub(super) fn preview_fixture(&mut self, ctx: &egui::Context) {
        self.preview.fixture(ctx);
    }
    pub fn return_to_library(&mut self, nav: &mut Nav) {
        self.stop_speed();
        self.player_full = false;
        self.vol_open = false;
        if self.review.take().is_some() {
            self.review_opened = None;
            self.player_clip = None;
            self.screen = Screen::Main;
            nav.reset(Some(Id::unique("review")));
            return;
        }
        self.screen = Screen::Library;
        let i = self.clip_index().unwrap_or(0);
        self.grid.reveal = Some(i);
        nav.reset(Some(if self.media_count() == 0 {
            self.filter.id()
        } else {
            Id::unique(("clip", i))
        }));
    }

    // Keep scan indices stable for asynchronous duration updates. Build
    // this projection only when the listing or filter changes.
    pub(super) fn reindex(&mut self) {
        self.filtered.clear();
        if self.filter != grid::Filter::All {
            let images = self.filter == grid::Filter::Images;
            self.filtered
                .extend(self.clips.iter().enumerate().filter_map(|(i, c)| {
                    (if self.filter == grid::Filter::Stars {
                        self.settings.favourites.contains(&c.path)
                    } else {
                        crate::library::is_image(&c.path) == images
                    })
                    .then_some(i)
                }));
        }
    }

    fn media_count(&self) -> usize {
        if self.filter == grid::Filter::All {
            self.clips.len()
        } else {
            self.filtered.len()
        }
    }

    fn media(&self, index: usize) -> &Clip {
        let i = if self.filter == grid::Filter::All {
            index
        } else {
            self.filtered[index]
        };
        &self.clips[i]
    }

    pub fn replace_listing(&mut self, nav: &mut Nav, clips: Vec<Clip>) {
        self.update_listing(nav, |items| *items = clips);
    }

    pub(super) fn update_listing(&mut self, nav: &mut Nav, update: impl FnOnce(&mut Vec<Clip>)) {
        let selected = if self.screen == Screen::Library {
            (0..self.media_count())
                .find(|&i| nav.focus == Some(Id::unique(("clip", i))))
                .map(|i| (i, self.media(i).path.clone()))
        } else {
            None
        };
        let initial = self.media_count() == 0
            && (nav.focus.is_none() || nav.focus == Some(Id::unique(("clip", 0usize))));
        update(&mut self.clips);
        self.reindex();
        if self.screen == Screen::Library && (selected.is_some() || initial) {
            let i = selected
                .map(|(slot, path)| {
                    (0..self.media_count())
                        .find(|&i| self.media(i).path == path)
                        .unwrap_or_else(|| {
                            self.delete_armed = None;
                            slot.min(self.media_count().saturating_sub(1))
                        })
                })
                .unwrap_or(0);
            self.grid.reveal = Some(i);
            nav.reset(Some(if self.media_count() == 0 {
                self.filter.id()
            } else {
                Id::unique(("clip", i))
            }));
        }
    }

    fn clip_index(&self) -> Option<usize> {
        let path = &self.player_clip.as_ref()?.path;
        if let Some(i) = self.player_index.get()
            && i < self.media_count()
            && &self.media(i).path == path
        {
            return Some(i);
        }
        let index = (0..self.media_count()).find(|&i| &self.media(i).path == path);
        self.player_index.set(index);
        index
    }

    pub(super) fn can_trim(&self) -> bool {
        self.screen == Screen::Player
            && !self.vol_open
            && self.trim.is_none()
            && self
                .player_clip
                .as_ref()
                .is_some_and(|c| !crate::library::is_image(&c.path))
            && self
                .player
                .as_ref()
                .is_some_and(|p| p.duration.is_finite() && p.duration >= 0.1)
    }
    pub(super) fn uses_pressure(&self) -> bool {
        self.trimming()
            || (self.screen == Screen::Player
                && self
                    .player_clip
                    .as_ref()
                    .is_some_and(|c| crate::library::is_image(&c.path)))
    }
    pub(super) fn trimming(&self) -> bool {
        self.trim.is_some()
    }
    pub fn controls_hidden(&self) -> bool {
        self.trim.is_none()
            && self.screen == Screen::Player
            && self.player_full
            && self.controls_until.is_none()
    }

    pub fn reveal_controls(&mut self) {
        if self.screen == Screen::Player && self.player_full {
            self.controls_until = Some(Instant::now() + CONTROLS_TIMEOUT);
        }
    }

    pub fn reveal_mouse_controls(&mut self) {
        if self.screen == Screen::Player && self.player_full {
            self.controls_until = Some(Instant::now() + std::time::Duration::from_secs(1));
        }
    }

    pub fn pointer_left(&mut self) {
        if self.player_full {
            self.controls_until = None;
            self.vol_open = false;
        }
    }

    fn finish_scrub(&mut self) {
        if let Some(scrub) = self.scrub.take() {
            self.actions.push(Action::Seek(scrub.target));
            self.seek_to = Some((scrub.target, Instant::now()));
            if scrub.resume {
                self.actions.push(Action::ScrubPause(false));
            }
        }
    }

    fn toggle_fullscreen(&mut self, nav: &mut Nav) {
        self.click_due = None;
        self.finish_scrub();
        self.player_full = !self.player_full;
        self.controls_until = None;
        self.vol_open = false;
        nav.reset(Some(Id::unique("picture")));
    }

    fn switch_clip(&mut self, nav: &mut Nav, index: usize) {
        let clip = self.media(index).clone();
        self.player_index.set(Some(index));
        self.actions.push(Action::Play(clip.path.clone()));
        self.player_clip = Some(clip);
        self.stop_speed();
        self.vol_open = false;
        nav.reset(Some(Id::unique("picture")));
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

/// `ring`, plus arrows either side while the setting is selected for editing (left/right change it).
fn ring_edit(ui: &Ui, nav: &Nav, id: Id, r: Rect, focused: bool, radius: f32) {
    if !nav.is_editing(id) {
        ring(ui, nav, r, focused, radius);
        return;
    }
    let p = ui.painter();
    p.rect_stroke(
        r.expand(3.0),
        CornerRadius::same((radius + 3.0) as u8),
        Stroke::new(3.0, TEXT),
        StrokeKind::Outside,
    );
    p.rect_filled(
        r,
        CornerRadius::same(radius as u8),
        Color32::from_white_alpha(10),
    );
    for (x, ic, al) in [
        (r.min.x - 12.0, icon::LEFT, Align2::RIGHT_CENTER),
        (r.max.x + 12.0, icon::RIGHT, Align2::LEFT_CENTER),
    ] {
        p.text(pos2(x, r.center().y), al, ic, icons(13.0), TEXT);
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

/// `text` cut to `width` with an ellipsis at the end.
fn fit_text(ui: &Ui, text: &str, width: f32, font: FontId) -> String {
    fit(ui, text, width, font, false)
}

/// Laid out once and cut where it stops fitting. `tail` keeps the end of the text instead (for paths).
fn fit(ui: &Ui, text: &str, width: f32, font: FontId, tail: bool) -> String {
    if text.is_empty() || width <= 0.0 {
        return String::new();
    }
    let g = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font.clone(), TEXT);
    if g.size().x <= width {
        return text.to_owned();
    }
    // One point spare for the rounding of glyph positions.
    let room = width - 1.0 - galley_w(ui, "\u{2026}", font);
    let glyphs = g.rows.first().map_or(&[][..], |r| &r.glyphs[..]);
    if tail {
        let end = g.size().x;
        let cut = glyphs.partition_point(|c| end - c.pos.x > room);
        let kept: String = glyphs[cut..].iter().map(|c| c.chr).collect();
        format!("\u{2026}{kept}")
    } else {
        let keep = glyphs.partition_point(|c| c.pos.x + c.advance_width <= room);
        let mut out: String = glyphs[..keep].iter().map(|c| c.chr).collect();
        out.push('\u{2026}');
        out
    }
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
    let room = r.width() - iw - 28.0;
    // A label that is a little too long gets slightly smaller before it loses its end (the trim markers' times on
    // clips over an hour).
    let mut lsize = fsize;
    if icon_s.is_none() && !label.is_empty() {
        let k = room / galley_w(ui, label, bold(fsize)).max(1.0);
        if (0.85..1.0).contains(&k) {
            lsize = (fsize * k * 4.0).floor() / 4.0;
        }
    }
    let fitted = fit_text(ui, label, room, bold(lsize));
    let label = fitted.as_str();
    let lw = if label.is_empty() {
        0.0
    } else {
        galley_w(ui, label, bold(lsize))
    };
    let gap = if iw > 0.0 && lw > 0.0 { 10.0 } else { 0.0 };
    let mut x = r.center().x - (iw + gap + lw) / 2.0;
    if let Some(s) = icon_s {
        ui.painter().text(
            pos2(x, r.center().y),
            Align2::LEFT_CENTER,
            s,
            icons(fsize),
            if s == icon::MIC_OFF && enabled {
                REC
            } else {
                col
            },
        );
        x += iw + gap;
    }
    if !label.is_empty() {
        ui.painter().text(
            pos2(x, r.center().y),
            Align2::LEFT_CENTER,
            label,
            bold(lsize),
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
    let (focused, _) = nav.item(id, r, Kind::Edit);
    ui.painter()
        .rect_filled(r, CornerRadius::same((r.height() / 2.0) as u8), PANEL);
    ring_edit(ui, nav, id, r, focused, r.height() / 2.0);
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
    // A flips it; left/right move on (a toggle needs no separate edit step).
    let (focused, act) = nav.item(id, r, Kind::Button);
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
    resp.clicked() || act
}

/// "◀ value ▶" selector for lists. Returns -1/+1 to step.
fn stepper(ui: &mut Ui, nav: &mut Nav, id: Id, r: Rect, text: &str) -> i32 {
    stepper_limits(ui, nav, id, r, text, [true, true])
}
fn stepper_limits(
    ui: &mut Ui,
    nav: &mut Nav,
    id: Id,
    r: Rect,
    text: &str,
    [left, right]: [bool; 2],
) -> i32 {
    let (focused, _) = nav.item(id, r, Kind::Edit);
    ui.painter()
        .rect_filled(r, CornerRadius::same((r.height() / 2.0) as u8), PANEL);
    ring_edit(ui, nav, id, r, focused, r.height() / 2.0);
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
        if !left {
            Color32::TRANSPARENT
        } else if ra.hovered() {
            TEXT
        } else {
            TEXT_DIM
        },
    );
    ui.painter().text(
        b.center(),
        Align2::CENTER_CENTER,
        icon::RIGHT,
        icons(12.0),
        if !right {
            Color32::TRANSPARENT
        } else if rb.hovered() {
            TEXT
        } else {
            TEXT_DIM
        },
    );
    let tr = Rect::from_min_max(pos2(a.max.x, r.min.y), pos2(b.min.x, r.max.y));
    let g =
        ui.painter()
            .layout_no_wrap(fit_text(ui, text, tr.width(), bold(15.0)), bold(15.0), TEXT);
    let clip = ui.painter().with_clip_rect(tr);
    clip.galley(
        pos2(
            tr.center().x - g.size().x.min(tr.width()) / 2.0,
            tr.center().y - g.size().y / 2.0,
        ),
        g,
        TEXT,
    );
    if left && ra.clicked() {
        nav.set_focus(id);
        return -1;
    }
    if right && rb.clicked() {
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
    let per_row = n_tiles.max(1).div_ceil(rows);
    let tile_w = ((w - TILE_GAP * (per_row as f32 - 1.0)) / per_row as f32).min(if rows > 1 {
        245.0
    } else {
        TILE_MAX_W
    });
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
        .unwrap_or(if st.buffered() + 0.5 < CHIPS[0] {
            CHIPS.len()
        } else {
            0
        });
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

/// The bar's fade, kept between frames: it only changes with the screen, the bar's height or the scale.
type Shade = ((Rect, f32, f32), std::sync::Arc<egui::Mesh>);

/// Dark fade behind the bar so it reads over any game without dimming the rest of the screen.
///
/// One mesh of rows that sit exactly on screen pixels. (Drawn as separate one-pixel rectangles, each row was
/// rounded to a pixel on its own, and at scales like 125% some rows landed on the same pixel and left the next one
/// bare: bright lines across the fade.)
fn bottom_shade(ui: &Ui, cache: &mut Option<Shade>, screen: Rect, bar_top: f32) {
    let key = (screen, bar_top, ui.ctx().pixels_per_point());
    if cache.as_ref().is_none_or(|(k, _)| *k != key) {
        *cache = Some((key, std::sync::Arc::new(shade_mesh(screen, bar_top, key.2))));
    }
    if let Some((_, mesh)) = cache {
        ui.painter().add(egui::Shape::Mesh(mesh.clone()));
    }
}

fn shade_mesh(screen: Rect, bar_top: f32, ppp: f32) -> egui::Mesh {
    // Ordered dithering between alpha steps, so there are no visible bands.
    const BAYER: [f32; 4] = [0.0, 0.5, 0.25, 0.75];
    let rows = (160.0 * ppp).ceil() as i32;
    let bar = (bar_top * ppp).round() as i32;
    let mut mesh = egui::Mesh::default();
    mesh.reserve_triangles(2 * (rows as usize + 1));
    mesh.reserve_vertices(4 * (rows as usize + 1));
    let mut strip = |y0: f32, y1: f32, alpha: u8| {
        mesh.add_colored_rect(
            Rect::from_min_max(pos2(screen.min.x, y0), pos2(screen.max.x, y1)),
            Color32::from_black_alpha(alpha),
        );
    };
    for i in 0..rows {
        let t = (i as f32 + 0.5) / rows as f32;
        let a = 235.0 * t.powf(1.6);
        let up = a.fract() > BAYER[(i & 3) as usize];
        let y = bar - rows + i;
        strip(
            y as f32 / ppp,
            (y + 1) as f32 / ppp,
            a.floor() as u8 + up as u8,
        );
    }
    strip(bar as f32 / ppp, screen.max.y, 246);
    mesh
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
    // Left/right wrap around the ends of the home bar's rows (for controllers: one press to the other end).
    nav.wrap_h = st.screen == Screen::Main;
    st.preview.active = false;
    st.right_zone = None;
    egui::Area::new(Id::unique("root"))
        .fade_in(false)
        .fixed_pos(Pos2::ZERO)
        .order(egui::Order::Background)
        .show(ctx, |ui| {
            ui.set_min_size(screen.size());
            let reviewing = st.preparing.is_some() || st.review.is_some();
            if st.rename.is_some() {
                edit::rename(ui, st, nav, screen);
                return;
            }
            if st.trim.as_ref().is_some_and(|t| !reviewing || t.full) {
                edit::trim(ui, st, nav, screen);
                return;
            }
            let full_player = st.screen == Screen::Player && st.player_full;
            let above = upper_area(screen, lay.bar.height());
            let standalone = matches!(st.screen, Screen::Settings(_)) && above.height() < 680.0;
            if standalone {
                ui.painter().rect_filled(
                    screen,
                    CornerRadius::ZERO,
                    Color32::from_black_alpha(172),
                );
            } else if full_player {
                ui.painter()
                    .rect_filled(screen, CornerRadius::ZERO, Color32::BLACK);
            } else {
                if reviewing || st.screen != Screen::Main {
                    ui.painter().rect_filled(
                        Rect::from_min_max(screen.min, pos2(screen.max.x, lay.bar.min.y)),
                        CornerRadius::ZERO,
                        Color32::from_black_alpha(120),
                    );
                }
                bottom_shade(ui, &mut st.shade, screen, lay.bar.min.y);
            }
            // A click on empty space closes whatever is open: the overlay itself on the home screen.
            let bg = ui.interact(screen, Id::unique("scrim"), Sense::click());
            let click_pos = if bg.clicked() {
                ui.input(|i| i.pointer.interact_pos())
            } else {
                None
            };
            if st.screen == Screen::Main && !reviewing {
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
            if !full_player && !standalone {
                // The bar stays fully drawn and usable with the mouse beside an open panel (save, switch between
                // clips and settings, close). The controller and keyboard stay in the panel: B / Esc backs out.
                let mut idle = Nav::new();
                idle.keyboard_mode = false;
                bar_req = main_bar(ui, st, &mut idle, &lay, false, false);
                if reviewing {
                    if let Some(target) = bar_req {
                        st.preparing = None;
                        close_screen(st, nav);
                        if target != Screen::Main {
                            bar_open(st, nav, target);
                        }
                    } else if st.trim.is_some() {
                        edit::trim(ui, st, nav, above);
                    } else {
                        review_loading(ui, st, nav, above);
                    }
                    return;
                }
                if st.screen == Screen::Main {
                    nav.reset(Some(Id::unique("review")));
                    return;
                }
            }
            let area = if full_player {
                screen
            } else if standalone {
                screen.shrink2(vec2(24.0, 20.0))
            } else {
                above
            };
            let panel = match st.screen {
                Screen::Settings(t) => settings_screen(ui, st, nav, area, t),
                Screen::Library => library_screen(ui, st, nav, area),
                Screen::Player => player_screen(ui, st, nav, area),
                Screen::Main => None,
            };
            // One click outside both the panel and the bar hides the overlay (the panel's X only closes the panel).
            if let (Some(p), Some(panel)) = (click_pos, panel) {
                if !panel.contains(p) && (standalone || !lay.bar.contains(p)) && !full_player {
                    st.actions.push(Action::Close);
                }
            }
            if let Some(target) = bar_req {
                bar_open(st, nav, target);
            }
        });
    if !st.preview.active {
        st.preview = Default::default();
    }
}

/// The bar's clips or settings button: opens that panel, or closes it if it is the one open.
fn bar_open(st: &mut UiState, nav: &mut Nav, target: Screen) {
    st.auto_review_pending = false;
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
    if st.screen == Screen::Main {
        st.home_return = nav.focus;
    }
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

fn review_loading(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, screen: Rect) {
    use std::sync::mpsc::TryRecvError;
    let r = Rect::from_center_size(screen.center(), vec2(340., 84.));
    card(ui, r);
    ui.painter().text(
        r.center() - vec2(18., 0.),
        Align2::CENTER_CENTER,
        "Preparing replay…",
        bold(19.),
        TEXT,
    );
    if button_k(
        ui,
        nav,
        Id::unique("cancel-review"),
        Rect::from_center_size(r.right_center() - vec2(32., 0.), vec2(44., 44.)),
        Some(icon::CLOSE),
        "",
        false,
        true,
        Kind::PointerOnly,
    ) || nav.input.back
    {
        st.preparing = None;
        if st.review.is_some() {
            close_screen(st, nav);
        } else {
            nav.reset(Some(Id::unique("review")));
        }
        return;
    }
    ui.ctx()
        .request_repaint_after(std::time::Duration::from_millis(32));
    if let Some((rx, _)) = &st.preparing {
        let result = match rx.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("Could not start replay review".to_owned()),
            Ok(result) => result,
        };
        st.preparing = None;
        match result {
            Ok(file) => {
                st.stop_speed();
                st.player_clip = Some(file.0.clone());
                st.actions.push(Action::Play(file.0.path.clone()));
                st.review = Some(file);
                st.review_opened = Some(Instant::now());
                st.screen = Screen::Player;
                st.player_full = false;
            }
            Err(msg) => {
                st.notice(&msg);
                nav.reset(Some(Id::unique("review")));
            }
        }
    } else if st
        .player
        .as_ref()
        .is_some_and(|p| p.duration.is_finite() && p.duration >= 0.1 && p.tex.is_some())
    {
        edit::begin(st, nav);
        let play = !st.review_paused;
        if let Some(t) = &mut st.trim {
            t.start_review(play);
        }
    } else if st.review_opened.is_some_and(|t| t.elapsed().as_secs() > 12) {
        close_screen(st, nav);
        st.notice("Could not load replay");
    }
}

fn close_screen(st: &mut UiState, nav: &mut Nav) {
    st.app_picker = None;
    st.capturing_hotkey = None;
    st.delete_armed = None;
    if st.screen == Screen::Player {
        st.actions.push(Action::StopPlayer);
        st.return_to_library(nav);
    } else {
        st.screen = Screen::Main;
        // Back where the focus was when the panel opened (the clips or settings button, a tile).
        let f = st.home_return.take().unwrap_or_else(|| home_focus(st));
        nav.reset(Some(f));
    }
}

fn card(ui: &Ui, r: Rect) {
    let p = ui.painter();
    for i in 1..=6 {
        let a = 22 - i * 3;
        // Only the rim: the opaque card covers the rest, and filling it six times over cost the GPU the panel's
        // whole area each time. The rim reaches 8 points under the card's edge, past its rounded corners.
        let out = i as f32 * 3.0;
        p.rect_stroke(
            r.expand(out).translate(vec2(0.0, 6.0)),
            CornerRadius::same((22 + i * 3) as u8),
            Stroke::new(out + 8.0, Color32::from_black_alpha(a as u8)),
            StrokeKind::Inside,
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
    Some(n)
}

/// Recording state, source and mic. Returns the right edge.
fn status_line(ui: &Ui, st: &UiState, pos: Pos2, max_w: f32) -> f32 {
    let s = &st.status;
    let p = ui.painter();
    let games = st.settings.mode == CaptureMode::Games;
    // In game mode the desktop is only the stand-in while no game is in front: say so, or the two modes would
    // read the same.
    let target = if games && s.target == "Desktop" {
        "Desktop  ·  no game".to_string()
    } else {
        s.target.clone()
    };
    let (dot, label) = if !s.error.is_empty() && !s.recording {
        (REC, "Recording unavailable".to_string())
    } else if s.user_paused && !s.recording {
        (TEXT_DIM, "Paused".to_string())
    } else if !s.recording {
        (
            TEXT_OFF,
            if games {
                "Waiting for a game".to_string()
            } else {
                "Not recording".to_string()
            },
        )
    } else if s.paused {
        (
            Color32::from_rgb(255, 190, 60),
            format!("{target}  ·  Paused"),
        )
    } else {
        (REC, target)
    };
    // The recording dot blinks once a second. The overlay already redraws when the buffered second changes, so
    // the blink rides on those frames and costs nothing extra (a smooth pulse would redraw the bar constantly).
    let dot = if dot == REC && s.buffered_now() as u64 % 2 == 1 {
        Color32::from_rgb(196, 54, 66)
    } else {
        dot
    };
    p.circle_filled(pos2(pos.x + 6.0, pos.y), 6.0, dot);
    let clip = p.with_clip_rect(Rect::from_min_max(
        pos2(pos.x, pos.y - 20.0),
        pos2(pos.x + max_w, pos.y + 20.0),
    ));
    let g = p.layout_no_wrap(
        fit_text(ui, &label, max_w - 20.0, bold(17.0)),
        bold(17.0),
        TEXT,
    );
    let mut x = pos.x + 20.0 + g.size().x;
    clip.galley(pos2(pos.x + 20.0, pos.y - g.size().y / 2.0), g, TEXT);
    // Not worth showing once only a letter or two would fit.
    let room = (pos.x + max_w - x - 18.0).min(300.0);
    if let Some(m) = mic_name(st).filter(|_| room >= 60.0) {
        x += 18.0;
        let g = p.layout_no_wrap(fit_text(ui, &m, room, font(15.0)), font(15.0), TEXT_DIM);
        let w = g.size().x;
        clip.galley(pos2(x, pos.y - g.size().y / 2.0), g, TEXT_DIM);
        x += w;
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
    let camera_r = lib_r.translate(vec2(-(ib + 10.), 0.));
    let review_r = camera_r.translate(vec2(-(ib + 10.), 0.));
    let meter_w = 330.0;
    let status_max = if lay.meter_row {
        review_r.min.x - inner.min.x - 16.0
    } else {
        review_r.min.x - inner.min.x - meter_w - 40.0
    };
    // Pause / resume recording. Manual pause persists after any automatic overlay pause ends.
    let pause_r = Rect::from_min_size(pos2(inner.min.x, ya - ib / 2.0), vec2(ib, ib));
    let user_paused = st.status.user_paused;
    if button(
        ui,
        nav,
        Id::unique("homepause"),
        pause_r,
        Some(if user_paused { icon::PLAY } else { icon::PAUSE }),
        "",
        false,
        true,
    ) || (live && nav.input.pad_x)
    {
        st.actions.push(Action::PauseRecording(!user_paused));
        // Show the new state now; the engine's status catches up a moment later.
        st.status.user_paused = !user_paused;
    }
    // A mode change can restart capture. Only an explicit button activation
    // switches targets, and a double click must not switch straight back.
    let mode_r = pause_r.translate(vec2(ib + 10., 0.));
    let games = st.settings.mode == CaptureMode::Games;
    if button(
        ui,
        nav,
        Id::unique("capmode"),
        mode_r,
        Some(if games { icon::PAD } else { icon::DESKTOP }),
        "",
        false,
        true,
    ) && st
        .mode_switched
        .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(700))
    {
        st.mode_switched = Some(Instant::now());
        st.settings.mode = if games {
            CaptureMode::Everything
        } else {
            CaptureMode::Games
        };
        st.change();
    }
    let mic_r = mode_r.translate(vec2(ib + 10., 0.));
    let available = !st.settings.mic_device.is_empty();
    if button(
        ui,
        nav,
        Id::unique("homemic"),
        mic_r,
        Some(if st.settings.mic_muted || !available {
            icon::MIC_OFF
        } else {
            icon::MIC
        }),
        "",
        false,
        available,
    ) {
        st.settings.mic_muted = !st.settings.mic_muted;
        st.change();
    }
    let sx = mic_r.max.x + 14.0;
    status_line(
        ui,
        st,
        pos2(sx, ya),
        (status_max - (sx - inner.min.x)).max(0.0),
    );
    let meter = if lay.meter_row {
        Rect::from_min_size(
            pos2(inner.min.x, ya + 26.0),
            vec2(inner.width().min(520.0), 24.0),
        )
    } else {
        Rect::from_min_size(
            pos2(review_r.min.x - 24.0 - meter_w, ya - 12.0),
            vec2(meter_w, 24.0),
        )
    };
    buffer_meter(ui, st, meter);
    if button(
        ui,
        nav,
        Id::unique("review"),
        review_r,
        Some("\u{E72C}"),
        "",
        false,
        st.review_ready() || st.review.is_some() || st.preparing.is_some(),
    ) {
        if st.review.is_some() || st.preparing.is_some() {
            return Some(Screen::Main);
        }
        if !live {
            if st.screen == Screen::Player {
                st.actions.push(Action::StopPlayer);
                st.stop_speed();
                st.player_clip = None;
                st.player_full = false;
            }
            st.app_picker = None;
            st.capturing_hotkey = None;
            st.screen = Screen::Main;
        }
        st.auto_review_pending = false;
        st.review_paused = false;
        st.actions.push(Action::Review);
        ui.ctx().request_repaint();
    }
    if button(
        ui,
        nav,
        Id::unique("camera"),
        camera_r,
        Some(icon::CAMERA),
        "",
        false,
        st.status.recording,
    ) {
        st.actions.push(Action::Screenshot);
    }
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

    if live && st.pad_connected {
        badge(ui, st.sony(), pause_r, "X");
        badge(ui, st.sony(), lib_r, "Y");
        badge(ui, st.sony(), set_r, "Menu");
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
                "Full buffer",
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
    if !live
        && (matches!(st.screen, Screen::Settings(_))
            || !st
                .notice
                .as_ref()
                .is_some_and(|(_, time)| time.elapsed().as_secs() < 5))
    {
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
    let msg = if st.status.saving > 0 {
        "Saving…".to_string()
    } else if buffered < 1.0 {
        if st.status.recording {
            String::new()
        } else {
            "Nothing recorded yet".to_string()
        }
    } else if st.pad_connected {
        String::new()
    } else if live && nav.show_ring() {
        "Arrows  select     Enter  save     Y  library     Esc  close".into()
    } else {
        String::new()
    };
    let notice = st.notice.as_ref().and_then(|(msg, time)| {
        let left = std::time::Duration::from_secs(5).checked_sub(time.elapsed())?;
        ui.ctx().request_repaint_after(left);
        Some(msg)
    });
    if notice.is_some() || !st.status.error.is_empty() {
        ui.painter().text(
            pos2(inner.center().x, hy),
            Align2::CENTER_CENTER,
            fit_text(
                ui,
                notice.unwrap_or(&st.status.error),
                inner.width(),
                font(14.0),
            ),
            font(14.0),
            if notice.is_some() {
                TEXT
            } else {
                Color32::from_rgb(255, 150, 120)
            },
        );
    } else {
        ui.painter().text(
            pos2(inner.center().x, hy),
            Align2::CENTER_CENTER,
            msg,
            font(14.0),
            TEXT_DIM,
        );
    }
    open
}

fn open_library(st: &mut UiState, nav: &mut Nav) {
    // Only clear on entry (the user may have changed the save folder).
    st.clips.clear();
    st.filtered.clear();
    st.grid = Default::default();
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
    ui.painter().text(
        pos2(inner.min.x + 12.0, inner.max.y - 5.0),
        Align2::LEFT_BOTTOM,
        concat!("RBSR ", env!("CARGO_PKG_VERSION")),
        font(13.0),
        TEXT_DIM,
    );
    if let Some((msg, time)) = &st.notice {
        if let Some(left) = std::time::Duration::from_secs(5).checked_sub(time.elapsed()) {
            ui.ctx().request_repaint_after(left);
            let line = fit_text(ui, msg, inner.width() - 260.0, font(15.0));
            ui.painter().text(
                pos2(inner.max.x - 72.0, inner.min.y + 22.0),
                Align2::RIGHT_CENTER,
                line,
                font(15.0),
                TEXT,
            );
        }
    }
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
        if sel && st.pad_connected {
            badge(ui, st.sony(), tr, "LB/RB");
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
        st.app_picker = None;
        st.capturing_hotkey = None;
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
    // Library paths are unrelated to the settings form and can number in the thousands.
    let favourites = std::mem::take(&mut st.settings.favourites);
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
    // How to change a setting, while one is focused (controller or keyboard).
    if nav.show_ring() && nav.focus_kind() == Some(super::nav::Kind::Edit) {
        let editing = nav.focus.is_some_and(|f| nav.is_editing(f));
        let (pad, keys) = if editing {
            ("◀ ▶  change    Ⓐ  done", "← →  change    Enter  done")
        } else {
            ("Ⓐ  change", "Enter  change")
        };
        ui.painter().text(
            pos2(inner.max.x, inner.max.y + 18.0),
            Align2::RIGHT_BOTTOM,
            if !st.pad_connected {
                keys
            } else if st.sony() {
                if editing {
                    "Left / right  change    Cross  done"
                } else {
                    "Cross  change"
                }
            } else {
                pad
            },
            font(13.0),
            TEXT_DIM,
        );
    }
    if before != st.settings {
        st.settings_dirty = true;
    }
    st.settings.favourites = favourites;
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
    stride: f32,
}
impl Rows {
    fn next(&mut self, ui: &Ui, label: &str) -> Rect {
        row_label(ui, self.x, self.y, self.h, label);
        let r = Rect::from_min_size(
            pos2(self.x + self.label_w, self.y),
            vec2(self.w - self.label_w, self.h),
        );
        self.y += self.stride;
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
        stride: ((c.height() - 48.0) / 9.0).clamp(52.0, 58.0),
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
    let tracks = 1 + s.extra_apps.len() + usize::from(!s.mic_device.is_empty());
    let tracks = if tracks > 1 { tracks + 1 } else { 1 };
    let kbps = s.video_kbps(av1, ow, oh) as f64 * 1.15 + s.audio_kbps as f64 * tracks as f64 + 30.0;
    let mins = s.ram_limit_mb as f64 * 1024.0 * 1024.0 * 8.0 / 1000.0 / kbps / 60.0 * 0.95;
    if s.history_secs > 0 && mins * 60. >= s.history_secs as f64 {
        return format!("Up to {}", fmt_short(s.history_secs as f64));
    }
    let m = if mins >= 30.0 {
        (mins / 5.0).floor() * 5.0
    } else if mins >= 2.0 {
        (mins / 2.0).floor() * 2.0
    } else {
        1.0
    };
    if mins < 2.0 {
        if mins < 1.0 {
            format!("About {} sec", (mins * 60.0).round().max(1.0) as u64)
        } else {
            "About 1 min".into()
        }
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
    let (focused, _) = nav.item(id, r, Kind::Edit);
    let track = slider_track(r);
    let f = ((gb - 0.25) / (max_gb - 0.25)).clamp(0.0, 1.0) as f32;
    paint_slider(ui, r, f, format!("{} GB", fmt_gb(gb)));
    ring_edit(ui, nav, id, r, focused, 22.0);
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
    let r = rw.next(ui, "Replay history");
    let values = crate::config::HISTORY_OPTIONS;
    let current = st.settings.history_secs;
    let label = match current {
        0 => "Memory limit only".to_owned(),
        30 => "Last 30 seconds".to_owned(),
        60 => "Last minute".to_owned(),
        n => format!("Last {} minutes", n / 60),
    };
    // Each change takes effect immediately. Approach shorter lengths from
    // above so choosing five minutes never trims the buffer to 30 seconds.
    let i = values
        .iter()
        .position(|&n| n == current)
        .unwrap_or(values.len() - 1);
    let step = stepper_limits(
        ui,
        nav,
        Id::unique("history"),
        r,
        &label,
        [i > 0, i + 1 < values.len()],
    );
    st.settings.history_secs = values[i.saturating_add_signed(step as isize).min(values.len() - 1)];
    let r = rw.next(ui, "Estimated replay");
    let est = length_estimate(st);
    ui.painter().text(
        pos2(r.min.x, r.center().y),
        Align2::LEFT_CENTER,
        est,
        bold(19.0),
        TEXT,
    );
}

fn audio_tab(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, c: Rect) {
    if let Some(list) = st.app_picker.take() {
        if !app_picker(ui, st, nav, c, &list) {
            st.app_picker = Some(list);
        }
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
    let r = rw.next(ui, "App tracks");
    let mut y = r.min.y;
    let mut x = r.min.x;
    let mut remove = None;
    for (i, app) in st.settings.extra_apps.iter().enumerate() {
        let name = app.trim_end_matches(".exe").trim_end_matches(".EXE");
        let w = (galley_w(ui, name, bold(18.5)) + 64.0).min((r.width() - 12.0) / 2.0);
        if x + w > r.max.x {
            x = r.min.x;
            y += rw.stride;
        }
        let cr = Rect::from_min_size(pos2(x, y), vec2(w, r.height()));
        if button(
            ui,
            nav,
            Id::unique(("app", i)),
            cr,
            Some(icon::CLOSE),
            name,
            false,
            true,
        ) {
            remove = Some(i);
        }
        x += w + 10.0;
    }
    if let Some(i) = remove {
        st.settings.extra_apps.remove(i);
    }
    if st.settings.extra_apps.len() < 4 {
        if x + 120.0 > r.max.x {
            x = r.min.x;
            y += rw.stride;
        }
        let ar = Rect::from_min_size(pos2(x, y), vec2(120.0, r.height()));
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
            st.scroll = 0.0;
            st.actions.push(Action::RequestApps);
        }
    }
    rw.y = y + rw.stride;
    // Mic.
    let r = rw.next(ui, "Microphone");
    let mut names: Vec<String> = vec!["None".into()];
    let mut ids: Vec<String> = vec![String::new()];
    for m in &st.mics {
        names.push(m.name.clone());
        ids.push(m.id.clone());
    }
    if !ids.contains(&st.settings.mic_device) {
        ids.push(st.settings.mic_device.clone());
        names.push("Selected microphone unavailable".into());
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
        let (focused, _) = nav.item(id, r, Kind::Edit);
        let track = slider_track(r);
        let f = (st.settings.mic_gain / 2.0).clamp(0.0, 1.0);
        paint_slider(
            ui,
            r,
            f,
            format!("{}%", (st.settings.mic_gain * 100.0).round() as i32),
        );
        ring_edit(ui, nav, id, r, focused, 22.0);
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
}

/// Returns true when it is done (an app was picked, or Back).
fn app_picker(
    ui: &mut Ui,
    st: &mut UiState,
    nav: &mut Nav,
    c: Rect,
    list: &[(String, String)],
) -> bool {
    ui.painter().text(
        pos2(c.min.x, c.min.y + 14.0),
        Align2::LEFT_CENTER,
        "Pick an app",
        bold(19.0),
        TEXT,
    );
    let back = Rect::from_min_size(pos2(c.max.x - 110.0, c.min.y - 4.0), vec2(110.0, 36.0));
    if button(
        ui,
        nav,
        Id::unique("pickback"),
        back,
        Some(icon::LEFT),
        "Back",
        false,
        true,
    ) {
        st.scroll = 0.0;
        nav.reset(Some(Id::unique("addapp")));
        return true;
    }
    if list.is_empty() {
        ui.painter().text(
            c.center(),
            Align2::CENTER_CENTER,
            "No other apps available",
            font(17.0),
            TEXT_DIM,
        );
    }
    let top = c.min.y + 44.0;
    let limit = (list.len() as f32 * 56.0 - (c.max.y - top)).max(0.0);
    st.scroll = (st.scroll - resp_scroll(ui, c)).clamp(0.0, limit);
    let mut y = top - st.scroll;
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
            if r.max.y > c.max.y || r.min.y < c.min.y + 44.0 {
                ui.ctx().request_repaint();
            }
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
            fit_text(ui, exe.trim_end_matches(".exe"), 225.0, bold(16.0)),
            bold(16.0),
            TEXT,
        );
        let t = fit_text(ui, title, r.width() - 275.0, font(14.0));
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
    ui.set_clip_rect(clip);
    scroll_indicator(
        ui,
        Rect::from_min_max(pos2(c.min.x, top), c.max),
        st.scroll,
        limit,
    );
    if let Some(exe) = picked {
        if !st
            .settings
            .extra_apps
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&exe))
        {
            st.settings.extra_apps.push(exe);
        }
        st.scroll = 0.0;
        nav.reset(Some(Id::unique("addapp")));
        return true;
    }
    false
}

fn scroll_indicator(ui: &Ui, view: Rect, scroll: f32, limit: f32) {
    if limit <= 0.0 {
        return;
    }
    let h = view.height();
    let thumb = (h * h / (h + limit)).max(24.0);
    let y = view.min.y + (h - thumb) * (scroll / limit).clamp(0.0, 1.0);
    ui.painter().rect_filled(
        Rect::from_min_size(pos2(view.max.x + 7.0, y), vec2(4.0, thumb)),
        CornerRadius::same(2),
        ACCENT_DIM,
    );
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
    let keys = st.settings.hotkeys();
    let hk = keys[which as usize];
    let capturing = st.capturing_hotkey == Some(which);
    let label = if capturing {
        "Press keys…".to_string()
    } else {
        hk.label()
    };
    // Wider for long combinations (Ctrl+Alt+Shift+Page Down), which were cut off.
    let w = (galley_w(ui, &label, bold(18.5)) + 66.0)
        .min(r.width() - r.height() - 12.0)
        .max(220.0);
    if button(
        ui,
        nav,
        id,
        Rect::from_min_size(r.min, vec2(w, r.height())),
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
            if !keys
                .iter()
                .enumerate()
                .any(|(i, key)| i != which as usize && *key == k)
            {
                st.settings.set_hotkey(which as usize, k);
                st.capturing_hotkey = None;
            } else {
                st.notice("That shortcut is already assigned");
            }
        }
    }
    let clear = Rect::from_min_size(
        pos2(r.min.x + w + 12.0, r.min.y),
        vec2(r.height(), r.height()),
    );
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
        st.settings
            .set_hotkey(which as usize, Hotkey { mods: 0, vk: 0 });
        st.capturing_hotkey = None;
        st.captured_key = None;
    }
}

fn slider_track(r: Rect) -> Rect {
    Rect::from_min_max(
        pos2(r.min.x + 12., r.center().y - 5.),
        pos2(r.max.x - 108., r.center().y + 5.),
    )
}

fn paint_slider(ui: &Ui, r: Rect, fraction: f32, label: String) {
    let track = slider_track(r);
    let x = track.left() + track.width() * fraction;
    let p = ui.painter();
    p.rect_filled(track, CornerRadius::same(5), PANEL);
    p.rect_filled(
        Rect::from_min_max(track.min, pos2(x, track.bottom())),
        CornerRadius::same(5),
        ACCENT,
    );
    p.circle_filled(pos2(x, track.center().y), 12., TEXT);
    p.text(
        pos2(r.right() - 4., r.center().y),
        Align2::RIGHT_CENTER,
        label,
        bold(17.),
        TEXT,
    );
}

fn quick_save_slider(ui: &mut Ui, nav: &mut Nav, r: Rect, settings: &mut Settings) {
    use crate::config::QUICK_STEP;
    let id = Id::unique("qslen");
    let track = slider_track(r);
    let hit = Rect::from_min_max(r.min, pos2(track.right() + 12., r.bottom()));
    let resp = ui.interact(hit, id, Sense::click_and_drag());
    let (focused, _) = nav.item(id, r, Kind::Edit);
    let last = settings.quick_limit() / QUICK_STEP;
    let current = settings.quick_length() / QUICK_STEP;
    let mut next = current;
    if let Some(pos) = resp.interact_pointer_pos()
        && (resp.is_pointer_button_down_on() || resp.clicked() || resp.drag_stopped())
    {
        let f = ((pos.x - track.left()) / track.width()).clamp(0., 1.);
        next = 1 + (f * (last - 1) as f32).round() as u32;
        nav.set_focus(id);
    } else {
        let delta = if focused && nav.adjust != 0 {
            nav.adjust * if nav.input.repeat && last > 24 { 6 } else { 1 }
        } else if ui.rect_contains_pointer(r) {
            ui.input(wheel_lines).round() as i32
        } else {
            0
        };
        next = next.saturating_add_signed(delta).clamp(1, last);
    }
    if next != current {
        settings.quick_save_secs = next * QUICK_STEP;
    }
    paint_slider(
        ui,
        r,
        (next - 1) as f32 / (last - 1) as f32,
        fmt_short(settings.quick_length() as f64),
    );
    ring_edit(ui, nav, id, r, focused, 22.);
}

fn controls_tab(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, c: Rect) {
    let mut rw = rows(c);
    let r = rw.next(ui, "Open overlay");
    hotkey_row(ui, st, nav, r, 1);
    let r = rw.next(ui, "Quick save");
    hotkey_row(ui, st, nav, r, 0);
    let r = rw.next(ui, "Quick screenshot");
    hotkey_row(ui, st, nav, r, 2);
    let r = rw.next(ui, "Quick save length");
    quick_save_slider(ui, nav, r, &mut st.settings);
    let r = rw.next(ui, "Controller badges");
    let styles = [PadStyle::Auto, PadStyle::PlayStation, PadStyle::Xbox];
    if let Some(i) = segmented(
        ui,
        nav,
        Id::unique("badge-style"),
        r,
        &["Auto", "PlayStation", "Xbox"],
        styles
            .iter()
            .position(|v| *v == st.settings.pad_style)
            .unwrap_or(0),
        &[],
    ) {
        st.settings.pad_style = styles[i];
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
        PadShortcut::ALL[cur].label(st.sony()),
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
        PadQuickSave::ALL[cur].label(st.sony()),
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
    if st.monitors > 1 && st.settings.mode == CaptureMode::Games {
        rw.stride = rw.stride.min((c.height() - 44.) / 10.);
    }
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
        let r = rw.next(ui, "Desktop outside games");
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
    // The end of the path says the most: a long one loses its start.
    ui.painter().text(
        pos2(r.min.x + 268.0, r.center().y),
        Align2::LEFT_CENTER,
        fit(
            ui,
            &st.settings.save_dir,
            r.width() - 270.0,
            font(14.0),
            true,
        ),
        font(14.0),
        TEXT_DIM,
    );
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
    let r = rw.next(ui, "Pause in overlay");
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
        crate::updater::State::UpToDate => ("Up to date".to_string(), true),
        crate::updater::State::Failed(e) => (e.clone(), true),
        _ => ("Check now".to_string(), true),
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
    let modes = [
        (UpdateMode::Manual, "Manual"),
        (UpdateMode::Check, "Auto check"),
        (UpdateMode::Install, "Auto install"),
    ];
    let i = modes
        .iter()
        .position(|(mode, _)| *mode == st.settings.auto_update)
        .unwrap_or(1);
    let picker = Rect::from_min_max(pos2(r.min.x + 182., r.min.y), r.max);
    let step = stepper_limits(
        ui,
        nav,
        Id::unique("autoupd"),
        picker,
        modes[i].1,
        [i > 0, i + 1 < modes.len()],
    );
    if step != 0 {
        st.settings.auto_update =
            modes[i.saturating_add_signed(step as isize).min(modes.len() - 1)].0;
    }
    if matches!(
        ust,
        crate::updater::State::Checking | crate::updater::State::Installing
    ) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(200));
    }
    let r = rw.next(ui, "Take focus on open");
    if toggle(
        ui,
        nav,
        Id::unique("takesfocus"),
        Rect::from_min_size(r.min, vec2(64.0, 36.0)).translate(vec2(0.0, 4.0)),
        st.settings.overlay_takes_focus,
    ) {
        st.settings.overlay_takes_focus = !st.settings.overlay_takes_focus;
    }
    let r = rw.next(ui, "Review on open");
    if toggle(
        ui,
        nav,
        Id::unique("review-on-open"),
        Rect::from_min_size(r.min, vec2(64., 36.)).translate(vec2(0., 4.)),
        st.settings.review_on_open,
    ) {
        st.settings.review_on_open = !st.settings.review_on_open;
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
}

// ------------------------------------------------------------------------------------------------ library

/// Thumbnails round their top corners to match the card.
const THUMB_CORNERS: CornerRadius = CornerRadius {
    nw: 16,
    ne: 16,
    sw: 0,
    se: 0,
};

fn badge(ui: &Ui, sony: bool, r: Rect, key: &str) {
    let text = match (key, sony) {
        ("LB", true) => "L1",
        ("RB", true) => "R1",
        ("LB/RB", true) => "L1/R1",
        ("Menu", true) => "Opt",
        ("Menu", false) => "≡",
        _ => key,
    };
    let p = ui.painter();
    let c = r.right_top()
        + if r.width() <= 32. {
            vec2(-2., 2.)
        } else {
            vec2(-5., 5.)
        };
    let ink = Color32::from_rgb(21, 24, 29);
    let bounds =
        Rect::from_center_size(c, vec2((galley_w(ui, text, bold(11.)) + 10.).max(20.), 20.));
    p.rect_filled(bounds.expand(1.), CornerRadius::same(11), ink);
    p.rect_filled(bounds, CornerRadius::same(10), Color32::from_gray(237));
    if sony && key == "X" {
        p.rect_stroke(
            Rect::from_center_size(c, vec2(10., 10.)),
            CornerRadius::ZERO,
            Stroke::new(1.7, ink),
            StrokeKind::Inside,
        );
    } else if sony && key == "Y" {
        p.add(egui::Shape::closed_line(
            vec![c + vec2(0., -6.), c + vec2(6., 4.), c + vec2(-6., 4.)],
            Stroke::new(1.6, ink),
        ));
    } else {
        p.text(
            c,
            Align2::CENTER_CENTER,
            text,
            bold(if text.len() == 1 { 14. } else { 11. }),
            ink,
        );
    }
}

fn library_screen(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, area: Rect) -> Option<Rect> {
    let r = panel_rect(area, 1180.0, 760.0);
    card(ui, r);
    let inner = r.shrink(if r.width() < 700.0 { 18.0 } else { 28.0 });
    if panel_header(ui, nav, inner, "Library") || nav.input.back {
        close_screen(st, nav);
        return None;
    }
    grid::filters(ui, nav, st, inner);
    let small = inner.width() < 830.;
    let folder_width = if small { 44. } else { 120. };
    let fr = Rect::from_min_size(
        pos2(inner.max.x - 54. - folder_width, inner.min.y),
        vec2(folder_width, 44.0),
    );
    if button(
        ui,
        nav,
        Id::unique("libfolder"),
        fr,
        Some(icon::FOLDER),
        if small { "" } else { "Folder" },
        false,
        true,
    ) {
        st.actions.push(Action::OpenFolder);
    }
    let old_size = st.settings.library_size;
    grid::size_slider(ui, nav, st, fr, inner.left());
    let list = st.settings.library_size == 0;
    let bounds = |is_list: bool| {
        Rect::from_min_max(
            pos2(
                inner.left() - 6.,
                inner.top() + if is_list { 86. } else { 56. },
            ),
            pos2(inner.right() + 6., inner.bottom() - 18.),
        )
    };
    let view = bounds(list);
    let area = view.shrink(8.);
    if list {
        grid::row(
            ui,
            Rect::from_min_size(
                pos2(area.left(), inner.top() + 51.),
                vec2(area.width(), 32.),
            ),
            None,
        );
    }
    if st.media_count() == 0 {
        ui.painter().text(
            area.center(),
            Align2::CENTER_CENTER,
            if st.loading {
                "Loading library..."
            } else if st.scan_failed {
                "Library folder unavailable"
            } else if st.filter == grid::Filter::Images {
                "No images"
            } else if st.filter == grid::Filter::Videos {
                "No videos"
            } else if st.filter == grid::Filter::Stars {
                "No favourites"
            } else {
                "Library is empty"
            },
            bold(22.0),
            TEXT_DIM,
        );
        return Some(r);
    }
    let (
        grid::Layout {
            gap,
            cols,
            cw,
            th,
            ch,
        },
        visible,
        wheel,
    ) = grid::viewport(
        ui,
        nav,
        st,
        area,
        old_size,
        bounds(old_size == 0).shrink(8.),
    );
    let old_clip = ui.clip_rect();
    ui.set_clip_rect(view);
    let hover = ui.input(|i| i.pointer.hover_pos());
    let mut play = None;
    if nav.input.dir.is_some() || wheel != 0.0 {
        st.delete_armed = None;
    }
    let mut delete = None;
    let mut star = None;
    let mut want = Vec::new();
    let mut prefetch = Vec::new();
    for i in visible {
        let clip = &st.clips[if st.filter == grid::Filter::All {
            i
        } else {
            st.filtered[i]
        }];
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
        if !cr.intersects(view) {
            if !list {
                prefetch.push(clip.path.clone());
            }
            continue;
        }
        if !list {
            want.push(clip.path.clone());
        }
        let vis = cr.intersect(view);
        let resp = ui.interact(vis, id, Sense::click());
        // Hover by position, so the delete button on top doesn't make the card flicker.
        let over = hover.is_some_and(|p| vis.contains(p)) && ui.is_enabled();
        // Match controller shortcuts to the tile whose badges are visible
        // when switching directly from mouse to controller.
        if over && !nav.keyboard_mode && st.pad_connected {
            nav.set_focus(id);
        }
        let hot = over || (focused && nav.show_ring());
        let radius = if list { 8 } else { 16 };
        ui.painter().rect_filled(
            cr,
            CornerRadius::same(radius),
            if hot { PANEL_HI } else { PANEL },
        );
        ring(ui, nav, cr, focused, radius as f32);
        let tr = if list {
            cr
        } else {
            Rect::from_min_size(cr.min, vec2(cw, th))
        };
        if list {
            grid::row(ui, cr, Some(clip));
        } else {
            let pad_preview = nav.keyboard_mode && focused && st.pad_connected && !st.pad_suspended;
            let preview = if (pad_preview || (!nav.keyboard_mode && over))
                && !st
                    .delete_armed
                    .as_ref()
                    .is_some_and(|(path, t)| *path == clip.path && t.elapsed().as_secs() < 3)
                && wheel == 0.
                && !ui.input(|i| i.pointer.any_down())
                && clip.secs > 0.
                && !crate::library::is_image(&clip.path)
            {
                st.preview.tile(ui, &clip.path, clip.secs, pad_preview)
            } else {
                None
            };
            if let Some((tex, tw, thh)) = preview.or_else(|| {
                st.thumbs
                    .get(&clip.path)
                    .map(|&(id, w, h)| (egui::TextureId::User(id), w, h))
            }) {
                // Keep the entire screenshot visible, even for portrait captures.
                let photo = crate::library::is_image(&clip.path);
                let image_rect = if photo {
                    let size = vec2(tw.max(1) as f32, thh.max(1) as f32);
                    ui.painter().rect_filled(tr, THUMB_CORNERS, Color32::BLACK);
                    Rect::from_center_size(
                        tr.center(),
                        size * (tr.width() / size.x).min(tr.height() / size.y),
                    )
                } else {
                    tr
                };
                let ta = tw as f32 / thh.max(1) as f32;
                let aspect = tr.width() / tr.height();
                let (u0, v0, u1, v1) = if photo {
                    (0., 0., 1., 1.)
                } else if ta > aspect {
                    let u = (1.0 - aspect / ta) / 2.0;
                    (u, 0.0, 1.0 - u, 1.0)
                } else {
                    let v = (1.0 - ta / aspect) / 2.0;
                    (0.0, v, 1.0, 1.0 - v)
                };
                let img =
                    egui::epaint::RectShape::filled(image_rect, THUMB_CORNERS, Color32::WHITE)
                        .with_texture(tex, Rect::from_min_max(pos2(u0, v0), pos2(u1, v1)));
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
                    if crate::library::is_image(&clip.path) {
                        icon::CAMERA
                    } else {
                        icon::VIDEO
                    },
                    icons(30.0),
                    TEXT_OFF,
                );
            }
            // Duration badge.
            let d = if crate::library::is_image(&clip.path) {
                "PNG".into()
            } else if clip.secs > 0.0 {
                fmt_duration(clip.secs)
            } else {
                "--:--".into()
            };
            let dw = galley_w(ui, &d, bold(13.0)) + 14.0;
            let db =
                Rect::from_min_size(pos2(tr.max.x - dw - 8.0, tr.max.y - 30.0), vec2(dw, 22.0));
            ui.painter()
                .rect_filled(db, CornerRadius::same(11), Color32::from_black_alpha(190));
            ui.painter()
                .text(db.center(), Align2::CENTER_CENTER, d, bold(13.0), TEXT);
            let stamp = clip_stamp(&clip.name);
            let generated = clip
                .name
                .strip_prefix(clip.game.as_str())
                .is_some_and(|tail| tail.starts_with(' '))
                && stamp.contains(':');
            let title = fit_text(
                ui,
                if generated { &clip.game } else { &clip.name },
                cr.width() - 54.,
                bold(15.),
            );
            ui.painter().with_clip_rect(vis).text(
                pos2(cr.min.x + 14.0, tr.max.y + 18.0),
                Align2::LEFT_CENTER,
                title,
                bold(15.0),
                TEXT,
            );
            grid::media_icon(ui, pos2(cr.right() - 23., tr.bottom() + 18.), clip);
            let stamp = if generated {
                stamp
            } else {
                fit_text(ui, &clip.game, cr.width() - 112., font(13.))
            };
            ui.painter().with_clip_rect(vis).text(
                pos2(cr.min.x + 14.0, tr.max.y + 40.0),
                Align2::LEFT_CENTER,
                if cw < 240. {
                    fit_text(ui, &stamp, cr.width() - 28., font(13.))
                } else {
                    format!("{stamp}  ·  {}", fmt_bytes(clip.bytes))
                },
                font(13.0),
                TEXT_DIM,
            );
        }
        // The confirmation pass paints before Windows processes the recycle request.
        let removing = st
            .actions
            .iter()
            .any(|a| matches!(a, Action::Delete(path) if path == &clip.path));
        let armed = st
            .delete_armed
            .as_ref()
            .map(|(p, t)| p == &clip.path && t.elapsed().as_secs_f32() < 3.0)
            .unwrap_or(false);
        if armed {
            if let Some((_, time)) = &st.delete_armed {
                ui.ctx().request_repaint_after(
                    std::time::Duration::from_secs(3).saturating_sub(time.elapsed()),
                );
            }
        }
        let mut on_del = false;
        let shade = ui
            .ctx()
            .animate_bool_with_time(id.with("delshade"), armed || removing, 0.10);
        if shade > 0.0 {
            ui.painter().with_clip_rect(view).rect_filled(
                tr,
                if list {
                    CornerRadius::same(8)
                } else {
                    THUMB_CORNERS
                },
                Color32::from_black_alpha((225.0 * shade) as u8),
            );
        }
        let tools_y = tr.top() + if list { 6. } else { 10. };
        let starred = st.settings.favourites.contains(&clip.path);
        let shortcuts =
            st.pad_connected && ((focused && nav.show_ring()) || (over && !nav.keyboard_mode));
        if starred || hot {
            let sr = Rect::from_min_size(
                pos2(tr.left() + if list { 4. } else { 10. }, tools_y),
                vec2(32., 32.),
            );
            if ui.interact(sr, id.with("star"), Sense::click()).clicked() {
                star = Some((clip.path.clone(), i));
            }
            on_del |= hover.is_some_and(|p| sr.contains(p));
            ui.painter()
                .circle_filled(sr.center(), 16., Color32::from_black_alpha(170));
            ui.painter().text(
                sr.center(),
                Align2::CENTER_CENTER,
                if starred { "\u{E735}" } else { "\u{E734}" },
                icons(17.),
                if starred {
                    Color32::from_rgb(255, 201, 72)
                } else {
                    TEXT
                },
            );
            if shortcuts {
                badge(ui, st.sony(), sr, "Y");
            }
        }
        if hot || armed {
            // Delete control on the card.
            let del = Rect::from_min_size(pos2(tr.max.x - 42.0, tools_y), vec2(32.0, 32.0));
            let dr = ui.interact(del, id.with("del"), Sense::click());
            on_del |= hover.is_some_and(|p| del.contains(p));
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
            if shortcuts {
                badge(ui, st.sony(), del, "X");
            }
            if dr.clicked() {
                delete = Some((clip.path.clone(), armed, i));
            }
        }
        if (over && !armed) || (focused && nav.input.rename) {
            let edit = Rect::from_min_size(pos2(tr.right() - 84., tools_y), vec2(34., 32.));
            if button_k(
                ui,
                nav,
                id.with("rename"),
                edit,
                Some("\u{E70F}"),
                "",
                false,
                true,
                Kind::PointerOnly,
            ) || (focused && nav.input.rename)
            {
                st.rename = Some(edit::Rename {
                    path: clip.path.clone(),
                    text: clip.name.clone(),
                    error: None,
                    initial: true,
                });
                st.delete_armed = None;
                nav.reset(Some(id));
                ui.set_clip_rect(old_clip);
                return Some(r);
            }
            on_del |= hover.is_some_and(|p| edit.contains(p));
        }
        if resp.clicked() && !on_del {
            play = Some(clip.clone());
        }
        if armed || removing {
            ui.painter().text(
                tr.center(),
                Align2::CENTER_CENTER,
                if removing {
                    "Removing..."
                } else {
                    "Press again to delete"
                },
                bold(15.0),
                TEXT,
            );
        }
        if act {
            play = Some(clip.clone());
        }
        if focused && nav.input.alt {
            delete = Some((clip.path.clone(), armed, i));
        }
        if focused && nav.input.alt2 {
            star = Some((clip.path.clone(), i));
        }
    }
    ui.set_clip_rect(old_clip);

    want.extend(prefetch);
    st.want_thumbs = want;
    let hint = if st.status.saving > 0 {
        "Saving..."
    } else if st.pad_connected {
        ""
    } else {
        "Enter open    Q / E size    F favourite    F2 rename    Del delete    Esc close"
    };
    ui.painter().text(
        pos2(inner.center().x, inner.max.y),
        Align2::CENTER_BOTTOM,
        hint,
        font(13.0),
        TEXT_OFF,
    );
    // A simultaneous favourite press must never confirm a pending deletion.
    if star.is_none()
        && let Some((p, armed, i)) = delete
    {
        play = None;
        if armed {
            st.actions.push(Action::Delete(p));
            st.delete_armed = None;
            // The last filtered item hands focus back to its filter.
            if st.media_count() == 1 {
                nav.set_focus(st.filter.id());
            } else if nav.focus == Some(Id::unique(("clip", i)))
                && i + 1 == st.media_count()
                && i > 0
            {
                nav.set_focus(Id::unique(("clip", i - 1)));
            }
        } else {
            st.delete_armed = Some((p, Instant::now()));
        }
    }
    if let Some((path, i)) = star {
        play = None;
        st.delete_armed = None;
        if !st.settings.favourites.remove(&path) {
            st.settings.favourites.insert(path);
        }
        if st.filter == grid::Filter::Stars {
            st.reindex();
            let j = i.min(st.media_count().saturating_sub(1));
            nav.reset(Some(if st.media_count() == 0 {
                st.filter.id()
            } else {
                Id::unique(("clip", j))
            }));
            st.grid.reveal = Some(j);
        }
        st.actions.push(Action::Favourites);
        ui.ctx().request_repaint();
    }
    if let Some(c) = play {
        st.delete_armed = None;
        st.vol_open = false;
        st.player_clip = Some(c.clone());
        st.screen = Screen::Player;
        st.player_full = false;
        st.actions.push(Action::Play(c.path));
        st.stop_speed();
        nav.reset(Some(Id::unique("picture")));
    }
    Some(r)
}

// ------------------------------------------------------------------------------------------------ player

const SKIP_WINDOW: std::time::Duration = std::time::Duration::from_millis(850);

fn skip_target(base: f64, duration: f64, direction: i32, stick: bool, previous: f64) -> (f64, f64) {
    let delta = direction as f64 * if stick { 10. } else { 5. };
    let target = (base + delta).clamp(0., duration);
    let total = if previous * delta > 0. { previous } else { 0. } + (target - base);
    (target, total)
}

const CONTROLS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

fn clip_button(ui: &mut Ui, rect: Rect, next: bool, enabled: bool) -> bool {
    let resp = ui.interact(
        rect,
        Id::unique(("change_clip", next)),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let c = rect.center();
    if enabled && resp.hovered() {
        ui.painter().circle_filled(c, 19., PANEL_HI);
    }
    let ink = if enabled {
        TEXT
    } else {
        Color32::from_white_alpha(66)
    };
    let d = if next { 1. } else { -1. };
    ui.painter().add(egui::Shape::convex_polygon(
        vec![
            c + vec2(-7. * d, -8.),
            c + vec2(4. * d, 0.),
            c + vec2(-7. * d, 8.),
        ],
        ink,
        Stroke::NONE,
    ));
    ui.painter().line_segment(
        [c + vec2(7. * d, -7.), c + vec2(7. * d, 7.)],
        Stroke::new(2.5, ink),
    );
    enabled && resp.clicked()
}

struct PhotoView {
    zoom: f32,
    pan: Vec2,
}
impl Default for PhotoView {
    fn default() -> Self {
        Self {
            zoom: 1.,
            pan: Vec2::ZERO,
        }
    }
}

impl PhotoView {
    fn draw(
        &mut self,
        ui: &mut Ui,
        nav: &Nav,
        area: Rect,
        hit: Rect,
        (tex, w, h): (u64, u32, u32),
        response: &egui::Response,
        trigger: f32,
    ) {
        use super::nav::Dir;
        let original = vec2(w.max(1) as f32, h.max(1) as f32);
        let scale = (area.width() / original.x).min(area.height() / original.y);
        let wheel = if response.hovered() {
            ui.input(wheel_lines)
        } else {
            0.
        };
        let dt = ui.input(|i| i.stable_dt.min(0.05));
        let old = self.zoom;
        self.zoom = (old * 2f32.powf(wheel * 0.25 + trigger * dt * 2.)).clamp(1., 32.);
        if trigger != 0. && self.zoom != old {
            ui.ctx().request_repaint();
        }
        let size = original * scale * self.zoom;
        let anchor = response
            .hover_pos()
            .filter(|_| wheel != 0.)
            .map_or(Vec2::ZERO, |p| p - area.center());
        self.pan = (self.pan + anchor) * (self.zoom / old) - anchor;
        if response.dragged() {
            self.pan -= response.drag_delta();
        }
        let dir = match nav.input.dir {
            Some(Dir::Left) => vec2(-1., 0.),
            Some(Dir::Right) => vec2(1., 0.),
            Some(Dir::Up) => vec2(0., -1.),
            Some(Dir::Down) => vec2(0., 1.),
            None => Vec2::ZERO,
        };
        self.pan += dir * area.size() * 0.09;
        let limit = ((size - area.size()) * 0.5).max(Vec2::ZERO);
        self.pan = self.pan.clamp(-limit, limit);
        let image = Rect::from_center_size(area.center() - self.pan, size);
        let uv = Rect::from_min_max(Pos2::ZERO, pos2(1., 1.));
        let id = egui::TextureId::User(tex);
        let painter = ui.painter().with_clip_rect(area);
        painter.rect_filled(area, CornerRadius::ZERO, Color32::BLACK);
        painter.image(id, image, uv, Color32::WHITE);
        if self.zoom > 1. {
            let factor =
                (hit.width().min(720.) * 0.22 / size.x).min(hit.height().min(540.) * 0.22 / size.y);
            let small = size * factor;
            let mini = Rect::from_min_size(hit.max - small - vec2(18., 18.), small);
            painter.rect_filled(
                mini.expand(5.),
                CornerRadius::same(5),
                Color32::from_black_alpha(215),
            );
            painter.image(id, mini, uv, Color32::from_gray(155));
            let visible = image.intersect(area);
            let outline = Rect::from_min_size(
                mini.min + (visible.min - image.min) * factor,
                visible.size() * factor,
            );
            painter.rect_stroke(
                outline,
                CornerRadius::ZERO,
                Stroke::new(2., TEXT),
                StrokeKind::Middle,
            );
        }
    }
}

/// The video owns left/right and play/pause. Down enters the buttons, Up returns.
fn player_screen(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, area: Rect) -> Option<Rect> {
    use super::nav::Dir;
    let sony = st.sony();
    let full = st.player_full;
    let photo = st
        .player_clip
        .as_ref()
        .is_some_and(|c| crate::library::is_image(&c.path));
    let picture = Id::unique("picture");
    if nav.input.trim && st.can_trim() {
        edit::begin(st, nav);
        return Some(area);
    }
    if nav.input.alt2 {
        st.toggle_fullscreen(nav);
        return Some(area);
    }
    if full {
        if nav.input.menu {
            st.reveal_controls();
        }
        if st.scrub.is_some() && st.controls_until.is_some() {
            st.reveal_mouse_controls();
        }
        let visible = st.controls_until.is_some_and(|at| at > Instant::now());
        let vertical = matches!(nav.input.dir, Some(Dir::Up | Dir::Down));
        if vertical && !st.vol_open && !(photo && st.photo.zoom > 1.) {
            let header = Id::unique("trim");
            let to_trim = !photo && nav.input.dir == Some(Dir::Up) && st.can_trim();
            let from_trim = nav.prev_focus == Some(header);
            if !nav.input.repeat {
                if visible && to_trim && !from_trim {
                    nav.set_focus(header);
                    st.reveal_controls();
                } else {
                    nav.set_focus(picture);
                    st.controls_until = (!visible).then(|| Instant::now() + CONTROLS_TIMEOUT);
                }
            } else if let Some(f) = nav.prev_focus {
                nav.set_focus(f);
            }
        } else if nav.input.back && !visible {
            nav.input.back = false;
            st.reveal_controls();
        } else if visible && (nav.input.dir.is_some() || nav.input.activate) {
            st.reveal_controls();
        } else if visible && ui.input(|i| i.pointer.any_pressed() || wheel_lines(i) != 0.) {
            st.reveal_mouse_controls();
        }
        if let Some(left) = st
            .controls_until
            .and_then(|at| at.checked_duration_since(Instant::now()))
        {
            ui.ctx().request_repaint_after(left);
        } else {
            st.controls_until = None;
            st.vol_open = false;
            nav.set_focus(picture);
        }
    }
    let show_controls = !st.controls_hidden();
    // A hidden player only needs to search the library when changing clips.
    let idx = if show_controls || nav.input.page != 0 {
        st.clip_index()
    } else {
        None
    };
    let previous = idx.and_then(|i| i.checked_sub(1));
    let next = idx.map(|i| i + 1).filter(|&i| i < st.media_count());
    if nav.input.page != 0
        && let Some(i) = if nav.input.page < 0 { previous } else { next }
    {
        st.switch_clip(nav, i);
        return Some(area);
    }
    // The window's shape follows the video's, within sane bounds (a sliver-thin or absurdly wide file still gets a
    // usable window; the picture itself is letterboxed to its true shape below).
    let aspect = st
        .player
        .as_ref()
        .and_then(|p| p.tex)
        .map(|(_, w, h)| w as f32 / h.max(1) as f32)
        .filter(|a| a.is_finite() && *a > 0.0)
        .unwrap_or(16.0 / 9.0)
        .clamp(0.25, 6.0);
    let (head_h, ctrl_h, pad) = (60.0, 76.0, if full { 0.0 } else { 20.0 });
    let r = if full {
        area
    } else {
        let max_w = area.width().min(1500.0);
        let room = (area.height() - head_h - ctrl_h - pad).max(80.0);
        let mut vw = max_w - pad * 2.0;
        let mut vh = vw / aspect;
        if vh > room {
            vh = room;
            vw = vh * aspect;
        }
        if vw > max_w - pad * 2.0 {
            vw = max_w - pad * 2.0;
            vh = vw / aspect;
        }
        let w = (vw + pad * 2.0).max(640.0_f32.min(area.width()));
        let h = (head_h + vh + ctrl_h + pad).min(area.height());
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
        pos2(inner.max.x, r.max.y - if full { 8.0 } else { 0.0 }),
    );
    let video_area = if full {
        r
    } else {
        Rect::from_min_max(
            pos2(r.min.x + pad, head.max.y + 8.0),
            pos2(r.max.x - pad, ctrl.min.y),
        )
    };
    let playing = st.player.as_ref().is_some_and(|p| p.playing);

    if !st.vol_open {
        if full || photo {
            if photo || nav.focus != Some(Id::unique("trim")) {
                nav.set_focus(picture);
            }
        } else {
            let from = nav.prev_focus;
            let controls = [Id::unique("pvol"), Id::unique("pfull")];
            if nav.input.dir == Some(Dir::Up) && from == Some(picture) && st.can_trim() {
                nav.set_focus(Id::unique("trim"));
            } else if nav.input.dir == Some(Dir::Down) && from == Some(Id::unique("trim")) {
                nav.set_focus(picture);
            } else if nav.input.dir == Some(Dir::Up)
                && from.is_some_and(|id| controls.contains(&id))
            {
                nav.set_focus(picture);
            } else if nav.input.dir == Some(Dir::Down) && from == Some(picture) {
                nav.set_focus(Id::unique("pvol"));
            }
        }
    }
    let (focused, activate) = nav.item(picture, video_area, Kind::Adjust);
    if photo {
        if activate {
            st.photo = Default::default();
        }
    } else if nav.input.frame_step != 0 && !st.vol_open {
        st.seek_to = None;
        st.click_due = None;
        st.skip_feedback = None;
        st.actions.push(Action::Step(nav.input.frame_step > 0));
        if full {
            st.controls_until = None;
        }
    } else if activate {
        st.click_due = None;
        st.actions.push(Action::TogglePlay);
        if full {
            st.controls_until = None;
        }
    }
    if let Some(pv) = &st.player {
        if let Some((t, when)) = st.seek_to
            && (!pv.seeking && ((pv.time - t).abs() < 0.15 || when.elapsed().as_millis() > 150)
                || when.elapsed().as_secs() >= 2)
        {
            st.seek_to = None;
        }
        if focused
            && nav.adjust != 0
            && pv.duration > 0.
            && nav.input.page == 0
            && nav.input.frame_step == 0
        {
            let base = st.seek_to.map_or(pv.time, |x| x.0);
            let previous = st
                .skip_feedback
                .filter(|(_, when)| when.elapsed() < SKIP_WINDOW)
                .map_or(0., |x| x.0);
            let (target, total) =
                skip_target(base, pv.duration, nav.adjust, nav.input.stick, previous);
            if target != base {
                let now = Instant::now();
                st.actions.push(Action::Seek(target));
                st.seek_to = Some((target, now));
                st.skip_feedback = Some((total, now));
            }
        }
    }
    let mut picture_rect = video_area;
    let mut back_click = false;
    let mut hold_rate = None;
    if photo {
        let hit = if full && show_controls {
            Rect::from_min_max(
                pos2(r.min.x, head.max.y + 16.),
                pos2(r.max.x, ctrl.min.y - 8.),
            )
        } else {
            video_area
        };
        let response = ui.interact(hit, Id::unique("photo-pan"), Sense::click_and_drag());
        if response.double_clicked() {
            st.toggle_fullscreen(nav);
        }
        if let Some(texture) = st.player.as_ref().and_then(|p| p.tex) {
            st.photo.draw(
                ui,
                nav,
                video_area,
                hit,
                texture,
                &response,
                st.pressure as f32,
            );
        }
    } else if let Some((tex, w, h)) = st.player.as_ref().and_then(|p| p.tex) {
        let a = w as f32 / h.max(1) as f32;
        let (vw, vh) = if video_area.width() / video_area.height().max(1.0) > a {
            (video_area.height() * a, video_area.height())
        } else {
            (video_area.width(), video_area.width() / a)
        };
        let vr = Rect::from_center_size(video_area.center(), vec2(vw, vh));
        if !full {
            // Fullscreen is black already.
            ui.painter()
                .rect_filled(vr, CornerRadius::same(10), Color32::BLACK);
        }
        let mut mesh = egui::Mesh::with_texture(egui::TextureId::User(tex));
        mesh.add_rect_with_uv(
            vr,
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        ui.painter().add(mesh);
        picture_rect = vr;
        let hit = if full && !st.controls_hidden() {
            vr.intersect(Rect::from_min_max(
                pos2(r.min.x, head.max.y + 16.),
                pos2(r.max.x, ctrl.min.y - 8.),
            ))
        } else {
            vr
        };
        st.right_zone = Some(hit);
        let click = ui.interact(hit, Id::unique("vclick"), Sense::click());
        // Held buttons on the picture: past a quarter second a press becomes a speed-up (left 2x, right 0.5x).
        let (pressed, down, pos) = ui.input(|i| {
            let p = &i.pointer;
            (
                if p.primary_pressed() {
                    Some(0u8)
                } else if p.secondary_pressed() {
                    Some(1u8)
                } else {
                    None
                },
                [p.primary_down(), p.secondary_down()],
                p.interact_pos(),
            )
        });
        if let Some(b) = pressed {
            if pos.is_some_and(|p| hit.contains(p)) && !st.vol_open {
                st.vpress = Some((b, Instant::now(), false));
            }
        }
        let mut was_hold = false;
        if let Some((b, at, held)) = st.vpress {
            if down[b as usize] {
                if held || at.elapsed().as_millis() >= 250 {
                    st.vpress = Some((b, at, true));
                    hold_rate = Some(if b == 0 { 2.0 } else { 0.5 });
                } else {
                    ui.ctx().request_repaint_after(
                        std::time::Duration::from_millis(250).saturating_sub(at.elapsed()),
                    );
                }
            } else {
                was_hold = held;
                st.vpress = None;
            }
        }
        if click.clicked() || click.is_pointer_button_down_on() {
            nav.set_focus(picture);
        }
        if st.vol_open && click.clicked() {
            st.vol_open = false;
        } else if click.double_clicked() && !was_hold {
            st.click_due = None;
            st.toggle_fullscreen(nav);
        } else if click.clicked() && !was_hold {
            if full {
                st.controls_until = None;
            }
            // Wait out egui's double-click interval before changing playback.
            st.click_due = Some(Instant::now() + CLICK_WINDOW);
        } else if click.secondary_clicked() && !was_hold {
            back_click = true;
        }
        if hold_rate.is_some() || st.pad_lt || st.pad_rt {
            st.click_due = None;
        }
        if let Some(at) = st.click_due {
            if let Some(left) = at.checked_duration_since(Instant::now()) {
                ui.ctx().request_repaint_after(left);
            } else {
                st.click_due = None;
                st.actions.push(Action::TogglePlay);
            }
        }
        // The speed while it is held.
        let rate = hold_rate.or(match (st.pad_lt, st.pad_rt) {
            (true, false) => Some(0.5),
            (false, true) => Some(2.0),
            _ => None,
        });
        st.rate = rate.unwrap_or(1.0);
    }
    if !full && focused && nav.show_ring() {
        ui.painter().rect_stroke(
            picture_rect.shrink(1.),
            CornerRadius::same(if full { 0 } else { 10 }),
            Stroke::new(2., TEXT),
            StrokeKind::Inside,
        );
    }
    let mut labels = Vec::new();
    if st.rate != 1. {
        labels.push(
            if st.rate > 1. {
                "2\u{00d7}"
            } else {
                "0.5\u{00d7}"
            }
            .to_owned(),
        );
    }
    if let Some((delta, when)) = st.skip_feedback {
        if let Some(left) = SKIP_WINDOW.checked_sub(when.elapsed()) {
            ui.ctx().request_repaint_after(left);
            labels.push(if delta.abs() < 1. {
                format!("{delta:+.1}s")
            } else {
                format!("{delta:+.0}s")
            });
        } else {
            st.skip_feedback = None;
        }
    }
    if let Some(at) = st.volume_feedback {
        if let Some(left) = SKIP_WINDOW.checked_sub(at.elapsed()) {
            ui.ctx().request_repaint_after(left);
            labels.push(format!("Volume  {:.0}%", st.settings.player_volume * 100.));
        } else {
            st.volume_feedback = None;
        }
    }
    if !labels.is_empty() {
        let g = ui
            .painter()
            .layout_no_wrap(labels.join("   "), bold(17.), TEXT);
        let br = Rect::from_center_size(
            pos2(
                picture_rect.center().x,
                picture_rect.min.y.max(if full && show_controls {
                    head.max.y + 16.
                } else {
                    r.min.y
                }) + 32.,
            ),
            g.size() + vec2(24., 10.),
        );
        ui.painter()
            .rect_filled(br, CornerRadius::same(14), Color32::from_black_alpha(190));
        ui.painter().galley(br.center() - g.size() / 2., g, TEXT);
    }
    if !photo && ui.rect_contains_pointer(r) && ui.input(wheel_lines) != 0. {
        st.reveal_mouse_controls();
    }
    if st.controls_hidden() {
        if !ui.input(|i| i.pointer.primary_down()) {
            st.finish_scrub();
        }
        if back_click {
            st.toggle_fullscreen(nav);
        }
        return Some(r);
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

    // Header: file name, which clip of how many, X.
    let xr = Rect::from_min_size(pos2(head.max.x - 44.0, head.min.y), vec2(44.0, 44.0));
    let mut count_x = xr.min.x - 14.0;
    if !photo && st.player.as_ref().is_some_and(|p| p.duration >= 0.1) {
        let trim = Rect::from_min_size(pos2(count_x - 100., head.top()), vec2(100., 44.));
        if button_k(
            ui,
            nav,
            Id::unique("trim"),
            trim,
            None,
            "Trim",
            false,
            true,
            Kind::Button,
        ) {
            edit::begin(st, nav);
            return Some(r);
        }
        if st.pad_connected && !st.vol_open {
            badge(ui, sony, trim, "X");
        }
        count_x = trim.left() - 14.;
    }
    if let Some(i) = idx {
        let t = format!("{} / {}", i + 1, st.media_count());
        let g = ui.painter().layout_no_wrap(t, bold(15.0), TEXT_DIM);
        count_x -= g.size().x;
        ui.painter().galley(
            pos2(count_x, head.center().y - g.size().y / 2.0),
            g,
            TEXT_DIM,
        );
        count_x -= 18.0;
    }
    if let Some(c) = &st.player_clip {
        let title_r = Rect::from_min_max(
            pos2(head.min.x + 4.0, head.min.y),
            pos2(count_x, head.max.y),
        );
        let g = ui
            .painter()
            .layout_no_wrap(c.name.clone(), bold(20.0), TEXT);
        let gw = g.size().x;
        let clip = ui.painter().with_clip_rect(title_r);
        clip.galley(
            pos2(title_r.min.x, head.center().y - g.size().y / 2.0),
            g,
            TEXT,
        );
        // Long names fade out at the edge instead of running under the count.
        if gw > title_r.width() {
            let edge = if full {
                Color32::from_black_alpha(138)
            } else {
                CARD
            };
            let fade = Rect::from_min_max(pos2(title_r.max.x - 24.0, head.min.y), title_r.max);
            let mut mesh = egui::Mesh::default();
            for (x, color) in [(fade.left(), Color32::TRANSPARENT), (fade.right(), edge)] {
                mesh.colored_vertex(pos2(x, fade.top()), color);
                mesh.colored_vertex(pos2(x, fade.bottom()), color);
            }
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(1, 2, 3);
            clip.add(mesh);
        }
    }
    let back_pressed = button_k(
        ui,
        nav,
        Id::unique("pback"),
        xr,
        Some(icon::CLOSE),
        "",
        false,
        true,
        if full {
            Kind::PointerOnly
        } else {
            Kind::Button
        },
    );
    if back_pressed {
        close_screen(st, nav);
        return None;
    }
    if nav.input.back || back_click {
        if st.vol_open {
            st.vol_open = false;
            nav.set_focus(if full { picture } else { Id::unique("pvol") });
        } else if st.player_full {
            st.toggle_fullscreen(nav);
        } else {
            close_screen(st, nav);
            return None;
        }
    }
    let Some(pv) = &st.player else { return Some(r) };
    let (time_now, duration, muted) = (pv.time, pv.duration, pv.muted);

    // Mouse equivalents of the bumpers stay out of the controller focus order.
    let cy = ctrl.center().y;
    let prev_rect = Rect::from_center_size(pos2(ctrl.min.x + 20., cy), vec2(40., 44.));
    let pp = Rect::from_center_size(pos2(ctrl.min.x + 70., cy), vec2(52., 52.));
    let next_rect = prev_rect.translate(vec2(100., 0.));
    for (rect, forward, index) in [(prev_rect, false, previous), (next_rect, true, next)] {
        if clip_button(ui, rect, forward, index.is_some())
            && let Some(i) = index
        {
            st.switch_clip(nav, i);
            return Some(r);
        }
        if st.pad_connected && index.is_some() {
            badge(ui, sony, rect, if forward { "RB" } else { "LB" });
        }
    }
    if photo {
        let texture = pv.tex;
        if button_k(
            ui,
            nav,
            Id::unique("fit"),
            pp,
            Some(icon::FIT),
            "",
            true,
            true,
            Kind::PointerOnly,
        ) {
            st.photo = Default::default();
            ui.ctx().request_repaint();
        }
        let fs = Rect::from_center_size(pos2(ctrl.max.x - 22., cy), vec2(44., 44.));
        if button_k(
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
            Kind::PointerOnly,
        ) {
            st.toggle_fullscreen(nav);
        }
        if st.pad_connected {
            badge(ui, sony, fs, "Y");
        }
        if let Some((_, w, h)) = texture {
            ui.painter().text(
                ctrl.center(),
                Align2::CENTER_CENTER,
                format!("{w} x {h}     {:.0}%", st.photo.zoom * 100.),
                bold(15.),
                TEXT_DIM,
            );
        }
        return Some(r);
    }
    if button_k(
        ui,
        nav,
        Id::unique("pp"),
        pp,
        Some(if playing { icon::PAUSE } else { icon::PLAY }),
        "",
        true,
        true,
        Kind::PointerOnly,
    ) {
        st.click_due = None;
        st.actions.push(Action::TogglePlay);
        if full {
            st.controls_until = None;
            nav.reset(Some(picture));
        }
    }
    let fs = Rect::from_center_size(pos2(ctrl.max.x - 22.0, cy), vec2(44.0, 44.0));
    let vb = fs.translate(vec2(-54.0, 0.0));
    // The time label's width is fixed per clip (the widest it gets), so the timeline doesn't twitch as digits change.
    let time_w = galley_w(
        ui,
        &format!("{0} / {0}", fmt_duration(duration)),
        bold(15.0),
    );
    let bar = Rect::from_min_max(
        pos2(next_rect.max.x + 14.0, cy - 22.0),
        pos2(vb.min.x - time_w - 30.0, cy + 22.0),
    );
    if !st.vol_open {
        st.preview.show(
            ui,
            nav,
            st.player_clip.as_ref(),
            bar,
            bar.top() - 8.,
            duration,
        );
    }
    let sid = Id::unique("scrub");
    let resp = ui.interact(bar, sid, Sense::click_and_drag());
    // Follow every pointer movement visually. Coalesce decoder requests while
    // a seek is in progress and always commit the last position on release.
    let mut shown_t = st.seek_to.map_or(time_now, |x| x.0);
    let down = ui.input(|i| i.pointer.primary_down());
    if duration > 0.
        && (st.scrub.is_some() || (down && resp.is_pointer_button_down_on()) || resp.clicked())
    {
        let target = ui
            .input(|i| i.pointer.hover_pos())
            .map(|pos| ((pos.x - bar.min.x) / bar.width().max(1.)).clamp(0., 1.) as f64 * duration)
            .or_else(|| st.scrub.map(|s| s.target));
        if let Some(t) = target {
            shown_t = t;
            st.skip_feedback = None;
            st.click_due = None;
            let previous = st.scrub;
            let resume = previous.map_or(down && playing, |s| s.resume);
            if previous.is_none() && resume {
                st.actions.push(Action::ScrubPause(true));
            }
            let sent = previous.and_then(|s| s.sent);
            let send = down && !pv.seeking && sent != Some(t);
            st.scrub = Some(Scrub {
                target: t,
                resume,
                sent: if send { Some(t) } else { sent },
            });
            if !down {
                st.finish_scrub();
            } else if send {
                st.actions.push(Action::Seek(t));
                st.seek_to = Some((t, Instant::now()));
            }
            nav.set_focus(picture);
        }
    }
    let track = Rect::from_min_max(
        pos2(bar.min.x, bar.center().y - 3.0),
        pos2(bar.max.x, bar.center().y + 3.0),
    );
    ui.painter()
        .rect_filled(track, CornerRadius::same(3), PANEL_HI);
    let f = if duration > 0.0 {
        (shown_t / duration).clamp(0.0, 1.0) as f32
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
    let knob = if resp.hovered() || resp.dragged() {
        9.0
    } else {
        7.0
    };
    ui.painter().circle_filled(
        pos2(track.min.x + track.width() * f, track.center().y),
        knob,
        Color32::WHITE,
    );
    let time = format!(
        "{} / {}",
        fmt_elapsed(shown_t, duration),
        fmt_duration(duration)
    );
    ui.painter().text(
        pos2(bar.max.x + 16.0, cy),
        Align2::LEFT_CENTER,
        time,
        bold(15.0),
        TEXT,
    );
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
        st.toggle_fullscreen(nav);
    }
    if st.pad_connected {
        badge(ui, sony, fs, "Y");
    }
    // Volume: a button that opens a slider above it, over the picture.
    let vol = if muted {
        0.0
    } else {
        st.settings.player_volume
    };
    let vbid = Id::unique("pvol");
    let vid = Id::unique("pvolbar");
    if button(
        ui,
        nav,
        vbid,
        vb,
        Some(if vol <= 0.0 { icon::MUTE } else { icon::AUDIO }),
        "",
        false,
        true,
    ) || nav.input.menu
    {
        st.vol_open = !st.vol_open;
        nav.set_focus(if st.vol_open {
            vid
        } else if full {
            picture
        } else {
            vbid
        });
    }
    if st.pad_connected {
        badge(ui, sony, vb, "Menu");
    }
    let mut nv = None;
    let wheel_over = |ui: &Ui, rr: Rect| {
        if ui.rect_contains_pointer(rr) {
            ui.input(wheel_lines)
        } else {
            0.0
        }
    };
    let w = wheel_over(ui, r);
    if w != 0.0 {
        st.volume_feedback = Some(Instant::now());
        ui.ctx().request_repaint();
        nv = Some((st.settings.player_volume + w * 0.05).clamp(0.0, 1.0));
    }
    if st.vol_open {
        let pop = Rect::from_min_max(
            pos2(vb.center().x - 26.0, vb.min.y - 10.0 - 176.0),
            pos2(vb.center().x + 26.0, vb.min.y - 10.0),
        );
        ui.painter().rect_filled(
            pop,
            CornerRadius::same(16),
            Color32::from_rgba_premultiplied(22, 23, 26, 245),
        );
        ui.painter().rect_stroke(
            pop,
            CornerRadius::same(16),
            Stroke::new(1.0, Color32::from_white_alpha(20)),
            StrokeKind::Inside,
        );
        ui.painter().text(
            pos2(pop.center().x, pop.min.y + 18.0),
            Align2::CENTER_CENTER,
            format!("{}", (vol * 100.0).round() as i32),
            bold(13.0),
            TEXT,
        );
        let sl = Rect::from_min_max(
            pos2(pop.min.x + 6.0, pop.min.y + 34.0),
            pos2(pop.max.x - 6.0, pop.max.y - 12.0),
        );
        let vresp = ui.interact(sl, vid, Sense::click_and_drag());
        let (vfocus, vact) = nav.item(vid, sl, Kind::AdjustV);
        let vt = Rect::from_center_size(sl.center(), vec2(6.0, sl.height() - 16.0));
        ui.painter()
            .rect_filled(vt, CornerRadius::same(3), PANEL_HI);
        let ky = vt.max.y - vt.height() * vol;
        ui.painter().rect_filled(
            Rect::from_min_max(pos2(vt.min.x, ky), vt.max),
            CornerRadius::same(3),
            TEXT,
        );
        ui.painter().circle_filled(
            pos2(vt.center().x, ky),
            if vresp.hovered() || vresp.dragged() || vfocus {
                8.0
            } else {
                7.0
            },
            Color32::WHITE,
        );
        ring(ui, nav, sl, vfocus, 14.0);
        if let Some(pos) = vresp.interact_pointer_pos() {
            if vresp.dragged() || vresp.clicked() {
                nv = Some(((vt.max.y - pos.y) / vt.height()).clamp(0.0, 1.0));
            }
        }
        if vfocus && nav.adjust != 0 {
            nv = Some((st.settings.player_volume + nav.adjust as f32 * 0.05).clamp(0.0, 1.0));
        }
        if vresp.drag_stopped() {
            // The end of a drag on the slider: remember the volume.
            st.actions.push(Action::ApplySettings);
        }
        if vfocus && st.pad_connected {
            badge(ui, sony, sl, "X");
        }
        if vfocus && nav.input.alt {
            st.actions.push(Action::ToggleMute);
        }
        if vact {
            st.vol_open = false;
            nav.set_focus(if full { picture } else { vbid });
            // The slider was already drawn. Clear it even on a paused frame.
            ui.ctx().request_repaint();
        }
        // Close when focus moves to another control or the mouse clicks elsewhere.
        let away_pad = nav.show_ring() && nav.focus.is_some_and(|f| f != vid && f != vbid) && !vact;
        let away_mouse = ui.input(|i| i.pointer.any_pressed())
            && !ui.rect_contains_pointer(pop)
            && !ui.rect_contains_pointer(vb);
        if st.vol_open && (away_pad || away_mouse) {
            st.vol_open = false;
            ui.ctx().request_repaint();
        }
    }
    if let Some(v) = nv {
        if (v - st.settings.player_volume).abs() > 1e-4 || muted {
            st.settings.player_volume = v;
            st.actions.push(Action::Volume(v));
            if !ui.input(|i| i.pointer.any_down()) {
                st.actions.push(Action::ApplySettings);
            }
        }
    }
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

fn clip_stamp(name: &str) -> String {
    let base = name
        .rsplit_once(" (")
        .filter(|(_, end)| {
            end.strip_suffix(')')
                .is_some_and(|s| s.parse::<u32>().is_ok())
        })
        .map_or(name, |(base, _)| base);
    let mut parts = base.rsplit(' ');
    if let (Some(t), Some(d)) = (parts.next(), parts.next()) {
        if t.len() == 8 && d.len() == 10 && t.matches('-').count() == 2 {
            return format!("{d}  {}", t.replace('-', ":"));
        }
    }
    name.chars().take(24).collect()
}

#[test]
fn displays_collision_suffix_and_external_names_correctly() {
    assert_eq!(
        clip_stamp("Game 2026-01-01 10-12-00 (2)"),
        "2026-01-01  10:12:00"
    );
    assert_eq!(clip_stamp("My video"), "My video");
}

#[test]
fn short_buffer_focus_is_saveable_and_narrow_rows_are_balanced() {
    let mut st = UiState::new(
        Settings::default(),
        Status {
            buffered_secs: 5.0,
            ..Default::default()
        },
    );
    assert_eq!(home_focus(&st), Id::unique(("tile", CHIPS.len())));
    st.status.buffered_secs = 65.;
    st.open_buffered = 65.;
    assert_eq!(home_focus(&st), Id::unique(("tile", 2usize)));
    let layout = bar_layout(Rect::from_min_size(Pos2::ZERO, vec2(1024., 768.)), TILES);
    assert_eq!(layout.per_row, 4);
}

#[test]
fn fade_covers_every_pixel_row_once_at_any_scale() {
    for scale in 0..=90 {
        let ppp = 0.75 + scale as f32 * 0.025;
        for h in [720, 768, 1080, 1200, 1440, 2160] {
            let screen = Rect::from_min_size(Pos2::ZERO, vec2(1920., h as f32) / ppp);
            let bar_top = bar_layout(screen, TILES).bar.min.y;
            let mesh = shade_mesh(screen, bar_top, ppp);
            let rows: Vec<_> = mesh
                .vertices
                .chunks_exact(4)
                .map(|v| (v[0].pos.y * ppp, v[3].pos.y * ppp))
                .collect();
            for r in &rows {
                assert!((r.0 - r.0.round()).abs() < 0.01, "row off the pixel grid");
            }
            for (a, b) in rows.iter().zip(&rows[1..]) {
                assert_eq!(a.1.round(), b.0.round());
                assert_eq!(a.0.round() + 1., a.1.round());
            }
            assert_eq!(rows.last().unwrap().1.round(), h as f32);
        }
    }
}

#[test]
fn cut_text_stays_inside_its_width() {
    let ctx = egui::Context::default();
    super::setup_egui(&ctx);
    let mut output = ctx.run_pass(Default::default(), |ctx| {
        egui::Area::new(Id::unique("fit")).show(ctx, |ui| {
            let path = r"D:\Media\Some long folder\Instant Replay";
            for width in (24..200).step_by(4) {
                for tail in [false, true] {
                    let cut = fit(ui, path, width as f32, font(14.), tail);
                    assert!(galley_w(ui, &cut, font(14.)) <= width as f32);
                    let kept = cut.trim_matches('\u{2026}');
                    assert!(if tail {
                        path.ends_with(kept)
                    } else {
                        path.starts_with(kept)
                    });
                }
            }
            assert_eq!(fit(ui, path, 2000., font(14.), true), path);
        });
    });
    output.textures_delta.clear();
}

#[test]
fn tallest_settings_page_fits_shortest_panel() {
    let c = Rect::from_min_size(Pos2::ZERO, vec2(650., 680. - 56. - 72.));
    let rw = rows(c);
    assert!(9. * rw.stride + rw.h <= c.height());
}

#[test]
fn history_steps_preserve_longer_replays() {
    let values = crate::config::HISTORY_OPTIONS;
    assert_eq!(values.last(), Some(&0));
    assert!(values[..values.len() - 1].windows(2).all(|p| p[0] < p[1]));
    let st = UiState::new(
        Settings {
            history_secs: 30,
            ram_limit_mb: 4096,
            ..Default::default()
        },
        Status::default(),
    );
    assert_eq!(length_estimate(&st), "Up to 30s");
}

#[test]
fn quick_slider_input() {
    use super::nav::{Dir, NavInput};
    let ctx = egui::Context::default();
    super::setup_egui(&ctx);
    let mut st = UiState::new(Settings::default(), Status::default());
    st.screen = Screen::Settings(Tab::Controls);
    let mut nav = Nav::new();
    let id = Id::unique("qslen");
    nav.reset(Some(id));
    let mut frame = |st: &mut UiState, input, events| {
        nav.begin(input);
        let mut output = ctx.run_pass(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1024., 768.))),
                events,
                ..Default::default()
            },
            |c| draw(c, st, &mut nav),
        );
        output.textures_delta.clear();
    };
    frame(&mut st, NavInput::default(), vec![]);
    frame(
        &mut st,
        NavInput {
            activate: true,
            ..Default::default()
        },
        vec![],
    );
    for (repeat, expected) in [(false, 65), (true, 95)] {
        frame(
            &mut st,
            NavInput {
                dir: Some(Dir::Right),
                repeat,
                ..Default::default()
            },
            vec![],
        );
        assert_eq!(st.settings.quick_save_secs, expected);
    }
    let hit = ctx.read_response(id).unwrap().rect;
    for (x, expected) in [(hit.left() + 1., 5), (hit.right() - 1., 1800)] {
        let pos = pos2(x, hit.center().y);
        for pressed in [true, false] {
            frame(
                &mut st,
                NavInput::default(),
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        assert_eq!(st.settings.quick_save_secs, expected);
    }
    st.settings.history_secs = 30;
    frame(&mut st, NavInput::default(), vec![]);
    assert_eq!(st.settings.quick_save_secs, 1800);
    frame(
        &mut st,
        NavInput::default(),
        vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: vec2(0., -1.),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: Default::default(),
        }],
    );
    assert_eq!(st.settings.quick_save_secs, 25);
}

#[test]
fn picture_skips_accumulate_reverse_and_clamp() {
    assert_eq!(skip_target(20., 60., 1, false, 0.), (25., 5.));
    assert_eq!(skip_target(25., 60., 1, true, 5.), (35., 15.));
    assert_eq!(skip_target(35., 60., -1, false, 15.), (30., -5.));
    assert_eq!(skip_target(3., 60., -1, true, 0.), (0., -3.));
    assert_eq!(skip_target(58., 60., 1, true, 0.), (60., 2.));
}

#[test]
fn volume_slider_survives_playback_and_buffer_redraws() {
    use super::nav::{Dir, NavInput};
    let ctx = egui::Context::default();
    super::setup_egui(&ctx);
    let mut st = UiState::new(Settings::default(), Status::default());
    st.screen = Screen::Player;
    st.settings.player_volume = 0.5;
    st.player = Some(PlayerView {
        tex: Some((42, 1920, 1080)),
        time: 10.,
        duration: 60.,
        playing: true,
        muted: false,
        seeking: false,
    });
    let mut nav = Nav::new();
    nav.reset(Some(Id::unique("picture")));
    let frame = |st: &mut UiState, nav: &mut Nav, input| {
        st.actions.clear();
        nav.begin(input);
        let mut output = ctx.run_pass(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280., 720.))),
                ..Default::default()
            },
            |c| draw(c, st, nav),
        );
        output.textures_delta.clear();
    };
    let activate = || NavInput {
        activate: true,
        ..Default::default()
    };
    let direction = |dir| NavInput {
        dir: Some(dir),
        ..Default::default()
    };
    frame(&mut st, &mut nav, NavInput::default());
    frame(&mut st, &mut nav, direction(Dir::Down));
    for playing in [true, false] {
        st.player.as_mut().unwrap().playing = playing;
        assert_eq!(nav.focus, Some(Id::unique("pvol")));
        frame(&mut st, &mut nav, activate());
        assert!(st.vol_open, "opening press also dismissed the slider");
        for second in 5..=7 {
            st.status.buffered_secs = second as f64;
            if playing {
                st.player.as_mut().unwrap().time += 1. / 60.;
            }
            frame(&mut st, &mut nav, NavInput::default());
            assert!(st.vol_open);
            assert_eq!(nav.focus, Some(Id::unique("pvolbar")));
            assert!(st.actions.is_empty());
        }
        let volume = st.settings.player_volume;
        frame(&mut st, &mut nav, direction(Dir::Up));
        assert!(st.settings.player_volume > volume && st.vol_open);
        frame(&mut st, &mut nav, direction(Dir::Down));
        assert!((st.settings.player_volume - volume).abs() < 0.001 && st.vol_open);
        let close = if playing {
            activate()
        } else {
            NavInput {
                back: true,
                ..Default::default()
            }
        };
        frame(&mut st, &mut nav, close);
        assert!(!st.vol_open);
        assert_eq!(st.screen, Screen::Player);
        assert_eq!(nav.focus, Some(Id::unique("pvol")));
    }
    st.toggle_fullscreen(&mut nav);
    frame(
        &mut st,
        &mut nav,
        NavInput {
            menu: true,
            ..Default::default()
        },
    );
    assert!(st.vol_open && !st.controls_hidden());
    frame(&mut st, &mut nav, direction(Dir::Up));
    assert!(st.vol_open && st.settings.player_volume > 0.5);
    frame(&mut st, &mut nav, activate());
    assert!(!st.vol_open && st.player_full);
    assert_eq!(nav.focus, Some(Id::unique("picture")));
}

#[test]
fn trim_drag_coalesces_seeks_and_stops_at_boundaries() {
    use super::nav::{Dir, NavInput};
    let ctx = egui::Context::default();
    super::setup_egui(&ctx);
    let mut st = UiState::new(Settings::default(), Status::default());
    st.screen = Screen::Player;
    st.player = Some(PlayerView {
        tex: None,
        time: 3.,
        duration: 60.,
        playing: false,
        seeking: false,
        muted: false,
    });
    let mut nav = Nav::new();
    edit::begin(&mut st, &mut nav);
    let mut frame = |st: &mut UiState, input: NavInput, events| {
        st.actions.clear();
        nav.begin(input);
        let mut output = ctx.run_pass(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1024., 768.))),
                events,
                ..Default::default()
            },
            |c| draw(c, st, &mut nav),
        );
        output.textures_delta.clear();
    };
    for _ in 0..2 {
        frame(&mut st, Default::default(), vec![]);
    }
    let bar = ctx.read_response(Id::unique("trim-range")).unwrap().rect;
    let press = |pos, pressed| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: Default::default(),
            },
        ]
    };
    st.player.as_mut().unwrap().playing = true;
    frame(&mut st, Default::default(), press(bar.center(), true));
    assert!(matches!(
        st.actions.as_slice(),
        [Action::ScrubPause(true), Action::Seek(30.)]
    ));
    st.player.as_mut().unwrap().playing = false;
    st.player.as_mut().unwrap().seeking = true;
    frame(
        &mut st,
        NavInput {
            activate: true,
            ..Default::default()
        },
        vec![],
    );
    assert!(st.actions.is_empty());
    for x in [20., 60., 100.] {
        frame(
            &mut st,
            Default::default(),
            vec![egui::Event::PointerMoved(bar.center() + vec2(x, 0.))],
        );
        assert!(st.actions.is_empty());
    }
    frame(
        &mut st,
        Default::default(),
        press(bar.right_center(), false),
    );
    assert!(st.actions.is_empty());
    st.player.as_mut().unwrap().seeking = false;
    frame(&mut st, Default::default(), vec![]);
    assert!(matches!(st.actions.as_slice(), [Action::Seek(60.)]));
    for repeat in [false, true] {
        frame(
            &mut st,
            NavInput {
                dir: Some(Dir::Right),
                repeat,
                ..Default::default()
            },
            vec![],
        );
        assert!(st.actions.is_empty());
    }
    frame(
        &mut st,
        NavInput {
            dir: Some(Dir::Left),
            ..Default::default()
        },
        vec![],
    );
    assert!(matches!(st.actions.as_slice(), [Action::Seek(55.)]));
    // Set an out point at 30s and drag beyond it during playback.
    frame(&mut st, Default::default(), press(bar.center(), true));
    frame(&mut st, Default::default(), press(bar.center(), false));
    assert!(st.actions.is_empty());
    frame(
        &mut st,
        NavInput {
            page: 1,
            ..Default::default()
        },
        vec![],
    );
    let after = bar.center() + vec2(100., 0.);
    st.player.as_mut().unwrap().playing = true;
    frame(&mut st, Default::default(), press(after, true));
    assert!(matches!(st.actions.as_slice(),[Action::ScrubPause(true),Action::Seek(t)] if *t>30.));
    st.player.as_mut().unwrap().playing = false;
    frame(&mut st, Default::default(), vec![]);
    assert!(st.actions.is_empty());
    frame(&mut st, Default::default(), press(after, false));
    assert!(matches!(st.actions.as_slice(), [Action::ScrubPause(false)]));
    let p = st.player.as_mut().unwrap();
    p.playing = true;
    p.time = 44.;
    frame(&mut st, Default::default(), vec![]);
    assert!(st.actions.is_empty());
    // Natural EOF and the selection boundary both restart at the in point.
    let activate = || NavInput {
        activate: true,
        ..Default::default()
    };
    st.player.as_mut().unwrap().playing = false;
    st.player.as_mut().unwrap().time = 60.;
    frame(&mut st, activate(), vec![]);
    assert!(matches!(st.actions.as_slice(), [Action::Seek(0.)]));
    st.player.as_mut().unwrap().time = 0.;
    frame(&mut st, Default::default(), vec![]);
    assert!(matches!(st.actions.as_slice(), [Action::ScrubPause(false)]));
    st.player.as_mut().unwrap().time = 12.;
    st.player.as_mut().unwrap().playing = true;
    frame(&mut st, Default::default(), vec![]);
    frame(
        &mut st,
        NavInput {
            page: -1,
            ..Default::default()
        },
        vec![],
    );
    st.player.as_mut().unwrap().playing = false;
    frame(&mut st, activate(), vec![]);
    assert!(matches!(st.actions.as_slice(), [Action::ScrubPause(false)]));
    st.player.as_mut().unwrap().playing = true;
    st.player.as_mut().unwrap().time = 30.018;
    frame(&mut st, Default::default(), vec![]);
    assert!(matches!(
        st.actions.as_slice(),
        [Action::ScrubPause(true), Action::Seek(30.)]
    ));
    st.player.as_mut().unwrap().playing = false;
    frame(&mut st, activate(), vec![]);
    assert!(matches!(st.actions.as_slice(), [Action::Seek(12.)]));
    st.player.as_mut().unwrap().time = 12.;
    frame(&mut st, Default::default(), vec![]);
    st.player.as_mut().unwrap().playing = true;
    // Fast click, with both events in the same pass.
    let mut click = press(bar.center(), true);
    click.extend(press(bar.center(), false));
    frame(&mut st, Default::default(), click);
    assert!(matches!(st.actions.as_slice(), [Action::Seek(30.)]));
    // An intentional skip beyond the selection remains playable. Pause
    // and resume there, then restart from the non-zero in point at EOF.
    let mut click = press(after, true);
    click.extend(press(after, false));
    frame(&mut st, Default::default(), click);
    assert!(matches!(st.actions.as_slice(), [Action::Seek(target)] if *target>30.));
    st.player.as_mut().unwrap().time = 42.;
    frame(&mut st, Default::default(), vec![]);
    frame(&mut st, activate(), vec![]);
    assert!(matches!(st.actions.as_slice(), [Action::ScrubPause(true)]));
    st.player.as_mut().unwrap().playing = false;
    frame(&mut st, activate(), vec![]);
    assert!(matches!(st.actions.as_slice(), [Action::ScrubPause(false)]));
    st.player.as_mut().unwrap().time = 60.;
    frame(&mut st, activate(), vec![]);
    assert!(matches!(st.actions.as_slice(), [Action::Seek(12.)]));
}

#[test]
fn library_editing_and_mouse_playback() {
    use super::nav::{Dir, NavInput};
    let ctx = egui::Context::default();
    super::setup_egui(&ctx);
    let mut st = UiState::new(Settings::default(), Status::default());
    let mut nav = Nav::new();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280., 720.));
    let pass = |st: &mut UiState, nav: &mut Nav, input: NavInput, events| {
        st.actions.clear();
        nav.begin(input);
        let mut output = ctx.run_pass(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |c| draw(c, st, nav),
        );
        output.textures_delta.clear();
    };
    let frame = |s: &mut UiState, n: &mut Nav, i| pass(s, n, i, vec![]);
    st.screen = Screen::Library;
    st.clips.push(Clip {
        path: "test.mp4".into(),
        game: "Game".into(),
        name: "Before".into(),
        secs: 60.,
        bytes: 100,
        modified: std::time::UNIX_EPOCH,
    });
    nav.reset(Some(Id::unique(("clip", 0usize))));
    let back = || NavInput {
        back: true,
        ..Default::default()
    };
    frame(
        &mut st,
        &mut nav,
        NavInput {
            rename: true,
            ..Default::default()
        },
    );
    frame(&mut st, &mut nav, Default::default());
    pass(
        &mut st,
        &mut nav,
        Default::default(),
        vec![egui::Event::Text("After".into())],
    );
    assert_eq!(st.rename.as_ref().unwrap().text, "After");
    frame(&mut st, &mut nav, back());
    assert!(st.rename.is_none() && st.actions.is_empty());
    st.screen = Screen::Player;
    st.player_clip = Some(st.clips[0].clone());
    st.player = Some(PlayerView {
        tex: Some((42, 1920, 1080)),
        time: 10.,
        duration: 60.,
        playing: false,
        muted: false,
        seeking: false,
    });
    let up = || NavInput {
        dir: Some(Dir::Up),
        ..Default::default()
    };
    let activate = || NavInput {
        activate: true,
        ..Default::default()
    };
    nav.reset(Some(Id::unique("picture")));
    frame(&mut st, &mut nav, Default::default());
    frame(&mut st, &mut nav, up());
    assert_eq!(nav.focus, Some(Id::unique("trim")));
    frame(&mut st, &mut nav, activate());
    assert!(st.trimming());
    frame(&mut st, &mut nav, Default::default());
    st.pressure = 0.6;
    frame(&mut st, &mut nav, Default::default());
    assert!(matches!(st.actions.as_slice(), [Action::Seek(at)] if *at > 10. && *at < 10.1));
    st.pressure = 0.;
    let outside = pos2(8., 8.);
    for pressed in [true, false] {
        pass(
            &mut st,
            &mut nav,
            Default::default(),
            vec![
                egui::Event::PointerMoved(outside),
                egui::Event::PointerButton {
                    pos: outside,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ],
        );
    }
    assert!(!st.trimming() && st.screen == Screen::Player);
    assert!(matches!(
        st.actions.as_slice(),
        [Action::ScrubPause(true), Action::Seek(10.)]
    ));
    // Separate the backdrop click from the later double-click gesture.
    let _ = ctx.run_pass(
        egui::RawInput {
            screen_rect: Some(screen),
            predicted_dt: 0.4,
            ..Default::default()
        },
        |_| {},
    );
    let mark = |page| NavInput {
        page,
        ..Default::default()
    };
    frame(
        &mut st,
        &mut nav,
        NavInput {
            trim: true,
            ..Default::default()
        },
    );
    frame(&mut st, &mut nav, Default::default());
    frame(&mut st, &mut nav, mark(-1));
    let replace = || NavInput {
        replace: true,
        ..Default::default()
    };
    frame(&mut st, &mut nav, replace());
    assert!(st.actions.is_empty());
    // A controller disconnect between taps must disarm replacement.
    st.clear_pad_input();
    frame(&mut st, &mut nav, replace());
    assert!(st.actions.is_empty());
    // Frame stepping disarms even a previously confirmed first tap.
    frame(
        &mut st,
        &mut nav,
        NavInput {
            frame_step: 1,
            ..Default::default()
        },
    );
    frame(&mut st, &mut nav, replace());
    assert!(st.actions.is_empty());
    frame(&mut st, &mut nav, replace());
    let [Action::Trim(_, 10., 60., Some((100, _)), tx)] = st.actions.as_slice() else {
        panic!("replacement was not confirmed")
    };
    tx.send(Err("File in use".into())).unwrap();
    frame(&mut st, &mut nav, Default::default());
    assert!(matches!(
        st.actions.as_slice(),
        [Action::Play(_), Action::ScrubPause(true)]
    ));
    st.player.as_mut().unwrap().duration = 0.;
    frame(&mut st, &mut nav, Default::default());
    assert!(st.actions.is_empty());
    st.player.as_mut().unwrap().duration = 60.;
    frame(&mut st, &mut nav, Default::default());
    assert!(matches!(st.actions.as_slice(), [Action::Seek(10.)]));
    frame(&mut st, &mut nav, replace());
    assert!(st.actions.is_empty());
    frame(&mut st, &mut nav, replace());
    let [Action::Trim(_, 10., 60., Some((100, _)), tx)] = st.actions.as_slice() else {
        panic!("lost range on replacement retry")
    };
    tx.send(Ok(())).unwrap();
    frame(&mut st, &mut nav, Default::default());
    assert_eq!(st.screen, Screen::Library);
    st.screen = Screen::Player;
    nav.reset(Some(Id::unique("pvol")));
    frame(&mut st, &mut nav, Default::default());
    let pos = st.right_zone.unwrap().center();
    let click = |s: &mut UiState, n: &mut Nav| {
        for pressed in [true, false] {
            pass(
                s,
                n,
                Default::default(),
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        pressed,
                        button: egui::PointerButton::Primary,
                        modifiers: Default::default(),
                    },
                ],
            );
            assert!(s.actions.is_empty());
        }
    };
    click(&mut st, &mut nav);
    assert!(st.click_due.is_some());
    assert_eq!(nav.focus, Some(Id::unique("picture")));
    click(&mut st, &mut nav);
    assert!(st.player_full && st.click_due.is_none());
    frame(&mut st, &mut nav, Default::default());
    let right = || NavInput {
        dir: Some(Dir::Right),
        ..Default::default()
    };
    frame(&mut st, &mut nav, right());
    assert!(matches!(st.actions.as_slice(), [Action::Seek(15.)]));
    frame(&mut st, &mut nav, up());
    assert!(!st.controls_hidden());
    frame(&mut st, &mut nav, up());
    assert_eq!(nav.focus, Some(Id::unique("trim")));
    st.player.as_mut().unwrap().playing = true;
    frame(&mut st, &mut nav, activate());
    assert!(st.trimming());
    frame(&mut st, &mut nav, back());
    assert!(matches!(
        st.actions.as_slice(),
        [Action::ScrubPause(true), Action::Seek(10.)]
    ));
    st.player.as_mut().unwrap().playing = false;
    for save in [false, true] {
        frame(
            &mut st,
            &mut nav,
            NavInput {
                trim: true,
                ..Default::default()
            },
        );
        frame(&mut st, &mut nav, Default::default());
        assert_eq!(nav.item_count(), 1);
        frame(&mut st, &mut nav, right());
        assert!(matches!(st.actions.as_slice(), [Action::Seek(15.)]));
        frame(&mut st, &mut nav, mark(-1));
        let stick = |dir| NavInput {
            dir: Some(dir),
            stick: true,
            ..Default::default()
        };
        frame(&mut st, &mut nav, stick(Dir::Right));
        assert!(matches!(st.actions.as_slice(), [Action::Seek(25.)]));
        frame(&mut st, &mut nav, mark(1));
        // Scrub past both boundaries. Invalid marks leave the cut intact.
        st.player.as_mut().unwrap().seeking = true;
        frame(&mut st, &mut nav, right());
        assert!(st.actions.is_empty());
        frame(&mut st, &mut nav, mark(-1));
        st.player.as_mut().unwrap().seeking = false;
        frame(&mut st, &mut nav, Default::default());
        assert!(matches!(st.actions.as_slice(), [Action::Seek(30.)]));
        frame(&mut st, &mut nav, mark(-1));
        frame(&mut st, &mut nav, stick(Dir::Left));
        frame(&mut st, &mut nav, stick(Dir::Left));
        assert!(matches!(st.actions.as_slice(), [Action::Seek(10.)]));
        frame(&mut st, &mut nav, mark(1));
        frame(&mut st, &mut nav, activate());
        // Play from the cursor even though it precedes the in point.
        assert!(matches!(st.actions.as_slice(), [Action::ScrubPause(false)]));
        frame(&mut st, &mut nav, Default::default());
        assert!(st.actions.is_empty());
        if save {
            frame(
                &mut st,
                &mut nav,
                NavInput {
                    alt2: true,
                    ..Default::default()
                },
            );
            let [Action::Trim(_, 15., 25., None, tx)] = st.actions.as_slice() else {
                panic!("missing trim")
            };
            tx.send(Err("Full disk".into())).unwrap();
            frame(&mut st, &mut nav, Default::default());
            assert!(st.trim.is_some());
            frame(
                &mut st,
                &mut nav,
                NavInput {
                    alt2: true,
                    ..Default::default()
                },
            );
            let [Action::Trim(_, 15., 25., None, tx)] = st.actions.as_slice() else {
                panic!("selection lost")
            };
            tx.send(Ok(())).unwrap();
            frame(&mut st, &mut nav, Default::default());
            assert!(matches!(st.actions.as_slice(), [Action::StopPlayer]));
        } else {
            frame(&mut st, &mut nav, back());
            assert!(matches!(
                st.actions.as_slice(),
                [Action::ScrubPause(true), Action::Seek(10.)]
            ));
        }
        assert!(st.trim.is_none());
    }
}

#[test]
fn overlay_shortcuts_and_fullscreen() {
    use super::nav::{Dir, NavInput};
    let ctx = egui::Context::default();
    super::setup_egui(&ctx);
    let mut st = UiState::new(Settings::default(), Status::default());
    let mut nav = Nav::new();
    let screen = Rect::from_min_size(Pos2::ZERO, vec2(1280., 720.));
    let pass = |st: &mut UiState, nav: &mut Nav, input: NavInput, events| {
        st.actions.clear();
        nav.begin(input);
        let mut output = ctx.run_pass(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |c| draw(c, st, nav),
        );
        output.textures_delta.clear();
    };
    let frame = |s: &mut UiState, n: &mut Nav, i| pass(s, n, i, vec![]);
    let delete = || NavInput {
        alt: true,
        ..Default::default()
    };
    let x = || NavInput {
        pad_x: true,
        ..delete()
    };
    frame(&mut st, &mut nav, delete());
    assert!(st.actions.is_empty());
    st.settings.mic_device = "test".into();
    st.settings.mic_gain = 0.75;
    for gain in [0., 0.75] {
        nav.set_focus(Id::unique("homemic"));
        frame(
            &mut st,
            &mut nav,
            NavInput {
                activate: true,
                ..Default::default()
            },
        );
        assert_eq!(st.settings.recording_gain(), gain);
        assert_eq!(st.settings.mic_gain, 0.75);
        assert!(matches!(st.actions.as_slice(), [Action::ApplySettings]));
    }
    st.status.recording = true;
    nav.set_focus(Id::unique("camera"));
    frame(
        &mut st,
        &mut nav,
        NavInput {
            activate: true,
            ..Default::default()
        },
    );
    assert!(matches!(st.actions.as_slice(), [Action::Screenshot]));
    let mode_id = Id::unique("capmode");
    nav.set_focus(mode_id);
    for paused in [true, false] {
        frame(&mut st, &mut nav, x());
        assert!(matches!(st.actions.as_slice(), [Action::PauseRecording(p)] if *p==paused));
    }
    assert_eq!(st.settings.mode, CaptureMode::Games);
    frame(
        &mut st,
        &mut nav,
        NavInput {
            activate: true,
            ..Default::default()
        },
    );
    assert!(matches!(st.actions.as_slice(), [Action::ApplySettings]));
    assert_eq!(st.settings.mode, CaptureMode::Everything);
    st.mode_switched = None;
    let pos = ctx.read_response(mode_id).unwrap().rect.center();
    for pressed in [true, false] {
        pass(
            &mut st,
            &mut nav,
            NavInput::default(),
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ],
        );
    }
    assert_eq!(st.settings.mode, CaptureMode::Games);
    assert!(matches!(st.actions.as_slice(), [Action::ApplySettings]));
    st.screen = Screen::Library;
    st.clips = (0..2)
        .map(|i| Clip {
            path: format!("test{i}.mp4").into(),
            name: "Example".into(),
            game: "Example".into(),
            modified: std::time::SystemTime::UNIX_EPOCH,
            bytes: 1000,
            secs: 60.,
        })
        .collect();
    nav.reset(Some(Id::unique(("clip", 0usize))));
    let before = st.view_key();
    frame(&mut st, &mut nav, delete());
    assert_ne!(before, st.view_key());
    assert!(st.actions.is_empty());
    st.pad_rt = true;
    st.suspend_pad();
    assert!(st.pad_suspended && !st.pad_rt && st.delete_armed.is_none());
    st.pad_suspended = false;
    frame(&mut st, &mut nav, x());
    assert!(st.actions.is_empty() && st.delete_armed.is_some());
    frame(&mut st, &mut nav, NavInput::default());
    frame(&mut st, &mut nav, x());
    assert!(matches!(st.actions.as_slice(),[Action::Delete(p)] if p==&st.clips[0].path));
    assert_eq!(before, st.view_key());

    // Saving while browsing keeps the selected file, even when indices shift.
    let mut listing = st.clips.clone();
    let mut photo = listing[0].clone();
    photo.path = "portrait.png".into();
    listing.insert(0, photo);
    st.replace_listing(&mut nav, listing);
    assert_eq!(nav.focus, Some(Id::unique(("clip", 1usize))));
    st.screen = Screen::Player;
    st.switch_clip(&mut nav, 1);
    st.toggle_fullscreen(&mut nav);
    frame(
        &mut st,
        &mut nav,
        NavInput {
            page: -1,
            ..Default::default()
        },
    );
    assert_eq!(st.clip_index(), Some(0));
    st.player = Some(PlayerView {
        tex: Some((42, 600, 2400)),
        time: 0.,
        duration: 0.,
        playing: false,
        muted: false,
        seeking: false,
    });
    st.pressure = 0.4;
    frame(&mut st, &mut nav, NavInput::default());
    assert!(st.photo.zoom > 1. && st.rate == 1.);
    st.pressure = 0.;
    frame(
        &mut st,
        &mut nav,
        NavInput {
            dir: Some(Dir::Down),
            ..Default::default()
        },
    );
    assert!(st.photo.pan.y > 0. && st.photo.pan.x == 0.);
    assert!(st.controls_hidden() && st.actions.is_empty());
    frame(
        &mut st,
        &mut nav,
        NavInput {
            page: 1,
            ..Default::default()
        },
    );
    assert_eq!(st.clip_index(), Some(1));
    assert_eq!(st.photo.zoom, 1.);
    st.return_to_library(&mut nav);
    st.clips.remove(0);

    st.screen = Screen::Player;
    st.player_clip = Some(st.clips[0].clone());
    st.player = Some(PlayerView {
        tex: Some((42, 1920, 1080)),
        time: 10.,
        duration: 60.,
        playing: true,
        muted: false,
        seeking: false,
    });
    st.toggle_fullscreen(&mut nav);
    frame(&mut st, &mut nav, NavInput::default());
    assert_eq!(st.right_zone, Some(screen));
    assert_eq!(nav.item_count(), 1);
    for (page, index, changed) in [(-1, 0, false), (1, 1, true), (1, 1, false), (-1, 0, true)] {
        frame(
            &mut st,
            &mut nav,
            NavInput {
                page,
                ..Default::default()
            },
        );
        assert_eq!(st.player_clip.as_ref().unwrap().path, st.clips[index].path);
        assert_eq!(matches!(st.actions.as_slice(), [Action::Play(_)]), changed);
    }
    st.settings.player_volume = 0.75;
    pass(
        &mut st,
        &mut nav,
        NavInput::default(),
        vec![
            egui::Event::PointerMoved(screen.center()),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: vec2(0., 1.),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Default::default(),
            },
        ],
    );
    assert!(st.volume_feedback.is_some());
    assert!((st.settings.player_volume - 0.8).abs() < 0.001);
    for playing in [true, false] {
        st.player.as_mut().unwrap().playing = playing;
        st.reveal_mouse_controls();
        assert!(
            st.controls_until.unwrap().duration_since(Instant::now())
                <= std::time::Duration::from_secs(1)
        );
        frame(&mut st, &mut nav, NavInput::default());
        let bar = ctx.read_response(Id::unique("scrub")).unwrap().rect;
        let pos = bar.center();
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: Default::default(),
        };
        pass(
            &mut st,
            &mut nav,
            NavInput::default(),
            vec![egui::Event::PointerMoved(pos), press(pos, true)],
        );
        assert!(st.scrub.is_some());
        assert_eq!(
            st.actions
                .iter()
                .any(|a| matches!(a, Action::ScrubPause(true))),
            playing
        );
        st.player.as_mut().unwrap().playing = false;
        st.controls_until = Some(Instant::now() - CONTROLS_TIMEOUT);
        frame(&mut st, &mut nav, NavInput::default());
        assert!(!st.controls_hidden() && st.scrub.is_some());
        st.player.as_mut().unwrap().seeking = true;
        let moved = pos + vec2(bar.width() * 0.25, 0.);
        pass(
            &mut st,
            &mut nav,
            NavInput::default(),
            vec![egui::Event::PointerMoved(moved)],
        );
        assert!((st.scrub.unwrap().target - 45.).abs() < 0.01);
        assert!(st.actions.is_empty());
        st.player.as_mut().unwrap().seeking = false;
        frame(&mut st, &mut nav, NavInput::default());
        assert!(matches!(st.actions.as_slice(), [Action::Seek(t)] if (*t - 45.).abs() < 0.01));
        frame(&mut st, &mut nav, NavInput::default());
        assert!(st.actions.is_empty());
        if playing {
            st.pointer_left();
            pass(
                &mut st,
                &mut nav,
                NavInput::default(),
                vec![egui::Event::PointerGone],
            );
            assert!(st.controls_hidden() && st.scrub.is_some());
            pass(
                &mut st,
                &mut nav,
                NavInput::default(),
                vec![press(pos2(-1., -1.), false), egui::Event::PointerGone],
            );
            assert!(
                matches!(st.actions.as_slice(), [Action::Seek(t),Action::ScrubPause(false)] if (*t-45.).abs()<0.01)
            );
        } else {
            pass(
                &mut st,
                &mut nav,
                NavInput::default(),
                vec![press(moved, false)],
            );
            assert!(matches!(st.actions.as_slice(), [Action::Seek(_)]));
        }
        assert!(st.scrub.is_none());
        st.pointer_left();
    }
    st.player.as_mut().unwrap().playing = true;
    let back = || NavInput {
        back: true,
        ..Default::default()
    };
    frame(&mut st, &mut nav, back());
    assert!(st.player_full && nav.item_count() > 1);
    assert!(st.right_zone.unwrap().height() < screen.height());
    // Real pointer events over the controls must never toggle the picture below.
    for (forward, changed) in [(false, false), (true, true), (true, false), (false, true)] {
        frame(&mut st, &mut nav, NavInput::default());
        let pos = ctx
            .read_response(Id::unique(("change_clip", forward)))
            .unwrap()
            .rect
            .center();
        for pressed in [true, false] {
            pass(
                &mut st,
                &mut nav,
                NavInput::default(),
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        if changed {
            assert!(matches!(st.actions.as_slice(), [Action::Play(_)]));
        } else {
            assert!(st.actions.is_empty());
        }
    }
    frame(&mut st, &mut nav, NavInput::default());
    frame(
        &mut st,
        &mut nav,
        NavInput {
            dir: Some(Dir::Down),
            ..Default::default()
        },
    );
    assert!(st.controls_hidden());
    assert_eq!(nav.focus, Some(Id::unique("picture")));
    for dir in [Dir::Up, Dir::Down] {
        frame(
            &mut st,
            &mut nav,
            NavInput {
                dir: Some(dir),
                ..Default::default()
            },
        );
        assert!(!st.controls_hidden());
        frame(
            &mut st,
            &mut nav,
            NavInput {
                dir: Some(dir),
                repeat: true,
                ..Default::default()
            },
        );
        assert!(!st.controls_hidden());
        frame(
            &mut st,
            &mut nav,
            NavInput {
                activate: true,
                ..Default::default()
            },
        );
        assert!(st.controls_hidden());
        assert!(matches!(st.actions.as_slice(), [Action::TogglePlay]));
    }
    for frame_step in [-1, 1] {
        frame(
            &mut st,
            &mut nav,
            NavInput {
                frame_step,
                ..Default::default()
            },
        );
        assert!(matches!(st.actions.as_slice(),[Action::Step(f)] if *f == (frame_step>0)));
    }
    st.pad_rt = true;
    frame(&mut st, &mut nav, NavInput::default());
    assert_eq!(st.rate, 2.);
    st.pad_rt = false;
    st.pad_lt = true;
    frame(&mut st, &mut nav, NavInput::default());
    assert_eq!(st.rate, 0.5);
    st.pad_lt = false;
    st.vol_open = true;
    st.controls_until = Some(Instant::now() - CONTROLS_TIMEOUT);
    frame(&mut st, &mut nav, NavInput::default());
    assert_eq!(nav.focus, Some(Id::unique("picture")));
    assert_eq!(st.right_zone, Some(screen));
    st.reveal_controls();
    frame(&mut st, &mut nav, back());
    assert!(!st.player_full);
    assert_eq!(st.screen, Screen::Player);
    st.toggle_fullscreen(&mut nav);
    st.reveal_controls();
    frame(&mut st, &mut nav, NavInput::default());
    let pos = ctx
        .read_response(Id::unique("pback"))
        .unwrap()
        .rect
        .center();
    for pressed in [true, false] {
        pass(
            &mut st,
            &mut nav,
            NavInput::default(),
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ],
        );
    }
    assert_eq!(st.screen, Screen::Library);
    assert!(matches!(st.actions.as_slice(), [Action::StopPlayer]));
}

#[test]
fn review_starts_near_end_and_returns_home() {
    use super::nav::NavInput;
    use std::sync::Arc;
    let ctx = egui::Context::default();
    super::setup_egui(&ctx);
    let mut st = UiState::new(Settings::default(), Status::default());
    let mut nav = Nav::new();
    let mut frame = |st: &mut UiState, input: NavInput| {
        st.actions.clear();
        nav.begin(input);
        let mut output = ctx.run_pass(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280., 720.))),
                ..Default::default()
            },
            |ctx| draw(ctx, st, &mut nav),
        );
        output.textures_delta.clear();
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let owner = Arc::new(());
    let weak = Arc::downgrade(&owner);
    st.preparing = Some((rx, owner));
    frame(
        &mut st,
        NavInput {
            back: true,
            ..Default::default()
        },
    );
    let home = ctx.read_response(Id::unique("homepause")).unwrap().rect;
    assert!(weak.upgrade().is_none());
    drop(tx);
    let (tx, rx) = std::sync::mpsc::channel();
    st.preparing = Some((rx, Arc::new(())));
    let path = std::env::temp_dir().join(format!(
        "rbsr-review-test-{}-{}.mp4.rbsr-review",
        std::process::id(),
        crate::util::qpc_now()
    ));
    drop(std::fs::File::create_new(&path).unwrap());
    assert!(
        tx.send(Ok(Arc::new(crate::save::Review(
            Clip {
                path: path.clone(),
                game: "Game".into(),
                name: "Replay".into(),
                bytes: 100,
                modified: std::time::UNIX_EPOCH,
                secs: 300.
            },
            None
        ))))
        .is_ok()
    );
    frame(&mut st, Default::default());
    assert!(matches!(st.actions.as_slice(), [Action::Play(_)]));
    st.player = Some(PlayerView {
        tex: Some((42, 1920, 1080)),
        time: 0.,
        duration: 300.,
        playing: false,
        muted: false,
        seeking: false,
    });
    frame(&mut st, Default::default());
    assert!(st.trimming());
    frame(&mut st, Default::default());
    assert_eq!(
        ctx.read_response(Id::unique("homepause")).unwrap().rect,
        home
    );
    assert!(
        ctx.read_response(Id::unique("trim-range"))
            .unwrap()
            .rect
            .bottom()
            < home.top()
    );
    assert!(matches!(st.actions.as_slice(), [Action::Seek(290.)]));
    // Opened by hand, so it plays as soon as the seek has landed, and only once.
    st.player.as_mut().unwrap().seeking = true;
    frame(&mut st, Default::default());
    assert!(st.actions.is_empty(), "review must wait for its first seek");
    st.player.as_mut().unwrap().seeking = false;
    frame(&mut st, Default::default());
    assert!(matches!(st.actions.as_slice(), [Action::ScrubPause(false)]));
    frame(&mut st, Default::default());
    assert!(st.actions.is_empty());
    frame(
        &mut st,
        NavInput {
            page: -1,
            ..Default::default()
        },
    );
    frame(
        &mut st,
        NavInput {
            replace: true,
            ..Default::default()
        },
    );
    assert!(st.actions.is_empty());
    frame(
        &mut st,
        NavInput {
            alt2: true,
            ..Default::default()
        },
    );
    let [Action::SaveReview(_, 290., 300., done)] = st.actions.as_slice() else {
        panic!("expected save replay")
    };
    done.send(Ok(())).unwrap();
    frame(&mut st, Default::default());
    assert_eq!(st.screen, Screen::Main);
    assert!(!path.exists());
}

/// Runs a Review from "Preparing replay" until it settles. Returns whether it asked to play.
#[cfg(test)]
fn review_plays(st: &mut UiState, secs: f64) -> bool {
    use std::sync::Arc;
    let ctx = egui::Context::default();
    super::setup_egui(&ctx);
    let mut nav = Nav::new();
    let path = std::env::temp_dir().join(format!("rbsr-missing-{}", crate::util::qpc_now()));
    let (tx, rx) = std::sync::mpsc::channel();
    st.preparing = Some((rx, Arc::new(())));
    let clip = Clip {
        path,
        game: "Game".into(),
        name: "Replay".into(),
        bytes: 100,
        modified: std::time::UNIX_EPOCH,
        secs,
    };
    assert!(
        tx.send(Ok(Arc::new(crate::save::Review(clip, None))))
            .is_ok()
    );
    let mut plays = false;
    for i in 0..6 {
        st.actions.clear();
        nav.begin(Default::default());
        let mut output = ctx.run_pass(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280., 720.))),
                ..Default::default()
            },
            |ctx| draw(ctx, st, &mut nav),
        );
        output.textures_delta.clear();
        plays |= st
            .actions
            .iter()
            .any(|a| matches!(a, Action::ScrubPause(false) | Action::TogglePlay));
        if i == 0 {
            st.player = Some(PlayerView {
                tex: Some((42, 1920, 1080)),
                time: 0.,
                duration: secs,
                playing: false,
                muted: false,
                seeking: false,
            });
        }
    }
    assert!(st.trimming());
    plays
}

#[test]
fn review_plays_unless_it_opened_with_the_overlay() {
    let auto = || {
        let mut st = UiState::new(
            Settings {
                review_on_open: true,
                ..Settings::default()
            },
            Status {
                buffered_secs: 60.,
                ..Status::default()
            },
        );
        assert!(st.take_auto_review());
        st
    };
    for secs in [5., 300.] {
        // "Review on open" off, opened by hand.
        let mut st = UiState::new(Settings::default(), Status::default());
        assert!(review_plays(&mut st, secs));
        // "Review on open" brought it up with the overlay.
        assert!(!review_plays(&mut auto(), secs));
        // The same overlay, Review closed and opened again from the bar.
        let mut st = auto();
        let ctx = egui::Context::default();
        super::setup_egui(&ctx);
        let mut nav = Nav::new();
        nav.reset(Some(Id::unique("review")));
        for activate in [false, true] {
            st.actions.clear();
            nav.begin(super::nav::NavInput {
                activate,
                ..Default::default()
            });
            let mut output = ctx.run_pass(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1280., 720.))),
                    ..Default::default()
                },
                |ctx| draw(ctx, &mut st, &mut nav),
            );
            output.textures_delta.clear();
        }
        assert!(matches!(st.actions.as_slice(), [Action::Review]));
        assert!(review_plays(&mut st, secs));
    }
}

#[test]
fn controller_layout_follows_device_unless_overridden() {
    let mut st = UiState::new(Settings::default(), Status::default());
    assert!(!st.sony());
    st.pad_sony = true;
    assert!(st.sony());
    st.settings.pad_style = PadStyle::Xbox;
    assert!(!st.sony());
    st.pad_sony = false;
    st.settings.pad_style = PadStyle::PlayStation;
    assert!(st.sony());
    assert_eq!(PadQuickSave::ShareY.label(st.sony()), "Share + Triangle");
    st.settings.pad_style = PadStyle::Auto;
    assert!(!st.sony());
}

#[test]
fn cold_review_uses_first_live_buffer_once_and_respects_navigation() {
    let cold = || {
        UiState::new(
            Settings {
                review_on_open: true,
                ..Settings::default()
            },
            Status::default(),
        )
    };
    let mut st = cold();
    assert!(!st.take_auto_review());
    st.status.buffered_secs = 0.9;
    assert!(!st.take_auto_review());
    st.status.buffered_secs = 1.1;
    assert!(st.review_ready());
    assert!(st.take_auto_review());
    assert_eq!(st.review_cutoff(10, 20), 20);
    assert!(!st.take_auto_review());
    for screen in [Screen::Library, Screen::Settings(Tab::Video)] {
        let mut st = cold();
        let mut nav = Nav::new();
        bar_open(&mut st, &mut nav, screen);
        close_screen(&mut st, &mut nav);
        st.status.buffered_secs = 2.;
        assert!(!st.take_auto_review());
        assert!(st.review_ready());
    }
    let mut warm = UiState::new(
        Settings {
            review_on_open: true,
            ..Settings::default()
        },
        Status {
            buffered_secs: 8.,
            ..Status::default()
        },
    );
    assert!(warm.take_auto_review());
    assert_eq!(warm.review_cutoff(10, 20), 10);
    assert!(!warm.take_auto_review());
    let mut manual = UiState::new(Settings::default(), Status::default());
    manual.status.buffered_secs = 3.;
    assert!(manual.review_ready());
    assert!(!manual.take_auto_review());
}
