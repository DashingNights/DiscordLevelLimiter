#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod dsp;
mod eq_view;
mod sys;

use audio::{DeviceInfo, Engine, EngineStatus, Shared};
use dsp::{EqPreset, Params, lin_to_db, matching_preset};
use eframe::egui::containers::menu::{MenuButton, MenuConfig};
use eframe::egui::{self, Color32, Sense, Slider, Ui, ViewportCommand};
use eq_view::EqView;
use std::sync::Arc;
use std::time::{Duration, Instant};
use sys::{APP_NAME, AppConfig};

const SECTION_H: f32 = 160.0;
const HINT: &str =
    "Pick Discord (direct) here, then set Discord's Output Device to a device you do not listen to.";
const PROCESS_PREFIX: &str = "process:";
const DISCORD_HOVER: &str = "Reads Discord's audio directly, with less delay than a cable. Set Discord's output device \
     to one you do not listen to, such as CABLE Input (VB-CABLE). Otherwise you hear Discord twice.";
const VB_CABLE_MISSING: &str = "Discord needs an output device that you do not listen to, or you hear it twice. \
     VB-CABLE, a donationware driver from VB-Audio (www.vb-cable.com), provides one. After installing it, restart \
     Windows and set Discord's Output Device to CABLE Input.";

/// The capture devices with "Discord (direct)" first, so the combo, the same-cable check, and the
/// status line treat the process source like any other input.
fn list_devices() -> (Vec<DeviceInfo>, Vec<DeviceInfo>) {
    let (mut inputs, outputs) = audio::list_devices();
    inputs.insert(0, DeviceInfo { id: format!("{PROCESS_PREFIX}Discord.exe"), name: "Discord (direct)".to_owned() });
    (inputs, outputs)
}

fn main() -> eframe::Result {
    let cfg = sys::load_config();
    let icon = egui::IconData { rgba: sys::icon_rgba(), width: sys::ICON_SIZE, height: sys::ICON_SIZE };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_inner_size([1040.0, 620.0])
            .with_min_inner_size([900.0, 560.0])
            .with_icon(icon),
        ..Default::default()
    };
    eframe::run_native(APP_NAME, options, Box::new(|cc| Ok(Box::new(App::new(cc, cfg)))))
}

type EngineKey = (Option<String>, Option<String>, u32);

fn engine_key(c: &AppConfig) -> EngineKey {
    (c.input_id.clone(), c.output_id.clone(), c.buffer_ms)
}

struct App {
    cfg: AppConfig,
    saved: AppConfig,
    sent_params: Params,
    shared: Arc<Shared>,
    engine: Option<Engine>,
    engine_key: EngineKey,
    inputs: Vec<DeviceInfo>,
    outputs: Vec<DeviceInfo>,
    hwnd: isize,
    _tray: Option<tray_icon::TrayIcon>,
    autostart: bool,
    error: Option<String>,
    in_db: f32,
    out_db: f32,
    gr_db: f32,
    gate_open: bool,
    last_frame: Instant,
    eq_view: EqView,
    hide_at_start: bool,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, mut cfg: AppConfig) -> Self {
        cc.egui_ctx.set_theme(egui::Theme::Dark);
        let saved = cfg.clone();
        if cfg.output_id.is_none() {
            cfg.output_id = audio::default_render_id();
        }
        let hwnd = sys::find_main_window();
        let (tray, error) = match sys::create_tray(hwnd, cc.egui_ctx.clone()) {
            Ok(t) => (Some(t), None),
            Err(e) => (None, Some(format!("Tray icon failed: {e}"))),
        };
        let (inputs, outputs) = list_devices();
        let (cfg_start_minimized, tray_ok) = (cfg.start_minimized, tray.is_some());
        let mut app = Self {
            sent_params: cfg.params,
            shared: Arc::new(Shared::new(cfg.params)),
            cfg,
            saved,
            engine: None,
            engine_key: Default::default(),
            inputs,
            outputs,
            hwnd,
            _tray: tray,
            autostart: sys::autostart_enabled(),
            error,
            in_db: -60.0,
            out_db: -60.0,
            gr_db: 0.0,
            gate_open: false,
            last_frame: Instant::now(),
            eq_view: EqView::default(),
            // Without a tray icon a hidden window could not be shown again.
            hide_at_start: cfg_start_minimized && tray_ok,
        };
        app.restart_engine();
        app
    }

    fn restart_engine(&mut self) {
        // The old engine must be joined before the new one opens the same devices.
        self.engine = None;
        self.engine_key = engine_key(&self.cfg);
        if let (Some(i), Some(o)) = (&self.cfg.input_id, &self.cfg.output_id) {
            self.engine = Some(Engine::start(i.clone(), o.clone(), self.cfg.buffer_ms, self.shared.clone()));
        }
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        let status = self.shared.status.lock().map(|s| s.clone()).unwrap_or(EngineStatus::Idle);
        let process_input = self.cfg.input_id.as_deref().is_some_and(|i| i.starts_with(PROCESS_PREFIX));
        let (text, color, timing, hover) = match status {
            EngineStatus::Idle => ("Idle: choose an input and an output".to_owned(), Color32::GRAY, None, None),
            EngineStatus::Starting => ("Starting...".to_owned(), Color32::YELLOW, None, None),
            EngineStatus::Running { sample_rate, timing } => {
                (format!("Running at {sample_rate} Hz"), Color32::GREEN, Some(timing), None)
            }
            // Only the two reasons audio.rs gives for a missing process mean "waiting"; a missing
            // output device must still read as a fault.
            EngineStatus::Retrying { reason }
                if process_input && (reason.ends_with(" is not running") || reason.ends_with(" exited")) =>
            {
                ("Waiting for Discord".to_owned(), ui.visuals().text_color(), None, Some(reason))
            }
            EngineStatus::Retrying { reason } => (format!("Retrying: {reason}"), Color32::ORANGE, None, None),
        };
        let lat = audio::predicted_latency(self.cfg.buffer_ms, timing.as_ref());
        let measured = timing.and(self.shared.meters.latency_ms());
        let (headline, source) = match measured {
            Some(ms) => (
                format!("Adds {ms:.0} ms"),
                format!("Measured {ms:.1} ms from the capture packet time and the output's IAudioClock."),
            ),
            None => (
                format!("Adds at least {:.0} ms (estimate)", lat.total_ms()),
                format!(
                    "Virtual cables add buffering that can only be measured while audio runs. {}",
                    if timing.is_some() { "The output gave no IAudioClock reading." } else { "The devices are not open." }
                ),
            ),
        };
        ui.horizontal(|ui| {
            ui.toggle_value(&mut self.cfg.params.bypass, "Bypass");
            ui.separator();
            ui.scope(|ui| {
                ui.set_max_width(300.0);
                let label = ui.add(egui::Label::new(egui::RichText::new(&text).color(color)).truncate());
                if let Some(reason) = hover {
                    label.on_hover_text(reason);
                }
            });
            ui.separator();
            ui.label(headline).on_hover_ui(|ui| {
                ui.set_min_width(380.0);
                ui.label(format!(
                    "{source}\n\nEstimate {:.1} ms:\nCapture period: {:.1} ms\nOutput buffer: {:.1} ms\n\
                     Jitter margin: {:.1} ms\nWait for the output's next period (average): {:.1} ms\n\
                     Limiter lookahead: {:.2} ms\nOutput stream latency: {:.1} ms\n\n\
                     Delay inside VB-Cable and Voicemeeter is not included, because Windows does not report it. \
                     Each extra cable in the path adds its own delay on top.",
                    lat.total_ms(),
                    lat.capture_period_ms,
                    lat.buffer_ms,
                    lat.margin_ms,
                    lat.engine_phase_ms,
                    lat.limiter_ms,
                    lat.device_ms
                ));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                MenuButton::new("Settings")
                    .config(MenuConfig::new().close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside))
                    .ui(ui, |ui| self.settings(ui));
            });
        });
        ui.horizontal(|ui| {
            ui.label("Discord audio from");
            let combo_w = ((ui.available_width() - 230.0) / 2.0).max(120.0);
            device_combo(ui, "input", combo_w, &self.inputs, &mut self.cfg.input_id);
            ui.label("->  Play to");
            device_combo(ui, "output", combo_w, &self.outputs, &mut self.cfg.output_id);
            if ui.button("Refresh").clicked() {
                (self.inputs, self.outputs) = list_devices();
            }
        });
        let name = |list: &[DeviceInfo], id: &Option<String>| {
            list.iter().find(|d| Some(&d.id) == id.as_ref()).map(|d| d.name.clone())
        };
        if let (Some(i), Some(o)) = (name(&self.inputs, &self.cfg.input_id), name(&self.outputs, &self.cfg.output_id))
            && audio::same_cable(&i, &o)
        {
            ui.colored_label(Color32::RED, "Input and output are the same cable, so the output feeds back into the input.");
        } else if self.cfg.input_id.is_none() {
            ui.label(HINT);
        } else if process_input && !audio::has_vb_cable(&self.outputs) {
            ui.horizontal(|ui| {
                ui.add(egui::Label::new(VB_CABLE_MISSING).wrap());
                if ui.button("Get VB-CABLE").clicked()
                    && let Err(code) = sys::open(sys::VB_CABLE_URL)
                {
                    self.error =
                        Some(format!("The browser did not open ({code}). Go to {} to download VB-CABLE.", sys::VB_CABLE_URL));
                }
            });
        }
        if let Some(e) = &self.error {
            ui.colored_label(Color32::RED, e);
        }
    }

    fn meters(&mut self, ui: &mut Ui) {
        let m = self.shared.meters.take();
        let dt = self.last_frame.elapsed().as_secs_f32();
        self.last_frame = Instant::now();
        let fall = 20.0 * dt;
        self.in_db = lin_to_db(m.in_peak).max(self.in_db - fall).max(-60.0);
        self.out_db = lin_to_db(m.out_peak).max(self.out_db - fall).max(-60.0);
        self.gr_db = m.gain_reduction_db.max(self.gr_db - fall).max(0.0);
        self.gate_open = m.gate_open;

        // (label, readout, fill fraction, grows downwards)
        let bars = [
            ("In", format!("{:.0}", self.in_db), (self.in_db + 60.0) / 60.0, false),
            ("GR", format!("{:.1}", self.gr_db), self.gr_db / 24.0, true),
            ("Out", format!("{:.0}", self.out_db), (self.out_db + 60.0) / 60.0, false),
        ];
        let h = ui.available_height() - 70.0;
        ui.columns(3, |cols| {
            for (ui, (label, value, frac, down)) in cols.iter_mut().zip(bars) {
                ui.vertical_centered(|ui| {
                    ui.label(label);
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(18.0, h), Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(rect, 2.0, Color32::from_gray(40));
                    let len = rect.height() * frac.clamp(0.0, 1.0);
                    let (fill, c) = if down {
                        (egui::Rect::from_min_size(rect.min, egui::vec2(rect.width(), len)), Color32::LIGHT_BLUE)
                    } else {
                        let db = frac * 60.0 - 60.0;
                        let c = if db > -6.0 {
                            Color32::RED
                        } else if db > -18.0 {
                            Color32::YELLOW
                        } else {
                            Color32::GREEN
                        };
                        (egui::Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - len), rect.max), c)
                    };
                    p.rect_filled(fill, 2.0, c);
                    ui.small(value);
                });
            }
        });
        ui.vertical_centered(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), Sense::hover());
            let c = if self.gate_open { Color32::GREEN } else { Color32::DARK_GRAY };
            ui.painter().circle_filled(rect.center(), 5.0, c);
            ui.small(if self.gate_open { "Gate open" } else { "Gate closed" });
        });
    }

    fn eq_presets(&mut self, ui: &mut Ui) {
        let current = matching_preset(&self.cfg.params.eq);
        ui.horizontal(|ui| {
            ui.strong("EQ");
            for p in EqPreset::ALL {
                if ui.selectable_label(current == Some(p), p.name()).clicked() {
                    self.cfg.params.eq = p.eq();
                }
            }
            if current.is_none() {
                ui.label("Custom");
            }
            if ui.button("Reset").clicked() {
                self.cfg.params.eq = Params::default().eq;
            }
        });
    }

    fn dynamics(&mut self, ui: &mut Ui) {
        let p = &mut self.cfg.params;
        let d = Params::default();
        ui.columns(4, |cols| {
            section(&mut cols[0], "Gate", &mut p.gate, d.gate, Some(|g| &mut g.enabled), |ui, g| {
                row(ui, "Threshold", Slider::new(&mut g.threshold_db, -80.0..=-20.0).suffix(" dB"));
                row(ui, "Range", Slider::new(&mut g.range_db, -60.0..=0.0).suffix(" dB"));
                row(ui, "Hold", Slider::new(&mut g.hold_ms, 0.0..=500.0).suffix(" ms"));
                row(ui, "Release", Slider::new(&mut g.release_ms, 10.0..=1000.0).suffix(" ms"));
            });
            section(&mut cols[1], "Compressor", &mut p.comp, d.comp, Some(|c| &mut c.enabled), |ui, c| {
                row(ui, "Threshold", Slider::new(&mut c.threshold_db, -60.0..=0.0).suffix(" dB"));
                row(ui, "Ratio", Slider::new(&mut c.ratio, 1.0..=20.0));
                row(ui, "Knee", Slider::new(&mut c.knee_db, 0.0..=24.0).suffix(" dB"));
                row(ui, "Attack", Slider::new(&mut c.attack_ms, 0.1..=100.0).suffix(" ms"));
                row(ui, "Release", Slider::new(&mut c.release_ms, 10.0..=1000.0).suffix(" ms"));
                row(ui, "Makeup", Slider::new(&mut c.makeup_db, 0.0..=30.0).suffix(" dB"));
            });
            section(&mut cols[2], "Limiter", &mut p.limiter, d.limiter, Some(|l| &mut l.enabled), |ui, l| {
                row(ui, "Ceiling", Slider::new(&mut l.ceiling_db, -30.0..=0.0).suffix(" dBFS"));
                row(ui, "Release", Slider::new(&mut l.release_ms, 10.0..=2000.0).suffix(" ms"));
            });
            section(&mut cols[3], "Output", &mut p.output_gain_db, d.output_gain_db, None, |ui, g| {
                row(ui, "Gain", Slider::new(g, -20.0..=20.0).suffix(" dB"));
            });
        });
    }

    fn settings(&mut self, ui: &mut Ui) {
        let mut on = self.autostart;
        if ui.checkbox(&mut on, "Start with Windows").changed() {
            match sys::set_autostart(on) {
                Ok(()) => self.autostart = on,
                Err(e) => self.error = Some(format!("Start with Windows failed: {e}")),
            }
        }
        ui.checkbox(&mut self.cfg.start_minimized, "Start minimised to tray");
        ui.checkbox(&mut self.cfg.close_to_tray, "Close button sends to tray");
        ui.add(Slider::new(&mut self.cfg.buffer_ms, 10..=40).text("Output buffer (ms)"));
    }
}

fn device_combo(ui: &mut Ui, id: &str, width: f32, devices: &[DeviceInfo], selected: &mut Option<String>) {
    let text = match selected {
        Some(s) => devices.iter().find(|d| &d.id == s).map_or("(device not present)", |d| d.name.as_str()),
        None => "(none)",
    };
    egui::ComboBox::from_id_salt(id).selected_text(text).truncate().width(width).show_ui(ui, |ui| {
        ui.selectable_value(selected, None, "(none)");
        for d in devices {
            let item = ui.selectable_value(selected, Some(d.id.clone()), &d.name);
            if d.id.starts_with(PROCESS_PREFIX) {
                item.on_hover_text(DISCORD_HOVER);
            }
        }
    });
}

/// A framed dynamics column with a name, an optional enable checkbox, and a Reset to `default`.
fn section<T>(
    ui: &mut Ui,
    name: &str,
    value: &mut T,
    default: T,
    enabled: Option<fn(&mut T) -> &mut bool>,
    body: impl FnOnce(&mut Ui, &mut T),
) {
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.set_min_height(SECTION_H);
        ui.horizontal(|ui| {
            ui.strong(name);
            if let Some(f) = enabled {
                ui.checkbox(f(value), "On");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Reset").clicked() {
                    *value = default;
                }
            });
        });
        body(ui, value);
    });
}

fn row(ui: &mut Ui, label: &str, slider: Slider) {
    ui.horizontal(|ui| {
        ui.add_sized([62.0, ui.spacing().interact_size.y], egui::Label::new(label));
        // The value box grows with its text ("-14.0 dBFS" against "4.0"), so the slider gets what
        // the box left last frame. A row wider than its column makes ui.columns widen all four
        // columns, which pushes the panel and its top line past the meters.
        let id = ui.scope_id().with(label);
        let value_w = ui.data(|d| d.get_temp::<f32>(id)).unwrap_or(72.0);
        ui.spacing_mut().slider_width = (ui.available_width() - value_w).max(24.0);
        let r = ui.add(slider);
        let w = r.rect.width() - ui.spacing().slider_width;
        ui.data_mut(|d| d.insert_temp(id, w));
    });
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // eframe shows the window after the first frame whatever with_visible says. Viewport
        // commands run after that show, so this one hides it again.
        if std::mem::take(&mut self.hide_at_start) {
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
        // Without a window handle there is nothing to hide, so the close goes ahead.
        if ctx.input(|i| i.viewport().close_requested()) && self.cfg.close_to_tray && self.hwnd != 0 {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            sys::hide_window(self.hwnd);
        }

        egui::Panel::top("top").show(ui, |ui| self.top_bar(ui));
        egui::Panel::right("meters").exact_size(120.0).show(ui, |ui| self.meters(ui));
        egui::Panel::bottom("dynamics").show(ui, |ui| self.dynamics(ui));
        egui::CentralPanel::default().show(ui, |ui| {
            self.eq_presets(ui);
            egui::Panel::bottom("eq_strip")
                .frame(egui::Frame::NONE)
                .show_separator_line(false)
                .show(ui, |ui| EqView::band_strip(ui, &mut self.cfg.params.eq));
            self.eq_view.graph(ui, &mut self.cfg.params.eq);
        });

        let released = !ctx.input(|i| i.pointer.any_down());
        if released && self.engine_key != engine_key(&self.cfg) {
            self.restart_engine();
        }
        if self.cfg.params != self.sent_params {
            *self.shared.params.lock().unwrap_or_else(|e| e.into_inner()) = self.cfg.params;
            self.sent_params = self.cfg.params;
        }
        if released && self.cfg != self.saved {
            match sys::save_config(&self.cfg) {
                Ok(()) => self.saved = self.cfg.clone(),
                Err(e) => self.error = Some(format!("Config not saved: {e}")),
            }
        }
        ctx.request_repaint_after(Duration::from_millis(33));
    }
}
