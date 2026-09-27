//! Tip preparation as a workbench tool.
//!
//! Setup is a form drawn from `AppConfig`'s JSON Schema, with the settings
//! that decide a run at the top and the rest in sections below, plus load
//! and save as TOML. The Run panel is the old Control tab: tip state, the
//! frequency-shift trace with the sharp band, and the pulse voltage
//! history. A thumbnail of the pulse method, the voltage it fires for a
//! shift, sits beside its combo on Setup and in the Run status box, where
//! each measured shift lands on it with the pulse it led to.

use std::path::PathBuf;

use eframe::egui;
use egui_plot::{HLine, Line, LineStyle, Plot, PlotPoints, Points, VLine};

use rusty_tip::config::AppConfig;
use rusty_tip::experiment_log::ToolSchema;
use rusty_tip::routine::{Outcome, run_routine};
use rusty_tip::session::{Job, JobCx, NanonisBackend};
use rusty_tip::spm_error::SpmError;
use rusty_tip::tip_prep::TipPrep;
use rusty_tip::{PolaritySign, PulseMethod};

use super::{SetupCx, Tool};
use crate::connection::ConnectionSettings;
use crate::form::{Beside, SchemaForm};
use crate::run_view::RunView;
use crate::units::{format_si, number};
use crate::widgets::{Note, note, path_field};

/// Tip prep as a [`Job`]: what the session runs.
pub struct TipPrepJob {
    pub config: AppConfig,
}

impl Job for TipPrepJob {
    fn name(&self) -> &str {
        "tip_prep"
    }

    fn log_schema(&self) -> ToolSchema {
        rusty_tip::tip_prep::log_schema()
    }

    fn header_config(&self) -> serde_json::Value {
        serde_json::to_value(&self.config).unwrap_or(serde_json::Value::Null)
    }

    fn run(&mut self, cx: JobCx<'_>) -> Result<Outcome, SpmError> {
        let fs = cx
            .registry
            .get_by_name("freq shift")
            .ok_or_else(|| {
                SpmError::Workflow("the controller has no frequency-shift signal".into())
            })?
            .signal_index();
        let mut routine = TipPrep::new(&self.config, fs);
        run_routine(cx.controller, cx.events, cx.shutdown, &mut routine)
    }
}

/// Series the panel reads off the [`RunView`], by the names the log uses.
const FREQ_SHIFT_SERIES: &str = "stable_read.value";
const CYCLE: &str = "tip_prep/cycle.cycle";
const CYCLE_FREQ_SHIFT: &str = "tip_prep/cycle.freq_shift";
const CYCLE_PULSE: &str = "tip_prep/cycle.pulse_voltage";
const CYCLE_SHARP: &str = "tip_prep/cycle.is_sharp";
const MAX_PULSE: &str = "tip_prep/max_pulse.pulse_voltage";

/// Size of the pulse-method thumbnail: a line's worth of height and a
/// little more, so it sits in a form row.
const SKETCH_SIZE: [f32; 2] = [180.0, 64.0];

/// Radius of the per-measurement markers. Both series are discrete
/// measurements, so they are drawn as points with a connecting line; a bare
/// `Line` renders nothing until the second point arrives.
const MARKER_RADIUS: f32 = 2.5;

/// The config tables the Connection page owns, plus `console`, which only
/// the CLI reads. Not drawn here; the connection tables are written from
/// the page on save and offered to the page on load, `console` is kept as
/// the file had it.
const CONNECTION_SECTIONS: &[&str] = &[
    "nanonis",
    "data_acquisition",
    "experiment_logging",
    "console",
    "tcp_channel_mapping",
];

/// The fields that decide a run, shown above everything else, in order.
const FEATURED: &[&str] = &[
    "tip_prep.sharp_tip_bounds",
    "pulse_method",
    "tip_prep.max_cycles",
    "tip_prep.max_duration_secs",
    "tip_prep.stability.check_stability",
    "tip_prep.stability.stable_tip_allowed_change",
    "tip_prep.initial_bias_v",
    "tip_prep.initial_z_setpoint_a",
    "tip_prep.safe_tip_threshold",
];

pub struct TipPrepTool {
    /// The config file the form was loaded from, or will be saved to.
    path: String,
    /// The config as the form edits it: JSON, SI units, the shape of
    /// `AppConfig`.
    value: serde_json::Value,
    form: SchemaForm,
    message: Option<Note>,
}

impl Default for TipPrepTool {
    fn default() -> Self {
        let schema = serde_json::to_value(schemars::schema_for!(AppConfig))
            .expect("the config schema serializes");
        Self {
            path: String::new(),
            value: serde_json::to_value(AppConfig::default()).unwrap_or(serde_json::Value::Null),
            form: SchemaForm::new(schema),
            message: None,
        }
    }
}

impl TipPrepTool {
    fn set_config(&mut self, config: &AppConfig) {
        self.value = serde_json::to_value(config).unwrap_or(serde_json::Value::Null);
    }

    /// The form's value as a config, validated the way the CLI validates a
    /// file.
    fn parse(&self) -> Result<AppConfig, String> {
        let config: AppConfig =
            serde_json::from_value(self.value.clone()).map_err(|e| e.to_string())?;
        config.validate().map_err(|e| e.to_string())?;
        Ok(config)
    }

    fn validate(&mut self) {
        self.message = Some(match self.parse() {
            Ok(_) => Note::ok("Config is valid"),
            Err(e) => Note::err(e),
        });
    }

    /// Read the file into the form and offer its connection tables to the
    /// Connection page.
    fn load(&mut self, cx: &mut SetupCx) {
        let loaded = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("Cannot read {}: {e}", self.path))
            .and_then(|text| toml::from_str::<AppConfig>(&text).map_err(|e| e.to_string()));
        match loaded {
            Ok(config) => {
                cx.import = Some(connection_of(&config));
                self.set_config(&config);
                self.message = Some(Note::ok(format!("Loaded {}", self.path)));
            }
            Err(e) => self.message = Some(Note::err(e)),
        }
    }

    /// Write the file with the Connection page's settings in its
    /// connection tables, so the same file drives the CLI.
    fn save(&mut self, connection: &Result<ConnectionSettings, String>) {
        if !self.path.to_lowercase().ends_with(".toml") {
            self.path.push_str(".toml");
        }
        let written = connection
            .clone()
            .map_err(|e| format!("Fix the Connection page first: {e}"))
            .and_then(|connection| {
                let mut config = self.parse()?;
                set_connection(&mut config, &connection);
                toml::to_string_pretty(&config).map_err(|e| e.to_string())
            })
            .and_then(|text| {
                std::fs::write(&self.path, text)
                    .map_err(|e| format!("Cannot write {}: {e}", self.path))
            });
        self.message = Some(match written {
            Ok(()) => Note::ok(format!("Saved {}", self.path)),
            Err(e) => Note::err(e),
        });
    }

    /// The sharp window as the form has it now, for the plot.
    fn sharp_bounds(&self) -> Option<(f64, f64)> {
        let b = self.value.get("tip_prep")?.get("sharp_tip_bounds")?;
        Some((b.get(0)?.as_f64()?, b.get(1)?.as_f64()?))
    }

    /// The pulse method as the form has it now.
    fn form_method(&self) -> Option<PulseMethod> {
        let m = self.value.get("pulse_method")?;
        serde_json::from_value(m.clone()).ok()
    }

    /// The pulse method behind a run: the one in the run's log header,
    /// which is also right for a replayed log, else the form's.
    fn pulse_method(&self, view: &RunView) -> Option<PulseMethod> {
        view.header
            .as_ref()
            .and_then(|h| h.config.get("pulse_method"))
            .and_then(|m| serde_json::from_value(m.clone()).ok())
            .or_else(|| self.form_method())
    }
}

impl Tool for TipPrepTool {
    fn id(&self) -> &'static str {
        "tip_prep"
    }

    fn label(&self) -> &str {
        "Tip prep"
    }

    fn setup(&mut self, ui: &mut egui::Ui, cx: &mut SetupCx) {
        // The path on its own line, taking the width there is; the buttons
        // wrap below it, so a narrow window pushes nothing off the edge.
        let mut load = false;
        ui.horizontal(|ui| {
            ui.label("Config file");
            let width = (ui.available_width() - 40.0).max(120.0);
            let (field, picked) = path_field(ui, &mut self.path, width, || {
                rfd::FileDialog::new()
                    .add_filter("TOML", &["toml"])
                    .pick_file()
            });
            let entered = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            load = picked || entered;
        });
        if load {
            self.load(cx);
        }
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(!self.path.is_empty(), egui::Button::new("Reload"))
                .on_hover_text("Read the file again, dropping edits made here")
                .clicked()
            {
                self.load(cx);
            }
            if ui
                .add_enabled(!self.path.is_empty(), egui::Button::new("Save"))
                .on_hover_text(
                    "Write the form to the file, with the Connection page's settings in \
                     its connection tables",
                )
                .clicked()
            {
                self.save(&cx.connection);
            }
            if ui.button("Save as…").clicked()
                && let Some(path) = rfd::FileDialog::new()
                    .add_filter("TOML", &["toml"])
                    .save_file()
            {
                self.path = path.display().to_string();
                self.save(&cx.connection);
            }
            if ui.button("Validate").clicked() {
                self.validate();
            }
            if ui.button("Defaults").clicked() {
                self.set_config(&AppConfig::default());
                self.message = Some(Note::ok("Reset to the built-in defaults"));
            }
        });
        note(ui, &self.message);
        ui.add_space(8.0);

        egui::ScrollArea::vertical().show(ui, |ui| {
            let mut changed = false;
            ui.label(egui::RichText::new("Key settings").strong());
            egui::Frame::group(ui.style()).show(ui, |ui| {
                egui::Grid::new("tip_prep_featured")
                    .num_columns(2)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        let colors = PlotColors::for_theme(ui.visuals().dark_mode);
                        for path in FEATURED {
                            if *path != "pulse_method" {
                                changed |= self.form.render_path(ui, &mut self.value, path);
                                continue;
                            }
                            let method = self.form_method();
                            let bounds = self.sharp_bounds();
                            let sketch: Beside<'_> = Box::new(move |ui: &mut egui::Ui| {
                                method_sketch(
                                    ui,
                                    "pulse_method_setup",
                                    method.as_ref(),
                                    bounds,
                                    &[],
                                    None,
                                    &colors,
                                );
                            });
                            changed |= self.form.render_path_beside(
                                ui,
                                &mut self.value,
                                path,
                                Some(sketch),
                            );
                        }
                    });
            });
            ui.add_space(8.0);
            ui.label(egui::RichText::new("Everything").strong());
            ui.label(
                egui::RichText::new(
                    "Where the controller is and where logs go are set on the Connection \
                     page; Save writes them into the file so the CLI reads the same one.",
                )
                .weak(),
            );
            changed |= self
                .form
                .render_except(ui, &mut self.value, CONNECTION_SECTIONS);
            if changed {
                self.message = None;
            }
        });
    }

    fn job(&self) -> Result<Box<dyn Job>, String> {
        let config = self.parse()?;
        Ok(Box::new(TipPrepJob { config }))
    }

    fn panel(&mut self, ui: &mut egui::Ui, view: &RunView) {
        let cycle = view.latest(CYCLE).unwrap_or(0.0) as usize;
        let phase = view.phase().unwrap_or("");
        let is_sharp = view.latest(CYCLE_SHARP) == Some(1.0);
        let shape = if phase == "stable" {
            "Stable"
        } else if is_sharp {
            "Sharp"
        } else if cycle > 0 {
            "Blunt"
        } else {
            "-"
        };
        let pulses = pulse_history(view);
        let colors = PlotColors::for_theme(ui.visuals().dark_mode);

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                egui::Grid::new("tip_prep_status")
                    .num_columns(4)
                    .spacing([20.0, 4.0])
                    .show(ui, |ui| {
                        ui.label("Tip shape:");
                        ui.label(shape);
                        ui.label("Phase:");
                        ui.label(if phase.is_empty() { "-" } else { phase });
                        ui.end_row();

                        ui.label("Cycle:");
                        ui.label(if cycle > 0 {
                            cycle.to_string()
                        } else {
                            "-".into()
                        });
                        ui.label("Freq shift:");
                        ui.label(
                            view.latest(CYCLE_FREQ_SHIFT)
                                .or_else(|| view.latest(FREQ_SHIFT_SERIES))
                                .map(|f| format_si(f, "Hz"))
                                .unwrap_or_else(|| "-".into()),
                        );
                        ui.end_row();

                        ui.label("Pulse voltage:");
                        ui.label(
                            pulses
                                .last()
                                .map(|p| format_si(p[1], "V"))
                                .unwrap_or_else(|| "-".into()),
                        );
                        ui.label("Sharp band:");
                        ui.label(
                            self.sharp_bounds()
                                .map(|(lo, hi)| format!("{} to {} Hz", number(lo), number(hi)))
                                .unwrap_or_else(|| "-".into()),
                        );
                        ui.end_row();
                    });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (pairs, latest) = response_pairs(view);
                    method_sketch(
                        ui,
                        "pulse_method_run",
                        self.pulse_method(view).as_ref(),
                        self.sharp_bounds(),
                        &pairs,
                        latest,
                        &colors,
                    );
                });
            });
        });

        ui.add_space(6.0);
        ui.label("Freq shift, one point per stable read");
        let fs = view.points(FREQ_SHIFT_SERIES);
        let fs_line =
            Line::new("Freq shift (Hz)", PlotPoints::from(fs.to_vec())).color(colors.freq_shift);
        let fs_marks = Points::new("Measurements", PlotPoints::from(fs.to_vec()))
            .color(colors.freq_shift)
            .radius(MARKER_RADIUS);
        let bounds = self.sharp_bounds();
        Plot::new("tip_prep_freq_shift")
            .height(160.0)
            .allow_drag(false)
            .allow_zoom(false)
            .allow_scroll(false)
            .x_axis_label("Time (s)")
            .y_axis_label("Hz")
            .show(ui, |plot_ui| {
                plot_ui.line(fs_line);
                plot_ui.points(fs_marks);
                if let Some((lower, upper)) = bounds {
                    for (name, y) in [("Lower bound", lower), ("Upper bound", upper)] {
                        plot_ui.hline(
                            HLine::new(name, y)
                                .color(colors.bounds)
                                .style(egui_plot::LineStyle::Dashed { length: 5.0 }),
                        );
                    }
                }
            });

        ui.add_space(6.0);
        ui.label("Pulse voltage, as fired");
        let v_line = Line::new("Pulse voltage (V)", PlotPoints::from(pulses.clone()))
            .color(colors.pulse_voltage);
        let v_marks = Points::new("Pulses", PlotPoints::from(pulses))
            .color(colors.pulse_voltage)
            .radius(MARKER_RADIUS);
        Plot::new("tip_prep_pulses")
            .height(120.0)
            .allow_drag(false)
            .allow_zoom(false)
            .allow_scroll(false)
            .x_axis_label("Time (s)")
            .y_axis_label("V")
            .show(ui, |plot_ui| {
                plot_ui.line(v_line);
                plot_ui.points(v_marks);
            });
    }

    fn prefs(&self) -> serde_json::Value {
        serde_json::json!({ "path": self.path, "config": self.value })
    }

    fn restore(&mut self, prefs: &serde_json::Value) {
        if let Some(path) = prefs.get("path").and_then(|p| p.as_str()) {
            self.path = path.to_string();
        }
        // Only a config that still deserializes is worth restoring; a
        // saved value from an older field layout falls back to the defaults.
        if let Some(saved) = prefs.get("config")
            && let Ok(config) = serde_json::from_value::<AppConfig>(saved.clone())
        {
            self.set_config(&config);
        }
    }
}

/// The connection tables of a config, as the Connection page holds them.
fn connection_of(config: &AppConfig) -> ConnectionSettings {
    ConnectionSettings {
        backend: NanonisBackend::from_config(config),
        log_dir: config
            .experiment_logging
            .enabled
            .then(|| PathBuf::from(&config.experiment_logging.output_path)),
    }
}

/// Put the Connection page's settings into a config's connection tables.
fn set_connection(config: &mut AppConfig, s: &ConnectionSettings) {
    s.backend.write_into(config);
    match &s.log_dir {
        Some(dir) => {
            config.experiment_logging.enabled = true;
            config.experiment_logging.output_path = dir.display().to_string();
        }
        None => config.experiment_logging.enabled = false,
    }
}

/// The pulse method as a thumbnail: no axes, no labels, not interactive.
/// The line is the voltage the method fires for a shift (stepping shows
/// its levels, since where it stands depends on the history), signed by
/// the polarity; the dashed verticals are the sharp window; measured
/// shifts land on it with the pulse each led to, the last one bigger,
/// and the latest reading, which has no pulse yet, as a dotted vertical.
#[allow(clippy::too_many_arguments)]
fn method_sketch(
    ui: &mut egui::Ui,
    id: &str,
    method: Option<&PulseMethod>,
    bounds: Option<(f64, f64)>,
    pairs: &[[f64; 2]],
    latest: Option<f64>,
    colors: &PlotColors,
) {
    let mut span = Span::default();
    for p in pairs {
        span.include(p[0]);
    }
    if let Some((lo, hi)) = bounds {
        span.include(lo);
        span.include(hi);
    }
    if let Some(fs) = latest {
        span.include(fs);
    }
    if let Some(PulseMethod::Linear { linear_clamp, .. }) = method {
        span.include(linear_clamp.0);
        span.include(linear_clamp.1);
    }
    let span = span.padded();
    let curves = method.map(|m| method_lines(m, span)).unwrap_or_default();
    let (earlier, last) = match pairs.split_last() {
        Some((last, earlier)) => (earlier.to_vec(), vec![*last]),
        None => (Vec::new(), Vec::new()),
    };
    let what = match method {
        Some(m) => format!(
            "{} pulse method: voltage against freq shift",
            m.method_name()
        ),
        None => "Pulse method: voltage against freq shift".to_string(),
    };
    Plot::new(id)
        .width(SKETCH_SIZE[0])
        .height(SKETCH_SIZE[1])
        .show_axes(false)
        .show_grid(false)
        .show_x(false)
        .show_y(false)
        .allow_drag(false)
        .allow_zoom(false)
        .allow_scroll(false)
        .allow_boxed_zoom(false)
        .include_x(span.0)
        .include_x(span.1)
        .include_y(0.0)
        .show(ui, |plot_ui| {
            for curve in curves {
                plot_ui.line(
                    Line::new("Method", PlotPoints::from(curve))
                        .color(colors.pulse_voltage)
                        .width(1.5),
                );
            }
            if let Some((lower, upper)) = bounds {
                for (name, x) in [("Lower bound", lower), ("Upper bound", upper)] {
                    plot_ui.vline(
                        VLine::new(name, x)
                            .color(colors.bounds)
                            .style(LineStyle::Dashed { length: 4.0 }),
                    );
                }
            }
            if let Some(fs) = latest {
                plot_ui.vline(
                    VLine::new("Latest reading", fs)
                        .color(colors.freq_shift)
                        .style(LineStyle::Dotted { spacing: 4.0 }),
                );
            }
            plot_ui.points(
                Points::new("Earlier pulses", PlotPoints::from(earlier))
                    .color(colors.freq_shift.gamma_multiply(0.5))
                    .radius(2.0),
            );
            plot_ui.points(
                Points::new("Last pulse", PlotPoints::from(last))
                    .color(colors.freq_shift)
                    .radius(3.5),
            );
        })
        .response
        .on_hover_text(what);
}

/// Each measured shift with the pulse it led to: cycle `k` measures after
/// its pulse, and the method turns that reading into cycle `k + 1`'s
/// pulse. The last reading has no pulse yet and comes back on its own.
fn response_pairs(view: &RunView) -> (Vec<[f64; 2]>, Option<f64>) {
    let shifts = view.points(CYCLE_FREQ_SHIFT);
    let pulses = view.points(CYCLE_PULSE);
    let pairs = shifts
        .iter()
        .zip(pulses.iter().skip(1))
        .map(|(fs, v)| [fs[1], v[1]])
        .collect();
    (pairs, shifts.last().map(|p| p[1]))
}

/// The voltage a method fires for a shift, as polylines over `span`:
/// one for a fixed voltage, one per level for stepping (where it stands
/// depends on the history), and for linear the clamp plateau with the
/// ramp inside it. Signed by the polarity; a random polarity switch adds
/// the mirror image.
fn method_lines(method: &PulseMethod, span: (f64, f64)) -> Vec<Vec<[f64; 2]>> {
    let (polarity, switch) = match method {
        PulseMethod::Fixed {
            polarity,
            random_polarity_switch,
            ..
        }
        | PulseMethod::Stepping {
            polarity,
            random_polarity_switch,
            ..
        }
        | PulseMethod::Linear {
            polarity,
            random_polarity_switch,
            ..
        } => (*polarity, random_polarity_switch),
    };
    let sign = match polarity {
        PolaritySign::Positive => 1.0,
        PolaritySign::Negative => -1.0,
    };
    let (x0, x1) = span;
    let flat = |v: f64| vec![[x0, v], [x1, v]];
    let magnitude: Vec<Vec<[f64; 2]>> = match method {
        PulseMethod::Fixed { voltage, .. } => vec![flat(*voltage)],
        PulseMethod::Stepping {
            voltage_bounds: (lo, hi),
            voltage_steps,
            ..
        } => {
            let steps = (*voltage_steps).max(1) as f64;
            let size = (hi - lo) / steps;
            (0..=*voltage_steps.max(&1))
                .map(|k| flat((lo + f64::from(k) * size).min(*hi)))
                .collect()
        }
        PulseMethod::Linear {
            voltage_bounds: (lo, hi),
            linear_clamp: (f0, f1),
            ..
        } => vec![vec![
            [x0.min(*f0), *hi],
            [*f0, *hi],
            [*f0, *lo],
            [*f1, *hi],
            [x1.max(*f1), *hi],
        ]],
    };
    let mirrored = switch.as_ref().is_some_and(|s| s.enabled);
    let mut lines = Vec::with_capacity(magnitude.len() * if mirrored { 2 } else { 1 });
    for line in magnitude {
        if mirrored {
            lines.push(line.iter().map(|[x, v]| [*x, -sign * v]).collect());
        }
        lines.push(line.into_iter().map(|[x, v]| [x, sign * v]).collect());
    }
    lines
}

/// The x-extent of the response plot, grown to hold every point and
/// padded so nothing sits on the frame.
#[derive(Default)]
struct Span(Option<(f64, f64)>);

impl Span {
    fn include(&mut self, x: f64) {
        self.0 = Some(match self.0 {
            Some((lo, hi)) => (lo.min(x), hi.max(x)),
            None => (x, x),
        });
    }

    fn padded(self) -> (f64, f64) {
        let (lo, hi) = self.0.unwrap_or((-1.0, 1.0));
        let pad = ((hi - lo) * 0.15).max(0.5);
        (lo - pad, hi + pad)
    }
}

/// Every pulse fired: the cycle pulses and the max pulses, each already in
/// time order, merged.
fn pulse_history(view: &RunView) -> Vec<[f64; 2]> {
    let (a, b) = (view.points(CYCLE_PULSE), view.points(MAX_PULSE));
    let mut merged = Vec::with_capacity(a.len() + b.len());
    let (mut i, mut j) = (0, 0);
    while i < a.len() || j < b.len() {
        let take_a = j >= b.len() || (i < a.len() && a[i][0] <= b[j][0]);
        if take_a {
            merged.push(a[i]);
            i += 1;
        } else {
            merged.push(b[j]);
            j += 1;
        }
    }
    merged
}

/// Plot colours for one theme.
#[derive(Clone, Copy)]
struct PlotColors {
    freq_shift: egui::Color32,
    pulse_voltage: egui::Color32,
    bounds: egui::Color32,
}

impl PlotColors {
    /// The dark palette is pale series and faint bounds, which wash out on
    /// white, so light mode gets saturated, darker equivalents and far more
    /// opaque bounds. That is what makes a screenshot survive being printed.
    fn for_theme(dark_mode: bool) -> Self {
        if dark_mode {
            Self {
                freq_shift: egui::Color32::LIGHT_BLUE,
                pulse_voltage: egui::Color32::from_rgb(255, 165, 0),
                bounds: egui::Color32::from_rgba_unmultiplied(0, 255, 0, 80),
            }
        } else {
            Self {
                freq_shift: egui::Color32::from_rgb(0, 84, 159),
                pulse_voltage: egui::Color32::from_rgb(191, 87, 0),
                bounds: egui::Color32::from_rgba_unmultiplied(0, 120, 40, 180),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_tip::config::TcpChannelMapping;

    /// A file's connection tables go into the Connection page and come back
    /// out unchanged, so saving from the workbench cannot lose what the CLI
    /// needs.
    #[test]
    fn connection_tables_round_trip_through_the_page() {
        let mut config = AppConfig::default();
        config.nanonis.host_ip = "192.168.1.10".into();
        config.nanonis.layout_file = Some("a.lyt".into());
        config.data_acquisition.sample_rate = 500;
        config.tcp_channel_mapping = Some(vec![TcpChannelMapping {
            nanonis_index: 76,
            tcp_channel: 3,
        }]);
        let settings = connection_of(&config);
        assert_eq!(settings.backend.host, "192.168.1.10");
        assert_eq!(settings.backend.port, 6501);
        assert_eq!(settings.backend.sample_rate_hz, 500.0);
        assert_eq!(settings.log_dir, Some(PathBuf::from("./experiments")));

        let mut written = AppConfig::default();
        set_connection(&mut written, &settings);
        assert_eq!(connection_of(&written), settings);
        assert_eq!(written.nanonis.host_ip, "192.168.1.10");
        assert_eq!(written.tcp_channel_mapping.unwrap()[0].nanonis_index, 76);
    }

    #[test]
    fn a_page_without_a_log_dir_switches_logging_off_in_the_file() {
        let settings = ConnectionSettings {
            log_dir: None,
            ..connection_of(&AppConfig::default())
        };
        let mut written = AppConfig::default();
        set_connection(&mut written, &settings);
        assert!(!written.experiment_logging.enabled);
        assert_eq!(connection_of(&written).log_dir, None);
    }

    #[test]
    fn pulses_merge_in_time_order() {
        let mut view = RunView::default();
        for (kind, v) in [
            ("tip_prep/cycle", 3.0),
            ("tip_prep/max_pulse", 6.0),
            ("tip_prep/cycle", 3.5),
        ] {
            view.apply_event(&rusty_tip::event::Event::custom(
                kind,
                serde_json::json!({ "pulse_voltage": v }),
            ));
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let pulses = pulse_history(&view);
        let volts: Vec<f64> = pulses.iter().map(|p| p[1]).collect();
        assert_eq!(volts, vec![3.0, 6.0, 3.5]);
        assert!(pulses.windows(2).all(|w| w[0][0] <= w[1][0]));
    }

    #[test]
    fn a_reading_pairs_with_the_pulse_that_followed_it() {
        let mut view = RunView::default();
        for (fs, v) in [(-3.0, 2.0), (-2.0, 3.0), (-8.0, 4.0)] {
            view.apply_event(&rusty_tip::event::Event::custom(
                "tip_prep/cycle",
                serde_json::json!({ "freq_shift": fs, "pulse_voltage": v }),
            ));
        }
        let (pairs, latest) = response_pairs(&view);
        assert_eq!(pairs, vec![[-3.0, 3.0], [-2.0, 4.0]]);
        assert_eq!(latest, Some(-8.0), "the last reading has no pulse yet");
        assert_eq!(response_pairs(&RunView::default()), (Vec::new(), None));
    }

    #[test]
    fn method_lines_follow_the_method() {
        let linear = PulseMethod::Linear {
            voltage_bounds: (2.0, 6.0),
            linear_clamp: (-10.0, -2.0),
            polarity: PolaritySign::Negative,
            random_polarity_switch: None,
        };
        let lines = method_lines(&linear, (-12.0, 0.0));
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0],
            vec![
                [-12.0, -6.0],
                [-10.0, -6.0],
                [-10.0, -2.0],
                [-2.0, -6.0],
                [0.0, -6.0]
            ],
            "max outside the clamp, a ramp inside, signed negative"
        );

        let stepping = PulseMethod::Stepping {
            voltage_bounds: (2.0, 6.0),
            voltage_steps: 4,
            cycles_before_step: 2,
            threshold_value: 0.1,
            polarity: PolaritySign::Positive,
            random_polarity_switch: Some(rusty_tip::RandomPolaritySwitch {
                enabled: true,
                switch_every_n_pulses: 3,
            }),
        };
        let lines = method_lines(&stepping, (-1.0, 1.0));
        assert_eq!(lines.len(), 10, "five levels, each with its mirror image");
        let levels: Vec<f64> = lines.iter().map(|l| l[0][1]).collect();
        assert!(levels.contains(&2.0) && levels.contains(&6.0) && levels.contains(&-6.0));

        let fixed = PulseMethod::Fixed {
            voltage: 4.0,
            polarity: PolaritySign::Positive,
            random_polarity_switch: None,
        };
        assert_eq!(
            method_lines(&fixed, (0.0, 1.0)),
            vec![vec![[0.0, 4.0], [1.0, 4.0]]]
        );
    }
}
