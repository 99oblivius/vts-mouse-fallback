//! The window: a main page with the on/off toggle (its brightness shows the live blend),
//! a settings page, and the per-parameter rules window. Widgets are painted by hand to
//! keep a fixed, compact look.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, Vec2};
use tokio::sync::watch;

use crate::APP;
use crate::audio;
use crate::settings::{self, Choice, Settings};
use crate::vts::Status;

/// Window and taskbar icon; the same artwork the packages install.
const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

// ---- Palette ----------------------------------------------------------------------------

const BG: Color32 = Color32::from_rgb(34, 34, 36);
const INK: Color32 = Color32::from_rgb(228, 228, 232);
const MUTED_INK: Color32 = Color32::from_rgb(148, 148, 156);
const ERROR: Color32 = Color32::from_rgb(214, 96, 96);
const FIELD_BG: Color32 = Color32::from_rgb(24, 24, 26);
const CONTROL_BG: Color32 = Color32::from_rgb(46, 46, 50);
const BUTTON_HOVER: Color32 = Color32::from_rgb(60, 60, 66);
const ICON_HOVER: Color32 = Color32::from_rgb(64, 64, 70);
const SEPARATOR: Color32 = Color32::from_rgb(56, 56, 62);
const METER_BG: Color32 = Color32::from_rgb(28, 28, 32);
const CHECK_OFF: Color32 = Color32::from_rgb(38, 38, 44);
const CHECK_BORDER: Color32 = Color32::from_rgb(96, 96, 104);
const SLIDER_TRACK: Color32 = Color32::from_rgb(30, 30, 34);
const SLIDER_TICK: Color32 = Color32::from_rgb(132, 132, 140);
/// Toggle track when on; also the selected button and filled slider.
const TRACK_ON: Color32 = Color32::from_rgb(52, 112, 214);
/// A source gauge's fill, dark enough to keep `INK` labels readable, and its
/// smoothing-lag band halfway to `CONTROL_BG`.
const GAUGE: Color32 = Color32::from_rgb(104, 104, 112);
const GAUGE_LAG: Color32 = Color32::from_rgb(75, 75, 81);
const TRACK_OFF: Color32 = Color32::from_rgb(168, 106, 26);
const STRIPE_OFF: Color32 = Color32::from_rgb(110, 66, 14);
const TRACK_OUTLINE: Color32 = Color32::from_rgb(18, 18, 20);
const KNOB: Color32 = Color32::from_rgb(242, 244, 248);
const KNOB_SHADOW: Color32 = Color32::from_black_alpha(110);

// ---- Layout -----------------------------------------------------------------------------

/// The main window's fixed size.
const BASE: [f32; 2] = [600.0, 250.0];
const PAGE_MARGIN: i8 = 16;
const ERROR_TEXT_SIZE: f32 = 11.0;
const VERSION_TEXT_SIZE: f32 = 11.0;
const CONTROL_HEIGHT: f32 = 20.0;
const CELL_HEIGHT: f32 = 22.0;
const SCALES: [(&str, f32); 4] = [("50%", 0.5), ("100%", 1.0), ("150%", 1.5), ("300%", 3.0)];
/// Widths of the rules table columns: enable, parameter, source, min, max, smoothing,
/// reset.
const PARAM_COLS: [f32; 7] = [20.0, 108.0, 74.0, 62.0, 62.0, 82.0, 22.0];
const PARAM_WIDTH: f32 = 522.0;
const PARAM_MIN_HEIGHT: f32 = 240.0;
/// Height of the rules window around its table, and a row's height before it is measured.
const PARAM_CHROME: f32 = 84.0;
const PARAM_ROW_ESTIMATE: f32 = 39.0;
/// The mic picker pads names to this many characters so its width never jumps.
const MIC_LABEL_CHARS: usize = 28;
const SYSTEM_DEFAULT: &str = "System default";
/// The smoothing slider snaps to this many steps and draws this many tick intervals.
const SLIDER_STEPS: f64 = 20.0;
const SLIDER_TICKS: usize = 5;
/// Frames to keep re-asserting the fixed window size at startup; some window managers
/// ignore the first requests.
const STARTUP_RESIZE_FRAMES: u8 = 3;
const RESIZE_FRAMES: u8 = 2;

// ---- Timing -----------------------------------------------------------------------------

/// Settings edits are saved once they have been still this long.
const SAVE_DELAY: Duration = Duration::from_millis(400);
/// Redraw interval for the live blend and mic meter.
const REPAINT: Duration = Duration::from_millis(100);
/// Redraw interval while the rules window shows the source gauges.
const GAUGE_REPAINT: Duration = Duration::from_millis(33);

// ---- App --------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Main,
    Settings,
}

#[derive(Clone, Copy)]
enum Icon {
    Gear,
    Cross,
}

struct App {
    /// What the fallback runs with.
    settings: Settings,
    /// What the settings page edits; applied live, except host and port, which apply on
    /// closing the page.
    draft: Settings,
    page: Page,
    status: Arc<Mutex<Status>>,
    settings_tx: watch::Sender<Settings>,
    styled: bool,
    /// When `settings` last changed without being saved.
    dirty_at: Option<Instant>,
    params_open: bool,
    /// Measured height the rules window needs; 0 until first measured.
    params_height: f32,
    /// This frame's copy of `Status::gauges`, kept to reuse its allocation.
    gauges: Vec<(f32, f32)>,
    /// Toggle knob position 0..=1, animated toward the enabled state.
    knob: f32,
    toggle_drag: bool,
    /// Frames left to re-assert window sizes after a zoom or content change.
    resize_frames: u8,
    mic: audio::Mic,
    mic_devices: Vec<String>,
}

pub fn run(
    settings: Settings,
    settings_tx: watch::Sender<Settings>,
    status: Arc<Mutex<Status>>,
    mic: audio::Mic,
) -> Result<(), Box<dyn std::error::Error>> {
    let app = App {
        draft: settings.clone(),
        knob: if settings.enabled { 1.0 } else { 0.0 },
        settings,
        page: Page::Main,
        status,
        settings_tx,
        styled: false,
        dirty_at: None,
        params_open: false,
        params_height: 0.0,
        gauges: Vec::new(),
        toggle_drag: false,
        resize_frames: STARTUP_RESIZE_FRAMES,
        mic,
        mic_devices: Vec::new(),
    };

    // The app id is what Wayland compositors match against the installed desktop entry.
    let mut viewport = egui::ViewportBuilder::default()
        .with_app_id(env!("CARGO_PKG_NAME"))
        .with_inner_size(BASE)
        .with_min_inner_size(BASE)
        .with_max_inner_size(BASE)
        .with_resizable(true)
        .with_transparent(false);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(ICON_PNG) {
        viewport = viewport.with_icon(icon);
    }

    eframe::run_native(
        APP,
        eframe::NativeOptions {
            viewport,
            ..Default::default()
        },
        Box::new(|_cc| Ok(Box::new(app))),
    )?;

    Ok(())
}

impl App {
    /// Applies and saves the draft at once, host and port included.
    fn commit(&mut self) {
        self.settings = self.draft.clone();
        let _ = self.settings_tx.send(self.settings.clone());
        self.settings.save();
        self.dirty_at = None;
    }

    /// Applies the draft live, keeping the running host and port; saving is deferred.
    fn apply_tuning(&mut self) {
        let mut next = self.draft.clone();
        next.host = self.settings.host.clone();
        next.port = self.settings.port;

        if next == self.settings {
            return;
        }

        if next.mic != self.settings.mic {
            self.mic.select(next.mic.clone());
        }

        self.settings = next;
        let _ = self.settings_tx.send(self.settings.clone());
        self.dirty_at = Some(Instant::now());
    }

    fn flush_save(&mut self) {
        if self
            .dirty_at
            .is_some_and(|changed| changed.elapsed() >= SAVE_DELAY)
        {
            self.settings.save();
            self.dirty_at = None;
        }
    }

    fn blend(&self) -> f32 {
        self.status
            .lock()
            .map_or(0.0, |status| status.weight as f32)
    }

    fn error(&self) -> Option<String> {
        if let Some(error) = self.mic.error() {
            return Some(error);
        }

        self.status
            .lock()
            .ok()
            .map(|status| status.error.clone())
            .filter(|error| !error.is_empty())
    }

    // ---- Pages --------------------------------------------------------------------------

    fn main_view(&mut self, ui: &mut egui::Ui) {
        let error = self.error();

        if header(ui, icon_size(ui), error.as_deref()).clicked() {
            self.draft = self.settings.clone();
            self.page = Page::Settings;
        }

        ui.add_space(8.0);

        let (_, change) = blend_toggle(
            ui,
            self.settings.enabled,
            self.blend(),
            &mut self.knob,
            &mut self.toggle_drag,
        );

        if let Some(next) = change {
            self.settings.enabled = next;
            self.draft.enabled = next;
            self.commit();
        }
    }

    fn settings_view(&mut self, ui: &mut egui::Ui) {
        let icon = icon_size(ui);
        let error = self.error();
        let height = ui.available_height();
        let gap = ui.spacing().item_spacing.x;
        let left_width = (ui.available_width() - icon - gap).max(220.0);

        ui.horizontal_top(|ui| {
            ui.allocate_ui_with_layout(
                Vec2::new(left_width, height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    // Claim the full width: the column is otherwise only as wide as its
                    // contents, which shifts the close button off the gear's position.
                    ui.set_min_width(left_width);
                    if let Some(error) = &error {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(error)
                                    .size(ERROR_TEXT_SIZE)
                                    .color(ERROR),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                    }

                    self.settings_grid(ui);

                    ui.add_space((ui.available_height() - 32.0).max(0.0));

                    let width = (ui.available_width() - 12.0).max(0.0);
                    if text_button(ui, Vec2::new(width, 32.0), "Parameters…", false).clicked() {
                        if self.params_open {
                            self.params_open = false;
                        } else {
                            self.mic_devices = audio::devices();
                            self.params_open = true;
                        }
                    }
                },
            );

            ui.allocate_ui_with_layout(
                Vec2::new(icon, height),
                egui::Layout::top_down(egui::Align::Max),
                |ui| {
                    if icon_button(ui, Icon::Cross, icon).clicked() {
                        self.commit();
                        self.page = Page::Main;
                    }

                    ui.add_space(4.0);

                    for (label, scale) in SCALES {
                        let selected = (self.settings.scale - scale).abs() < 0.01;
                        if text_button(ui, Vec2::new(icon, 26.0), label, selected).clicked() {
                            self.settings.scale = scale;
                            self.draft.scale = scale;
                            ui.ctx().set_zoom_factor(scale);
                            self.resize_frames = RESIZE_FRAMES;
                            self.settings.save();
                        }
                    }

                    ui.with_layout(egui::Layout::bottom_up(egui::Align::Max), |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                                    .size(VERSION_TEXT_SIZE)
                                    .color(MUTED_INK),
                            )
                            .extend(),
                        );
                    });
                },
            );
        });

        self.apply_tuning();
    }

    fn settings_grid(&mut self, ui: &mut egui::Ui) {
        egui::Grid::new("settings")
            .num_columns(6)
            .spacing([8.0, 5.0])
            .show(ui, |ui| {
                ui.label("Host");
                field(ui, |ui| {
                    ui.add_sized(
                        [112.0, CONTROL_HEIGHT],
                        egui::TextEdit::singleline(&mut self.draft.host),
                    );
                });
                ui.label("Port");
                field(ui, |ui| {
                    ui.add_sized(
                        [70.0, CONTROL_HEIGHT],
                        egui::DragValue::new(&mut self.draft.port).range(1..=65535),
                    );
                });
                ui.label("Rate");
                number(ui, &mut self.draft.rate_hz, settings::RATE_HZ, " Hz");
                ui.end_row();

                ui.label("Ramp");
                number(ui, &mut self.draft.ramp_ms, settings::RAMP_MS, " ms");
                ui.label("Engage");
                number(
                    ui,
                    &mut self.draft.debounce_lost_ms,
                    settings::DEBOUNCE_MS,
                    " ms",
                );
                ui.label("Release");
                number(
                    ui,
                    &mut self.draft.debounce_found_ms,
                    settings::DEBOUNCE_MS,
                    " ms",
                );
                ui.end_row();

                ui.label("Tracker");
                if cycle_button(ui, 80.0, self.draft.tracker.label(), None)
                    .on_hover_text(
                        "What tracks your face. VTS: VTube Studio's own tracking. \
                         VBridger: VBridger drives the model; pick it whenever VBridger runs.",
                    )
                    .clicked()
                {
                    self.draft.tracker = self.draft.tracker.next();
                }
                ui.end_row();
            });
    }

    fn parameters_window(&mut self, ctx: &egui::Context, refresh: bool) {
        let monitor = ctx.input(|input| input.viewport().monitor_size);
        let measured = if self.params_height > 0.0 {
            self.params_height
        } else {
            PARAM_CHROME + self.draft.rules.len() as f32 * PARAM_ROW_ESTIMATE
        };

        let height = monitor
            .map_or(measured, |size| measured.min(size.y * 0.9))
            .max(PARAM_MIN_HEIGHT);
        let (min, max) = (
            Vec2::new(PARAM_WIDTH, PARAM_MIN_HEIGHT),
            Vec2::new(PARAM_WIDTH, height),
        );

        let viewport = egui::ViewportBuilder::default()
            .with_title("Mouse parameters")
            .with_inner_size(max)
            .with_min_inner_size(min)
            .with_max_inner_size(max)
            .with_transparent(false);

        ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("parameters"),
            viewport,
            |ctx, _class| {
                if refresh {
                    ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(min));
                    ctx.send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(max));
                    ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(max));
                }

                if ctx.input(|input| input.viewport().close_requested()) {
                    self.params_open = false;
                }

                egui::CentralPanel::default()
                    .frame(
                        egui::Frame::NONE
                            .fill(BG)
                            .inner_margin(egui::Margin::same(PAGE_MARGIN)),
                    )
                    .show(ctx, |ui| {
                        self.mic_row(ui);
                        ui.add_space(10.0);

                        let scroll = egui::ScrollArea::both()
                            .auto_shrink([false, false])
                            .show(ui, |ui| self.rules_table(ui));

                        let needed = scroll.content_size.y + PARAM_CHROME;
                        if (needed - self.params_height).abs() > 2.0 {
                            self.params_height = needed;
                            self.resize_frames = RESIZE_FRAMES;
                        }

                        self.apply_tuning();
                    });
            },
        );
    }

    fn mic_row(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.label("Mic");

            let name = self.draft.mic.as_deref().unwrap_or(SYSTEM_DEFAULT);
            let padded: String = format!("{name:<MIC_LABEL_CHARS$}")
                .chars()
                .take(MIC_LABEL_CHARS)
                .collect();
            let label = egui::RichText::new(padded).monospace();
            let devices = self.mic_devices.clone();

            ui.allocate_ui_with_layout(
                Vec2::new(240.0, CELL_HEIGHT),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_max_width(240.0);

                    ui.menu_button(label, |ui| {
                        ui.set_min_width(260.0);

                        egui::ScrollArea::vertical()
                            .max_height(240.0)
                            .show(ui, |ui| {
                                if ui.button(SYSTEM_DEFAULT).clicked() {
                                    self.draft.mic = None;
                                    ui.close();
                                }

                                for device in &devices {
                                    if ui.button(device).clicked() {
                                        self.draft.mic = Some(device.clone());
                                        ui.close();
                                    }
                                }
                            });
                    });
                },
            );

            if ui
                .small_button("rescan")
                .on_hover_text("Rescan input devices")
                .clicked()
            {
                self.mic_devices = audio::devices();
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let level = audio::read(&self.mic.level()).clamp(0.0, 1.0);
                meter(ui, Vec2::new(130.0, 10.0), level);
            });
        });
    }

    fn rules_table(&mut self, ui: &mut egui::Ui) {
        let gap = ui.spacing().item_spacing.x;
        let table_width = PARAM_COLS.iter().sum::<f32>() + gap * (PARAM_COLS.len() - 1) as f32;

        row_separator(ui, table_width);

        for (index, rule) in self.draft.rules.iter_mut().enumerate() {
            let gauge = self.gauges.get(index).copied();
            ui.horizontal(|ui| {
                cell(ui, PARAM_COLS[0], |ui| {
                    if enable_toggle(ui, rule.enabled).clicked() {
                        rule.enabled = !rule.enabled;
                    }
                });
                cell(ui, PARAM_COLS[1], |ui| {
                    ui.add_space(4.0);
                    ui.label(egui::RichText::new(&rule.parameter).monospace().size(12.0));
                });
                cell(ui, PARAM_COLS[2], |ui| {
                    if cycle_button(ui, PARAM_COLS[2] - 4.0, rule.source.label(), gauge)
                        .on_hover_text("Click to cycle source")
                        .clicked()
                    {
                        rule.source = rule.source.next();
                    }
                });
                cell(ui, PARAM_COLS[3], |ui| {
                    ui.add_sized(
                        [PARAM_COLS[3] - 4.0, CONTROL_HEIGHT],
                        egui::DragValue::new(&mut rule.min).speed(0.05),
                    );
                });
                cell(ui, PARAM_COLS[4], |ui| {
                    ui.add_sized(
                        [PARAM_COLS[4] - 4.0, CONTROL_HEIGHT],
                        egui::DragValue::new(&mut rule.max).speed(0.05),
                    );
                });
                cell(ui, PARAM_COLS[5], |ui| {
                    step_slider(ui, PARAM_COLS[5] - 4.0, &mut rule.smoothing);
                });
                cell(ui, PARAM_COLS[6], |ui| {
                    if reset_button(ui).clicked()
                        && let Some(default) = settings::default_rule(&rule.parameter)
                    {
                        *rule = default;
                    }
                });
            });
            row_separator(ui, table_width);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.styled {
            style(ui.ctx());
            let (min, max) = (SCALES[0].1, SCALES[SCALES.len() - 1].1);
            ui.ctx()
                .set_zoom_factor(self.settings.scale.clamp(min, max));
            self.styled = true;
        }

        ui.painter().rect_filled(ui.max_rect(), 0.0, BG);
        ui.ctx().request_repaint_after(if self.params_open {
            GAUGE_REPAINT
        } else {
            REPAINT
        });

        let refresh = self.resize_frames > 0;
        if refresh {
            let base = Vec2::from(BASE);
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::MinInnerSize(base));
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(base));
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::InnerSize(base));
        }

        egui::Frame::NONE
            .inner_margin(egui::Margin::same(PAGE_MARGIN))
            .show(ui, |ui| match self.page {
                Page::Main => self.main_view(ui),
                Page::Settings => self.settings_view(ui),
            });

        self.flush_save();

        if let Ok(mut status) = self.status.lock() {
            status.preview = self.params_open;
            if self.params_open {
                self.gauges.clone_from(&status.gauges);
            }
        }

        if self.params_open {
            self.parameters_window(ui.ctx(), refresh);
        }

        if refresh {
            self.resize_frames -= 1;
        }
    }
}

fn style(ctx: &egui::Context) {
    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        style.visuals = egui::Visuals::dark();
        style.visuals.panel_fill = BG;
        style.visuals.window_fill = BG;
        style.visuals.extreme_bg_color = FIELD_BG;
        style.visuals.override_text_color = Some(INK);

        for widget in [
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
            &mut style.visuals.widgets.open,
            &mut style.visuals.widgets.noninteractive,
        ] {
            widget.expansion = 0.0;
        }
    });
}

/// Side of the gear and close buttons, scaled with the page height.
fn icon_size(ui: &egui::Ui) -> f32 {
    (ui.available_height() * 0.26).clamp(26.0, 56.0)
}

// ---- Widgets ----------------------------------------------------------------------------

/// Runs `add` with field backgrounds darkened, for text and number inputs.
fn field<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.scope(|ui| {
        let visuals = &mut ui.style_mut().visuals;

        for widget in [
            &mut visuals.widgets.inactive,
            &mut visuals.widgets.hovered,
            &mut visuals.widgets.active,
            &mut visuals.widgets.open,
            &mut visuals.widgets.noninteractive,
        ] {
            widget.weak_bg_fill = FIELD_BG;
            widget.bg_fill = FIELD_BG;
        }

        add(ui)
    })
    .inner
}

fn number(ui: &mut egui::Ui, value: &mut u64, range: std::ops::RangeInclusive<u64>, suffix: &str) {
    field(ui, |ui| {
        ui.add(egui::DragValue::new(value).range(range).suffix(suffix));
    });
}

fn icon_button(ui: &mut egui::Ui, icon: Icon, size: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), Sense::click());
    paint_icon(ui.painter(), rect, icon, response.hovered());
    response
}

/// The main page's top row: the error text, if any, and the settings gear.
fn header(ui: &mut egui::Ui, size: f32, error: Option<&str>) -> egui::Response {
    let width = ui.available_width();
    let text_width = (width - size - 10.0).max(0.0);

    let galley = error.map(|text| {
        ui.painter().layout(
            text.to_owned(),
            egui::FontId::proportional(ERROR_TEXT_SIZE),
            ERROR,
            text_width,
        )
    });

    let text_height = galley.as_ref().map_or(0.0, |galley| galley.size().y);
    let height = size.max(text_height);

    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let icon_rect = Rect::from_min_size(
        Pos2::new(rect.right() - size, rect.top() + (height - size) * 0.5),
        Vec2::splat(size),
    );
    let response = ui.interact(icon_rect, ui.scope_id().with("header-icon"), Sense::click());
    paint_icon(ui.painter(), icon_rect, Icon::Gear, response.hovered());

    if let Some(galley) = galley {
        let at = Pos2::new(rect.left(), rect.top() + (height - galley.size().y) * 0.5);
        ui.painter().galley(at, galley, ERROR);
    }

    response
}

/// A fixed-width table cell, padded so every row lines up.
fn cell(ui: &mut egui::Ui, width: f32, contents: impl FnOnce(&mut egui::Ui)) {
    let inner = ui.allocate_ui_with_layout(
        Vec2::new(width, CELL_HEIGHT),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            ui.set_max_width(width);
            contents(ui);
        },
    );

    let used = inner.response.rect.width();
    if used < width {
        ui.add_space(width - used);
    }
}

fn enable_toggle(ui: &mut egui::Ui, enabled: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
    let base = if enabled { Color32::WHITE } else { CHECK_OFF };
    let fill = if response.hovered() {
        tint(base, 1.25)
    } else {
        base
    };

    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, fill);
    painter.rect_stroke(
        rect,
        3.0,
        Stroke::new(1.0, CHECK_BORDER),
        egui::StrokeKind::Inside,
    );

    response
}

fn text_button(ui: &mut egui::Ui, size: Vec2, label: &str, selected: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let fill = if selected {
        TRACK_ON
    } else if response.hovered() {
        BUTTON_HOVER
    } else {
        CONTROL_BG
    };

    ui.painter().rect_filled(rect, 3.0, fill);
    button_label(ui.painter(), rect, label);
    response
}

fn button_label(painter: &egui::Painter, rect: Rect, label: &str) {
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(13.0),
        INK,
    );
}

/// A button showing a `Choice`'s label; clicking advances it. A `gauge` of raw and
/// smoothed 0..=1 fractions fills it from the left: `GAUGE` up to the lower of the two,
/// `GAUGE_LAG` between them, so the dimmer band is the smoothing lag.
fn cycle_button(
    ui: &mut egui::Ui,
    width: f32,
    label: &str,
    gauge: Option<(f32, f32)>,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, CONTROL_HEIGHT), Sense::click());
    let hovered = response.hovered();
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, if hovered { BUTTON_HOVER } else { CONTROL_BG });

    if let Some((raw, smoothed)) = gauge {
        for (fraction, color) in [(raw.max(smoothed), GAUGE_LAG), (raw.min(smoothed), GAUGE)] {
            // NaN fails the comparison and draws nothing.
            if fraction > 0.0 {
                let right = rect.left() + rect.width() * fraction.min(1.0);
                let color = if hovered { tint(color, 1.25) } else { color };
                painter
                    .with_clip_rect(Rect::from_min_max(
                        rect.min,
                        Pos2::new(right, rect.bottom()),
                    ))
                    .rect_filled(rect, 3.0, color);
            }
        }
    }

    button_label(painter, rect, label);
    response
}

fn reset_button(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::click());
    let color = if response.hovered() {
        ui.painter().rect_filled(rect, 4.0, CONTROL_BG);
        INK
    } else {
        MUTED_INK
    };
    paint_reset(ui.painter(), rect.center(), 6.5, color);
    response
}

/// A 0..=1 slider snapping to `SLIDER_STEPS` steps.
fn step_slider(ui: &mut egui::Ui, width: f32, value: &mut f64) {
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, CONTROL_HEIGHT), Sense::click_and_drag());
    let track = Rect::from_min_max(
        Pos2::new(rect.left() + 2.0, rect.center().y - 2.0),
        Pos2::new(rect.right() - 2.0, rect.center().y + 2.0),
    );

    if (response.dragged() || response.clicked())
        && let Some(position) = response.interact_pointer_pos()
    {
        let fraction = ((position.x - track.left()) / track.width()).clamp(0.0, 1.0);
        *value = ((f64::from(fraction) * SLIDER_STEPS).round() / SLIDER_STEPS).clamp(0.0, 1.0);
    }

    let fraction = (*value as f32).clamp(0.0, 1.0);
    let painter = ui.painter();
    painter.rect_filled(track, 2.0, SLIDER_TRACK);

    if fraction > 0.0 {
        painter.rect_filled(
            Rect::from_min_max(
                track.min,
                Pos2::new(track.left() + track.width() * fraction, track.bottom()),
            ),
            2.0,
            TRACK_ON,
        );
    }

    for step in 0..=SLIDER_TICKS {
        let x = track.left() + track.width() * (step as f32 / SLIDER_TICKS as f32);
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(x, track.center().y - 4.0),
                Pos2::new(x + 1.0, track.center().y + 4.0),
            ),
            0.0,
            SLIDER_TICK,
        );
    }

    painter.circle_filled(
        Pos2::new(track.left() + track.width() * fraction, rect.center().y),
        5.0,
        KNOB,
    );
}

fn meter(ui: &mut egui::Ui, size: Vec2, level: f32) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 3.0, METER_BG);
    painter.rect_filled(
        Rect::from_min_size(rect.min, Vec2::new(rect.width() * level, rect.height())),
        3.0,
        TRACK_ON,
    );
}

fn row_separator(ui: &mut egui::Ui, width: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 5.0), Sense::hover());
    ui.painter().rect_filled(
        Rect::from_min_max(
            Pos2::new(rect.left(), rect.bottom() - 1.0),
            Pos2::new(rect.right(), rect.bottom()),
        ),
        0.0,
        SEPARATOR,
    );
}

/// The main on/off toggle. Clicking flips it; dragging the knob past halfway does too.
/// Its brightness follows `blend`, the fallback's current weight. Returns the requested
/// state when it changed.
fn blend_toggle(
    ui: &mut egui::Ui,
    enabled: bool,
    blend: f32,
    knob: &mut f32,
    dragging: &mut bool,
) -> (egui::Response, Option<bool>) {
    let height = (ui.available_height() - 2.0).clamp(64.0, 160.0);
    let (rect, response) = ui.allocate_exact_size(
        Vec2::new(ui.available_width(), height),
        Sense::click_and_drag(),
    );

    let radius = rect.height() * 0.5;
    let travel = (rect.width() - rect.height()).max(1.0);
    let mut change = None;

    if response.drag_started() {
        *dragging = true;
    }

    if response.dragged()
        && let Some(position) = response.interact_pointer_pos()
    {
        *knob = ((position.x - rect.left() - radius) / travel).clamp(0.0, 1.0);
    }

    if response.drag_stopped() && *dragging {
        *dragging = false;
        let want = *knob > 0.5;
        if want != enabled {
            change = Some(want);
        }
    } else if response.clicked() {
        change = Some(!enabled);
    }

    let target = if change.unwrap_or(enabled) { 1.0 } else { 0.0 };

    if !*dragging {
        let delta = target - *knob;
        if delta.abs() > 0.002 {
            *knob += delta * 0.35;
            ui.ctx().request_repaint();
        } else {
            *knob = target;
        }
    }

    let brightness = 0.45 + 0.55 * blend.clamp(0.0, 1.0);
    let painter = ui.painter();
    let track = if enabled { TRACK_ON } else { TRACK_OFF };
    let stripe = if enabled { TRACK_ON } else { STRIPE_OFF };

    painter.rect_filled(rect, radius, tint(track, brightness));
    paint_stripes(painter, rect, radius, tint(stripe, brightness));

    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, TRACK_OUTLINE),
        egui::StrokeKind::Inside,
    );

    let knob_radius = (radius - 8.0).max(4.0);
    let knob_center = Pos2::new(rect.left() + radius + travel * *knob, rect.center().y);

    painter.circle_filled(
        knob_center + Vec2::new(0.0, 1.0),
        knob_radius + 2.0,
        KNOB_SHADOW,
    );
    painter.circle_filled(knob_center, knob_radius, KNOB);
    painter.circle_stroke(
        knob_center,
        (knob_radius - 2.0).max(1.0),
        Stroke::new(3.0, track),
    );

    (response, change)
}

// ---- Painting ---------------------------------------------------------------------------

fn paint_icon(painter: &egui::Painter, rect: Rect, icon: Icon, hovered: bool) {
    let size = rect.width();
    let background = if hovered { ICON_HOVER } else { CONTROL_BG };
    painter.rect_filled(rect, size * 0.28, background);

    match icon {
        Icon::Gear => paint_gear(painter, rect.center(), size * 0.27, INK, background),
        Icon::Cross => paint_cross(painter, rect.center(), size * 0.24, INK),
    }
}

/// Diagonal stripes across the toggle track, clipped to its rounded shape.
fn paint_stripes(painter: &egui::Painter, rect: Rect, radius: f32, color: Color32) {
    let bar = 48.0;
    let period = 96.0;
    let direction = Vec2::new(1.0, -1.0).normalized();
    let normal = Vec2::new(1.0, 1.0).normalized();
    let reach = (rect.width() + rect.height()) * 1.5;
    let clip = stadium(rect, radius);

    let mut offset = -reach;
    while offset < reach {
        let (near, far) = (offset, offset + bar);
        let band = vec![
            rect.center() + normal * near - direction * reach,
            rect.center() + normal * far - direction * reach,
            rect.center() + normal * far + direction * reach,
            rect.center() + normal * near + direction * reach,
        ];

        let clipped = clip_polygon(&band, &clip);
        if clipped.len() >= 3 {
            painter.add(egui::Shape::convex_polygon(clipped, color, Stroke::NONE));
        }

        offset += period;
    }
}

fn paint_reset(painter: &egui::Painter, center: Pos2, radius: f32, color: Color32) {
    use std::f32::consts::TAU;

    let start = -0.6f32;
    let sweep = TAU * 0.78;
    let steps = 22;
    let stroke = Stroke::new(1.5, color);

    let points = (0..=steps)
        .map(|step| {
            let angle = start + sweep * (step as f32 / steps as f32);
            center + Vec2::new(radius * angle.cos(), radius * angle.sin())
        })
        .collect();
    painter.add(egui::Shape::line(points, stroke));

    let end = start + sweep;
    let tip = center + Vec2::new(radius * end.cos(), radius * end.sin());
    let tangent = Vec2::new(-end.sin(), end.cos());
    let normal = Vec2::new(end.cos(), end.sin());

    painter.add(egui::Shape::convex_polygon(
        vec![tip + tangent * 4.5, tip + normal * 3.0, tip - normal * 3.0],
        color,
        Stroke::NONE,
    ));
}

fn paint_gear(painter: &egui::Painter, center: Pos2, radius: f32, color: Color32, hole: Color32) {
    use std::f32::consts::TAU;

    let teeth = 8;
    let inner = radius * 0.66;
    let half = TAU / teeth as f32 * 0.30;
    let point = |r: f32, a: f32| center + Vec2::new(r * a.cos(), r * a.sin());

    for tooth in 0..teeth {
        let angle = tooth as f32 * TAU / teeth as f32;
        let (a0, a1) = (angle - half, angle + half);

        painter.add(egui::Shape::convex_polygon(
            vec![
                point(inner, a0),
                point(radius, a0),
                point(radius, a1),
                point(inner, a1),
            ],
            color,
            Stroke::NONE,
        ));
    }

    painter.circle_filled(center, inner, color);
    painter.circle_filled(center, inner * 0.42, hole);
}

fn paint_cross(painter: &egui::Painter, center: Pos2, half: f32, color: Color32) {
    let stroke = Stroke::new((half * 0.34).max(1.5), color);
    painter.line_segment(
        [
            center + Vec2::new(-half, -half),
            center + Vec2::new(half, half),
        ],
        stroke,
    );
    painter.line_segment(
        [
            center + Vec2::new(-half, half),
            center + Vec2::new(half, -half),
        ],
        stroke,
    );
}

/// Outline of a rounded-end rectangle as a convex polygon.
fn stadium(rect: Rect, radius: f32) -> Vec<Pos2> {
    use std::f32::consts::{FRAC_PI_2, PI};

    let steps = 16;
    let r = radius.min(rect.height() * 0.5);
    let cy = rect.center().y;
    let mut points = Vec::with_capacity((steps + 1) * 2);

    for (cx, start) in [(rect.right() - r, -FRAC_PI_2), (rect.left() + r, FRAC_PI_2)] {
        for step in 0..=steps {
            let angle = start + (step as f32 / steps as f32) * PI;
            points.push(Pos2::new(cx + r * angle.cos(), cy + r * angle.sin()));
        }
    }

    points
}

/// Sutherland–Hodgman: `subject` clipped to the convex polygon `clip`, either winding.
fn clip_polygon(subject: &[Pos2], clip: &[Pos2]) -> Vec<Pos2> {
    let mut area = 0.0;
    for index in 0..clip.len() {
        let a = clip[index];
        let b = clip[(index + 1) % clip.len()];
        area += a.x * b.y - b.x * a.y;
    }
    let sign = if area >= 0.0 { 1.0 } else { -1.0 };

    let mut output = subject.to_vec();

    for index in 0..clip.len() {
        if output.is_empty() {
            break;
        }

        let a = clip[index];
        let b = clip[(index + 1) % clip.len()];
        let edge = b - a;
        let inside =
            |point: Pos2| sign * (edge.x * (point.y - a.y) - edge.y * (point.x - a.x)) >= 0.0;

        let input = output;
        output = Vec::with_capacity(input.len() + 2);

        for position in 0..input.len() {
            let current = input[position];
            let previous = input[(position + input.len() - 1) % input.len()];
            let (current_in, previous_in) = (inside(current), inside(previous));

            if current_in != previous_in
                && let Some(point) = line_intersection(previous, current, a, b)
            {
                output.push(point);
            }
            if current_in {
                output.push(current);
            }
        }
    }

    output
}

/// Where the line through `p0`, `p1` crosses the line through `q0`, `q1`.
fn line_intersection(p0: Pos2, p1: Pos2, q0: Pos2, q1: Pos2) -> Option<Pos2> {
    let ray = p1 - p0;
    let edge = q1 - q0;
    let denominator = ray.x * edge.y - ray.y * edge.x;

    if denominator.abs() < 1e-6 {
        return None;
    }

    let t = ((q0.x - p0.x) * edge.y - (q0.y - p0.y) * edge.x) / denominator;
    Some(p0 + ray * t)
}

fn tint(color: Color32, factor: f32) -> Color32 {
    let scale = |value: u8| ((f32::from(value) * factor).min(255.0)) as u8;
    Color32::from_rgb(scale(color.r()), scale(color.g()), scale(color.b()))
}

#[cfg(test)]
mod tests {
    use super::*;

    type Widget = fn(&mut egui::Ui) -> egui::Response;

    /// Lays out `widget` twice (egui settles hover on the second pass) with the pointer at
    /// `hover`; returns the size it took and whether it registered the hover.
    fn measure(hover: Option<Pos2>, widget: Widget) -> (Vec2, bool) {
        let ctx = egui::Context::default();
        let mut result = (Vec2::ZERO, false);

        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(400.0, 200.0))),
                events: hover.map(egui::Event::PointerMoved).into_iter().collect(),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                let response = widget(ui);
                result = (response.rect.size(), response.hovered());
            })
            .textures_delta
            .clear();
        }
        result
    }

    #[test]
    fn widgets_keep_their_size_when_hovered() {
        let widgets: [(&str, Widget); 2] = [
            ("text button", |ui| {
                text_button(ui, Vec2::new(72.0, 26.0), "100%", false)
            }),
            ("enable toggle", |ui| enable_toggle(ui, true)),
        ];

        for (name, widget) in widgets {
            let (idle, idle_hovered) = measure(None, widget);
            let (hovered, was_hovered) = measure(Some(Pos2::new(9.0, 9.0)), widget);

            assert!(!idle_hovered && was_hovered, "{name}: hover not registered");
            assert_eq!(idle, hovered, "{name} changed size on hover");
        }
    }
}
