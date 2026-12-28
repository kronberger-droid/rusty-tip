//! The O-tip job as a workbench tool: tip after tip, each by tip prep and
//! pickup in turn, with its fingerprint.
//!
//! Setup has the parameters an operator sets for a run: biases, setpoints,
//! the Z controller preset, scan and dip sizes. Everything else is in the
//! file, and folded away below. The Run panel shows two scans side by side:
//! the topography of the latest scan, which after a dip is the one the tip is
//! checked on, and the fingerprint as it is taken line by line.

use eframe::egui;

use rusty_tip::experiment_log::LogEvent;
use rusty_tip::fingerprint::{EndEvent as FingerprintEndEvent, FingerprintConfig, LineEvent};
use rusty_tip::o_tip::{OTipConfig, OTipJob, Tally, TipEvent};
use rusty_tip::pickup::{CloseUpEvent, EndEvent as PickupEndEvent, ImageEvent, StateEvent};
use rusty_tip::routine::FinishedEvent;
use rusty_tip::session::Job;

use super::tip_prep::{CONNECTION_SECTIONS, ZPresetPick, connection_of, set_connection};
use super::{SetupCx, Tool, load_toml, save_toml};
use crate::connection::ConnectionSettings;
use crate::form::SchemaForm;
use crate::run_view::RunView;
use crate::units::format_si;
use crate::widgets::{Note, Palette, note, path_field, section, stat};

/// What an operator sets for a run, by what it is for, in order.
const SECTIONS: &[(&str, &[&str])] = &[
    (
        "Run",
        &[TIPS, "o_tip.max_rounds", "o_tip.max_duration_secs"],
    ),
    (
        "Tip preparation",
        &[
            "tip_prep.initial_bias_v",
            "tip_prep.initial_z_setpoint_a",
            Z_PRESET,
            "tip_prep.sharp_tip_bounds",
        ],
    ),
    (
        "Scan and dip",
        &[
            "pickup.bias_v",
            "pickup.z_setpoint_a",
            "pickup.scan_size_m",
            "pickup.scan_speed_m_s",
            "pickup.first_depth_m",
            "pickup.max_depth_m",
        ],
    ),
];

/// Drawn as a choice between one tip and tip after tip, not as a number.
const TIPS: &str = "o_tip.tips";

/// Drawn as a pick of the preset file's Z presets, not by the form.
const Z_PRESET: &str = "tip_prep.z_controller_preset";

/// The same for the fingerprint, inside its table.
const FINGERPRINT: &[&str] = &["scan_bias_v", "scan_speed_m_s", "step_m", "max_approach_m"];

/// The close-up a fingerprint needs: the shortest that holds every step, on
/// a grid of 0.1 nm.
fn close_up_for(fingerprint: &FingerprintConfig) -> f64 {
    (fingerprint.frame_height_m() * 1e10).ceil() / 1e10
}

/// What a fresh form holds: the defaults, taking fingerprints, as
/// `configs/o_tip.toml` does.
fn defaults() -> OTipConfig {
    let mut config = OTipConfig::default();
    let fingerprint = FingerprintConfig::default();
    config.pickup.close_up_height_m = close_up_for(&fingerprint);
    config.pickup.fingerprint = Some(fingerprint);
    config
}

pub struct OTipTool {
    /// The config file the form was loaded from, or will be saved to.
    path: String,
    /// The config as the form edits it: JSON, SI units, the shape of
    /// `OTipConfig`.
    value: serde_json::Value,
    form: SchemaForm,
    message: Option<Note>,
    z_preset: ZPresetPick,
    shown: Shown,
}

impl Default for OTipTool {
    fn default() -> Self {
        let schema = serde_json::to_value(schemars::schema_for!(OTipConfig))
            .expect("the config schema serializes");
        Self {
            path: String::new(),
            value: serde_json::to_value(defaults()).unwrap_or(serde_json::Value::Null),
            form: SchemaForm::new(schema),
            message: None,
            z_preset: ZPresetPick::default(),
            shown: Shown::default(),
        }
    }
}

impl OTipTool {
    fn set_config(&mut self, config: &OTipConfig) {
        self.value = serde_json::to_value(config).unwrap_or(serde_json::Value::Null);
    }

    /// The form's value as a config, validated the way `o-tip` validates a
    /// file.
    fn parse(&self) -> Result<OTipConfig, String> {
        let config: OTipConfig =
            serde_json::from_value(self.value.clone()).map_err(|e| e.to_string())?;
        config.validate()?;
        Ok(config)
    }

    /// What a file is written with and a run started with: the form, with
    /// the Connection page's settings in its connection tables.
    fn config(
        &self,
        connection: &Result<ConnectionSettings, String>,
    ) -> Result<OTipConfig, String> {
        let connection = connection
            .as_ref()
            .map_err(|e| format!("Fix the Connection page first: {e}"))?;
        let mut config = self.parse()?;
        set_connection(&mut config.app, connection);
        Ok(config)
    }

    /// Read the file into the form and offer its connection tables to the
    /// Connection page.
    fn load(&mut self, cx: &mut SetupCx<'_>) {
        let loaded = load_toml::<OTipConfig>(&self.path)
            .and_then(|config| config.validate().map(|()| config));
        match loaded {
            Ok(config) => {
                cx.import = Some(connection_of(&config.app));
                self.set_config(&config);
                self.message = Some(Note::ok(format!("Loaded {}", self.path)));
            }
            Err(e) => self.message = Some(Note::err(e)),
        }
    }

    /// Write the file with the Connection page's settings in its
    /// connection tables, so the same file drives the CLI.
    fn save(&mut self, connection: &Result<ConnectionSettings, String>) {
        let written = self
            .config(connection)
            .and_then(|config| save_toml(&mut self.path, &config));
        self.message = Some(match written {
            Ok(()) => Note::ok(format!("Saved {}", self.path)),
            Err(e) => Note::err(e),
        });
    }

    /// A box of fields, one a row, by their dotted paths.
    fn rows<'a>(
        &mut self,
        ui: &mut egui::Ui,
        id: &str,
        paths: impl Iterator<Item = &'a str>,
        connection: &Result<ConnectionSettings, String>,
    ) -> bool {
        let mut changed = false;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::Grid::new(id)
                .num_columns(2)
                .min_col_width(LABEL_WIDTH)
                .spacing([16.0, 6.0])
                .show(ui, |ui| {
                    for path in paths {
                        changed |= if path == TIPS {
                            tips_row(ui, &mut self.value)
                        } else if path == Z_PRESET {
                            (self.z_preset).row(ui, &mut self.value, connection, true)
                        } else {
                            self.form.render_path(ui, &mut self.value, path)
                        };
                    }
                });
        });
        changed
    }

    /// Whether a fingerprint is taken, as a checkbox. Switching it on makes
    /// room for the close-up it needs.
    fn fingerprint_switch(&mut self, ui: &mut egui::Ui) -> bool {
        let set = |value: &serde_json::Value| {
            (value.pointer("/pickup/fingerprint")).is_some_and(|table| !table.is_null())
        };
        let mut on = set(&self.value);
        let switch = ui
            .checkbox(
                &mut on,
                "Take the fingerprint of a tip that passed the check",
            )
            .on_hover_text(
                "Without it a tip counts as an O tip once its frequency shift is in \
                 bounds after a dip, and nothing tells it from a metal tip.",
            );
        if !switch.changed() {
            return false;
        }
        let Some(pickup) = self.value.get_mut("pickup").and_then(|p| p.as_object_mut()) else {
            return false;
        };
        if on {
            let fingerprint = FingerprintConfig::default();
            let room = close_up_for(&fingerprint);
            let has = pickup.get("close_up_height_m").and_then(|h| h.as_f64());
            if has.is_none_or(|has| has < room) {
                pickup.insert("close_up_height_m".into(), room.into());
            }
            let table = serde_json::to_value(fingerprint).unwrap_or(serde_json::Value::Null);
            pickup.insert("fingerprint".into(), table);
        } else {
            pickup.insert("fingerprint".into(), serde_json::Value::Null);
        }
        true
    }

    /// The form: what an operator sets, then everything else folded away.
    fn render_form(
        &mut self,
        ui: &mut egui::Ui,
        connection: &Result<ConnectionSettings, String>,
    ) -> bool {
        let mut changed = false;
        for (title, paths) in SECTIONS {
            section(ui, title, None);
            changed |= self.rows(ui, title, paths.iter().copied(), connection);
        }

        section(
            ui,
            "Fingerprint",
            Some(
                "A close-up of a band with the Z loop off, the tip a step nearer after \
                 every period along the rows. The oxygen repels an O tip and not a \
                 metal one.",
            ),
        );
        changed |= self.fingerprint_switch(ui);
        let paths: Vec<String> = (FINGERPRINT.iter())
            .map(|field| format!("pickup.fingerprint.{field}"))
            .collect();
        if self.value.pointer("/pickup/fingerprint/bias_v").is_some() {
            changed |= self.rows(
                ui,
                "Fingerprint",
                paths.iter().map(String::as_str),
                connection,
            );
        }

        ui.add_space(10.0);
        // What is drawn above, and the fingerprint's own table: the rest of
        // it is in the file.
        let mut hidden: Vec<&str> = CONNECTION_SECTIONS.to_vec();
        hidden.extend(SECTIONS.iter().flat_map(|(_, paths)| paths.iter()));
        hidden.extend(["o_tip", "pickup.fingerprint"]);
        egui::CollapsingHeader::new("Everything else")
            .id_salt("o_tip_rest")
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(
                        "The rest of the config, as the file has it. Where the controller \
                         is and where logs go are set on the Connection page.",
                    )
                    .weak(),
                );
                changed |= self.form.render_except(ui, &mut self.value, &hidden);
            });
        changed
    }
}

/// Width of the label column of every box of the form, so they line up.
const LABEL_WIDTH: f32 = 150.0;

impl Tool for OTipTool {
    fn id(&self) -> &'static str {
        "o_tip"
    }

    fn label(&self) -> &str {
        "O tip"
    }

    fn setup(&mut self, ui: &mut egui::Ui, cx: &mut SetupCx<'_>) {
        let mut load = false;
        ui.horizontal(|ui| {
            ui.label("Config file");
            let width = (ui.available_width() - 60.0).max(120.0);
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
                .add_enabled(!self.path.is_empty(), egui::Button::new("Re-read file"))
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
                self.message = Some(match self.parse() {
                    Ok(_) => Note::ok("Config is valid"),
                    Err(e) => Note::err(e),
                });
            }
            if ui.button("Defaults").clicked() {
                self.set_config(&defaults());
                self.message = Some(Note::ok("Reset to the built-in defaults"));
            }
        });
        note(ui, &self.message);
        ui.add_space(8.0);

        // As wide as the page, so the scroll bar is at its edge and not
        // over the boxes.
        let page = egui::ScrollArea::vertical().auto_shrink([false, true]);
        page.show(ui, |ui| {
            if self.render_form(ui, &cx.connection) {
                self.message = None;
            }
        });
    }

    fn job(&self, connection: &Result<ConnectionSettings, String>) -> Result<Box<dyn Job>, String> {
        Ok(Box::new(OTipJob::new(self.config(connection)?)))
    }

    fn panel(&mut self, ui: &mut egui::Ui, view: &RunView) {
        self.shown.follow(ui.ctx(), view);
        let run = &self.shown.progress;
        let colors = Palette::for_theme(ui.visuals().dark_mode);
        let big = |text: String| egui::RichText::new(text).size(24.0).strong();
        let value = |text: String| egui::RichText::new(text).size(16.0).monospace();
        let dash = || "-".to_string();

        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 28.0;
                let tip = match (run.tip, run.tips) {
                    (0, _) => dash(),
                    (tip, Some(of)) => format!("{tip} of {of}"),
                    (tip, None) => tip.to_string(),
                };
                stat(ui, "Tip", big(tip));
                stat(
                    ui,
                    "Passed",
                    big(run.tally.passed.to_string()).color(colors.bounds.to_opaque()),
                );
                stat(ui, "Unverified", big(run.tally.unverified.to_string()))
                    .on_hover_text("Finished, but no fingerprint vouches for the tip");
                stat(
                    ui,
                    "Out of rounds",
                    big(run.tally.out_of_rounds.to_string()),
                );
                let doing = if view.finish.is_some() {
                    "ended".to_string()
                } else {
                    run.doing.clone().unwrap_or_else(dash)
                };
                stat(ui, "Doing", value(doing.replace('_', " ")));
                let last = run.last_pickup.clone().unwrap_or_else(dash);
                stat(ui, "Last pickup", value(last.replace('_', " ")));
            });
        });
        ui.add_space(4.0);

        let gap = ui.spacing().item_spacing.x;
        // Clear of the scroll bar, which floats over the right edge.
        let side = ((ui.available_width() - gap) / 2.0 - 8.0).clamp(120.0, 450.0);
        ui.horizontal_top(|ui| {
            scan_window(
                ui,
                "Scan",
                "The topography of the latest scan, levelled. After a dip it is the one \
                 the tip is checked on.",
                side,
                self.shown.scan.as_ref().map(|(_, picture)| picture),
                "no scan yet",
            );
            scan_window(
                ui,
                "Fingerprint",
                "The frequency shift of the close-up, Z loop off, as its lines come in \
                 from the bottom, each line about its own median. The tip is a step \
                 nearer after every period along the rows, so the rows of an O tip \
                 turn from dark to bright on the way up.",
                side,
                self.shown.fingerprint.as_ref().map(|(_, picture)| picture),
                "no fingerprint yet",
            );
        });

        if !run.made.is_empty() {
            section(ui, "Tips", Some("Every tip the job is done with"));
            egui::Grid::new("o_tip_made")
                .num_columns(5)
                .striped(true)
                .spacing([24.0, 4.0])
                .show(ui, |ui| {
                    for head in ["Tip", "Ended", "Rounds", "Fingerprint", "Nearer by"] {
                        ui.label(egui::RichText::new(head).weak());
                    }
                    ui.end_row();
                    for tip in &run.made {
                        ui.label(tip.tip.to_string());
                        ui.label(tip.end.map_or("out of rounds".into(), name));
                        ui.label(tip.rounds.to_string());
                        ui.label(tip.fingerprint.map_or_else(dash, name));
                        ui.label(tip.depth_m.map_or_else(dash, |m| format_si(m, "m")));
                        ui.end_row();
                    }
                });
        }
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
            && let Ok(config) = serde_json::from_value::<OTipConfig>(saved.clone())
        {
            self.set_config(&config);
        }
    }
}

/// `o_tip.tips` as the choice it is at the instrument: one run that ends
/// with the first tip made, or tip after tip, and then how many.
fn tips_row(ui: &mut egui::Ui, value: &mut serde_json::Value) -> bool {
    let tips = (value.pointer("/o_tip/tips"))
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1);
    let (mut after, mut count) = (tips > 1, tips.max(2));
    ui.label("Make");
    ui.horizontal(|ui| {
        ui.selectable_value(&mut after, false, "one tip")
            .on_hover_text("The run ends with the first tip that is finished, and leaves it on.");
        ui.selectable_value(&mut after, true, "tip after tip")
            .on_hover_text(
                "A pulse takes a finished tip off and the next one is made, in a new \
                 area. The last one stays on.",
            );
        if after {
            ui.add(
                egui::DragValue::new(&mut count)
                    .range(2..=999)
                    .suffix(" tips"),
            );
        }
    });
    ui.end_row();
    let now = if after { count } else { 1 };
    if now == tips {
        return false;
    }
    value["o_tip"]["tips"] = now.into();
    true
}

/// A unit variant as the log names it, with spaces.
fn name<T: serde::Serialize>(variant: T) -> String {
    match serde_json::to_value(variant) {
        Ok(serde_json::Value::String(name)) => name.replace('_', " "),
        _ => "-".into(),
    }
}

/// A custom event as the view keeps it: its time and its data.
type Row = (f64, serde_json::Value);

/// The data of a row as its event, without a copy of it.
fn read<T: serde::de::DeserializeOwned>(data: &serde_json::Value) -> Option<T> {
    T::deserialize(data).ok()
}

/// Every event of a kind in the view that reads as one, with its time.
fn events<T>(view: &RunView) -> impl DoubleEndedIterator<Item = (f64, T)> + '_
where
    T: LogEvent + serde::de::DeserializeOwned,
{
    let rows = view.custom(T::KIND).iter();
    rows.filter_map(|(at, data)| Some((*at, read(data)?)))
}

/// One of the two windows: a title, the picture in a square as large as
/// its frame fits, and a line about it.
fn scan_window(
    ui: &mut egui::Ui,
    title: &str,
    help: &str,
    side: f32,
    picture: Option<&Picture>,
    empty: &str,
) {
    ui.vertical(|ui| {
        ui.set_width(side);
        ui.label(egui::RichText::new(title).heading().size(17.0))
            .on_hover_text(help);
        let (square, _) = ui.allocate_exact_size(egui::Vec2::splat(side), egui::Sense::hover());
        let painter = ui.painter_at(square);
        painter.rect_filled(square, 2.0, ui.visuals().extreme_bg_color);
        let Some(picture) = picture else {
            painter.text(
                square.center(),
                egui::Align2::CENTER_CENTER,
                empty,
                egui::FontId::proportional(14.0),
                ui.visuals().weak_text_color(),
            );
            ui.label("");
            return;
        };
        let frame = egui::Rect::from_center_size(square.center(), picture.fit(side));
        // The lines there are fill the frame from its bottom.
        let top = frame.bottom() - frame.height() * picture.filled;
        let drawn = egui::Rect::from_min_max(egui::pos2(frame.left(), top), frame.max);
        let whole = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        painter.image(picture.texture.id(), drawn, whole, egui::Color32::WHITE);
        painter.rect_stroke(
            frame,
            0.0,
            ui.visuals().widgets.noninteractive.bg_stroke,
            egui::StrokeKind::Inside,
        );
        ui.label(egui::RichText::new(&picture.caption).weak());
    });
}

/// A scan as the panel draws it.
struct Picture {
    texture: egui::TextureHandle,
    /// Width of the frame over its height.
    aspect: f32,
    /// The part of the frame the texture covers, from the bottom: 1 for a
    /// finished scan.
    filled: f32,
    caption: String,
}

impl Picture {
    /// The size of the frame in a square of `side`, as large as fits.
    fn fit(&self, side: f32) -> egui::Vec2 {
        if self.aspect >= 1.0 {
            egui::vec2(side, side / self.aspect)
        } else {
            egui::vec2(side * self.aspect, side)
        }
    }
}

/// What the Run panel draws, worked out anew only when the run has moved
/// on: a frame's worth of JSON is too much to read on every repaint.
#[derive(Default)]
struct Shown {
    /// The run this is of, and how many of its records it has seen.
    seen: Option<(Option<f64>, usize)>,
    progress: Progress,
    /// The latest scan, with the time of its event.
    scan: Option<(f64, Picture)>,
    /// The fingerprint, with the time of its first line and how many lines
    /// and whether its end are in it.
    fingerprint: Option<((f64, usize, bool), Picture)>,
}

impl Shown {
    fn follow(&mut self, ctx: &egui::Context, view: &RunView) {
        let now = (view.started_at(), view.records);
        if self.seen == Some(now) {
            return;
        }
        // Another run's pictures are not this one's.
        if self.seen.map(|(run, _)| run) != Some(now.0) {
            (self.scan, self.fingerprint) = (None, None);
        }
        self.seen = Some(now);
        self.progress = Progress::of(view);

        let latest = view.custom(ImageEvent::KIND).last().map(|(at, _)| *at);
        if latest != self.scan.as_ref().map(|(at, _)| *at) {
            let scan = events::<ImageEvent>(view).next_back();
            self.scan = scan.and_then(|(at, image)| Some((at, topography(ctx, &image)?)));
        }

        let (rows, end) = fingerprint_rows(view);
        let of = rows.first().map(|(at, _)| (*at, rows.len(), end.is_some()));
        if of != self.fingerprint.as_ref().map(|(of, _)| *of) {
            let close_up = events::<CloseUpEvent>(view).next_back();
            let (lines, end) = fingerprint_shown(view);
            let lines: Vec<&LineEvent> = lines.iter().collect();
            let picture = fingerprint(ctx, &lines, end.as_ref(), close_up.map(|(_, c)| c));
            self.fingerprint = of.zip(picture);
        }
    }
}

/// The rows of the fingerprint being taken, or of the last one with the row
/// of how it ended. Nothing is read from them: a line is hundreds of numbers.
fn fingerprint_rows(view: &RunView) -> (&[Row], Option<&Row>) {
    let ends = view.custom(FingerprintEndEvent::KIND);
    let lines = view.custom(LineEvent::KIND);
    let last_end = ends.last().map_or(f64::NEG_INFINITY, |(at, _)| *at);
    // Lines since the last end are of one not over yet.
    let taking = lines.last().is_some_and(|(at, _)| *at > last_end);
    let (end, earlier) = match ends.split_last() {
        Some((end, earlier)) if !taking => (Some(end), earlier),
        _ => (None, ends),
    };
    let from = earlier.last().map_or(f64::NEG_INFINITY, |(at, _)| *at);
    let first = lines.partition_point(|(at, _)| *at <= from);
    (&lines[first..], end)
}

/// The same, read.
fn fingerprint_shown(view: &RunView) -> (Vec<LineEvent>, Option<FingerprintEndEvent>) {
    let (lines, end) = fingerprint_rows(view);
    let lines = lines.iter().filter_map(|(_, data)| read(data));
    let end = end.and_then(|(_, data)| read(data));
    (lines.collect(), end)
}

/// The picture of a scan's topography.
fn topography(ctx: &egui::Context, image: &ImageEvent) -> Option<Picture> {
    let texture = ctx.load_texture(
        "o_tip_scan",
        grey(&levelled(&image.z_m))?,
        egui::TextureOptions::NEAREST,
    );
    let which = if image.check {
        "after the dip"
    } else {
        "before a dip"
    };
    Some(Picture {
        texture,
        aspect: (image.width_m / image.height_m) as f32,
        filled: 1.0,
        caption: format!(
            "{} by {}, {which}",
            format_si(image.width_m, "m"),
            format_si(image.height_m, "m")
        ),
    })
}

/// The picture of a fingerprint from the lines there are, the first at the
/// bottom.
fn fingerprint(
    ctx: &egui::Context,
    lines: &[&LineEvent],
    end: Option<&FingerprintEndEvent>,
    close_up: Option<CloseUpEvent>,
) -> Option<Picture> {
    let last = lines.last()?;
    let top = lines.iter().map(|line| line.line).max()?;
    let mut rows = vec![Vec::new(); top + 1];
    for line in lines {
        rows[top - line.line] = about_its_median(&line.shift_hz);
    }
    let width = rows.iter().map(Vec::len).max()?;
    let of = last.of.max(top + 1);
    let texture = ctx.load_texture(
        "o_tip_fingerprint",
        grey(&rows)?,
        egui::TextureOptions::NEAREST,
    );
    let nearer = |depth_m: f64| format!("{} nearer", format_si(depth_m, "m"));
    let caption = match end {
        Some(end) => format!("{}, {}", name(end.end), nearer(end.depth_m)),
        None => {
            let alike = last.correlation.map_or(String::new(), |c| {
                format!(", oxygen against copper {c:+.2}")
            });
            format!(
                "line {} of {of}, {}{alike}",
                last.line + 1,
                nearer(last.depth_m)
            )
        }
    };
    Some(Picture {
        texture,
        aspect: match close_up {
            Some(frame) if frame.height_m > 0.0 => (frame.width_m / frame.height_m) as f32,
            // Square pixels, when nothing says how large the frame is.
            _ => width as f32 / of as f32,
        },
        filled: (top + 1) as f32 / of as f32,
        caption,
    })
}

/// A line with its median taken off: the tip steps nearer line after line,
/// and the mean shift follows, far more than the rows show in it.
fn about_its_median(line: &[f32]) -> Vec<f32> {
    let mut sorted: Vec<f32> = line.iter().copied().filter(|v| v.is_finite()).collect();
    sorted.sort_by(f32::total_cmp);
    let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
    line.iter().map(|v| v - median).collect()
}

/// `rows` with the plane that fits them best taken off: a sample is never
/// level under the tip, and its tilt is all a raw image shows.
fn levelled(rows: &[Vec<f32>]) -> Vec<Vec<f32>> {
    let width = rows.iter().map(Vec::len).max().unwrap_or(0);
    let middle = |n: usize| (n as f64 - 1.0) / 2.0;
    let (mid_x, mid_y) = (middle(width), middle(rows.len()));
    let from_middle = |x: usize, y: usize| (x as f64 - mid_x, y as f64 - mid_y);
    // On a full grid the two slopes and the mean fit apart from each other.
    let (mut n, mut sum, mut xz, mut xx, mut yz, mut yy) = (0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    for (y, row) in rows.iter().enumerate() {
        for (x, z) in row.iter().enumerate().filter(|(_, z)| z.is_finite()) {
            let (dx, dy) = from_middle(x, y);
            let z = f64::from(*z);
            n += 1.0;
            sum += z;
            xz += dx * z;
            xx += dx * dx;
            yz += dy * z;
            yy += dy * dy;
        }
    }
    if n == 0.0 {
        return rows.to_vec();
    }
    let slope = |covariance: f64, variance: f64| {
        if variance > 0.0 {
            covariance / variance
        } else {
            0.0
        }
    };
    let (mean, along, down) = (sum / n, slope(xz, xx), slope(yz, yy));
    let level = |(y, row): (usize, &Vec<f32>)| {
        let off = |(x, z): (usize, &f32)| {
            let (dx, dy) = from_middle(x, y);
            (f64::from(*z) - mean - along * dx - down * dy) as f32
        };
        row.iter().enumerate().map(off).collect()
    };
    rows.iter().enumerate().map(level).collect()
}

/// `rows` in grey, black at the 1st percentile and white at the 99th, so
/// one spike does not flatten the rest. A pixel that is missing is black.
fn grey(rows: &[Vec<f32>]) -> Option<egui::ColorImage> {
    let width = rows.iter().map(Vec::len).max().filter(|width| *width > 0)?;
    let mut sorted: Vec<f32> = (rows.iter().flatten().copied())
        .filter(|v| v.is_finite())
        .collect();
    sorted.sort_by(f32::total_cmp);
    let at = |part: f32| {
        sorted
            .get(((sorted.len() - 1) as f32 * part) as usize)
            .copied()
    };
    let (low, high) = (at(0.01)?, at(0.99)?);
    let span = (high - low).max(f32::MIN_POSITIVE);
    let level = |v: Option<&f32>| match v {
        Some(v) if v.is_finite() => (((v - low) / span).clamp(0.0, 1.0) * 255.0) as u8,
        _ => 0,
    };
    let pixels: Vec<u8> = (rows.iter())
        .flat_map(|row| (0..width).map(|x| level(row.get(x))))
        .collect();
    Some(egui::ColorImage::from_gray([width, rows.len()], &pixels))
}

/// Where a run of the job stands, read off its log.
#[derive(Debug, Default, PartialEq)]
struct Progress {
    /// The tip being made, counted from 1, or the last one once the job is
    /// done with all. 0 before the run has started.
    tip: usize,
    /// How many the config asks for.
    tips: Option<usize>,
    tally: Tally,
    made: Vec<TipEvent>,
    /// The routine at work, and the state of the pickup if it is that.
    doing: Option<String>,
    /// How the last pickup ended.
    last_pickup: Option<String>,
}

impl Progress {
    fn of(view: &RunView) -> Self {
        let made: Vec<TipEvent> = events(view).map(|(_, tip)| tip).collect();
        let tips = (view.header.as_ref())
            .and_then(|header| header.config.pointer("/o_tip/tips"))
            .and_then(serde_json::Value::as_u64)
            .map(|tips| tips as usize);
        let started = view.header.is_some() || view.records > 0;
        let tip = match tips {
            _ if !started => 0,
            Some(of) => (made.len() + 1).min(of),
            None => made.len() + 1,
        };

        // What happened last says what is going on: a pickup state, or a
        // routine that ended, after which the other one runs.
        let state = (events::<StateEvent>(view).next_back()).and_then(|(at, event)| {
            let state = serde_json::to_value(event.state).ok()?;
            Some((at, format!("pickup: {}", state.get("state")?.as_str()?)))
        });
        let routine = events::<FinishedEvent>(view).next_back();
        let doing = match (state, routine.map(|(at, finished)| (at, finished.routine))) {
            (Some((since, state)), Some((ended, _))) if since > ended => Some(state),
            (Some((_, state)), None) => Some(state),
            (_, Some((_, routine))) if routine == "pickup" => Some("tip prep".into()),
            (_, Some(_)) => Some("pickup: landing".into()),
            (None, None) => started.then(|| "tip prep".into()),
        };
        let last_pickup = events::<PickupEndEvent>(view)
            .next_back()
            .map(|(_, ended)| name(ended.end));
        Self {
            tip,
            tips,
            tally: Tally::of(&made),
            made,
            doing,
            last_pickup,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_tip::event::Event;
    use rusty_tip::fingerprint::FingerprintEnd;
    use rusty_tip::pickup::{PickupEnd, State};

    fn view(events: Vec<Event>) -> RunView {
        let mut view = RunView::default();
        let start = std::time::SystemTime::now();
        for (at, mut event) in events.into_iter().enumerate() {
            // Events are ordered by their time, and these were all made at
            // once.
            if let Event::Custom { timestamp, .. } = &mut event {
                *timestamp = start + std::time::Duration::from_millis(at as u64);
            }
            view.apply_event(event);
        }
        view
    }

    /// A line of four pixels at `level` Hz, the third one 1 Hz above.
    fn line(line: usize, level: f32, correlation: Option<f64>) -> Event {
        Event::typed(&LineEvent {
            line,
            of: 4,
            depth_m: line as f64 * 20e-12,
            bare_shift_hz: -1.0,
            correlation,
            shift_hz: vec![level, level, level + 1.0, level],
        })
    }

    fn fingerprint_end(end: FingerprintEnd) -> Event {
        Event::typed(&FingerprintEndEvent {
            end,
            line: Some(1),
            depth_m: 20e-12,
        })
    }

    fn made(tip: usize, end: Option<PickupEnd>) -> Event {
        Event::typed(&TipEvent {
            tip,
            end,
            rounds: 1,
            fingerprint: end.map(|_| FingerprintEnd::Repulsion),
            depth_m: end.map(|_| 280e-12),
        })
    }

    /// A scan of 3 by 2 pixels, tilted along its lines, one pixel high.
    fn image(check: bool) -> Event {
        Event::typed(&ImageEvent {
            check,
            width_m: 20e-9,
            height_m: 10e-9,
            z_m: vec![vec![0.0, 1e-9, 2e-9], vec![0.0, 1e-9, 2.5e-9]],
        })
    }

    fn lines_of(view: &RunView) -> Vec<usize> {
        let (lines, _) = fingerprint_shown(view);
        lines.iter().map(|line| line.line).collect()
    }

    #[test]
    fn the_kinds_are_those_the_job_logs() {
        let schema = serde_json::to_string(&rusty_tip::o_tip::log_schema()).unwrap();
        for kind in [
            TipEvent::KIND,
            StateEvent::KIND,
            PickupEndEvent::KIND,
            ImageEvent::KIND,
            CloseUpEvent::KIND,
            LineEvent::KIND,
            FingerprintEndEvent::KIND,
            FinishedEvent::KIND,
        ] {
            assert!(schema.contains(kind), "{kind}");
        }
    }

    #[test]
    fn nothing_has_happened_before_a_run() {
        assert_eq!(Progress::of(&RunView::default()), Progress::default());
        let mut shown = Shown::default();
        shown.follow(&egui::Context::default(), &RunView::default());
        assert!(shown.scan.is_none() && shown.fingerprint.is_none());
    }

    #[test]
    fn the_tips_are_counted_by_how_they_ended() {
        let run = Progress::of(&view(vec![
            made(1, Some(PickupEnd::Passed)),
            made(2, Some(PickupEnd::Unverified)),
            made(3, None),
            made(4, Some(PickupEnd::Passed)),
        ]));
        let tally = run.tally;
        assert_eq!(
            (tally.passed, tally.unverified, tally.out_of_rounds),
            (2, 1, 1)
        );
        assert_eq!(run.made.len(), 4);
        // No header, so nothing says how many are asked for.
        assert_eq!((run.tip, run.tips), (5, None));
    }

    #[test]
    fn the_fingerprint_shown_is_the_one_being_taken_or_the_last() {
        let first = [line(0, -1.0, None), line(1, -2.0, Some(0.8))];
        let ended = fingerprint_end(FingerprintEnd::TipChange);
        let second = [line(0, -1.0, Some(0.5))];

        let taken = view([&first[..], std::slice::from_ref(&ended)].concat());
        assert_eq!(lines_of(&taken), [0, 1]);
        let (_, end) = fingerprint_shown(&taken);
        assert_eq!(end.unwrap().end, FingerprintEnd::TipChange);

        let events = [&first[..], std::slice::from_ref(&ended), &second[..]].concat();
        let taking = view(events.clone());
        assert_eq!(lines_of(&taking), [0]);
        assert!(fingerprint_shown(&taking).1.is_none(), "not over yet");

        let again = fingerprint_end(FingerprintEnd::Repulsion);
        let both = view([&events[..], &[again]].concat());
        assert_eq!(lines_of(&both), [0]);
        let (_, end) = fingerprint_shown(&both);
        assert_eq!(end.unwrap().end, FingerprintEnd::Repulsion);
    }

    #[test]
    fn what_it_is_doing_follows_the_last_thing_logged() {
        let state = |state| Event::typed(&StateEvent { state });
        let finished = |routine: &str| {
            Event::typed(&FinishedEvent {
                routine: routine.into(),
                outcome: "completed".into(),
                detail: None,
                duration_s: 1.0,
            })
        };
        let doing = |events| Progress::of(&view(events)).doing;
        assert_eq!(
            doing(vec![finished("tip_prep")]).unwrap(),
            "pickup: landing"
        );
        let check = vec![finished("tip_prep"), state(State::Check)];
        assert_eq!(doing(check.clone()).unwrap(), "pickup: check");
        let next = [check, vec![finished("pickup")]].concat();
        assert_eq!(doing(next).unwrap(), "tip prep");
    }

    #[test]
    fn a_tilted_scan_is_drawn_level() {
        let tilted: Vec<Vec<f32>> = (0..20)
            .map(|y| (0..20).map(|x| (2 * x + 3 * y) as f32).collect())
            .collect();
        let flat = levelled(&tilted);
        assert!(flat.iter().flatten().all(|z| z.abs() < 1e-3), "{flat:?}");

        // What is left of an island on the plane is the island.
        let mut island = tilted.clone();
        for row in &mut island[4..10] {
            row[8..14].iter_mut().for_each(|z| *z += 10.0);
        }
        let grey = grey(&levelled(&island)).unwrap();
        assert_eq!(grey.size, [20, 20]);
        let level = |x: usize, y: usize| grey.pixels[y * 20 + x].r();
        assert!(level(10, 6) > 230, "{}", level(10, 6));
        for (x, y) in [(0, 0), (19, 0), (0, 19), (19, 19)] {
            assert!(level(x, y) < 60, "{x} {y}: {}", level(x, y));
        }
    }

    #[test]
    fn a_fingerprint_grows_from_the_bottom_of_its_frame() {
        let ctx = egui::Context::default();
        let run = view(vec![line(0, -1.0, None), line(1, -9.0, Some(0.4))]);
        let mut shown = Shown::default();
        shown.follow(&ctx, &run);
        let (_, picture) = shown.fingerprint.as_ref().unwrap();
        assert_eq!(picture.texture.size(), [4, 2]);
        assert_eq!(picture.filled, 0.5, "two lines of four");
        assert!(picture.caption.starts_with("line 2 of 4, 20.00 pm nearer"));
        assert!(picture.caption.ends_with("+0.40"), "{}", picture.caption);

        // Each line is about its own median, so the step nearer between
        // them does not drown the pixel that stands out.
        let rows = [about_its_median(&[-9.0, -9.0, -8.0, -9.0])];
        assert_eq!(rows[0], [0.0, 0.0, 1.0, 0.0]);

        // With its end the caption says how it ended.
        let over = [
            line(0, -1.0, None),
            fingerprint_end(FingerprintEnd::Repulsion),
        ];
        shown.follow(&ctx, &view(over.to_vec()));
        let (_, picture) = shown.fingerprint.as_ref().unwrap();
        assert_eq!(picture.caption, "repulsion, 20.00 pm nearer");
    }

    #[test]
    fn the_scan_shown_is_the_latest() {
        let ctx = egui::Context::default();
        let mut shown = Shown::default();
        shown.follow(&ctx, &view(vec![image(false)]));
        let (_, picture) = shown.scan.as_ref().unwrap();
        assert_eq!(picture.texture.size(), [3, 2]);
        assert_eq!(picture.aspect, 2.0);
        assert_eq!(picture.fit(100.0), egui::vec2(100.0, 50.0));
        assert!(
            picture.caption.ends_with("before a dip"),
            "{}",
            picture.caption
        );

        shown.follow(&ctx, &view(vec![image(false), image(true)]));
        let (_, picture) = shown.scan.as_ref().unwrap();
        assert!(
            picture.caption.ends_with("after the dip"),
            "{}",
            picture.caption
        );
    }

    /// The form and the panel lay out headlessly, and drawing edits nothing.
    #[test]
    fn the_form_and_the_panel_draw_and_the_config_round_trips() {
        let mut tool = OTipTool::default();
        let before = tool.value.clone();
        let run = view(vec![
            image(true),
            line(0, -1.0, Some(0.9)),
            line(1, -2.0, Some(-0.3)),
            fingerprint_end(FingerprintEnd::Repulsion),
            made(1, Some(PickupEnd::Passed)),
            made(2, None),
        ]);
        let ctx = egui::Context::default();
        let mut changed = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                changed |= tool.render_form(ui, &Err("no page".into()));
                tool.panel(ui, &run);
            });
        });
        assert!(!changed, "an untouched form edits nothing");
        assert!(tool.shown.scan.is_some() && tool.shown.fingerprint.is_some());
        // The form writes a null for an option the config leaves out, which
        // reads back as the same config.
        let config = tool.parse().unwrap();
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
        assert!(config.pickup.fingerprint.is_some());
        assert!(tool.job(&Err("no page".into())).is_err());
        let mut page = connection_of(&config.app);
        page.presets_file = "page.toml".into();
        tool.job(&Ok(page.clone())).unwrap();
        let started = tool.config(&Ok(page)).unwrap();
        assert_eq!(started.app.controllers.presets_file, "page.toml");
    }

    /// Every field the form names is one the config has.
    #[test]
    fn the_fields_of_the_form_are_in_the_config() {
        let value = serde_json::to_value(defaults()).unwrap();
        let paths = (SECTIONS.iter().flat_map(|(_, paths)| paths.iter()))
            .map(|path| path.to_string())
            .chain(
                FINGERPRINT
                    .iter()
                    .map(|f| format!("pickup.fingerprint.{f}")),
            );
        for path in paths {
            let pointer = format!("/{}", path.replace('.', "/"));
            // An option the config leaves out is still one of its fields.
            let optional = path.ends_with("max_duration_secs")
                || path.ends_with("scan_speed_m_s")
                || path.ends_with("z_controller_preset");
            assert!(value.pointer(&pointer).is_some() || optional, "{path}");
        }
    }

    #[test]
    fn the_shipped_config_survives_the_form() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/configs/o_tip.toml");
        let config: OTipConfig = load_toml(path).unwrap();
        let mut tool = OTipTool::default();
        tool.set_config(&config);
        let before = tool.value.clone();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                tool.render_form(ui, &Err("no page".into()));
            });
        });
        assert_eq!(serde_json::to_value(tool.parse().unwrap()).unwrap(), before);
    }
}
