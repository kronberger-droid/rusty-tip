//! The O-tip job as a workbench tool: tip after tip, each by tip prep and
//! pickup in turn, with its fingerprint.
//!
//! Setup is a form drawn from `OTipConfig`'s JSON Schema, with the settings
//! that decide a run at the top, plus load and save as TOML: the same file
//! `o-tip` reads. The Run panel says which tip the job is at and what it is
//! doing, draws the fingerprint being taken line by line, and lists the tips
//! it is done with.

use eframe::egui;
use egui_plot::{HLine, Line, Plot, PlotPoints};

use rusty_tip::experiment_log::LogEvent;
use rusty_tip::fingerprint::{EndEvent as FingerprintEndEvent, LineEvent};
use rusty_tip::o_tip::{OTipConfig, OTipJob, TipEvent};
use rusty_tip::pickup::{EndEvent as PickupEndEvent, PickupEnd, StateEvent};
use rusty_tip::routine::FinishedEvent;
use rusty_tip::session::Job;

use super::tip_prep::{Mark, connection_of, plot_header, plot_height, set_connection};
use super::{SetupCx, Tool, load_toml, save_toml};
use crate::connection::ConnectionSettings;
use crate::form::SchemaForm;
use crate::run_view::RunView;
use crate::units::{format_si, number};
use crate::widgets::{Note, Palette, Y_AXIS_WIDTH, note, path_field, section, stat};

/// The config tables the Connection page owns, plus `console`, which only
/// the CLI reads. As in tip prep.
const CONNECTION_SECTIONS: &[&str] = &[
    "nanonis",
    "safety",
    "data_acquisition",
    "experiment_logging",
    "console",
    "tcp_channel_mapping",
];

/// The fields that decide a run, shown above everything else, in order. The
/// fingerprint is a table of its own under Pickup: the form reaches into an
/// optional table only where it draws all of it.
const FEATURED: &[&str] = &[
    "o_tip.tips",
    "o_tip.max_rounds",
    "o_tip.max_duration_secs",
    "tip_prep.sharp_tip_bounds",
    "pickup.scan_size_m",
    "pickup.scan_speed_m_s",
    "pickup.first_depth_m",
    "pickup.max_depth_m",
    "pickup.freq_shift_bounds",
    "pickup.max_fingerprints",
];

/// What a fresh form holds: the defaults, taking fingerprints, as
/// `configs/o_tip.toml` does.
fn defaults() -> OTipConfig {
    let mut config = OTipConfig::default();
    let fingerprint = rusty_tip::fingerprint::FingerprintConfig::default();
    // The shortest close-up that holds every step, on a grid of 0.1 nm.
    config.pickup.close_up_height_m = (fingerprint.frame_height_m() * 1e10).ceil() / 1e10;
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
        let written = connection
            .clone()
            .map_err(|e| format!("Fix the Connection page first: {e}"))
            .and_then(|connection| {
                let mut config = self.parse()?;
                set_connection(&mut config.app, &connection);
                Ok(config)
            })
            .and_then(|config| save_toml(&mut self.path, &config));
        self.message = Some(match written {
            Ok(()) => Note::ok(format!("Saved {}", self.path)),
            Err(e) => Note::err(e),
        });
    }

    /// The form: the key settings, then everything else.
    fn render_form(&mut self, ui: &mut egui::Ui) -> bool {
        let mut changed = false;
        section(ui, "Key settings", Some("The settings that decide a run"));
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::Grid::new("o_tip_featured")
                .num_columns(2)
                .spacing([16.0, 6.0])
                .show(ui, |ui| {
                    for path in FEATURED {
                        changed |= self.form.render_path(ui, &mut self.value, path);
                    }
                });
        });
        section(
            ui,
            "All settings",
            Some(
                "Everything else in the config: tip preparation, and the rest of the \
                 pickup. Where the controller is and where logs go are set on the \
                 Connection page; Save writes them into the file so the CLI reads the \
                 same one.",
            ),
        );
        // All of `o_tip` is among the key settings.
        let hidden: Vec<&str> = CONNECTION_SECTIONS
            .iter()
            .chain(FEATURED)
            .chain(&["o_tip"])
            .copied()
            .collect();
        changed |= self.form.render_except(ui, &mut self.value, &hidden);
        changed
    }
}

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

        egui::ScrollArea::vertical().show(ui, |ui| {
            if self.render_form(ui) {
                self.message = None;
            }
        });
    }

    fn job(&self) -> Result<Box<dyn Job>, String> {
        Ok(Box::new(OTipJob::new(self.parse()?)))
    }

    fn panel(&mut self, ui: &mut egui::Ui, view: &RunView) {
        let run = Progress::of(view);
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
                    big(run.passed.to_string()).color(colors.bounds.to_opaque()),
                );
                stat(ui, "Unverified", big(run.unverified.to_string()))
                    .on_hover_text("Finished, but no fingerprint vouches for the tip");
                stat(ui, "Out of rounds", big(run.missed.to_string()));
                let doing = if view.finish.is_some() {
                    "ended".to_string()
                } else {
                    run.doing.clone().unwrap_or_else(dash)
                };
                stat(ui, "Doing", value(doing.replace('_', " ")));
                let last = run.last_pickup.clone().unwrap_or_else(dash);
                stat(ui, "Last pickup", value(last.replace('_', " ")));
                let depth = run.depth_pm.last().map(|p| format_si(p[1] * 1e-12, "m"));
                stat(ui, "Nearer by", value(depth.unwrap_or_else(dash)))
                    .on_hover_text("How far past the height the Z loop held the tip is");
            });
        });

        let height = plot_height(ui);
        let last_line = run.alike.last().map_or(1.0, |p| p[0]).max(1.0);
        let fingerprint = |id: &'static str, unit: &'static str| {
            Plot::new(id)
                .height(height)
                .link_axis("o_tip_fingerprint", [true, false])
                .link_cursor("o_tip_fingerprint", [true, false])
                .include_x(0.0)
                .include_x(last_line)
                .x_axis_label("line")
                .custom_y_axes(vec![
                    egui_plot::AxisHints::new_y()
                        .min_thickness(Y_AXIS_WIDTH)
                        .formatter(move |mark, _| format!("{} {unit}", number(mark.value))),
                ])
        };

        plot_header(
            ui,
            "Oxygen against copper",
            &[
                (Mark::Dot, "correlation", colors.first),
                (Mark::Dash, "repels below", colors.bounds.to_opaque()),
            ],
            "How alike the lines on the oxygen and on the copper are, for the fingerprint \
             being taken or taken last. The oxygen repels the tip once this stays below \
             zero for a period along the rows.",
        );
        fingerprint("o_tip_alike", "")
            .include_y(-1.0)
            .include_y(1.0)
            .show(ui, |plot_ui| {
                plot_ui.hline(
                    HLine::new("repels below", 0.0)
                        .color(colors.bounds)
                        .style(egui_plot::LineStyle::Dashed { length: 5.0 }),
                );
                plot_ui.line(
                    Line::new("correlation", PlotPoints::from(run.alike.clone()))
                        .color(colors.first),
                );
            });

        plot_header(
            ui,
            "Nearer than the loop held",
            &[(Mark::Dot, "depth", colors.second)],
            "How far past the height the Z loop held the tip is at each line. It steps \
             nearer after every period along the rows, while the band is in sight.",
        );
        fingerprint("o_tip_depth", "pm")
            .include_y(0.0)
            .show(ui, |plot_ui| {
                plot_ui.line(
                    Line::new("depth", PlotPoints::from(run.depth_pm.clone())).color(colors.second),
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

/// A unit variant as the log names it, with spaces.
fn name<T: serde::Serialize>(variant: T) -> String {
    match serde_json::to_value(variant) {
        Ok(serde_json::Value::String(name)) => name.replace('_', " "),
        _ => "-".into(),
    }
}

/// Where a run of the job stands, read off its log.
#[derive(Debug, Default, PartialEq)]
struct Progress {
    /// The tip being made, counted from 1, or the last one once the job is
    /// done with all. 0 before the run has started.
    tip: usize,
    /// How many the config asks for.
    tips: Option<usize>,
    passed: usize,
    unverified: usize,
    missed: usize,
    made: Vec<TipEvent>,
    /// The routine at work, and the state of the pickup if it is that.
    doing: Option<String>,
    /// How the last pickup ended.
    last_pickup: Option<String>,
    /// `[line, correlation]` of the fingerprint being taken or taken last.
    alike: Vec<[f64; 2]>,
    /// `[line, pm past the loop's height]` of the same.
    depth_pm: Vec<[f64; 2]>,
}

impl Progress {
    fn of(view: &RunView) -> Self {
        let typed = |kind: &str| {
            let rows = view.custom(kind).iter();
            rows.map(|(at, data)| (*at, data.clone()))
        };
        let made: Vec<TipEvent> = typed(TipEvent::KIND)
            .filter_map(|(_, data)| serde_json::from_value(data).ok())
            .collect();
        let ended = |end| made.iter().filter(|tip| tip.end == end).count();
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
        let state = typed(StateEvent::KIND).next_back().and_then(|(at, data)| {
            let state = serde_json::from_value::<StateEvent>(data).ok()?.state;
            let state = serde_json::to_value(state).ok()?;
            Some((at, format!("pickup: {}", state.get("state")?.as_str()?)))
        });
        let routine = typed(FinishedEvent::KIND)
            .next_back()
            .and_then(|(at, data)| {
                let finished = serde_json::from_value::<FinishedEvent>(data).ok()?;
                Some((at, finished.routine))
            });
        let doing = match (state, routine) {
            (Some((since, state)), Some((ended, _))) if since > ended => Some(state),
            (Some((_, state)), None) => Some(state),
            (_, Some((_, routine))) if routine == "pickup" => Some("tip prep".into()),
            (_, Some(_)) => Some("pickup: landing".into()),
            (None, None) => started.then(|| "tip prep".into()),
        };
        let last_pickup = typed(PickupEndEvent::KIND)
            .next_back()
            .and_then(|(_, data)| serde_json::from_value::<PickupEndEvent>(data).ok())
            .map(|ended| name(ended.end));

        // The lines since the last fingerprint ended, or of the last one if
        // none has started since.
        let ends: Vec<f64> = typed(FingerprintEndEvent::KIND).map(|(at, _)| at).collect();
        let lines: Vec<(f64, LineEvent)> = typed(LineEvent::KIND)
            .filter_map(|(at, data)| Some((at, serde_json::from_value(data).ok()?)))
            .collect();
        let last_end = ends.last().copied().unwrap_or(f64::NEG_INFINITY);
        let from = if lines.last().is_some_and(|(at, _)| *at > last_end) {
            last_end
        } else {
            let before = ends.len().checked_sub(2).map(|at| ends[at]);
            before.unwrap_or(f64::NEG_INFINITY)
        };
        let shown = || {
            lines
                .iter()
                .filter(|(at, _)| *at > from)
                .map(|(_, line)| line)
        };
        Self {
            tip,
            tips,
            passed: ended(Some(PickupEnd::Passed)),
            unverified: ended(Some(PickupEnd::Unverified)),
            missed: ended(None),
            made,
            doing,
            last_pickup,
            alike: shown()
                .filter_map(|line| Some([line.line as f64, line.correlation?]))
                .collect(),
            depth_pm: shown()
                .map(|line| [line.line as f64, line.depth_m * 1e12])
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_tip::event::Event;
    use rusty_tip::fingerprint::FingerprintEnd;
    use rusty_tip::pickup::State;

    fn view(events: Vec<Event>) -> RunView {
        let mut view = RunView::default();
        for event in events {
            view.apply_event(event);
            // Events are ordered by their time.
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        view
    }

    fn line(line: usize, depth_pm: f64, correlation: Option<f64>) -> Event {
        Event::typed(&LineEvent {
            line,
            depth_m: depth_pm * 1e-12,
            bare_shift_hz: -1.0,
            correlation,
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

    #[test]
    fn the_kinds_are_those_the_job_logs() {
        let schema = serde_json::to_string(&rusty_tip::o_tip::log_schema()).unwrap();
        for kind in [
            TipEvent::KIND,
            StateEvent::KIND,
            PickupEndEvent::KIND,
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
    }

    #[test]
    fn the_tips_are_counted_by_how_they_ended() {
        let run = Progress::of(&view(vec![
            made(1, Some(PickupEnd::Passed)),
            made(2, Some(PickupEnd::Unverified)),
            made(3, None),
            made(4, Some(PickupEnd::Passed)),
        ]));
        assert_eq!((run.passed, run.unverified, run.missed), (2, 1, 1));
        assert_eq!(run.made.len(), 4);
        // No header, so nothing says how many are asked for.
        assert_eq!((run.tip, run.tips), (5, None));
    }

    #[test]
    fn the_fingerprint_shown_is_the_one_being_taken_or_the_last() {
        let first = [line(0, 0.0, None), line(1, 20.0, Some(0.8))];
        let ended = fingerprint_end(FingerprintEnd::TipChange);
        let second = [line(0, 0.0, Some(0.5)), line(1, 0.0, Some(-0.2))];

        let taken = Progress::of(&view([&first[..], std::slice::from_ref(&ended)].concat()));
        assert_eq!(taken.alike, [[1.0, 0.8]]);
        assert_eq!(taken.depth_pm.len(), 2);
        assert!((taken.depth_pm[1][1] - 20.0).abs() < 1e-9);

        let events = [&first[..], std::slice::from_ref(&ended), &second[..]].concat();
        let taking = Progress::of(&view(events.clone()));
        assert_eq!(taking.alike, [[0.0, 0.5], [1.0, -0.2]]);

        let again = fingerprint_end(FingerprintEnd::Repulsion);
        let both = Progress::of(&view([&events[..], &[again]].concat()));
        assert_eq!(both.alike, taking.alike);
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

    /// The form and the panel lay out headlessly, and drawing edits nothing.
    #[test]
    fn the_form_and_the_panel_draw_and_the_config_round_trips() {
        let mut tool = OTipTool::default();
        let before = tool.value.clone();
        let run = view(vec![
            line(0, 0.0, Some(0.9)),
            line(1, 20.0, Some(-0.3)),
            fingerprint_end(FingerprintEnd::Repulsion),
            made(1, Some(PickupEnd::Passed)),
            made(2, None),
        ]);
        let ctx = egui::Context::default();
        let mut changed = false;
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                changed |= tool.render_form(ui);
                tool.panel(ui, &run);
            });
        });
        assert!(!changed, "an untouched form edits nothing");
        // The form writes a null for an option the config leaves out, which
        // reads back as the same config.
        let config = tool.parse().unwrap();
        assert_eq!(serde_json::to_value(&config).unwrap(), before);
        assert!(config.pickup.fingerprint.is_some());
        tool.job().unwrap();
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
                tool.render_form(ui);
            });
        });
        assert_eq!(serde_json::to_value(tool.parse().unwrap()).unwrap(), before);
    }
}
