use super::*;

pub(super) struct Trim {
    start: f64,
    end: f64,
    duration: f64,
    original: f64,
    pending: Option<f64>,
    last_scrub: Option<f64>,
    shown: Option<f64>,
    resume_pending: bool,
    stop_at_end: bool,
    pub(super) full: bool,
    frames: std::cell::OnceCell<Option<Vec<f64>>>,
    last_pressure: Option<Instant>,
    replace_until: Option<Instant>,
    replacing: bool,
    saving: Option<std::sync::mpsc::Receiver<Result<(), String>>>,
    error: Option<String>,
}

pub(super) fn begin(st: &mut UiState, nav: &mut Nav) {
    let Some(p) = st
        .player
        .as_ref()
        .filter(|p| p.duration.is_finite() && p.duration >= 0.1)
    else {
        return;
    };
    let trim = Trim {
        start: 0.,
        end: p.duration,
        duration: p.duration,
        original: p.time,
        pending: None,
        last_scrub: None,
        shown: Some(p.time),
        resume_pending: false,
        stop_at_end: true,
        full: st.player_full,
        frames: Default::default(),
        last_pressure: None,
        replace_until: None,
        replacing: false,
        saving: None,
        error: None,
    };
    st.stop_speed();
    st.pad_lt = false;
    st.pad_rt = false;
    st.trim = Some(trim);
    st.vol_open = false;
    st.actions.push(Action::ScrubPause(true));
    nav.reset(Some(Id::unique("trim-range")));
}

pub(super) fn precise(t: f64) -> String {
    let ms = (t * 1000.).round() as u64;
    format!("{}.{:03}", fmt_duration((ms / 1000) as f64), ms % 1000)
}

fn step_frame(times: &[f64], time: f64, steps: i32, duration: f64) -> f64 {
    // At the exclusive end, one backward step lands on the last frame.
    let count = times.partition_point(|&t| t < duration);
    if count == 0 {
        return time;
    }
    let current = if time >= duration {
        count
    } else {
        times[..count]
            .partition_point(|&t| t <= time + 0.00001)
            .saturating_sub(1)
    };
    let next = current.saturating_add_signed(steps as isize);
    if next >= count { time } else { times[next] }
}

fn scrub_rate(axis: f64, duration: f64) -> f64 {
    let max = (duration / 12.).clamp(2., 120.);
    let depth = ((axis.abs() - 0.1) / 0.9).clamp(0., 1.);
    axis.signum() * (0.25 * depth + (max - 0.25) * depth.powi(3))
}

fn stamp(t: f64) -> String {
    let tenths = (t * 10.).round() as u64;
    format!("{}.{:01}", fmt_duration((tenths / 10) as f64), tenths % 10)
}

impl Trim {
    pub(super) fn start_review(&mut self, play: bool) {
        // Playback starts once the seek below has landed.
        self.resume_pending = play;
        // Short reviews are already on their first frame.
        if self.duration > 10. {
            self.pending = Some(self.duration - 10.);
        }
    }

    pub(super) fn reset_input(&mut self) {
        self.replace_until = None;
        self.last_pressure = None;
    }

    // Keep the requested position authoritative while paused. The decoder
    // may still be seeking or display a sample that spans this position.
    fn cursor(&self, clock: f64) -> f64 {
        self.pending
            .or(self.shown)
            .unwrap_or(clock)
            .clamp(0., self.duration)
    }
}

fn timeline(ui: &mut Ui, nav: &Nav, t: &mut Trim, bar: Rect, id: Id, base: f64) -> Option<f64> {
    let resp = ui.interact(bar.expand2(vec2(24., 12.)), id, Sense::click_and_drag());
    let mut seek = None;
    if let Some(pos) = resp.interact_pointer_pos()
        && pos != pos2(-1., -1.)
        && (resp.is_pointer_button_down_on() || resp.drag_stopped() || resp.clicked())
    {
        let target = ((pos.x - bar.left()) / bar.width()).clamp(0., 1.) as f64 * t.duration;
        if t.last_scrub != Some(target) {
            seek = Some(target);
            t.last_scrub = Some(target);
        }
    }
    if !ui.input(|i| i.pointer.primary_down()) {
        t.last_scrub = None;
    }
    if seek.is_some() || t.last_scrub.is_some() {
        return seek;
    }
    if nav.adjust != 0 {
        return Some(skip_target(base, t.duration, nav.adjust, nav.input.stick, 0.).0);
    }
    if resp.hovered() {
        let delta = ui.input(wheel_lines) as f64 * 0.1;
        if delta != 0. {
            return Some((base + delta).clamp(0., t.duration));
        }
    }
    None
}

fn paint_timeline(ui: &Ui, t: &Trim, bar: Rect, time: f64) {
    let paint = ui.painter();
    let x = |time: f64| bar.left() + bar.width() * (time / t.duration) as f32;
    let y = bar.center().y;
    let a = x(t.start);
    let b = x(t.end);
    let accent = Color32::from_rgb(115, 211, 255);
    paint.rect_filled(bar, CornerRadius::same(4), PANEL);
    let selected = Rect::from_min_max(pos2(a, bar.top()), pos2(b, bar.bottom()));
    paint.rect_filled(selected, CornerRadius::ZERO, Color32::from_rgb(48, 85, 110));
    paint.rect_stroke(
        selected,
        CornerRadius::ZERO,
        Stroke::new(1.5, accent),
        StrokeKind::Inside,
    );
    // Keep major ticks on real time boundaries. Don't crowd the last
    // label when a clip ends just beyond a tick.
    let spacing = t.duration / (bar.width() as f64 / 96.).clamp(4., 16.);
    let step = [
        0.1, 0.2, 0.5, 1., 2., 5., 10., 15., 30., 60., 120., 300., 600., 900., 1800., 3600., 7200.,
    ]
    .into_iter()
    .find(|&n| n >= spacing)
    // Whole multiples beyond that, so a file with a nonsense length can't ask for millions of ticks.
    .unwrap_or_else(|| (spacing / 14400.).ceil() * 14400.);
    let label = |at: f64| {
        if step < 1. {
            stamp(at)
        } else {
            fmt_duration(at)
        }
    };
    for i in 0..(5. * t.duration / step).ceil() as usize {
        let at = step * i as f64 / 5.;
        let cx = x(at);
        let major = i % 5 == 0;
        paint.vline(
            cx,
            y - 4.0..=y + if major { 5. } else { 0. },
            Stroke::new(1., Color32::from_white_alpha(if major { 112 } else { 54 })),
        );
        if major && bar.right() - cx > 88. {
            paint.text(
                pos2(cx, bar.top() - 10.),
                if i == 0 {
                    Align2::LEFT_BOTTOM
                } else {
                    Align2::CENTER_BOTTOM
                },
                label(at),
                font(13.),
                TEXT_DIM,
            );
        }
    }
    paint.text(
        pos2(bar.right(), bar.top() - 10.),
        Align2::RIGHT_BOTTOM,
        label(t.duration),
        font(13.),
        TEXT_DIM,
    );
    for (cx, sign) in [(a, 1.), (b, -1.)] {
        paint.vline(cx, y - 16.0..=y + 16., Stroke::new(3., accent));
        for dy in [-16., 16.] {
            paint.line_segment(
                [pos2(cx, y + dy), pos2(cx + sign * 9., y + dy)],
                Stroke::new(3., accent),
            );
        }
    }
    let cx = x(time);
    paint.vline(cx, y - 17.0..=y + 17., Stroke::new(4., INK));
    paint.vline(cx, y - 17.0..=y + 17., Stroke::new(2., TEXT));
    paint.circle_filled(pos2(cx, y - 17.), 3.5, TEXT);
}

pub(super) fn trim(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, screen: Rect) {
    let Some(p) = &st.player else { return };
    let sony = st.sony();
    let t = st.trim.as_mut().unwrap();
    let room = if st.review.is_some() {
        screen
    } else {
        screen.shrink(24.)
    };
    let width = room.width().min(1440.);
    let r = if t.full {
        ui.painter().rect_filled(screen, CornerRadius::ZERO, CARD);
        screen
    } else {
        let height = room.height().min(width * 9. / 16. + 240.);
        let rect = if st.review.is_some() {
            panel_rect(room, width, height)
        } else {
            ui.painter()
                .rect_filled(screen, CornerRadius::ZERO, Color32::from_black_alpha(155));
            Rect::from_center_size(screen.center(), vec2(width, height))
        };
        card(ui, rect);
        rect
    };
    let outside = !t.full
        && ui
            .interact(screen, Id::unique("trim-backdrop"), Sense::click())
            .clicked()
        && ui.input(|i| {
            i.pointer
                .interact_pos()
                .is_some_and(|p| screen.contains(p) && !r.contains(p))
        });

    let id = Id::unique("trim-range");
    let at = |x, y, w, h| Rect::from_center_size(pos2(x, y), vec2(w, h));
    let left = r.left() + 28.;
    let right = r.right() - 28.;
    let mid = r.center().x;
    let top = r.top() + 34.;
    let bottom = r.bottom() - if st.pad_connected { 56. } else { 42. };
    let y = bottom - 62.;
    let panel = Rect::from_min_max(pos2(r.left(), y - 52.), r.max);
    let bar = Rect::from_min_max(pos2(left + 22., y - 13.), pos2(right - 22., y + 13.));
    let view = Rect::from_min_max(pos2(r.left(), top + 32.), pos2(r.right(), panel.top()));
    let paint = ui.painter();
    paint.rect_filled(view, CornerRadius::ZERO, Color32::BLACK);
    if let Some((id, w, h)) = p.tex {
        let size = vec2(w.max(1) as f32, h.max(1) as f32);
        let img = Rect::from_center_size(
            view.center(),
            size * (view.width() / size.x).min(view.height() / size.y),
        );
        paint.image(
            egui::TextureId::User(id),
            img,
            Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
            Color32::WHITE,
        );
    }

    if let Some(rx) = &t.saving {
        match rx.try_recv() {
            Ok(Ok(())) => {
                close_screen(st, nav);
                return;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            }
            result => {
                t.error = Some(match result {
                    Ok(Err(e)) => e,
                    _ => "Could not start save. Try again.".into(),
                });
                t.saving = None;
                if t.replacing {
                    t.replacing = false;
                    if let Some(c) = &st.player_clip {
                        st.actions.push(Action::Play(c.path.clone()));
                        st.actions.push(Action::ScrubPause(true));
                        t.pending = Some(t.cursor(p.time));
                        t.last_scrub = None;
                        t.last_pressure = None;
                        return;
                    }
                }
            }
        }
    }
    if button_k(
        ui,
        nav,
        id.with("full"),
        at(right - 76., top, 44., 44.),
        Some(if t.full {
            icon::WINDOWED
        } else {
            icon::FULLSCREEN
        }),
        "",
        false,
        true,
        Kind::PointerOnly,
    ) || nav.input.menu
    {
        t.replace_until = None;
        t.full = !t.full;
        nav.reset(Some(id));
        return;
    }
    if st.pad_connected {
        badge(ui, sony, at(right - 76., top, 44., 44.), "Menu");
    }
    if button_k(
        ui,
        nav,
        Id::unique("trim-close"),
        at(right - 22., top, 44., 44.),
        Some(icon::CLOSE),
        "",
        false,
        true,
        Kind::PointerOnly,
    ) || nav.input.back
        || outside
    {
        if t.replacing || st.review.is_some() {
            close_screen(st, nav);
            return;
        }
        st.pressure = 0.;
        st.actions.push(Action::ScrubPause(true));
        st.actions.push(Action::Seek(t.original));
        st.pad_lt = false;
        st.pad_rt = false;
        st.trim = None;
        nav.reset(Some(Id::unique("picture")));
        return;
    }
    let (_, play) = nav.item(id, bar, Kind::Adjust);
    let busy = t.saving.is_some();
    let base = t.cursor(p.time);
    let mut seek = if busy {
        None
    } else {
        timeline(ui, nav, t, bar, id, base)
    };
    // Ordinary timeline navigation preserves playback. Frame stepping,
    // analogue precision scrubbing and setting a marker still pause.
    let timeline_seek = seek.is_some();
    if !timeline_seek && t.last_scrub.is_none() && base >= t.duration {
        t.resume_pending = false;
    }
    if !busy && seek.is_none() && t.last_scrub.is_none() && nav.input.frame_step != 0 {
        if let Some(c) = &st.player_clip {
            let times = t.frames.get_or_init(|| {
                let lead = crate::player::edit_lead_in(&c.path).unwrap_or(0.);
                crate::player::frame_times(&c.path, lead)
            });
            if let Some(times) = times {
                seek = Some(step_frame(times, base, nav.input.frame_step, t.duration));
            } else {
                t.error = Some("Frame timing unavailable".into());
            }
        }
    }
    if !busy
        && seek.is_none()
        && t.last_scrub.is_none()
        && nav.input.page == 0
        && st.pressure.abs() > 0.1
    {
        let now = Instant::now();
        let dt = t
            .last_pressure
            .replace(now)
            .map_or(1. / 60., |last| (now - last).as_secs_f64().min(0.08));
        let target = (base + dt * scrub_rate(st.pressure, t.duration)).clamp(0., t.duration);
        if target != base || p.playing || t.resume_pending {
            seek = Some(target);
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(16));
        }
    } else {
        t.last_pressure = None;
    }
    // Held input at a boundary must not keep the decoder seeking.
    if seek == Some(base) && !p.playing && !t.resume_pending {
        seek = None;
    }
    let caption = |ui: &Ui, cx, text: &str| {
        ui.painter().text(
            pos2(cx, bottom + 34.),
            Align2::CENTER_CENTER,
            text,
            font(13.),
            TEXT_DIM,
        );
    };
    let start_x = mid - 143.;
    let end_x = mid + 19.;
    let cursor = seek.unwrap_or(base);
    let mut marked = false;
    for (end, cx, label, time, valid) in [
        (false, start_x, "Start", t.start, cursor + 0.1 <= t.end),
        (true, end_x, "End", t.end, cursor >= t.start + 0.1),
    ] {
        let click = button_k(
            ui,
            nav,
            id.with(label),
            at(cx, bottom, 154., 40.),
            None,
            &format!("{label}  {}", precise(time)),
            false,
            !busy && valid,
            Kind::PointerOnly,
        );
        if st.pad_connected {
            badge(
                ui,
                sony,
                at(cx, bottom, 154., 40.),
                if end { "RB" } else { "LB" },
            );
        }
        if !marked
            && !busy
            && valid
            && (click || nav.input.page.signum() == if end { 1 } else { -1 })
        {
            if end {
                t.end = cursor;
            } else {
                t.start = cursor;
            }
            marked = true;
            t.error = None;
            t.replace_until = None;
            ui.ctx().request_repaint();
        }
    }
    if marked && (p.playing || t.resume_pending) {
        seek = Some(cursor);
    }
    let toggle = button_k(
        ui,
        nav,
        id.with("play"),
        at(left + 23., bottom, 46., 46.),
        Some(if p.playing { icon::PAUSE } else { icon::PLAY }),
        "",
        false,
        !busy,
        Kind::PointerOnly,
    ) || ui
        .interact(view, id.with("preview"), Sense::click())
        .clicked()
        || play;
    // An input arriving during an active drag must not restart playback
    // under the pointer. Honour a simultaneous seek before previewing.
    if !busy && toggle && t.last_scrub.is_none() && seek.is_none() {
        if p.playing || t.resume_pending {
            t.resume_pending = false;
            st.actions.push(Action::ScrubPause(true));
        } else {
            // Replay only at an endpoint. A paused position beyond the
            // selection is a valid starting point in its own right.
            if (base - t.end).abs() < 0.0005 || base >= t.duration - 0.0005 {
                t.pending = Some(t.start);
            } else {
                t.stop_at_end = base < t.end;
            }
            t.resume_pending = true;
        }
    } else if let Some(target) = seek {
        // A completed click or skip can seek the running player directly.
        // During a drag pause once, then resume after release and decoder catch-up.
        let preserve = timeline_seek && !marked;
        let pause = p.playing && (!preserve || t.last_scrub.is_some());
        if pause {
            st.actions.push(Action::ScrubPause(true));
        }
        t.resume_pending = preserve
            && (target < t.duration || t.last_scrub.is_some())
            && (pause || t.resume_pending);
        t.pending = Some(target);
        t.error = None;
        ui.ctx().request_repaint();
    } else if !busy
        && !p.seeking
        && t.pending.is_none()
        && !t.resume_pending
        && t.last_scrub.is_none()
    {
        let limit = if t.stop_at_end { t.end } else { t.duration };
        if p.time >= limit
            && (p.playing
                || (t.stop_at_end
                    && t.shown.is_none()
                    && t.end < t.duration
                    && p.time >= t.duration))
        {
            st.actions.push(Action::ScrubPause(true));
            t.pending = Some(limit);
        }
    }
    // Never queue a chain of obsolete seeks behind the decoder. Resume only
    // when the final requested position has been accepted.
    if !p.seeking && !busy && p.duration > 0. {
        if let Some(target) = t.pending.take() {
            // Seeking over the out point deliberately bypasses it. Re-arm
            // when the cursor moves back inside or before the selection.
            t.stop_at_end = target <= t.end;
            st.actions.push(Action::Seek(target));
            t.shown = Some(target);
        } else {
            if p.playing {
                t.shown = None;
            }
            if t.resume_pending && t.last_scrub.is_none() {
                st.actions.push(Action::ScrubPause(false));
                t.resume_pending = false;
            }
        }
    }
    let time = t.cursor(p.time);
    paint_timeline(ui, t, bar, time);
    if !busy {
        st.preview.show(
            ui,
            nav,
            st.player_clip.as_ref(),
            bar.expand2(vec2(0., 10.)),
            panel.top() - 8.,
            t.duration,
        );
    }
    ui.painter().text(
        pos2(left, top),
        Align2::LEFT_CENTER,
        format!(
            "{}    ·    {}",
            if st.review.is_some() {
                "Review"
            } else {
                "Trim"
            },
            stamp(t.end - t.start)
        ),
        bold(21.),
        TEXT,
    );
    let cursor = left + 148.;
    ui.painter().text(
        pos2(cursor, bottom),
        Align2::CENTER_CENTER,
        precise(time),
        bold(18.),
        TEXT,
    );
    if st.pad_connected {
        caption(
            ui,
            cursor,
            if sony {
                "L2 / R2   Scrub"
            } else {
                "LT / RT   Scrub"
            },
        );
    }
    if let Some(err) = &t.error {
        ui.painter().text(
            pos2(mid, top),
            Align2::CENTER_CENTER,
            fit_text(ui, err, r.width() - 460., font(15.)),
            font(15.),
            REC,
        );
    }
    let changed = st.review.is_some() || t.start > 0.0005 || t.end < t.duration - 0.0005;
    let now = Instant::now();
    let editing = seek.is_some()
        || marked
        || nav.input.page != 0
        || nav.input.dir.is_some()
        || t.last_scrub.is_some()
        || st.pressure.abs() > 0.1
        || nav.input.frame_step != 0
        || toggle;
    if editing || t.replace_until.is_some_and(|until| until <= now) {
        t.replace_until = None;
    }
    let replace_x = right - 244.;
    let copy_x = right - 69.;
    if busy {
        ui.painter().text(
            pos2(if t.replacing { replace_x } else { copy_x }, bottom),
            Align2::CENTER_CENTER,
            if t.replacing {
                "Replacing..."
            } else {
                "Saving..."
            },
            bold(16.),
            TEXT,
        );
        return;
    }
    let armed = t.replace_until.is_some();
    let replace = st.review.is_none()
        && (button_k(
            ui,
            nav,
            id.with("replace"),
            at(replace_x, bottom, 192., 40.),
            None,
            if armed {
                "Confirm replace"
            } else {
                "Replace original"
            },
            false,
            changed && !editing,
            Kind::PointerOnly,
        ) || nav.input.replace);
    let copy = button_k(
        ui,
        nav,
        id.with("save"),
        at(copy_x, bottom, 138., 40.),
        None,
        if st.review.is_some() {
            "Save replay"
        } else {
            "Save copy"
        },
        true,
        changed,
        Kind::PointerOnly,
    ) || nav.input.alt2;
    if armed {
        ui.painter().rect_stroke(
            at(replace_x, bottom, 192., 40.),
            CornerRadius::same(20),
            Stroke::new(1.5, REC),
            StrokeKind::Inside,
        );
    }
    if st.pad_connected {
        if st.review.is_none() {
            badge(ui, sony, at(replace_x, bottom, 192., 40.), "X");
        }
        badge(ui, sony, at(copy_x, bottom, 138., 40.), "Y");
    }
    let replace = replace && !editing;
    if changed && replace && !copy && !armed {
        t.replace_until = Some(now + std::time::Duration::from_secs(3));
        ui.ctx().request_repaint();
    } else if changed
        && (copy || replace)
        && let Some(c) = &st.player_clip
    {
        let (tx, rx) = std::sync::mpsc::channel();
        t.replacing = replace && !copy;
        let original = t.replacing.then_some((c.bytes, c.modified));
        t.replace_until = None;
        t.saving = Some(rx);
        t.resume_pending = false;
        t.shown = Some(t.cursor(p.time));
        t.pending = None;
        t.error = None;
        if p.playing {
            st.actions.push(Action::ScrubPause(true));
        }
        st.actions.push(if let Some(file) = &st.review {
            Action::SaveReview(file.clone(), t.start, t.end, tx)
        } else {
            Action::Trim(c.path.clone(), t.start, t.end, original, tx)
        });
        ui.ctx().request_repaint();
    }
    if let Some(until) = t.replace_until {
        ui.ctx()
            .request_repaint_after(until.saturating_duration_since(now));
    }
}

pub(in crate::overlay) struct Rename {
    pub path: PathBuf,
    pub text: String,
    pub error: Option<String>,
    pub initial: bool,
}

pub(super) fn rename(ui: &mut Ui, st: &mut UiState, nav: &mut Nav, screen: Rect) {
    let r = Rect::from_center_size(screen.center(), vec2(540., 214.));
    ui.painter()
        .rect_filled(screen, CornerRadius::ZERO, Color32::from_black_alpha(185));
    card(ui, r);
    let inner = r.shrink(24.);
    let edit = st.rename.as_mut().unwrap();
    ui.painter().text(
        inner.min + vec2(0., 22.),
        Align2::LEFT_CENTER,
        "Rename",
        bold(24.),
        TEXT,
    );
    let cancel = Rect::from_min_size(pos2(inner.right() - 44., inner.top()), vec2(44., 44.));
    if button_k(
        ui,
        nav,
        Id::unique("rename-close"),
        cancel,
        Some(icon::CLOSE),
        "",
        false,
        true,
        Kind::PointerOnly,
    ) || nav.input.back
    {
        st.rename = None;
        nav.reset(nav.focus);
        return;
    }
    let field = Rect::from_min_size(inner.min + vec2(0., 54.), vec2(inner.width(), 40.));
    let response = ui.put(
        field,
        egui::TextEdit::singleline(&mut edit.text)
            .id(Id::unique("rename-field"))
            .font(font(18.))
            .text_color(TEXT)
            // Centres the line in the box (the box is taller than the text, which otherwise sits at its top).
            .margin(egui::Margin::symmetric(7, 8))
            .char_limit(180),
    );
    response.request_focus();
    if edit.initial {
        if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), response.id) {
            use egui::text::{CCursor, CCursorRange};
            state.cursor.set_char_range(Some(CCursorRange::two(
                CCursor::new(0),
                CCursor::new(edit.text.chars().count()),
            )));
            state.store(ui.ctx(), response.id);
        }
        edit.initial = false;
        ui.ctx().request_repaint();
    }
    if response.changed() {
        edit.error = None;
    }
    let btn = Rect::from_min_size(inner.max - vec2(112., 44.), vec2(112., 44.));
    if let Some(msg) = &edit.error {
        ui.painter().text(
            pos2(inner.left(), btn.center().y),
            Align2::LEFT_CENTER,
            msg,
            font(14.),
            REC,
        );
    }
    if button_k(
        ui,
        nav,
        Id::unique("rename-save"),
        btn,
        None,
        "Rename",
        true,
        true,
        Kind::PointerOnly,
    ) || nav.input.activate
    {
        st.actions.push(Action::Rename(
            edit.path.clone(),
            edit.text.trim().to_owned(),
        ));
    }
}

#[test]
fn trim_cursor_uses_frame_times_and_pressure() {
    let times = [0., 0.02, 0.05, 0.45, 0.52];
    assert_eq!(step_frame(&times, 0.2, 1, 0.5), 0.45);
    assert_eq!(step_frame(&times, 0.45, -1, 0.5), 0.05);
    assert_eq!(step_frame(&times, 0.45, 1, 0.5), 0.45);
    assert_eq!(step_frame(&times, 0.5, -1, 0.5), 0.45);
    assert_eq!(scrub_rate(0.08, 60.), 0.);
    assert_eq!(scrub_rate(-1., 60.), -5.);
    assert!(scrub_rate(0.25, 60.) > 0. && scrub_rate(0.25, 60.) < scrub_rate(0.6, 60.));
}
