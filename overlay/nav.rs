//! Controller and keyboard focus navigation for the overlay.

use egui::{Id, Pos2, Rect};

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
    /// Left/right change its value instead of moving focus.
    Adjust,
}

#[derive(Default)]
pub struct NavInput {
    pub dir: Option<Dir>,
    pub activate: bool,
    pub back: bool,
    pub page: i32, // LB/RB, PgUp/PgDn
    pub alt: bool, // X / Delete
    pub alt2: bool, // Y
    pub menu: bool, // Menu / Start
    pub trigger: f32, // RT - LT, -1..1 (held)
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
}

impl Nav {
    pub fn new() -> Nav {
        Nav { focus: None, items: Vec::new(), prev: Vec::new(), input: NavInput::default(), adjust: 0, keyboard_mode: true, default_focus: None, deferred: None, stale: false, prev_focus: None }
    }

    /// Call before drawing a frame with this frame's input.
    pub fn begin(&mut self, input: NavInput) {
        self.prev = std::mem::take(&mut self.items);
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
            if !self.prev.is_empty() && !self.prev.iter().any(|i| i.0 == f) {
                self.focus = None;
            }
        }
        if self.focus.is_none() {
            self.focus = self.default_focus.filter(|d| self.prev.is_empty() || self.prev.iter().any(|i| i.0 == *d)).or_else(|| self.prev.first().map(|i| i.0));
        }
        self.prev_focus = self.focus;
        let mut dir = input.dir.or(self.deferred.take());
        if dir.is_some() && self.prev.is_empty() {
            // New screen, no layout yet: apply the direction next frame.
            self.deferred = dir.take();
        }
        if let Some(d) = dir {
            let cur = self.focus.and_then(|f| self.prev.iter().find(|i| i.0 == f).copied());
            match cur {
                Some((_, _, Kind::Adjust)) if matches!(d, Dir::Left | Dir::Right) => {
                    self.adjust = if d == Dir::Left { -1 } else { 1 };
                }
                Some((_, r, _)) => {
                    if let Some(n) = self.nearest(r, d) {
                        self.focus = Some(n);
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
            let score = along + if overlap { 0.0 } else { across * 2.0 + 40.0 };
            if best.map(|b| score < b.0).unwrap_or(true) {
                best = Some((score, id));
            }
        }
        best.map(|b| b.1)
    }

    /// Registers a focusable widget. Returns (focused, activated by A/Enter).
    pub fn item(&mut self, id: Id, rect: Rect, kind: Kind) -> (bool, bool) {
        self.items.push((id, rect, kind));
        let f = self.focus == Some(id);
        (f, f && self.input.activate)
    }

    pub fn item_count(&self) -> usize {
        self.items.len()
    }

    pub fn item_at(&self, i: usize) -> Option<Id> {
        self.items.get(i).map(|x| x.0)
    }

    pub fn is_focused(&self, id: Id) -> bool {
        self.focus == Some(id)
    }

    pub fn set_focus(&mut self, id: Id) {
        self.focus = Some(id);
    }

    pub fn reset(&mut self, default: Option<Id>) {
        self.focus = default;
        self.default_focus = default;
        self.prev.clear();
        self.items.clear();
        self.stale = true;
    }

    pub fn show_ring(&self) -> bool {
        self.keyboard_mode
    }

    pub fn mouse_used(&mut self) {
        self.keyboard_mode = false;
    }

    #[allow(dead_code)]
    pub fn center_of(&self, id: Id) -> Option<Pos2> {
        self.prev.iter().find(|i| i.0 == id).map(|i| i.1.center())
    }
}
