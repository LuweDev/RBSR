use super::*;
use std::sync::mpsc::TryRecvError;
use std::time::Duration;

const DELAY: Duration = Duration::from_millis(25);
const INTERVAL: Duration = Duration::from_millis(65);

#[derive(Default)]
pub(super) struct Preview {
    pub active: bool,
    tile: Option<PathBuf>,
    entered: Option<Instant>,
    worker: Option<crate::preview::Worker>,
    sent: Option<(Instant, f64)>,
    pending: bool,
    failed: bool,
    retries: u8,
    image: Option<(f64, egui::TextureHandle)>,
}

impl Preview {
    #[cfg(test)]
    pub(super) fn fixture(&mut self, ctx: &egui::Context) {
        let pixels = (0..224 * 126)
            .map(|i| {
                Color32::from_rgb(
                    ((i % 224) * 255 / 224) as u8,
                    ((i / 224) * 255 / 126) as u8,
                    150,
                )
            })
            .collect();
        self.image = Some((
            30.,
            ctx.load_texture(
                "fixture",
                egui::ColorImage::new([224, 126], pixels),
                egui::TextureOptions::LINEAR,
            ),
        ));
        self.entered = Some(Instant::now() - DELAY);
        self.failed = true;
    }

    pub fn show(
        &mut self,
        ui: &Ui,
        nav: &Nav,
        clip: Option<&Clip>,
        bar: Rect,
        bottom: f32,
        duration: f64,
    ) {
        let Some(clip) = clip else { return };
        if nav.keyboard_mode
            || duration <= 0.
            || !duration.is_finite()
            || !ui.rect_contains_pointer(bar)
            || ui.input(|i| i.pointer.any_down())
        {
            return;
        }
        let Some(pos) = ui.input(|i| i.pointer.hover_pos()) else {
            return;
        };
        if self.tile.is_some() {
            *self = Default::default();
        }
        self.active = true;
        let now = Instant::now();
        let entered = *self.entered.get_or_insert(now);
        if let Some(wait) = DELAY.checked_sub(now - entered) {
            ui.ctx().request_repaint_after(wait);
            return;
        }
        let fraction = ((pos.x - bar.left()) / bar.width().max(1.)).clamp(0., 1.);
        let at = fraction as f64 * duration;
        let target = at.min((duration - 0.001).max(0.));
        self.sample(ui, &clip.path, target, INTERVAL);
        // Keep the most recent completed frame visible during rapid movement.
        let frame = self.image.as_ref();
        let size = frame.map_or(Vec2::ZERO, |(_, tex)| {
            let [w, h] = tex.resolution();
            let scale = (bar.width() / 340.).clamp(0.72, 1.);
            vec2(w as f32, h as f32) * scale
        });
        let screen = ui.ctx().content_rect().shrink(8.);
        let width = (size.x + 8.).max(96.);
        let height = size.y + 32.;
        let x = pos
            .x
            .clamp(screen.left() + width / 2., screen.right() - width / 2.);
        let rect = Rect::from_center_size(pos2(x, bottom - height / 2.), vec2(width, height));
        let paint = ui.painter();
        paint.rect_filled(rect, CornerRadius::same(9), Color32::from_black_alpha(240));
        paint.rect_stroke(
            rect,
            CornerRadius::same(9),
            Stroke::new(1., Color32::from_white_alpha(65)),
            StrokeKind::Inside,
        );
        if let Some((_, tex)) = frame {
            let image = Rect::from_center_size(pos2(x, rect.top() + 4. + size.y / 2.), size);
            paint.image(
                tex.id(),
                image,
                Rect::from_min_max(Pos2::ZERO, pos2(1., 1.)),
                Color32::WHITE,
            );
        }
        paint.text(
            pos2(x, bottom - 15.),
            Align2::CENTER_CENTER,
            edit::precise(at),
            bold(14.),
            TEXT,
        );
    }

    fn sample(&mut self, ui: &Ui, path: &PathBuf, target: f64, interval: Duration) {
        let now = Instant::now();
        if self.worker.is_none() && !self.failed {
            self.worker = crate::preview::Worker::start(path.clone());
            self.failed = self.worker.is_none();
        }
        if let Some(worker) = &self.worker {
            if self.pending {
                match worker.rx.try_recv() {
                    Ok(frame) => {
                        self.pending = false;
                        if let Some(image) = frame {
                            self.retries = 0;
                            let at = self.sent.unwrap().1;
                            if let Some((time, tex)) = &mut self.image
                                && tex.resolution() == image.resolution()
                            {
                                tex.set_partial([0, 0], image, egui::TextureOptions::LINEAR);
                                *time = at;
                            } else {
                                let texture = ui.ctx().load_texture(
                                    "timeline",
                                    image,
                                    egui::TextureOptions::LINEAR,
                                );
                                self.image = Some((at, texture));
                            }
                        } else if self.tile.is_none()
                            && (self.sent.unwrap().1 - target).abs() < 0.001
                        {
                            self.image = None;
                            // The decoder ran out of time: it continues where it stopped.
                            if self.retries < 8 {
                                self.retries += 1;
                                self.sent = None;
                            }
                        } else {
                            self.retries = 0;
                        }
                    }
                    Err(TryRecvError::Disconnected) => {
                        self.failed = true;
                        self.pending = false;
                    }
                    Err(TryRecvError::Empty) => {}
                }
            }
            // One in-flight sample, no queue. Once the pointer stops, issue
            // the last request even if there are no further mouse events.
            if !self.failed
                && !self.pending
                && self.sent.is_none_or(|(_, t)| (t - target).abs() > 0.00001)
            {
                if let Some(wait) = self
                    .sent
                    .and_then(|(sent, _)| interval.checked_sub(now - sent))
                {
                    ui.ctx().request_repaint_after(wait);
                } else {
                    self.pending = worker.request(target);
                    self.failed = !self.pending;
                    self.sent = Some((now, target));
                }
            }
            // Looking for the result means drawing the whole overlay again: a library tile, which only asks for a
            // picture every 125 ms, doesn't need to look on every refresh.
            if self.pending {
                ui.ctx().request_repaint_after(interval / 4);
            }
        }
    }

    pub fn tile(
        &mut self,
        ui: &Ui,
        path: &PathBuf,
        duration: f64,
        pad: bool,
    ) -> Option<(egui::TextureId, u32, u32)> {
        if self.tile.as_ref() != Some(path) {
            *self = Self {
                tile: Some(path.clone()),
                ..Default::default()
            };
        }
        self.active = true;
        let elapsed = self.entered.get_or_insert_with(Instant::now).elapsed();
        let dwell = Duration::from_millis(if pad { 1000 } else { 425 });
        if elapsed < dwell {
            ui.ctx().request_repaint_after(dwell - elapsed);
            return None;
        }
        let played = (elapsed - dwell).as_secs_f64();
        // A controller can rest on a selection indefinitely.
        if pad && played >= duration.min(10.) {
            self.worker = None;
            self.pending = false;
            return None;
        }
        let t = played % duration;
        let step = Duration::from_millis(125);
        self.sample(ui, path, t, step);
        if !self.failed && !self.pending {
            ui.ctx().request_repaint_after(step);
        }
        self.image.as_ref().map(|(_, tex)| {
            let [w, h] = tex.resolution();
            (tex.id(), w as u32, h as u32)
        })
    }
}
