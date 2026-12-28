//! The window: a connection bar on top, a tree down the side (Connection,
//! then the tools), and in the middle either the Connection page or the
//! selected tool's Setup / Run / History.
//!
//! The GUI thread never touches the controller. It sends [`SessionCmd`]s to
//! the session thread, mirrors its [`SessionUpdate`]s into the connection
//! pane, and folds the running job's events into a [`RunView`] each frame.
//! Stop is the job's [`ShutdownFlag`].

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use crossbeam_channel::{Receiver, unbounded};
use eframe::egui;
use serde::{Deserialize, Serialize};

use rusty_tip::control;
use rusty_tip::event::Event;
use rusty_tip::experiment_log::reader::{self, Log, LogEntry};
use rusty_tip::routine::Outcome;
use rusty_tip::session::{self, ConnState, Job, SessionCmd, SessionHandle, SessionUpdate};
use rusty_tip::shutdown::ShutdownFlag;

use crate::connection::{
    AgentSocket, ConnectionForm, ConnectionPane, ConnectionSettings, PaneAction,
};
use crate::run_view::RunView;
use crate::samples::Samples;
use crate::tools::{self, SetupCx, Tool};
use crate::widgets::{Note, Tone, apply_style, note, toned_if};

/// Which of a tool's tabs is shown. Not saved: a start opens on Run,
/// where the Start button and the last run are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Tab {
    #[default]
    Run,
    Setup,
    History,
}

/// What the Run tab reports about the last or current job.
#[derive(Debug, Clone, PartialEq)]
enum RunStatus {
    /// Nothing finished yet; `run` says whether one is going.
    Idle,
    Finished(Result<Outcome, String>),
    /// A log opened from the History tab.
    Replay(PathBuf),
}

/// A job in flight.
struct ActiveRun {
    tool_id: &'static str,
    shutdown: ShutdownFlag,
    events: Receiver<Event>,
}

/// What the middle shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Page {
    Connection,
    Tool(usize),
}

/// Saved between starts.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct Prefs {
    connection: ConnectionForm,
    theme: egui::ThemePreference,
    /// `"connection"` or a tool id.
    page: String,
    tools: BTreeMap<String, serde_json::Value>,
}

const PREFS_KEY: &str = "rusty-tip-workbench";

/// How often the window redraws on its own, by what could have changed.
fn repaint_after(state: ConnState, running: bool) -> Duration {
    Duration::from_millis(match (running, state) {
        (true, _) => 100,
        (false, ConnState::Connected) => 250,
        _ => 1000,
    })
}

pub struct WorkbenchApp {
    session: SessionHandle,
    /// The agent socket, while it is on.
    control: Option<control::server::Server>,
    pane: ConnectionPane,
    tools: Vec<Box<dyn Tool>>,
    page: Page,
    tab: Tab,
    run: Option<ActiveRun>,
    status: RunStatus,
    view: RunView,
    /// The tool `view` and `status` belong to. Every other tool shows a
    /// blank run, so one tool's outcome never reads as another's.
    view_owner: Option<&'static str>,
    /// What a tool with no run of its own is shown.
    blank: RunView,
    /// Show every tool's logs on the History tab, not just this one's.
    history_all: bool,
    theme: egui::ThemePreference,
    message: Option<Note>,
    log_lines: Vec<String>,
    log_rx: Receiver<String>,
    history: Vec<LogEntry>,
    /// The last seconds of the stream while the session is idle.
    samples: Samples,
    /// The window was asked to close during a run; it closes once the run
    /// has stopped and cleaned up.
    closing: bool,
}

impl WorkbenchApp {
    pub fn new(cc: &eframe::CreationContext<'_>, log_rx: Receiver<String>) -> Self {
        apply_style(&cc.egui_ctx);
        let prefs: Prefs = cc
            .storage
            .and_then(|s| eframe::get_value(s, PREFS_KEY))
            .unwrap_or_default();
        let mut tools = tools::all();
        for tool in &mut tools {
            if let Some(saved) = prefs.tools.get(tool.id()) {
                tool.restore(saved);
            }
        }
        let page = tools
            .iter()
            .position(|t| t.id() == prefs.page)
            .map_or(Page::Connection, Page::Tool);
        let tab = match page {
            Page::Tool(i) if !tools[i].has_run_tab() => Tab::Setup,
            _ => Tab::default(),
        };
        let pane = ConnectionPane::new(prefs.connection);
        log::set_max_level(pane.form.log_level);
        let session = session::spawn(pane.form.log_dir());
        let mut app = Self {
            session,
            control: None,
            pane,
            tools,
            page,
            tab,
            run: None,
            status: RunStatus::Idle,
            view: RunView::default(),
            view_owner: None,
            blank: RunView::default(),
            history_all: false,
            theme: prefs.theme,
            message: None,
            log_lines: Vec::new(),
            log_rx,
            history: Vec::new(),
            samples: Samples::default(),
            closing: false,
        };
        app.apply_agent_socket();
        app
    }

    /// Start, restart or stop the agent socket to match the pane.
    fn apply_agent_socket(&mut self) {
        // Drop first: a restart on the same address needs it free.
        self.control = None;
        let form = &self.pane.form;
        self.pane.agent_applied = Some(form.agent_wanted());
        let read_only = match form.agent_socket {
            AgentSocket::Off => {
                self.pane.agent_status = None;
                return;
            }
            AgentSocket::ReadOnly => true,
            AgentSocket::Full => false,
        };
        let limits = match form.safety.limits() {
            Ok(limits) => limits,
            Err(e) => {
                self.pane.agent_status = Some(Err(format!("not listening: {e}")));
                return;
            }
        };
        let serving = control::Serving { read_only, limits };
        match control::server::Server::start(form.agent_addr.trim(), self.session.remote(), serving)
        {
            Ok(server) => {
                self.pane.agent_status = Some(Ok(format!("listening on {}", server.addr())));
                self.control = Some(server);
            }
            Err(e) => {
                self.pane.agent_status = Some(Err(format!("not listening: {e}")));
            }
        }
    }

    fn running(&self) -> bool {
        self.run.is_some()
    }

    /// The tool a log belongs to: its job's name is the tool's id, or the
    /// id and what the job did (`controllers_read`).
    fn tool_for_log(&self, log_tool: &str) -> Option<usize> {
        self.tools
            .iter()
            .position(|t| log_is_from(t.id(), log_tool))
    }

    /// Show another page. A message is about the page it came up on, so it
    /// goes.
    fn go_to(&mut self, page: Page) {
        if self.page != page {
            self.message = None;
        }
        self.page = page;
        if let Page::Tool(i) = page
            && !self.tools[i].has_run_tab()
            && self.tab == Tab::Run
        {
            self.tab = Tab::Setup;
        }
    }

    /// The run a tool shows: the last one if it was this tool's, else
    /// nothing.
    fn owns_view(&self, tool: usize) -> bool {
        self.view_owner == Some(self.tools[tool].id())
    }

    /// The tool the middle shows, if a tool page is up.
    fn tool(&self) -> Option<usize> {
        match self.page {
            Page::Tool(i) => Some(i),
            Page::Connection => None,
        }
    }

    fn send(&mut self, cmd: SessionCmd) {
        if let Err(e) = self.session.send(cmd) {
            self.message = Some(Note::err(e.to_string()));
        }
    }

    /// Pull everything the other threads produced since the last frame.
    fn drain(&mut self) {
        while let Ok(line) = self.log_rx.try_recv() {
            self.log_lines.push(line);
            if self.log_lines.len() > 1000 {
                self.log_lines.drain(0..200);
            }
        }
        for update in self.session.drain() {
            self.pane.apply(&update);
            match update {
                SessionUpdate::JobFinished(result) => self.finish(result),
                SessionUpdate::Samples(piece) => self.samples.take(&piece),
                SessionUpdate::State(ConnState::Disconnected) => self.samples.clear(),
                _ => {}
            }
        }
        self.drain_run_events();
    }

    /// Fold everything the running job has sent since the last frame.
    fn drain_run_events(&mut self) {
        if let Some(run) = &self.run {
            while let Ok(event) = run.events.try_recv() {
                self.view.apply_event(event);
            }
        }
    }

    fn finish(&mut self, result: Result<Outcome, String>) {
        // Whatever is still in the channel belongs to this run.
        self.drain_run_events();
        self.run = None;
        // The status line says how a run ended; only a failure needs the
        // message line too, for the error's text. "Stop requested" is
        // answered by the run ending, so it goes.
        self.message = match &result {
            Ok(_) => None,
            Err(e) => Some(Note::err(format!("Run failed: {e}"))),
        };
        self.status = RunStatus::Finished(result);
    }

    /// Start the tool's job from the Run tab.
    fn start(&mut self, tool: usize) {
        let job = match self.tools[tool].job(&self.pane.form.settings()) {
            Ok(job) => job,
            Err(e) => {
                self.message = Some(Note::err(format!("Cannot start: {e}")));
                self.tab = Tab::Setup;
                return;
            }
        };
        self.tab = Tab::Run;
        self.start_job(tool, job);
    }

    /// Start a job for a tool, on whichever tab is up.
    fn start_job(&mut self, tool: usize, job: Box<dyn Job>) {
        let shutdown = ShutdownFlag::new();
        let (tx, rx) = unbounded();
        self.view = RunView::default();
        self.view_owner = Some(self.tools[tool].id());
        self.status = RunStatus::Idle;
        self.message = None;
        self.send(SessionCmd::Run {
            job,
            shutdown: shutdown.clone(),
            events: tx,
        });
        self.run = Some(ActiveRun {
            tool_id: self.tools[tool].id(),
            shutdown,
            events: rx,
        });
    }

    fn stop(&mut self) {
        if let Some(run) = &self.run {
            run.shutdown.request();
            self.message = Some(Note::ok("Stop requested…"));
        }
    }

    /// Hold a close back while a run is going: stop it, keep drawing while
    /// it withdraws and cleans up, then close. Closing at once would leave
    /// `on_exit` waiting on the cleanup with the window frozen.
    fn close_after_the_run(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested()) && self.running() {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.closing {
                log::info!("Close requested during a run; stopping it before closing");
                self.closing = true;
                self.stop();
                self.message = Some(Note::ok(
                    "Stopping the run before closing: withdrawing and cleaning up…",
                ));
            }
        }
        if self.closing && !self.running() {
            log::info!("Run stopped; closing");
            self.closing = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn refresh_history(&mut self) {
        self.history = match self.pane.form.log_dir() {
            Some(dir) => reader::list_dir(&dir).unwrap_or_default(),
            None => Vec::new(),
        };
    }

    fn open_log(&mut self, path: PathBuf) {
        match Log::read(&path) {
            Ok(log) => {
                let mut view = RunView::default();
                for record in log.records {
                    view.apply(record);
                }
                let tool = view.header.as_ref().map(|h| h.tool.clone());
                let found = tool.and_then(|tool| self.tool_for_log(&tool));
                if let Some(i) = found {
                    self.page = Page::Tool(i);
                }
                self.view_owner = found.map(|i| self.tools[i].id());
                self.view = view;
                self.status = RunStatus::Replay(path);
                self.tab = match found {
                    Some(i) if !self.tools[i].has_run_tab() => Tab::Setup,
                    _ => Tab::Run,
                };
            }
            Err(e) => {
                self.message = Some(Note::err(format!("Cannot open {}: {e}", path.display())));
            }
        }
    }

    /// A loaded file's connection tables: taken into the Connection page
    /// when disconnected, mentioned when not.
    fn import_connection(&mut self, settings: ConnectionSettings) {
        if self.pane.form.settings().ok().as_ref() == Some(&settings) {
            return;
        }
        if self.pane.status.state != ConnState::Disconnected {
            self.message = Some(Note::ok(
                "The file's connection settings differ from the Connection page; \
                 disconnect and load again to take them",
            ));
            return;
        }
        let log_dir_before = self.pane.form.log_dir();
        self.pane.form.apply_settings(&settings);
        if self.pane.form.log_dir() != log_dir_before {
            self.send(SessionCmd::SetLogDir(self.pane.form.log_dir()));
        }
        self.message = Some(Note::ok(
            "Connection page updated from the file's connection tables",
        ));
    }

    // -- Rendering --

    fn apply_pane_action(&mut self, action: Option<PaneAction>) {
        match action {
            Some(PaneAction::Connect(backend)) => {
                // An agent is told the limits the connection runs with.
                if self.pane.agent_applied != Some(self.pane.form.agent_wanted()) {
                    self.apply_agent_socket();
                }
                self.send(SessionCmd::Connect(backend));
            }
            Some(PaneAction::Disconnect) => self.send(SessionCmd::Disconnect),
            Some(PaneAction::Reconnect) => self.send(SessionCmd::Reconnect),
            Some(PaneAction::ReloadPresets) => self.send(SessionCmd::ReloadPresets),
            Some(PaneAction::LogDir(dir)) => self.send(SessionCmd::SetLogDir(dir)),
            Some(PaneAction::LogLevel(level)) => log::set_max_level(level),
            Some(PaneAction::AgentSocket) => self.apply_agent_socket(),
            None => {}
        }
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        // The connection's state shows on the top bar, so the tab needs no
        // dot of its own.
        if ui
            .selectable_label(self.page == Page::Connection, "Connection")
            .clicked()
        {
            self.go_to(Page::Connection);
        }
        ui.add_space(10.0);
        ui.label(egui::RichText::new("Tools").weak().size(12.0));
        let running_id = self.run.as_ref().map(|r| r.tool_id);
        for i in 0..self.tools.len() {
            // Only the running tool carries a marker; the others line up
            // with Connection rather than leaving room for one.
            let label = self.tools[i].label();
            let text = if running_id == Some(self.tools[i].id()) {
                format!("▶ {label}")
            } else {
                label.to_string()
            };
            if ui
                .selectable_label(self.page == Page::Tool(i), text)
                .clicked()
            {
                self.go_to(Page::Tool(i));
            }
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            egui::ComboBox::from_id_salt("theme")
                .selected_text(match self.theme {
                    egui::ThemePreference::Light => "Light",
                    egui::ThemePreference::Dark => "Dark",
                    egui::ThemePreference::System => "System",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.theme, egui::ThemePreference::System, "System");
                    ui.selectable_value(&mut self.theme, egui::ThemePreference::Light, "Light");
                    ui.selectable_value(&mut self.theme, egui::ThemePreference::Dark, "Dark");
                })
                .response
                .on_hover_text(
                    "Light prints far better than dark; the plots pick higher-contrast \
                     colours to match.",
                );
            ui.label("Theme");
        });
    }

    fn render_center(&mut self, ui: &mut egui::Ui) {
        let Some(tool) = self.tool() else {
            let running = self.running();
            let action = egui::ScrollArea::vertical()
                .show(ui, |ui| self.pane.render_page(ui, running))
                .inner;
            self.apply_pane_action(action);
            return;
        };
        let has_run = self.tools[tool].has_run_tab();
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new(self.tools[tool].label()).heading());
            ui.add_space(12.0);
            for (tab, label) in [
                (Tab::Run, "Run"),
                (Tab::Setup, "Setup"),
                (Tab::History, "History"),
            ] {
                if tab == Tab::Run && !has_run {
                    continue;
                }
                let text = egui::RichText::new(label).size(15.0);
                if ui.selectable_label(self.tab == tab, text).clicked() {
                    self.tab = tab;
                    if tab == Tab::History {
                        self.refresh_history();
                    }
                }
            }
        });
        ui.separator();
        match self.tab {
            Tab::Setup => {
                let owns = self.owns_view(tool);
                let mut cx = SetupCx {
                    connection: self.pane.form.settings(),
                    import: None,
                    can_run: !self.running() && self.pane.status.state == ConnState::Connected,
                    run: None,
                    view: if owns { &self.view } else { &self.blank },
                    samples: &self.samples,
                    readouts: &self.pane.status.readouts,
                };
                note(ui, &self.message);
                self.tools[tool].setup(ui, &mut cx);
                let SetupCx { import, run, .. } = cx;
                // A tool without a Run tab shows its last job here.
                if !has_run && owns {
                    ui.add_space(8.0);
                    egui::CollapsingHeader::new("Last action")
                        .default_open(true)
                        .show(ui, |ui| self.tools[tool].panel(ui, &self.view));
                }
                if let Some(settings) = import {
                    self.import_connection(settings);
                }
                if let Some(job) = run
                    && !self.running()
                {
                    self.start_job(tool, job);
                }
            }
            Tab::Run => self.render_run(ui, tool),
            Tab::History => self.render_history(ui, tool),
        }
    }

    fn render_run(&mut self, ui: &mut egui::Ui, tool: usize) {
        let running = self.running();
        let this_running = self
            .run
            .as_ref()
            .is_some_and(|r| r.tool_id == self.tools[tool].id());
        let can_start = !running && self.pane.status.state == ConnState::Connected;
        let owns = self.owns_view(tool);
        let (mut start, mut stop) = (false, false);
        let view = if owns { &self.view } else { &self.blank };

        ui.horizontal(|ui| {
            start = ui
                .add_enabled(
                    can_start,
                    toned_if(ui, can_start, "Start", Tone::Primary)
                        .min_size(egui::vec2(90.0, 30.0)),
                )
                .on_disabled_hover_text(if running {
                    "A job is running"
                } else {
                    "Connect first"
                })
                .clicked();
            stop = ui
                .add_enabled(
                    this_running,
                    toned_if(ui, this_running, "Stop", Tone::Danger)
                        .min_size(egui::vec2(90.0, 30.0)),
                )
                .clicked();
            self.tools[tool].run_controls(ui, view, &self.pane.form.settings());
            ui.separator();
            let status = if owns { &self.status } else { &RunStatus::Idle };
            match status {
                RunStatus::Idle => {
                    ui.label(if this_running { "running" } else { "ready" });
                }
                RunStatus::Finished(Ok(outcome)) => {
                    ui.label(egui::RichText::new(outcome_text(*outcome)).strong());
                }
                RunStatus::Finished(Err(e)) => {
                    ui.colored_label(ui.visuals().error_fg_color, "error")
                        .on_hover_text(e);
                }
                RunStatus::Replay(path) => {
                    ui.label(format!("replay of {}", file_name(path)));
                }
            }
            if this_running && let Some((action, _)) = &view.current_action {
                ui.label(egui::RichText::new(action.replace('_', " ")).weak());
            }
            if let Some(elapsed) = view.elapsed_s() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(elapsed_text(elapsed));
                });
            }
        });
        if start {
            self.start(tool);
        }
        if stop {
            self.stop();
        }
        note(ui, &self.message);
        ui.add_space(6.0);

        let view = if owns { &self.view } else { &self.blank };
        egui::ScrollArea::vertical().show(ui, |ui| {
            // The tool's own view first; its series names are its own.
            self.tools[tool].panel(ui, view);

            ui.add_space(8.0);
            ui.collapsing("Run events", |ui| {
                log_lines(ui, "run_events", view.tail.iter().map(String::as_str));
            });
            ui.collapsing("Process log", |ui| {
                log_lines(ui, "process_log", self.log_lines.iter().map(String::as_str));
                if ui.button("Clear").clicked() {
                    self.log_lines.clear();
                }
            });
        });
    }

    fn render_history(&mut self, ui: &mut egui::Ui, tool: usize) {
        ui.horizontal(|ui| {
            match self.pane.form.log_dir() {
                Some(dir) => ui
                    .label(egui::RichText::new(dir.display().to_string()).weak())
                    .on_hover_text("The log directory, set on the Connection page"),
                None => ui.label("no log directory set"),
            };
            if ui.button("Refresh").clicked() {
                self.refresh_history();
            }
            ui.checkbox(&mut self.history_all, "All tools");
        });
        ui.add_space(4.0);
        let mut rows: Vec<&LogEntry> = self
            .history
            .iter()
            .filter(|e| {
                self.history_all
                    || e.tool.as_deref().and_then(|t| self.tool_for_log(t)) == Some(tool)
            })
            .collect();
        rows.sort_by(|a, b| {
            b.started_at
                .partial_cmp(&a.started_at)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let mut open = None;
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("history")
                .num_columns(5)
                .striped(true)
                .spacing([20.0, 6.0])
                .show(ui, |ui| {
                    for h in ["Started", "Tool", "Outcome", "Duration", ""] {
                        ui.label(egui::RichText::new(h).strong());
                    }
                    ui.end_row();
                    for entry in &rows {
                        ui.label(entry.started_at.map(started_text).unwrap_or_default())
                            .on_hover_text(file_name(&entry.path));
                        ui.label(
                            entry
                                .tool
                                .as_deref()
                                .map(|t| t.replace('_', " "))
                                .unwrap_or_else(|| "(no header)".into()),
                        );
                        match &entry.finished {
                            Some((outcome, detail, _)) => {
                                let r = ui.label(outcome.replace('_', " "));
                                if let Some(detail) = detail {
                                    r.on_hover_text(detail);
                                }
                            }
                            None => {
                                ui.colored_label(ui.visuals().error_fg_color, "cut off")
                                    .on_hover_text("The log ends without a finish line");
                            }
                        }
                        ui.label(
                            entry
                                .finished
                                .as_ref()
                                .map(|(_, _, ms)| elapsed_text(ms / 1000.0))
                                .unwrap_or_default(),
                        );
                        if ui.button("Open").clicked() {
                            open = Some(entry.path.clone());
                        }
                        ui.end_row();
                    }
                });
            if rows.is_empty() {
                ui.label(egui::RichText::new("no logs").weak());
            }
        });
        if let Some(path) = open {
            self.open_log(path);
        }
    }
}

impl eframe::App for WorkbenchApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain();
        self.close_after_the_run(ctx);
        ctx.set_theme(self.theme);
        ctx.request_repaint_after(repaint_after(self.pane.status.state, self.running()));

        egui::TopBottomPanel::top("connection")
            .resizable(false)
            .show(ctx, |ui| {
                ui.add_space(4.0);
                let running = self.running();
                let action = self.pane.render_bar(ui, running);
                self.apply_pane_action(action);
                ui.add_space(4.0);
            });
        egui::SidePanel::left("tools")
            .resizable(false)
            .default_width(130.0)
            .show(ctx, |ui| self.render_sidebar(ui));
        egui::CentralPanel::default().show(ctx, |ui| self.render_center(ui));
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let prefs = Prefs {
            connection: self.pane.form.clone(),
            theme: self.theme,
            page: match self.page {
                Page::Connection => "connection".to_string(),
                Page::Tool(i) => self.tools[i].id().to_string(),
            },
            tools: self
                .tools
                .iter()
                .map(|t| (t.id().to_string(), t.prefs()))
                .collect(),
        };
        eframe::set_value(storage, PREFS_KEY, &prefs);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // A job still running is asked to stop, and the window waits for its
        // cleanup: returning first would let the process end with the tip
        // engaged. The session thread disconnects on its way out.
        if let Some(run) = &self.run {
            run.shutdown.request();
        }
        self.session.shutdown();
    }
}

/// A scrolling list of monospace lines, laying out only the visible ones.
fn log_lines<'a>(ui: &mut egui::Ui, id: &str, lines: impl Iterator<Item = &'a str>) {
    let lines: Vec<&str> = lines.collect();
    if lines.is_empty() {
        ui.label(egui::RichText::new("nothing yet").weak());
        return;
    }
    let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
    egui::ScrollArea::vertical()
        .id_salt(id)
        .max_height(220.0)
        .stick_to_bottom(true)
        .show_rows(ui, row_height, lines.len(), |ui, rows| {
            for line in &lines[rows] {
                ui.label(egui::RichText::new(*line).monospace().size(11.0));
            }
        });
}

/// The outcome as the log spells it, with underscores as spaces.
fn outcome_text(outcome: Outcome) -> String {
    let (name, detail) = outcome.log_name();
    let name = name.replace('_', " ");
    match detail {
        Some(detail) => format!("{name} ({detail})"),
        None => name,
    }
}

/// Whether a log whose header names `log_tool` came from the tool `id`:
/// the job is named after the tool, or the tool and what it did.
fn log_is_from(id: &str, log_tool: &str) -> bool {
    log_tool == id
        || log_tool
            .strip_prefix(id)
            .is_some_and(|rest| rest.starts_with('_'))
}

/// A duration: tenths under ten seconds, so a quick job does not read as
/// `0 s`, then whole seconds, then minutes and seconds.
fn elapsed_text(secs: f64) -> String {
    if secs < 10.0 {
        format!("{secs:.1} s")
    } else if secs < 120.0 {
        format!("{secs:.0} s")
    } else {
        let whole = secs.round() as u64;
        format!("{} min {:02} s", whole / 60, whole % 60)
    }
}

/// A log's first timestamp as local date and time.
fn started_text(unix_secs: f64) -> String {
    chrono::DateTime::from_timestamp(unix_secs as i64, 0)
        .map(|t| {
            t.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_belongs_to_the_tool_its_job_is_named_after() {
        assert!(log_is_from("tip_prep", "tip_prep"));
        assert!(log_is_from("controllers", "controllers_read"));
        assert!(!log_is_from("drift", "driftwood"));
        assert!(!log_is_from("tip_prep", "drift"));
    }

    #[test]
    fn durations_keep_tenths_while_short() {
        assert_eq!(elapsed_text(0.4), "0.4 s");
        assert_eq!(elapsed_text(3.2), "3.2 s");
        assert_eq!(elapsed_text(95.0), "95 s");
        assert_eq!(elapsed_text(125.0), "2 min 05 s");
    }
}
