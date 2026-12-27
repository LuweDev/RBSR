//! Controller and keyboard focus navigation for the overlay.

use egui::{Id, Rect};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dir {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Button,
    PointerOnly,
    /// Left/right change its value instead of moving focus.
    Adjust,
    /// Up/down change its value (a vertical slider).
    AdjustV,
    /// A setting: left/right move focus past it until A selects it for editing; then left/right change it, and
    /// A, B or up/down finish. (Left/right changing a setting outright made Resolution easy to change by accident.)
    Edit,
}

#[derive(Default)]
pub struct NavInput {
    pub trim: bool,
    pub replace: bool,
    pub rename: bool,
    pub dir: Option<Dir>,
    pub stick: bool,
    pub activate: bool,
    pub back: bool,
    pub frame_step: i32,
    pub page: i32, // LB/RB, PgUp/PgDn
    pub alt: bool, // X / Delete
    /// The controller's X itself (Delete must never pause recording).
    pub pad_x: bool,
    pub alt2: bool, // Y
    pub menu: bool, // Menu / Start
    /// `dir` is an auto-repeat of a held direction, not a fresh press.
    pub repeat: bool,
}

pub struct Nav {
    pub focus: Option<Id>,
    items: Vec<(Id, Rect, Kind)>,
    prev: Vec<(Id, Rect, Kind)>,
    pub input: NavInput,
    /// Left/right on an Adjust widget this frame: -1 / +1.
    pub adjust: i32,
    /// A controller or keyboard was used last (show the focus ring).
    pub keyboard_mode: bool,
    pub default_focus: Option<Id>,
    pub deferred: Option<Dir>,
    stale: bool,
    pub prev_focus: Option<Id>,
    /// Set by `reset`, read (and cleared) by the overlay: the screen changed during the frame, so it draws the new
    /// one straight away instead of presenting a half-drawn frame and waiting for the next input or tick.
    reset_pending: bool,
    /// Auto-repeats are ignored until a fresh press: a direction held while a screen opens or closes doesn't run on
    /// into the new screen.
    block_repeat: bool,
    /// The item that had focus when the held direction was first pressed. Only that item is changed by the
    /// repeat (holding left/right on a slider); a repeat that has moved focus onto a value row stops there rather
    /// than changing the value.
    press_focus: Option<Id>,
    /// Left/right wrap around the ends of a row (the home bar), on a fresh press only: a held direction stops at
    /// the end.
    pub wrap_h: bool,
    /// The `Kind::Edit` item being edited.
    pub editing: Option<Id>,
    /// The focus is a stand-in (the default item wasn't laid out yet, e.g. the player's controls before the clip
    /// has loaded): it moves to the default once that appears, unless a direction was pressed meanwhile.
    fallback: bool,
    /// `set_focus` named an item that isn't laid out yet (it appears next frame, like the volume popup's
    /// slider): keep the focus on it through the next `begin` instead of treating it as gone.
    keep_focus: bool,
}

impl Nav {
    pub fn new() -> Nav {
        Nav {
            focus: None,
            items: Vec::new(),
            prev: Vec::new(),
            input: NavInput::default(),
            adjust: 0,
            keyboard_mode: true,
            default_focus: None,
            deferred: None,
            stale: false,
            prev_focus: None,
            reset_pending: false,
            block_repeat: false,
            press_focus: None,
            wrap_h: false,
            editing: None,
            fallback: false,
            keep_focus: false,
        }
    }

    /// Call before drawing a frame with this frame's input.
    pub fn begin(&mut self, mut input: NavInput) {
        // Swapped rather than taken, so neither list is reallocated every frame.
        std::mem::swap(&mut self.prev, &mut self.items);
        self.items.clear();
        if self.stale {
            // The screen changed mid-frame: what was registered after the change is the old screen.
            self.prev.clear();
            self.stale = false;
        }
        self.adjust = 0;
        if input.dir.is_some() || input.activate || input.back || input.page != 0 {
            self.keyboard_mode = true;
        }
        // Focus lost (widget gone): fall back to the default.
        if let Some(f) = self.focus {
            if !self.prev.is_empty()
                && !self.prev.iter().any(|i| i.0 == f)
                && !std::mem::take(&mut self.keep_focus)
            {
                self.focus = None;
            }
        }
        self.keep_focus = false;
        if self.focus.is_none() {
            let d = self
                .default_focus
                .filter(|d| self.prev.is_empty() || self.prev.iter().any(|i| i.0 == *d));
            self.fallback = d.is_none();
            self.focus = d.or_else(|| self.prev.first().map(|i| i.0));
        } else if self.fallback {
            if let Some(d) = self
                .default_focus
                .filter(|d| self.prev.iter().any(|i| i.0 == *d))
            {
                self.focus = Some(d);
                self.fallback = false;
            }
        }
        if input.dir.is_some() || input.activate {
            self.fallback = false;
        }
        self.prev_focus = self.focus;
        if self.editing.is_some() && self.editing != self.focus {
            self.editing = None;
        }
        let focused_kind = self
            .focus
            .and_then(|f| self.prev.iter().find(|i| i.0 == f))
            .map(|i| i.2);
        if focused_kind == Some(Kind::Edit) {
            if input.activate {
                // A selects the setting for editing, or finishes editing it.
                self.editing = if self.editing.is_some() {
                    None
                } else {
                    self.focus
                };
                input.activate = false;
            } else if input.back && self.editing.is_some() {
                self.editing = None;
                input.back = false;
            }
        }
        let repeat = input.repeat && input.dir.is_some();
        let mut dir = input.dir;
        if dir.is_some() {
            if repeat {
                if self.block_repeat {
                    dir = None;
                    // Screens that read the direction themselves (tabs, the player) don't see it either.
                    input.dir = None;
                }
            } else {
                self.block_repeat = false;
                self.press_focus = self.focus;
            }
        }
        // A fresh press that arrived before the screen had a layout (moves focus only, never changes a value).
        let mut deferred = false;
        if dir.is_none() {
            if let Some(d) = self.deferred.take() {
                dir = Some(d);
                deferred = true;
            }
        }
        if dir.is_some() && self.prev.is_empty() {
            // New screen, no layout yet: apply a fresh press next frame; a repeat is dropped.
            if !repeat {
                self.deferred = dir;
            }
            dir = None;
        }
        if let Some(d) = dir {
            let cur = self
                .focus
                .and_then(|f| self.prev.iter().find(|i| i.0 == f).copied());
            match cur {
                Some((id, _, kind))
                    if (matches!(d, Dir::Left | Dir::Right)
                        && (kind == Kind::Adjust
                            || (kind == Kind::Edit && self.editing == Some(id))))
                        || (kind == Kind::AdjustV && matches!(d, Dir::Up | Dir::Down)) =>
                {
                    // Only the item the press started on changes, and only for a real press on this screen.
                    if !deferred && (!repeat || self.press_focus == Some(id)) {
                        self.adjust = if matches!(d, Dir::Left | Dir::Down) {
                            -1
                        } else {
                            1
                        };
                    }
                }
                Some((_, r, _)) => {
                    // Up/down off a setting being edited finishes editing it.
                    self.editing = None;
                    if let Some(n) = self.nearest(r, d) {
                        self.focus = Some(n);
                    } else if self.wrap_h && !repeat {
                        if let Some(n) = self.wrap(r, d) {
                            self.focus = Some(n);
                        }
                    }
                }
                None => self.focus = self.prev.first().map(|i| i.0),
            }
        }
        self.input = input;
    }

    fn nearest(&self, from: Rect, d: Dir) -> Option<Id> {
        let c = from.center();
        let mut best: Option<(f32, Id)> = None;
        for &(id, r, _) in &self.prev {
            if r == from {
                continue;
            }
            let o = r.center();
            let (along, across, ok) = match d {
                Dir::Up => (c.y - o.y, (o.x - c.x).abs(), r.max.y <= from.min.y + 2.0),
                Dir::Down => (o.y - c.y, (o.x - c.x).abs(), r.min.y >= from.max.y - 2.0),
                Dir::Left => (c.x - o.x, (o.y - c.y).abs(), r.max.x <= from.min.x + 2.0),
                Dir::Right => (o.x - c.x, (o.y - c.y).abs(), r.min.x >= from.max.x - 2.0),
            };
            if !ok || along <= 0.0 {
                continue;
            }
            // Overlapping on the cross axis counts as aligned.
            let overlap = match d {
                Dir::Up | Dir::Down => r.min.x < from.max.x && r.max.x > from.min.x,
                _ => r.min.y < from.max.y && r.max.y > from.min.y,
            };
            // On a bar of rows, left/right stay in the row (the end wraps instead of jumping to another row).
            if self.wrap_h && matches!(d, Dir::Left | Dir::Right) && !overlap {
                continue;
            }
            let score = along + if overlap { 0.0 } else { across * 2.0 + 40.0 };
            if best.map(|b| score < b.0).unwrap_or(true) {
                best = Some((score, id));
            }
        }
        best.map(|b| b.1)
    }

    /// The far end of `from`'s row: where left from the first item and right from the last one go.
    fn wrap(&self, from: Rect, d: Dir) -> Option<Id> {
        let row = self
            .prev
            .iter()
            .filter(|(_, r, _)| *r != from && r.min.y < from.max.y && r.max.y > from.min.y);
        let x = |r: &Rect| r.center().x;
        match d {
            Dir::Left => row
                .filter(|(_, r, _)| x(r) > x(&from))
                .max_by(|a, b| x(&a.1).total_cmp(&x(&b.1))),
            Dir::Right => row
                .filter(|(_, r, _)| x(r) < x(&from))
                .min_by(|a, b| x(&a.1).total_cmp(&x(&b.1))),
            _ => None,
        }
        .map(|i| i.0)
    }

    /// Registers a focusable widget. Returns (focused, activated by A/Enter).
    pub fn item(&mut self, id: Id, rect: Rect, kind: Kind) -> (bool, bool) {
        if kind == Kind::PointerOnly {
            return (false, false);
        }
        self.items.push((id, rect, kind));
        let f = self.focus == Some(id);
        // An activated widget can move focus to another widget later in this
        // pass. The new focus must wait for a separate press.
        (f, f && std::mem::take(&mut self.input.activate))
    }

    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    pub fn item_at(&self, i: usize) -> Option<Id> {
        self.items.get(i).map(|x| x.0)
    }

    pub fn set_focus(&mut self, id: Id) {
        self.fallback = false;
        self.keep_focus = !self.items.iter().any(|i| i.0 == id);
        self.focus = Some(id);
    }

    pub fn reset(&mut self, default: Option<Id>) {
        self.focus = default;
        self.default_focus = default;
        self.prev.clear();
        self.items.clear();
        self.stale = true;
        self.reset_pending = true;
        self.block_repeat = true;
        self.deferred = None;
        self.press_focus = None;
        self.editing = None;
        self.fallback = false;
    }

    pub fn is_editing(&self, id: Id) -> bool {
        self.editing == Some(id) && self.keyboard_mode
    }

    /// The kind of the focused item (as laid out last frame).
    pub fn focus_kind(&self) -> Option<Kind> {
        let f = self.focus?;
        self.prev.iter().find(|i| i.0 == f).map(|i| i.2)
    }

    /// True once after `reset` (the screen changed): the overlay draws the new screen in the same frame.
    pub fn take_reset(&mut self) -> bool {
        std::mem::take(&mut self.reset_pending)
    }

    pub fn show_ring(&self) -> bool {
        self.keyboard_mode
    }

    pub fn mouse_used(&mut self) {
        self.keyboard_mode = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn held_direction_does_not_change_a_new_slider() {
        let mut nav = Nav::new();
        let slider = Id::unique("slider");
        nav.reset(Some(slider));
        let next = |repeat| NavInput {
            dir: Some(Dir::Right),
            repeat,
            ..Default::default()
        };
        nav.begin(next(true));
        nav.item(slider, Rect::ZERO, Kind::Adjust);
        nav.begin(next(true));
        assert_eq!(nav.adjust, 0);
        nav.item(slider, Rect::ZERO, Kind::Adjust);
        nav.begin(next(false));
        assert_eq!(nav.adjust, 1);
    }
    #[test]
    fn back_finishes_edit_without_closing_panel() {
        let mut nav = Nav::new();
        let row = Id::unique("setting");
        nav.reset(Some(row));
        nav.begin(Default::default());
        nav.item(row, Rect::ZERO, Kind::Edit);
        nav.begin(NavInput {
            activate: true,
            ..Default::default()
        });
        assert!(nav.is_editing(row));
        nav.item(row, Rect::ZERO, Kind::Edit);
        nav.begin(NavInput {
            back: true,
            ..Default::default()
        });
        assert!(!nav.input.back && !nav.is_editing(row));
    }
}
