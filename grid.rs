//! Library layout and virtual scrolling. Only register the visible rows and
//! one neighbour on each side so directional focus can cross a viewport edge.
use super::super::nav::Dir;
use super::*;
use std::ops::Range;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Filter {
    All,
    Videos,
    Images,
    Stars,
}

impl Filter {
    pub(super) fn id(self) -> Id {
        Id::unique(("lib-filter", self as u8))
    }
}

pub(super) fn filters(ui: &mut Ui, nav: &mut Nav, st: &mut UiState, inner: Rect) {
    let mut x = inner.left() + 112.;
    for (filter, label, width) in [
        (Filter::All, "All", 60.),
        (Filter::Videos, "Videos", 88.),
        (Filter::Images, "Images", 90.),
        (Filter::Stars, "", 42.),
    ] {
        let rect = Rect::from_min_size(pos2(x, inner.top() + 3.), vec2(width, 38.));
        if button(
            ui,
            nav,
            filter.id(),
            rect,
            (filter == Filter::Stars).then_some("\u{E735}"),
            label,
            filter == st.filter,
            true,
        ) && st.filter != filter
        {
            st.filter = filter;
            st.reindex();
            st.scroll = 0.;
            st.grid = Default::default();
            st.delete_armed = None;
            nav.reset(Some(filter.id()));
            ui.ctx().request_repaint();
        }
        x += width + 8.;
    }
}

fn is_filter(id: Option<Id>) -> bool {
    [Filter::All, Filter::Videos, Filter::Images, Filter::Stars]
        .iter()
        .any(|f| Some(f.id()) == id)
}

pub(super) fn media_icon(ui: &Ui, at: Pos2, c: &Clip) {
    let (glyph, color) = if crate::library::is_image(&c.path) {
        (icon::LIBRARY, Color32::from_rgb(103, 182, 255))
    } else {
        (icon::VIDEO, Color32::from_rgb(255, 97, 106))
    };
    ui.painter()
        .text(at, Align2::CENTER_CENTER, glyph, icons(17.), color);
}

#[derive(Default)]
pub(super) struct Viewport {
    pub reveal: Option<usize>,
    range: Range<usize>,
    anchor: Option<usize>,
    dirty: bool,
    drag_offset: Option<f32>,
}

pub(super) struct Layout {
    pub cols: usize,
    pub gap: f32,
    pub cw: f32,
    pub ch: f32,
    pub th: f32,
}

impl Layout {
    fn new(size: u8, area: Rect) -> Self {
        if size == 0 {
            return Self {
                cols: 1,
                gap: 6.,
                cw: area.width(),
                ch: 44.,
                th: 0.,
            };
        }
        let cols = 6 - size as usize;
        let gap = if size == 1 { 12. } else { 18. };
        let cw = (area.width() - gap * (cols - 1) as f32) / cols as f32;
        let th = (cw * 9. / 16.).min((area.height() - 58.).max(60.));
        Self {
            cols,
            gap,
            cw,
            th,
            ch: th + 58.,
        }
    }
    fn stride(&self) -> f32 {
        self.ch + self.gap
    }
    fn top(&self, i: usize) -> f32 {
        (i / self.cols) as f32 * self.stride()
    }
    fn visible(&self, area: Rect, scroll: f32, n: usize) -> Range<usize> {
        let start = (scroll / self.stride()).floor() as usize;
        let end = ((scroll + area.height()) / self.stride()).ceil() as usize;
        (start.saturating_sub(1) * self.cols).min(n)..((end + 1) * self.cols).min(n)
    }
}

fn clip_id(i: usize) -> Id {
    Id::unique(("clip", i))
}

pub(super) fn size_slider(ui: &mut Ui, nav: &mut Nav, st: &mut UiState, folder: Rect, left: f32) {
    let id = Id::unique("library-size");
    let width = (folder.left() - left - 444.).clamp(152., 296.);
    let r = Rect::from_min_size(folder.min - vec2(width + 22., 0.), vec2(width, 44.));
    let (focused, _) = nav.item(id, r, Kind::Edit);
    let hit = Rect::from_min_max(r.min, pos2(slider_track(r).right() + 12., r.bottom()));
    let response = ui.interact(hit, id, Sense::drag());
    let old = st.settings.library_size;
    let track = slider_track(r);
    let next;
    if let Some(pos) = response.interact_pointer_pos()
        && pos != pos2(-1., -1.)
        && (response.is_pointer_button_down_on() || response.clicked() || response.drag_stopped())
    {
        next = (((pos.x - track.left()) / track.width()).clamp(0., 1.) * 4.).round() as u8;
    } else {
        let d = if nav.input.page != 0 {
            nav.input.page.signum()
        } else if focused && nav.adjust != 0 {
            nav.adjust
        } else if response.hovered() {
            ui.input(wheel_lines).clamp(-1., 1.).round() as i32
        } else {
            0
        };
        next = (old as i32 + d).clamp(0, 4) as u8;
    }
    if old != next {
        st.grid.dirty = true;
        st.settings.library_size = next;
        st.delete_armed = None;
    }
    if st.grid.dirty && !ui.input(|i| i.pointer.primary_down()) {
        st.grid.dirty = false;
        st.change();
    }
    paint_slider(
        ui,
        r,
        next as f32 / 4.,
        ["List", "Small", "Medium", "Large", "Extra large"][next as usize].into(),
    );
    ring_edit(ui, nav, id, r, focused, 22.);
    if st.pad_connected {
        badge(ui, st.sony(), r, "LB/RB");
    }
}

pub(super) fn viewport(
    ui: &mut Ui,
    nav: &mut Nav,
    st: &mut UiState,
    area: Rect,
    old_size: u8,
    old_area: Rect,
) -> (Layout, Range<usize>, f32) {
    let n = st.media_count();
    let layout = Layout::new(st.settings.library_size, area);
    let old = Layout::new(old_size, old_area);
    let state = &mut st.grid;
    let limit = (layout.top(n - 1) + layout.ch - area.height()).max(0.);
    let reveal = state.reveal.is_some();
    let mut selected = state.reveal.take().map(|i| i.min(n - 1)).or_else(|| {
        state
            .range
            .clone()
            .find(|&i| nav.focus == Some(clip_id(i)) && i < n)
    });
    let previous = state
        .range
        .clone()
        .find(|&i| nav.prev_focus == Some(clip_id(i)) && i < n);
    let slider = Id::unique("library-size");
    if nav.input.dir == Some(Dir::Down)
        && (nav.prev_focus == Some(slider) || is_filter(nav.prev_focus))
    {
        let anchor = state.anchor.unwrap_or(0).min(n - 1);
        selected = Some(anchor);
        nav.set_focus(clip_id(anchor));
    } else if nav.input.dir == Some(Dir::Up) && previous.is_some_and(|i| i < layout.cols) {
        selected = None;
        nav.set_focus(st.filter.id());
    } else if let Some(i) = previous
        && matches!(nav.input.dir, Some(Dir::Up | Dir::Down))
    {
        let j = if nav.input.dir == Some(Dir::Up) {
            i.saturating_sub(layout.cols)
        } else if i / layout.cols == (n - 1) / layout.cols {
            i
        } else {
            (i + layout.cols).min(n - 1)
        };
        nav.set_focus(clip_id(j));
        selected = Some(j);
    } else if let Some(i) = previous
        && matches!(nav.input.dir, Some(Dir::Left | Dir::Right))
    {
        // Do not jump diagonally into the header at the end of a row.
        let j = if nav.input.dir == Some(Dir::Left) {
            i.saturating_sub(1)
        } else {
            (i + 1).min(n - 1)
        };
        let next = if j / layout.cols == i / layout.cols {
            j
        } else {
            i
        };
        nav.set_focus(clip_id(next));
        selected = Some(next);
    }
    if old_size != st.settings.library_size {
        let first = (st.scroll / old.stride()).floor() as usize * old.cols;
        let anchor = selected.or(state.anchor).unwrap_or(first).min(n - 1);
        let offset = (old.top(anchor) - st.scroll).clamp(0., (area.height() - layout.ch).max(0.));
        st.scroll = layout.top(anchor) - offset;
        state.anchor = Some(anchor);
    }
    let wheel = resp_scroll(ui, area);
    let rail = Rect::from_center_size(
        pos2(area.right() + 14., area.center().y),
        vec2(16., area.height()),
    );
    let response = ui.interact(rail, Id::unique("library-scroll"), Sense::drag());
    let h = area.height();
    let thumb = (h * h / (h + limit)).max(30.).min(h);
    let travel = h - thumb;
    let direct = wheel != 0.
        || response.is_pointer_button_down_on()
        || response.clicked()
        || response.drag_stopped();
    if direct {
        st.delete_armed = None;
        if let Some(p) = response
            .interact_pointer_pos()
            .filter(|p| *p != pos2(-1., -1.))
            && limit > 0.
            && travel > 0.
        {
            let origin = ui.input(|i| i.pointer.press_origin()).unwrap_or(p);
            let offset = state.drag_offset.get_or_insert_with(|| {
                let d = origin.y - area.top() - travel * st.scroll / limit;
                if (0.0..=thumb).contains(&d) {
                    d
                } else {
                    thumb / 2.
                }
            });
            st.scroll = (p.y - area.top() - *offset) / travel * limit;
        } else {
            st.scroll -= wheel;
        }
        st.scroll = st.scroll.clamp(0., limit);
        let first = ((st.scroll / layout.stride()).ceil() as usize * layout.cols).min(n - 1);
        nav.set_focus(clip_id(first));
        nav.mouse_used();
        state.anchor = Some(first);
    } else if let Some(i) = selected
        && (reveal || nav.show_ring() || old_size != st.settings.library_size)
    {
        let top = layout.top(i);
        st.scroll = st.scroll.min(top).max(top + layout.ch - h);
        state.anchor = Some(i);
    }
    if !ui.input(|i| i.pointer.primary_down()) {
        state.drag_offset = None;
    }
    st.scroll = st.scroll.clamp(0., limit);
    if limit > 0. {
        let hot = response.hovered() || response.dragged();
        ui.painter().rect_filled(
            Rect::from_center_size(
                pos2(
                    rail.center().x,
                    area.top() + thumb / 2. + travel * st.scroll / limit,
                ),
                vec2(if hot { 9. } else { 5. }, thumb),
            ),
            CornerRadius::same(4),
            if hot { TEXT } else { TEXT_DIM },
        );
    }
    state.range = layout.visible(area, st.scroll, n);
    (layout, state.range.clone(), wheel)
}

pub(super) fn row(ui: &Ui, r: Rect, clip: Option<&Clip>) {
    let label = |x: f32, width: f32, text: &str, primary: bool| {
        let f = if primary { bold(15.) } else { font(14.) };
        ui.painter().text(
            pos2(x, r.center().y),
            Align2::LEFT_CENTER,
            fit_text(ui, text, width, f.clone()),
            f,
            if primary { TEXT } else { TEXT_DIM },
        );
    };
    let folder = r.left() + r.width() * 0.43;
    let length = r.right() - 310.;
    let size = r.right() - 204.;
    let name = r.left() + 84.;
    if let Some(c) = clip {
        let photo = crate::library::is_image(&c.path);
        media_icon(ui, pos2(r.left() + 60., r.center().y), c);
        label(name, folder - name - 20., &c.name, true);
        label(folder, length - folder - 12., &c.game, false);
        let d = if photo {
            "PNG".into()
        } else if c.secs > 0. {
            fmt_duration(c.secs)
        } else {
            "--:--".into()
        };
        label(length, 98., &d, false);
        label(size, 105., &fmt_bytes(c.bytes), false);
    } else {
        for (x, text) in [
            (name, "Name"),
            (folder, "Folder"),
            (length, "Length"),
            (size, "Size"),
        ] {
            label(x, 100., text, false);
        }
    }
}

#[test]
fn large_library_reflows_and_scrolls_with_bounded_work() {
    use super::super::nav::NavInput;
    let ctx = egui::Context::default();
    super::super::setup_egui(&ctx);
    let mut nav = Nav::new();
    let mut st = UiState::new(Settings::default(), Status::default());
    st.screen = Screen::Library;
    st.clips = (0..50_003)
        .map(|i| Clip {
            path: format!("file{i}.mp4").into(),
            name: format!("Clip {i}"),
            game: "Test".into(),
            modified: std::time::UNIX_EPOCH,
            bytes: 1024,
            secs: 5.,
        })
        .collect();
    let last = st.clips.len() - 1;
    let frame = |st: &mut UiState, nav: &mut Nav, input: NavInput, events| {
        nav.begin(input);
        st.actions.clear();
        let mut output = ctx.run_pass(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1024., 768.))),
                events,
                ..Default::default()
            },
            |c| draw(c, st, nav),
        );
        output.textures_delta.clear();
        assert!(nav.item_count() < 45 && st.want_thumbs.len() < 45);
        if st.settings.library_size == 0 {
            assert!(st.want_thumbs.is_empty());
        }
    };
    nav.reset(Some(clip_id(0)));
    frame(&mut st, &mut nav, NavInput::default(), vec![]);
    frame(&mut st, &mut nav, NavInput::default(), vec![]);
    let rail = ctx
        .read_response(Id::unique("library-scroll"))
        .unwrap()
        .rect;
    for (pos, pressed) in [
        (rail.center_top() + vec2(0., 6.), true),
        (rail.center_bottom() - vec2(0., 1.), false),
    ] {
        frame(
            &mut st,
            &mut nav,
            NavInput::default(),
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
    }
    assert!(st.grid.range.contains(&last));
    nav.set_focus(clip_id(last));
    for size in [1, 0, 1, 2, 3, 4, 3, 2, 1, 0] {
        let page = (size as i32 - st.settings.library_size as i32).signum();
        frame(
            &mut st,
            &mut nav,
            NavInput {
                page,
                ..Default::default()
            },
            vec![],
        );
        assert_eq!(st.settings.library_size, size);
        assert!(st.grid.range.contains(&last));
        assert_eq!(nav.focus, Some(clip_id(last)));
        assert!(matches!(st.actions.as_slice(), [Action::ApplySettings]));
    }
    for i in 1..=35 {
        frame(
            &mut st,
            &mut nav,
            NavInput {
                dir: Some(Dir::Up),
                repeat: i > 1,
                ..Default::default()
            },
            vec![],
        );
        assert_eq!(nav.focus, Some(clip_id(last - i)));
    }
    frame(
        &mut st,
        &mut nav,
        NavInput {
            activate: true,
            ..Default::default()
        },
        vec![],
    );
    assert!(matches!(st.actions.as_slice(),[Action::Play(path)] if path==&st.clips[last-35].path));
    st.player_clip = Some(st.clips[21_987].clone());
    st.return_to_library(&mut nav);
    frame(&mut st, &mut nav, Default::default(), vec![]);
    assert!(st.grid.range.contains(&21_987));
    let before = st.scroll;
    let pos = ctx.read_response(clip_id(21_987)).unwrap().rect.center();
    frame(
        &mut st,
        &mut nav,
        Default::default(),
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Line,
                delta: vec2(0., -3.),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: Default::default(),
            },
        ],
    );
    assert_eq!(st.scroll, before + 150.);
    // Change the projection while scrolled deep into a long list.
    for c in st.clips.iter_mut().step_by(2) {
        c.path.set_extension("png");
    }
    nav.set_focus(Filter::Images.id());
    frame(
        &mut st,
        &mut nav,
        NavInput {
            activate: true,
            ..Default::default()
        },
        vec![],
    );
    assert_eq!(st.media_count(), 25_002);
    assert_eq!(st.scroll, 0.);
    assert_eq!(st.media(25_001).path, st.clips[last].path);
    frame(&mut st, &mut nav, Default::default(), vec![]);
    st.grid.reveal = Some(25_001);
    nav.set_focus(clip_id(25_001));
    frame(&mut st, &mut nav, Default::default(), vec![]);
    assert!(st.grid.range.contains(&25_001));
}

#[test]
fn filters_keep_actions_and_clip_navigation_on_visible_files() {
    use super::super::nav::NavInput;
    let ctx = egui::Context::default();
    super::super::setup_egui(&ctx);
    let mut nav = Nav::new();
    let mut st = UiState::new(Settings::default(), Status::default());
    st.screen = Screen::Library;
    st.clips = ["a.png", "b.mp4", "c.png", "d.mp4"]
        .into_iter()
        .map(|name| Clip {
            path: name.into(),
            name: name.into(),
            game: "Game".into(),
            modified: std::time::UNIX_EPOCH,
            bytes: 1024,
            secs: 5.,
        })
        .collect();
    let frame = |st: &mut UiState, nav: &mut Nav, input: NavInput| {
        st.actions.clear();
        nav.begin(input);
        let mut output = ctx.run_pass(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1024., 768.))),
                ..Default::default()
            },
            |c| draw(c, st, nav),
        );
        output.textures_delta.clear();
    };
    let dir = |dir| NavInput {
        dir: Some(dir),
        ..Default::default()
    };
    let press = || NavInput {
        activate: true,
        ..Default::default()
    };
    nav.reset(Some(clip_id(0)));
    frame(&mut st, &mut nav, Default::default());
    frame(&mut st, &mut nav, dir(Dir::Up));
    assert_eq!(nav.focus, Some(Filter::All.id()));
    frame(&mut st, &mut nav, dir(Dir::Right));
    assert_eq!(nav.focus, Some(Filter::Videos.id()));
    frame(&mut st, &mut nav, press());
    assert_eq!(st.media_count(), 2);
    assert_eq!(st.media(0).name, "b.mp4");
    frame(&mut st, &mut nav, Default::default());
    frame(&mut st, &mut nav, dir(Dir::Down));
    assert_eq!(nav.focus, Some(clip_id(0)));
    frame(&mut st, &mut nav, press());
    assert!(matches!(st.actions.as_slice(),[Action::Play(path)] if path.ends_with("b.mp4")));
    frame(
        &mut st,
        &mut nav,
        NavInput {
            page: 1,
            ..Default::default()
        },
    );
    assert!(matches!(st.actions.as_slice(),[Action::Play(path)] if path.ends_with("d.mp4")));
    st.return_to_library(&mut nav);
    assert_eq!(nav.focus, Some(clip_id(1)));
    frame(
        &mut st,
        &mut nav,
        NavInput {
            alt2: true,
            ..Default::default()
        },
    );
    assert!(matches!(st.actions.as_slice(), [Action::Favourites]));
    assert!(st.settings.favourites.contains(&st.media(1).path));
    st.filter = Filter::Stars;
    st.reindex();
    assert_eq!(st.media_count(), 1);
    nav.reset(Some(clip_id(0)));
    frame(
        &mut st,
        &mut nav,
        NavInput {
            alt2: true,
            ..Default::default()
        },
    );
    assert_eq!(nav.focus, Some(Filter::Stars.id()));
    assert_eq!(st.media_count(), 0);
    st.filter = Filter::Videos;
    st.reindex();
    nav.reset(Some(clip_id(1)));
    let mut listing = st.clips.clone();
    listing.insert(
        0,
        Clip {
            name: "new.png".into(),
            path: "new.png".into(),
            ..listing[0].clone()
        },
    );
    st.replace_listing(&mut nav, listing);
    assert_eq!(nav.focus, Some(clip_id(1)));
    frame(&mut st, &mut nav, Default::default());
    frame(&mut st, &mut nav, dir(Dir::Up));
    frame(&mut st, &mut nav, dir(Dir::Right));
    frame(&mut st, &mut nav, press());
    assert_eq!(st.media_count(), 3);
    assert_eq!(st.media(0).name, "new.png");
    assert!(st.want_thumbs.iter().all(|p| crate::library::is_image(p)));
    frame(&mut st, &mut nav, dir(Dir::Down));
    for _ in 0..2 {
        frame(
            &mut st,
            &mut nav,
            NavInput {
                alt: true,
                ..Default::default()
            },
        );
    }
    assert!(matches!(st.actions.as_slice(),[Action::Delete(path)] if path.ends_with("new.png")));
    nav.set_focus(clip_id(2));
    let last = st.media(2).path.clone();
    st.update_listing(&mut nav, |items| items.retain(|c| c.path != last));
    assert_eq!(nav.focus, Some(clip_id(1)));
    st.replace_listing(&mut nav, vec![]);
    frame(&mut st, &mut nav, Default::default());
    assert_eq!(nav.focus, Some(Filter::Images.id()));
    let slider = Id::unique("library-size");
    nav.set_focus(slider);
    st.replace_listing(&mut nav, vec![]);
    assert_eq!(nav.focus, Some(slider));
}
