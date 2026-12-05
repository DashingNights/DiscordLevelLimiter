use crate::dsp::{EqParams, eq_response_db};
use eframe::egui::{self, Align2, Color32, DragValue, FontId, Pos2, Rect, Sense, Stroke, Ui, Vec2, pos2, vec2};
use std::ops::RangeInclusive;

const SR: f32 = 48000.0;
const F_MIN: f32 = 20.0;
const F_MAX: f32 = 20000.0;
const DB_SPAN: f32 = 18.0;
const GAIN: RangeInclusive<f32> = -15.0..=15.0;
const Q: RangeInclusive<f32> = 0.3..=5.0;
const POINTS: usize = 256;
const HANDLE_R: f32 = 9.0;
const LOW_CUT_ON_HZ: f32 = 100.0;

#[derive(Clone, Copy, PartialEq)]
enum Band {
    LowCut,
    LowShelf,
    Mid,
    HighShelf,
}

impl Band {
    const ALL: [Band; 4] = [Band::LowCut, Band::LowShelf, Band::Mid, Band::HighShelf];

    fn label(self) -> &'static str {
        ["LC", "L", "M", "H"][self as usize]
    }

    fn name(self) -> &'static str {
        ["Low cut", "Low shelf", "Mid", "High shelf"][self as usize]
    }

    fn color(self) -> Color32 {
        [
            Color32::from_rgb(230, 120, 90),
            Color32::from_rgb(220, 190, 80),
            Color32::from_rgb(110, 200, 120),
            Color32::from_rgb(110, 160, 240),
        ][self as usize]
    }

    fn hz_range(self) -> RangeInclusive<f32> {
        match self {
            Band::LowCut => 20.0..=500.0,
            Band::LowShelf => 50.0..=1000.0,
            Band::Mid => 200.0..=8000.0,
            Band::HighShelf => 1000.0..=16000.0,
        }
    }

    fn hz(self, e: &mut EqParams) -> &mut f32 {
        match self {
            Band::LowCut => &mut e.low_cut_hz,
            Band::LowShelf => &mut e.low_shelf_hz,
            Band::Mid => &mut e.mid_hz,
            Band::HighShelf => &mut e.high_shelf_hz,
        }
    }

    fn db(self, e: &mut EqParams) -> Option<&mut f32> {
        match self {
            Band::LowCut => None,
            Band::LowShelf => Some(&mut e.low_shelf_db),
            Band::Mid => Some(&mut e.mid_db),
            Band::HighShelf => Some(&mut e.high_shelf_db),
        }
    }
}

/// Plot area mapping: log frequency on x, dB on y.
struct Axes(Rect);

impl Axes {
    fn x(&self, hz: f32) -> f32 {
        self.0.left() + self.0.width() * (hz / F_MIN).ln() / (F_MAX / F_MIN).ln()
    }
    fn hz(&self, x: f32) -> f32 {
        F_MIN * (F_MAX / F_MIN).powf((x - self.0.left()) / self.0.width())
    }
    fn y(&self, db: f32) -> f32 {
        self.0.center().y - db.clamp(-DB_SPAN, DB_SPAN) / DB_SPAN * self.0.height() / 2.0
    }
    fn db(&self, y: f32) -> f32 {
        (self.0.center().y - y) / (self.0.height() / 2.0) * DB_SPAN
    }
}

#[derive(Default)]
pub struct EqView {
    drawn: Option<EqParams>,
    curve: Vec<f32>,
}

impl EqView {
    /// Response graph with draggable band handles, filling `ui`'s available space.
    pub fn graph(&mut self, ui: &mut Ui, eq: &mut EqParams) {
        let (outer, _) = ui.allocate_exact_size(ui.available_size(), Sense::hover());
        let ax = Axes(outer.shrink2(vec2(HANDLE_R + 2.0, HANDLE_R + 2.0)));
        let p = ui.painter_at(outer);
        p.rect_filled(outer, 4.0, Color32::from_gray(22));

        let grid = Stroke::new(1.0, Color32::from_gray(45));
        let small = FontId::proportional(10.0);
        for hz in [50.0, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0] {
            let x = ax.x(hz);
            p.vline(x, ax.0.y_range(), grid);
            let t = if hz >= 1000.0 { format!("{}k", hz / 1000.0) } else { format!("{hz}") };
            p.text(pos2(x + 2.0, ax.0.bottom()), Align2::LEFT_BOTTOM, t, small.clone(), Color32::GRAY);
        }
        for db in [-18.0, -12.0, -6.0, 0.0, 6.0, 12.0, 18.0] {
            let y = ax.y(db);
            let s = if db == 0.0 { Stroke::new(1.0, Color32::from_gray(90)) } else { grid };
            p.hline(ax.0.x_range(), y, s);
            p.text(pos2(ax.0.left() + 2.0, y), Align2::LEFT_BOTTOM, format!("{db:+}"), small.clone(), Color32::GRAY);
        }

        if self.drawn != Some(*eq) {
            self.curve = (0..POINTS)
                .map(|i| {
                    let hz = F_MIN * (F_MAX / F_MIN).powf(i as f32 / (POINTS - 1) as f32);
                    eq_response_db(eq, SR, hz)
                })
                .collect();
            self.drawn = Some(*eq);
        }
        let pts: Vec<Pos2> = self
            .curve
            .iter()
            .enumerate()
            .map(|(i, &db)| pos2(ax.0.left() + ax.0.width() * i as f32 / (POINTS - 1) as f32, ax.y(db)))
            .collect();
        p.line(pts, Stroke::new(2.0, Color32::from_rgb(240, 240, 240)));

        for band in Band::ALL {
            handle(ui, &p, &ax, band, eq);
        }
    }

    /// One column per band with a `DragValue` for each field.
    pub fn band_strip(ui: &mut Ui, eq: &mut EqParams) {
        ui.columns(4, |cols| {
            for (ui, band) in cols.iter_mut().zip(Band::ALL) {
                ui.colored_label(band.color(), egui::RichText::new(band.name()).strong());
                egui::Grid::new(band.label()).num_columns(2).show(ui, |ui| {
                    if band == Band::LowCut {
                        let mut on = eq.low_cut_hz > 0.0;
                        ui.label("On");
                        if ui.checkbox(&mut on, "").changed() {
                            eq.low_cut_hz = if on { LOW_CUT_ON_HZ } else { 0.0 };
                        }
                        ui.end_row();
                    }
                    let enabled = band != Band::LowCut || eq.low_cut_hz > 0.0;
                    // DragValue clamps its value into range even when disabled, which would turn 0 Hz (off) into 20 Hz.
                    let mut off_hz = LOW_CUT_ON_HZ;
                    let hz = if enabled { band.hz(eq) } else { &mut off_hz };
                    ui.label("Freq");
                    ui.add_enabled(enabled, DragValue::new(hz).range(band.hz_range()).speed(1.0).suffix(" Hz"));
                    ui.end_row();
                    if let Some(db) = band.db(eq) {
                        ui.label("Gain");
                        ui.add(DragValue::new(db).range(GAIN).speed(0.1).fixed_decimals(1).suffix(" dB"));
                        ui.end_row();
                    }
                    if band == Band::Mid {
                        ui.label("Q");
                        ui.add(DragValue::new(&mut eq.mid_q).range(Q).speed(0.01).fixed_decimals(2));
                        ui.end_row();
                    }
                });
            }
        });
    }
}

fn handle(ui: &Ui, p: &egui::Painter, ax: &Axes, band: Band, eq: &mut EqParams) {
    let off = band == Band::LowCut && eq.low_cut_hz <= 0.0;
    let hz = if off { F_MIN } else { *band.hz(eq) };
    let y = match band.db(eq) {
        Some(db) => ax.y(*db),
        None => ax.y(eq_response_db(eq, SR, hz)),
    };
    let pos = pos2(ax.x(hz), y);
    let id = ui.scope_id().with(("eq_handle", band as usize));
    let resp = ui.interact(Rect::from_center_size(pos, Vec2::splat(2.0 * HANDLE_R + 4.0)), id, Sense::click_and_drag());

    if resp.dragged()
        && resp.drag_delta() != Vec2::ZERO
        && (!off || resp.drag_delta().x > 0.0)
        && let Some(ptr) = resp.interact_pointer_pos()
    {
        let r = band.hz_range();
        *band.hz(eq) = ax.hz(ptr.x).clamp(*r.start(), *r.end()).round();
        if let Some(db) = band.db(eq) {
            *db = (ax.db(ptr.y).clamp(*GAIN.start(), *GAIN.end()) * 10.0).round() / 10.0;
        }
    }
    if band == Band::LowCut && resp.double_clicked() {
        eq.low_cut_hz = if off { LOW_CUT_ON_HZ } else { 0.0 };
    }
    if band == Band::Mid && resp.hovered() {
        let scroll = ui.input(|i| i.smooth_scroll_delta.y);
        if scroll != 0.0 {
            eq.mid_q = (eq.mid_q * (scroll * 0.005).exp()).clamp(*Q.start(), *Q.end());
        }
    }

    let active = resp.hovered() || resp.dragged();
    let fill = if off { Color32::from_gray(110) } else { band.color() };
    p.circle(pos, HANDLE_R, fill, Stroke::new(if active { 2.0 } else { 1.0 }, Color32::WHITE));
    p.text(pos, Align2::CENTER_CENTER, band.label(), FontId::proportional(9.0), Color32::BLACK);

    resp.on_hover_text(match band {
        Band::LowCut if off => "Low cut off. Drag right or double click to turn it on.".to_owned(),
        Band::LowCut => format!("Low cut {:.0} Hz\nDouble click to turn off.", eq.low_cut_hz),
        Band::LowShelf => format!("Low shelf {:.0} Hz, {:+.1} dB", eq.low_shelf_hz, eq.low_shelf_db),
        Band::Mid => format!("Mid {:.0} Hz, {:+.1} dB, Q {:.2}\nScroll to change Q.", eq.mid_hz, eq.mid_db, eq.mid_q),
        Band::HighShelf => format!("High shelf {:.0} Hz, {:+.1} dB", eq.high_shelf_hz, eq.high_shelf_db),
    });
}
