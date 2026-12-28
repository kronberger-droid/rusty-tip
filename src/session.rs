//! One connection, many runs.
//!
//! A [`Session`] owns the controller for as long as it is connected and runs
//! [`Job`]s against it one at a time. Connecting loads the layout and
//! settings files, builds the signal registry and starts the data stream;
//! each job then gets its own JSONL log, and the connection, the stream
//! and the registry carry over to the next.
//!
//! `Session` is synchronous and knows nothing about threads or windows, so
//! a test can drive it against the mock. [`spawn`] puts one on a thread of
//! its own behind a pair of channels, which is how a GUI uses it: exactly
//! one thread touches the controller, the GUI sends [`SessionCmd`]s and
//! reads [`SessionUpdate`]s, and while no job runs the session polls a few
//! live readouts.
//!
//! ```no_run
//! use rusty_tip::session::{Backend, Session};
//! use rusty_tip::ShutdownFlag;
//! # use rusty_tip::session::Job;
//! # fn tip_prep_job() -> Box<dyn Job> { unimplemented!() }
//!
//! # fn main() -> Result<(), rusty_tip::spm_error::SpmError> {
//! let mut session = Session::new(Some("./experiments".into()));
//! session.connect(&Backend::mock())?;
//! let shutdown = ShutdownFlag::new();
//! let mut job = tip_prep_job();
//! let first = session.run(&mut *job, &shutdown, Vec::new())?;
//! let second = session.run(&mut *job, &shutdown, Vec::new())?; // no reconnect
//! session.disconnect();
//! # Ok(())
//! # }
//! ```

use std::collections::HashSet;
use std::fs;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use parking_lot::Mutex;

use nanonis_rs::motor::MotorGroup;

use crate::action::signals::{MAX_POLLED_SAMPLES, compute_stability_metrics};
use crate::config::{AppConfig, NanonisConfig, SafetyConfig, TcpChannelMapping};
use crate::event::{ChannelForwarder, Event, EventBus, EventEmitter, FileLogger, Observer};
use crate::experiment_log::{ControllerFacts, LogEvent, RunHeader, ToolSchema};
use crate::guarded::GuardedController;
use crate::limits::Limits;
use crate::mock_controller::{MockController, SurfaceScenario, models};
use crate::nanonis_controller::{CoarseMotor, NanonisController, NanonisSetupConfig, StreamSetup};
use crate::routine::{
    LayoutLoadedEvent, Outcome, SettingsLoadedEvent, closing_the_log, panic_message,
};
use crate::shutdown::ShutdownFlag;
use crate::signal_registry::{SignalIndex, SignalRegistry};
use crate::spm_controller::{Capability, SpmController, StreamSnapshot};
use crate::spm_error::SpmError;

/// The signals the session polls while idle, by registry name. Fixed for
/// now; a tool cannot yet say which readouts matter to it.
const READOUT_NAMES: [&str; 4] = ["bias", "z", "current", "freq shift"];

/// How often the session thread taps the stream while idle, and every
/// how many taps it polls the readouts.
const TAP_PERIOD: Duration = Duration::from_millis(100);
const READOUT_EVERY: u32 = 5;

/// A Nanonis controller to connect to.
#[derive(Debug, Clone, PartialEq)]
pub struct NanonisBackend {
    /// Host name or address of the machine running Nanonis.
    pub host: String,
    /// Command port, 6501 by default.
    pub port: u16,
    /// TCP logger data port, 6590 by default.
    pub data_port: u16,
    /// Stream rate to ask the TCP logger for, in Hz.
    pub sample_rate_hz: f64,
    pub layout_file: Option<PathBuf>,
    pub settings_file: Option<PathBuf>,
    /// Signal index to TCP channel assignments beyond the standard map.
    pub tcp_channel_mapping: Vec<TcpChannelMapping>,
    /// Which coarse motor to drive, and which way along Z approaches.
    pub motor: CoarseMotor,
    /// How contact is noticed, and the limits.
    pub safety: SafetyConfig,
}

impl Default for NanonisBackend {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 6501,
            data_port: 6590,
            sample_rate_hz: 1000.0,
            layout_file: None,
            settings_file: None,
            tcp_channel_mapping: Vec::new(),
            motor: CoarseMotor::default(),
            safety: SafetyConfig::default(),
        }
    }
}

impl NanonisBackend {
    /// The connection a tip-prep config file describes: its `[nanonis]`,
    /// `[data_acquisition]` and TCP mapping tables.
    pub fn from_config(config: &AppConfig) -> Self {
        Self {
            host: config.nanonis.host_ip.clone(),
            port: config
                .nanonis
                .control_ports
                .first()
                .copied()
                .unwrap_or(Self::default().port),
            data_port: config.data_acquisition.data_port,
            sample_rate_hz: f64::from(config.data_acquisition.sample_rate),
            layout_file: config.nanonis.layout_file.as_ref().map(PathBuf::from),
            settings_file: config.nanonis.settings_file.as_ref().map(PathBuf::from),
            tcp_channel_mapping: config.tcp_channel_mapping.clone().unwrap_or_default(),
            motor: motor_of(&config.nanonis),
            safety: config.safety.clone(),
        }
    }

    /// Write this connection into a config's connection tables, the
    /// inverse of [`from_config`](Self::from_config).
    pub fn write_into(&self, config: &mut AppConfig) {
        config.nanonis.host_ip = self.host.clone();
        match config.nanonis.control_ports.first_mut() {
            Some(first) => *first = self.port,
            None => config.nanonis.control_ports.push(self.port),
        }
        config.nanonis.layout_file = self.layout_file.as_ref().map(|p| p.display().to_string());
        config.nanonis.settings_file = self.settings_file.as_ref().map(|p| p.display().to_string());
        config.data_acquisition.data_port = self.data_port;
        config.data_acquisition.sample_rate = self.sample_rate_hz.round() as u32;
        config.tcp_channel_mapping =
            (!self.tcp_channel_mapping.is_empty()).then(|| self.tcp_channel_mapping.clone());
        config.nanonis.motor_group = self.motor.group_number();
        config.nanonis.motor_z_approach = self.motor.z_approach;
        config.safety = self.safety.clone();
    }
}

/// The coarse motor a config's `[nanonis]` table describes. A group number
/// outside 1 to 6 falls back to group 1 with a warning: `validate` rejects
/// it, and this is not the place to fail.
pub fn motor_of(nanonis: &NanonisConfig) -> CoarseMotor {
    CoarseMotor {
        group: CoarseMotor::group_from_number(nanonis.motor_group).unwrap_or_else(|| {
            log::warn!(
                "nanonis.motor_group {} is not 1 to 6; driving group 1",
                nanonis.motor_group
            );
            MotorGroup::Group1
        }),
        z_approach: nanonis.motor_z_approach,
    }
}

/// What a session connects to.
#[derive(Debug, Clone, PartialEq)]
pub enum Backend {
    Nanonis(NanonisBackend),
    /// The in-memory mock, for trying tools without hardware: the
    /// `realistic` tip model over a partially oxidized Cu(110) surface, and
    /// no data stream. Seeded, so a run is reproducible.
    Mock(MockBackend),
}

impl Backend {
    /// The mock as tests want it: no limits file, and scans that take no
    /// time.
    pub fn mock() -> Self {
        Backend::Mock(MockBackend::default())
    }
}

/// How the mock is set up. What it simulates is fixed: a tip that pulses
/// make sharp or blunt, bands of Cu-O rows to scan and to dip into, and
/// dips that pick up an O atom, damage the tip or do nothing, by the odds
/// of [`DipRules::default`](crate::mock_controller::DipRules).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct MockBackend {
    /// Contact check, Z direction and limits, as for a real controller: a
    /// run is rehearsed under the rules it will have.
    pub safety: SafetyConfig,
    /// How long a scan line takes, each way. Zero for a test; some
    /// milliseconds let a scan be watched as it comes in.
    pub line_time: Duration,
    /// How pulses change the tip: by default as on a real conditioning
    /// run, where a sharp tip takes hundreds of them.
    pub tip: models::RealisticParams,
}

/// The layout and settings files a session loads on connect.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PresetFiles {
    pub layout: Option<PathBuf>,
    pub settings: Option<PathBuf>,
}

/// A settings or layout load that has happened this session. Shown so the
/// next operator knows the controller's state has moved.
#[derive(Debug, Clone, PartialEq)]
pub struct PresetLoad {
    pub path: PathBuf,
    /// `"connect"`, `"reload"`, or the name of the job that loaded it.
    pub by: String,
    pub at: SystemTime,
}

impl PresetLoad {
    /// A load of `path` by `by`, stamped now.
    pub fn now(path: impl Into<PathBuf>, by: &str) -> Self {
        Self {
            path: path.into(),
            by: by.to_string(),
            at: SystemTime::now(),
        }
    }
}

/// Where the session stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnState {
    #[default]
    Disconnected,
    /// A connect is under way on the session thread.
    Connecting,
    /// Connected and idle: the stream and the readouts are live.
    Connected,
    /// A job is running; the controller is busy.
    Running,
    /// The connection is broken; [`Session::reconnect`] may fix it.
    Poisoned,
}

/// One live value from the idle poll.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Readout {
    /// The registry name it was asked for: `"current"`, `"freq shift"`.
    pub key: &'static str,
    /// The signal's name as the controller reports it.
    pub name: String,
    pub index: SignalIndex,
    pub value: f64,
}

/// A signal read by name, from [`Session::read_named`].
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct SignalReading {
    /// The name it was asked for.
    pub asked: String,
    /// The signal's name as the controller reports it.
    pub name: String,
    pub index: u8,
    /// The value, or the mean of the samples, in `unit`.
    pub value: f64,
    /// The unit the controller names the signal with, `"A"` for
    /// `"Current (A)"`; `None` when the name carries none.
    pub unit: Option<String>,
    /// The samples' standard deviation, when more than one was read.
    pub std_dev: Option<f64>,
    pub samples: usize,
}

/// The unit in a controller's signal name, `"A"` from `"Current (A)"`.
pub(crate) fn unit_of(name: &str) -> Option<String> {
    let inner = name.trim_end().strip_suffix(')')?;
    let (_, unit) = inner.rsplit_once('(')?;
    (!unit.trim().is_empty()).then(|| unit.trim().to_string())
}

/// What a session last reported: kept by the session thread for whoever
/// asks without waiting for it, so it answers while a job runs, and by a
/// window mirroring the same updates.
#[derive(Debug, Clone, Default)]
pub struct SessionStatus {
    pub state: ConnState,
    pub facts: Option<ControllerFacts>,
    pub capabilities: HashSet<Capability>,
    pub readouts: Vec<Readout>,
    pub layout: Option<PresetLoad>,
    pub settings: Option<PresetLoad>,
    /// The last error the thread reported, cleared by the next state.
    pub error: Option<String>,
}

impl SessionStatus {
    /// The status of a session at hand, for a caller without a thread.
    pub fn of(session: &Session) -> Self {
        Self {
            state: session.state(),
            facts: session.facts().cloned(),
            capabilities: session.capabilities(),
            readouts: Vec::new(),
            layout: session.layout_load().cloned(),
            settings: session.settings_load().cloned(),
            error: None,
        }
    }

    /// Take in one update. A disconnect forgets the connection, all but
    /// the last error, which says why.
    pub fn apply(&mut self, update: &SessionUpdate) {
        match update {
            SessionUpdate::State(ConnState::Disconnected) => {
                *self = Self {
                    error: self.error.take(),
                    ..Self::default()
                };
            }
            SessionUpdate::State(state) => self.state = *state,
            SessionUpdate::Facts(facts) => self.facts = Some(facts.clone()),
            SessionUpdate::Capabilities(caps) => self.capabilities = caps.clone(),
            SessionUpdate::Readouts(readouts) => self.readouts = readouts.clone(),
            SessionUpdate::PresetsLoaded { layout, settings } => {
                self.layout = layout.clone();
                self.settings = settings.clone();
            }
            SessionUpdate::Error(e) => self.error = Some(e.clone()),
            SessionUpdate::Samples(_) | SessionUpdate::JobFinished(_) => {}
        }
    }
}

/// What the session runs.
///
/// A job owns its parameters and does its work against the borrowed
/// controller; the session brackets it with a run log, so a job that is a
/// [`Routine`](crate::routine::Routine) wrapper is a few lines:
///
/// ```ignore
/// impl Job for TipPrepJob {
///     fn run(&mut self, cx: JobCx<'_>) -> Result<Outcome, SpmError> {
///         let fs = cx.registry.require("freq shift")?;
///         let current = cx.registry.require("current")?;
///         let mut routine = TipPrep::new(&self.config, fs, current);
///         run_routine(cx.controller, cx.events, cx.shutdown, &mut routine)
///     }
///     // ...
/// }
/// ```
///
/// A job that is not a routine gets the bare controller and is responsible
/// for its own cleanup. Either way the session writes `run_started` before
/// and `run_finished` after.
pub trait Job: Send {
    /// Short identifier: the log file name starts with it.
    fn name(&self) -> &str;

    /// The custom event kinds this job can write, for the run header.
    fn log_schema(&self) -> ToolSchema;

    /// The job's parameters as loaded, for the run header.
    fn header_config(&self) -> serde_json::Value;

    /// Do the work.
    fn run(&mut self, cx: JobCx<'_>) -> Result<Outcome, SpmError>;
}

/// What a [`Job`] runs against.
pub struct JobCx<'a> {
    pub controller: &'a mut GuardedController,
    pub registry: &'a SignalRegistry,
    pub events: &'a EventBus,
    pub shutdown: &'a ShutdownFlag,
}

struct Connection {
    controller: GuardedController,
    registry: SignalRegistry,
    files: PresetFiles,
    facts: ControllerFacts,
    settings: Option<PresetLoad>,
    layout: Option<PresetLoad>,
    readouts: Vec<(&'static str, String, SignalIndex)>,
}

/// A connection and the runs on it. See the [module docs](self).
pub struct Session {
    log_dir: Option<PathBuf>,
    conn: Option<Connection>,
    poisoned: bool,
}

impl Session {
    /// A disconnected session. Each job's JSONL log goes into `log_dir`;
    /// `None` writes no logs.
    pub fn new(log_dir: Option<PathBuf>) -> Self {
        Self {
            log_dir,
            conn: None,
            poisoned: false,
        }
    }

    /// Where the next job's log goes; `None` writes none. Takes effect from
    /// the next run.
    pub fn set_log_dir(&mut self, log_dir: Option<PathBuf>) {
        self.log_dir = log_dir;
    }

    /// Where the session stands; never `Connecting` or `Running`, which
    /// only the thread around it reports.
    pub fn state(&self) -> ConnState {
        match (&self.conn, self.poisoned) {
            (None, _) => ConnState::Disconnected,
            (Some(_), true) => ConnState::Poisoned,
            (Some(_), false) => ConnState::Connected,
        }
    }

    /// Connect to `backend`: build the controller, load its preset files,
    /// build the registry and, for Nanonis, start the data stream. An
    /// existing connection is closed first.
    pub fn connect(&mut self, backend: &Backend) -> Result<(), SpmError> {
        self.disconnect();
        match backend {
            Backend::Nanonis(nanonis) => self.connect_nanonis(nanonis),
            Backend::Mock(backend) => {
                // Before anything is built, as for Nanonis.
                backend.safety.limits().map_err(SpmError::Workflow)?;
                // What the mock's tip model counts as a sharp tip: what tip
                // prep does unless it is told otherwise.
                let [low, high] = crate::config::TipPrepConfig::default().sharp_tip_bounds;
                let scenario = SurfaceScenario::default().conditioned_by_pulses((low, high));
                let mut mock = MockController::builder()
                    .freq_shift_index(SignalIndex(2))
                    .freq_shift(models::realistic(backend.tip))
                    // Within-batch scatter, well under the default 1.0 Hz
                    // `max_std_dev`, so the stable-read statistics do real
                    // work without stalling in retries.
                    .sample_noise_hz(0.25)
                    // Z and current come from a loop behind the
                    // Z-controller, so the workbench has something to
                    // chart; the tip model keeps the frequency shift.
                    .loop_model(SignalIndex(3), SignalIndex(0), None)
                    // The same Z is the tip's height over the surface in a
                    // scan and in a dip.
                    .surface(SignalIndex(3), scenario)
                    .z_toward_surface(backend.safety.z_toward_surface)
                    .line_time(backend.line_time)
                    .build();
                let registry = build_registry(&mut mock, &[])?;
                // The model answers for index 2; make sure the registry
                // agrees, so a change to the mock's names cannot silently
                // point the tool at a constant channel.
                let resolved = registry.get_by_name("freq shift").map(|s| s.signal_index());
                if resolved != Some(SignalIndex(2)) {
                    return Err(SpmError::Workflow(format!(
                        "mock freq-shift index drifted: registry resolved {resolved:?}, \
                         the model answers for 2"
                    )));
                }
                let files = PresetFiles::default();
                self.install(
                    Box::new(mock),
                    registry,
                    files,
                    (None, None),
                    &backend.safety,
                )
            }
        }
    }

    fn connect_nanonis(&mut self, backend: &NanonisBackend) -> Result<(), SpmError> {
        // Before anything is connected or loaded.
        backend.safety.limits().map_err(SpmError::Workflow)?;
        let client = crate::NanonisClient::builder()
            .address(&backend.host)
            .port(backend.port)
            .build()?;
        let setup = NanonisSetupConfig {
            motor: backend.motor,
            ..Default::default()
        };
        let mut controller = NanonisController::new(client, setup);
        log::info!(
            "Connected to Nanonis at {}:{}; coarse motor group {}, {:?} approaches",
            backend.host,
            backend.port,
            backend.motor.group_number(),
            backend.motor.z_approach
        );

        // Files first, stream second: a settings file can change the TCP
        // logger's channel list, and Nanonis stops a live stream on that.
        let files = PresetFiles {
            layout: backend.layout_file.clone(),
            settings: backend.settings_file.clone(),
        };
        let (layout, settings) = load_presets(&mut controller, &files, "connect")?;

        let mapping: Vec<(u8, u8)> = backend
            .tcp_channel_mapping
            .iter()
            .map(|m| (m.nanonis_index, m.tcp_channel))
            .collect();
        let registry = build_registry(&mut controller, &mapping)?;

        let stream = StreamSetup::new(
            backend.host.as_str(),
            backend.data_port,
            backend.sample_rate_hz,
        );
        controller.start_streaming(&registry, &stream)?;

        self.install(
            Box::new(controller),
            registry,
            files,
            (layout, settings),
            &backend.safety,
        )
    }

    /// What the rules hold a routine to; `None` without a connection.
    pub fn limits(&self) -> Option<&Limits> {
        self.conn.as_ref().map(|conn| conn.controller.limits())
    }

    /// Connect with a controller and registry built elsewhere, loading
    /// `files` on the way in. For tests, and for controllers the session
    /// does not know how to build.
    pub fn connect_with(
        &mut self,
        mut controller: Box<dyn SpmController>,
        registry: SignalRegistry,
        files: PresetFiles,
    ) -> Result<(), SpmError> {
        self.disconnect();
        let loads = load_presets(&mut *controller, &files, "connect")?;
        let safety = SafetyConfig::default();
        self.install(controller, registry, files, loads, &safety)
    }

    fn install(
        &mut self,
        mut controller: Box<dyn SpmController>,
        registry: SignalRegistry,
        files: PresetFiles,
        (layout, settings): (Option<PresetLoad>, Option<PresetLoad>),
        safety: &SafetyConfig,
    ) -> Result<(), SpmError> {
        let facts = ControllerFacts::gather(&mut *controller, Some(&registry));
        let readouts = READOUT_NAMES
            .iter()
            .filter_map(|key| registry.get_by_name(key).map(|s| (key, s)))
            .map(|(key, s)| (*key, s.name.clone(), s.signal_index()))
            .collect();
        let signal = |key: &str| registry.get_by_name(key).map(|s| s.signal_index());
        let mut controller = GuardedController::new(controller);
        controller.configure(safety, signal("freq shift"), signal("current"))?;
        self.poisoned = false;
        self.conn = Some(Connection {
            controller,
            registry,
            files,
            facts,
            settings,
            layout,
            readouts,
        });
        Ok(())
    }

    /// Stop the stream and drop the controller. A no-op when disconnected.
    pub fn disconnect(&mut self) {
        if let Some(mut conn) = self.conn.take() {
            conn.controller.disconnect();
        }
        self.poisoned = false;
    }

    /// Re-establish a poisoned connection.
    pub fn reconnect(&mut self) -> Result<(), SpmError> {
        let conn = self.conn.as_mut().ok_or_else(not_connected)?;
        conn.controller.reconnect()?;
        self.poisoned = false;
        Ok(())
    }

    /// Load the connect-time layout and settings files again.
    pub fn reload_presets(&mut self) -> Result<(), SpmError> {
        let conn = self.connected_mut()?;
        let (layout, settings) = load_presets(&mut conn.controller, &conn.files, "reload")?;
        if layout.is_some() {
            conn.layout = layout;
        }
        if settings.is_some() {
            conn.settings = settings;
        }
        conn.facts = ControllerFacts::gather(&mut conn.controller, Some(&conn.registry));
        Ok(())
    }

    /// The connection's signal registry; `None` while disconnected.
    pub fn registry(&self) -> Option<&SignalRegistry> {
        self.conn.as_ref().map(|c| &c.registry)
    }

    /// What was learned about the controller on connect.
    pub fn facts(&self) -> Option<&ControllerFacts> {
        self.conn.as_ref().map(|c| &c.facts)
    }

    /// What the connected controller can do; empty while disconnected.
    pub fn capabilities(&self) -> HashSet<Capability> {
        self.conn
            .as_ref()
            .map(|c| c.controller.capabilities())
            .unwrap_or_default()
    }

    /// The last settings file loaded this session, by whom and when.
    pub fn settings_load(&self) -> Option<&PresetLoad> {
        self.conn.as_ref().and_then(|c| c.settings.as_ref())
    }

    /// The last layout file loaded this session.
    pub fn layout_load(&self) -> Option<&PresetLoad> {
        self.conn.as_ref().and_then(|c| c.layout.as_ref())
    }

    /// The stream's samples since `since`, if the connection streams.
    pub fn stream_since(&mut self, since: Instant) -> Option<StreamSnapshot> {
        self.conn.as_mut()?.controller.stream_since(since)
    }

    /// Read the idle readouts once. A connection error poisons the session.
    pub fn read_readouts(&mut self) -> Result<Vec<Readout>, SpmError> {
        let conn = self.connected_mut()?;
        let indices: Vec<SignalIndex> = conn.readouts.iter().map(|(_, _, i)| *i).collect();
        if indices.is_empty() {
            return Ok(Vec::new());
        }
        let values = match conn.controller.read_signals(&indices, false) {
            Ok(values) => values,
            Err(e) => {
                if e.is_connection_error() {
                    self.poisoned = true;
                }
                return Err(e);
            }
        };
        Ok(conn
            .readouts
            .iter()
            .zip(values)
            .map(|((key, name, index), value)| Readout {
                key,
                name: name.clone(),
                index: *index,
                value,
            })
            .collect())
    }

    /// Read signals by registry name: each once, or with `samples` set, as
    /// the mean and spread of that many stream samples. An unknown name is
    /// an error naming it; a connection error poisons the session.
    pub fn read_named(
        &mut self,
        names: &[String],
        samples: Option<usize>,
    ) -> Result<Vec<SignalReading>, SpmError> {
        let conn = self.connected_mut()?;
        let signals = names
            .iter()
            .map(|name| {
                conn.registry
                    .get_by_name(name)
                    .cloned()
                    .ok_or_else(|| SpmError::Workflow(format!("no signal called {name:?}")))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let read = |controller: &mut dyn SpmController| -> Result<Vec<SignalReading>, SpmError> {
            match samples {
                None => {
                    let indices: Vec<SignalIndex> =
                        signals.iter().map(|s| s.signal_index()).collect();
                    let values = controller.read_signals(&indices, true)?;
                    Ok(names
                        .iter()
                        .zip(&signals)
                        .zip(values)
                        .map(|((asked, signal), value)| SignalReading {
                            asked: asked.clone(),
                            name: signal.name.clone(),
                            index: signal.index,
                            value,
                            unit: unit_of(&signal.name),
                            std_dev: None,
                            samples: 1,
                        })
                        .collect())
                }
                Some(n) => {
                    // Streamed signals over the same stretch of the stream, so
                    // the readings are of one moment and the read lasts as
                    // long as one signal's would.
                    let indices: Vec<SignalIndex> =
                        signals.iter().map(|s| s.signal_index()).collect();
                    let columns = if indices.iter().all(|&i| controller.streams_signal(i)) {
                        controller.read_signals_samples(&indices, n)?
                    } else {
                        // One after another, and a polled one no longer than
                        // its round trips allow a caller to wait for.
                        let mut columns = Vec::with_capacity(indices.len());
                        for &index in &indices {
                            let n = match controller.streams_signal(index) {
                                true => n,
                                false => n.min(MAX_POLLED_SAMPLES),
                            };
                            columns.push(controller.read_signal_samples(index, n)?);
                        }
                        columns
                    };
                    Ok(names
                        .iter()
                        .zip(&signals)
                        .zip(columns)
                        .map(|((asked, signal), values)| {
                            // The same statistics the stable read judges by.
                            let (mean, std_dev, _) = compute_stability_metrics(&values);
                            SignalReading {
                                asked: asked.clone(),
                                name: signal.name.clone(),
                                index: signal.index,
                                value: mean,
                                unit: unit_of(&signal.name),
                                std_dev: Some(std_dev),
                                samples: values.len(),
                            }
                        })
                        .collect())
                }
            }
        };
        let result = read(&mut conn.controller);
        if let Err(e) = &result
            && e.is_connection_error()
        {
            self.poisoned = true;
        }
        result
    }

    /// Ask the controller something outside a job, with the registry at
    /// hand to name what comes back. Nothing is logged; a connection error
    /// poisons the session, as a job's would.
    pub fn query<T>(
        &mut self,
        f: impl FnOnce(&mut dyn SpmController, &SignalRegistry) -> Result<T, SpmError>,
    ) -> Result<T, SpmError> {
        let conn = self.connected_mut()?;
        let result = f(&mut conn.controller, &conn.registry);
        if let Err(e) = &result
            && e.is_connection_error()
        {
            self.poisoned = true;
        }
        result
    }

    /// Where job logs go, if anywhere.
    pub fn log_dir(&self) -> Option<&Path> {
        self.log_dir.as_deref()
    }

    /// Run one job on the connection.
    ///
    /// Opens the job's log (when the session has a log directory), writes
    /// `run_started` with the job's schema, config and the controller facts,
    /// runs the job with `observers` also attached, and writes
    /// `run_finished`. A panic inside the job is caught and reported as an
    /// error; the connection stays usable unless the controller reports
    /// itself poisoned afterwards.
    pub fn run(
        &mut self,
        job: &mut dyn Job,
        shutdown: &ShutdownFlag,
        observers: Vec<Box<dyn Observer>>,
    ) -> Result<Outcome, SpmError> {
        let log_dir = self.log_dir.clone();
        let conn = self.connected_mut()?;

        let mut events = EventBus::new();
        let loads = Arc::new(LoadWatcher::default());
        events.add_observer(Box::new(Arc::clone(&loads)));
        if let Some(dir) = log_dir {
            let path = log_path(&dir, job.name())
                .map_err(|e| SpmError::Workflow(format!("cannot open the run log: {e}")))?;
            let file = fs::File::create(&path)
                .map_err(|e| SpmError::Workflow(format!("cannot open the run log: {e}")))?;
            log::info!("Event log: {}", path.display());
            events.add_observer(Box::new(FileLogger::new(file)));
        }
        for observer in observers {
            events.add_observer(observer);
        }

        events.emit(Event::run_started(RunHeader::new(
            job.log_schema(),
            job.header_config(),
            conn.facts.clone(),
        )));

        // Between jobs the instrument is the operator's.
        conn.controller.forget();
        let name = job.name().to_string();
        // After a panic the job is not touched again, and the controller's
        // own harness has already restored the hardware.
        let caught = closing_the_log(&events, || {
            job.run(JobCx {
                controller: &mut conn.controller,
                registry: &conn.registry,
                events: &events,
                shutdown,
            })
        });
        let result = match caught {
            Ok(result) => result,
            Err(payload) => {
                let message = panic_message(&*payload);
                log::error!("Job '{name}' panicked: {message}");
                Err(SpmError::Workflow(format!(
                    "job '{name}' panicked: {message}"
                )))
            }
        };

        // A load during the run moved the controller's state for good.
        let (layout, settings) = loads.take();
        if let Some(path) = layout {
            conn.layout = Some(PresetLoad::now(path, &name));
        }
        if let Some(path) = settings {
            conn.settings = Some(PresetLoad::now(path, &name));
        }
        if !conn.controller.is_connected() {
            log::warn!("The connection is poisoned after job '{name}'; reconnect before the next");
            self.poisoned = true;
        }
        result
    }

    fn connected_mut(&mut self) -> Result<&mut Connection, SpmError> {
        if self.poisoned {
            return Err(SpmError::Workflow(
                "the connection is poisoned; reconnect first".into(),
            ));
        }
        self.conn.as_mut().ok_or_else(not_connected)
    }
}

fn not_connected() -> SpmError {
    SpmError::Workflow("not connected".into())
}

/// The registry every backend gets: the standard TCP map plus `mapping`,
/// names from the controller, aliases.
fn build_registry(
    controller: &mut dyn SpmController,
    mapping: &[(u8, u8)],
) -> Result<SignalRegistry, SpmError> {
    Ok(SignalRegistry::builder()
        .with_standard_map()
        .add_tcp_map(mapping)
        .from_controller(controller)?
        .create_aliases()
        .build())
}

/// Load the layout, then the settings, through the same controller methods
/// a routine uses. Returns what was loaded, stamped with `by`.
fn load_presets(
    controller: &mut dyn SpmController,
    files: &PresetFiles,
    by: &str,
) -> Result<(Option<PresetLoad>, Option<PresetLoad>), SpmError> {
    let layout = match &files.layout {
        Some(path) => {
            controller.load_layout(path)?;
            Some(PresetLoad::now(path, by))
        }
        None => None,
    };
    let settings = match &files.settings {
        Some(path) => {
            controller.load_settings(path)?;
            Some(PresetLoad::now(path, by))
        }
        None => None,
    };
    Ok((layout, settings))
}

/// `<dir>/<job>_<UTC timestamp>.jsonl`, creating `dir`.
fn log_path(dir: &Path, job: &str) -> std::io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    Ok(dir.join(format!(
        "{job}_{}.jsonl",
        chrono::Utc::now().format("%Y%m%d_%H%M%S")
    )))
}

/// Picks the preset loads a job reports out of its event stream.
#[derive(Default)]
struct LoadWatcher(Mutex<(Option<PathBuf>, Option<PathBuf>)>);

impl LoadWatcher {
    fn take(&self) -> (Option<PathBuf>, Option<PathBuf>) {
        std::mem::take(&mut *self.0.lock())
    }
}

impl Observer for Arc<LoadWatcher> {
    fn on_event(&self, event: &Event) {
        let Event::Custom { kind, data, .. } = event else {
            return;
        };
        let path = data.get("path").and_then(|p| p.as_str()).map(PathBuf::from);
        let mut loads = self.0.lock();
        if kind == LayoutLoadedEvent::KIND {
            loads.0 = path;
        } else if kind == SettingsLoadedEvent::KIND {
            loads.1 = path;
        }
    }
}

// ============================================================================
// The session thread
// ============================================================================

/// What a GUI asks the session thread to do.
pub enum SessionCmd {
    /// Connect to a backend, closing any connection first.
    Connect(Backend),
    Disconnect,
    /// Connect again to the same backend, after a poisoned connection.
    Reconnect,
    /// Load the connection's layout and settings files again.
    ReloadPresets,
    /// Where the next job's log goes; `None` writes none.
    SetLogDir(Option<PathBuf>),
    /// Run a job. `events` receives every event of the run; `shutdown` is
    /// how to stop it.
    Run {
        job: Box<dyn Job>,
        shutdown: ShutdownFlag,
        events: Sender<Event>,
    },
    /// Run a closure on the session thread, with the session. How a
    /// control server reads the controller without a command per request.
    Call(Box<dyn FnOnce(&mut Session) + Send>),
    /// End the thread, disconnecting first.
    Quit,
}

/// What the session thread reports.
#[derive(Debug, Clone)]
pub enum SessionUpdate {
    State(ConnState),
    /// On connect and after a preset reload.
    Facts(ControllerFacts),
    Capabilities(HashSet<Capability>),
    /// Idle only, about twice a second.
    Readouts(Vec<Readout>),
    /// Idle only, about ten times a second: the stream's samples since the
    /// last piece, for a live chart.
    Samples(StreamSamples),
    /// The last loads, after a connect, a reload or a job that loaded one.
    PresetsLoaded {
        layout: Option<PresetLoad>,
        settings: Option<PresetLoad>,
    },
    JobFinished(Result<Outcome, String>),
    Error(String),
}

/// A piece of the stream: `at_s` is when it was taken, in seconds since
/// the session thread started, and the snapshot's times are relative to
/// that, so a sample's time is `at_s + t_s[i]`.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamSamples {
    pub at_s: f64,
    pub snapshot: StreamSnapshot,
}

/// The GUI's end of a session thread. Dropping it asks the thread to quit.
pub struct SessionHandle {
    remote: SessionRemote,
    updates: Receiver<SessionUpdate>,
    thread: Option<JoinHandle<()>>,
}

/// A second way into a session thread, for a server beside the GUI: sends
/// commands and reads the last status, but does not own the thread or its
/// updates. Cheap to clone.
#[derive(Clone)]
pub struct SessionRemote {
    commands: Sender<SessionCmd>,
    status: Arc<Mutex<SessionStatus>>,
}

impl SessionRemote {
    /// Send a command. Fails only if the thread is gone.
    pub fn send(&self, cmd: SessionCmd) -> Result<(), SpmError> {
        self.commands
            .send(cmd)
            .map_err(|_| SpmError::Workflow("the session thread has ended".into()))
    }

    /// What the thread last reported. Never waits for the thread.
    pub fn status(&self) -> SessionStatus {
        self.status.lock().clone()
    }
}

impl SessionHandle {
    /// A remote on this thread, for a server.
    pub fn remote(&self) -> SessionRemote {
        self.remote.clone()
    }

    /// Send a command. Fails only if the thread is gone.
    pub fn send(&self, cmd: SessionCmd) -> Result<(), SpmError> {
        self.remote.send(cmd)
    }

    /// Updates since the last call, oldest first. Never blocks.
    pub fn drain(&self) -> Vec<SessionUpdate> {
        self.updates.try_iter().collect()
    }

    /// The update channel, for a caller that wants to block on it.
    pub fn updates(&self) -> &Receiver<SessionUpdate> {
        &self.updates
    }

    /// Ask the thread to quit and wait for it. Blocks until a running job
    /// ends, so request its shutdown first.
    pub fn join(mut self) {
        self.shutdown();
    }

    /// [`join`](Self::join) for an owner that cannot give the handle up,
    /// such as an app's exit hook. A second call returns at once.
    pub fn shutdown(&mut self) {
        let _ = self.remote.send(SessionCmd::Quit);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for SessionHandle {
    /// Waits for the thread, so a process on its way out cannot end it
    /// mid-cleanup with the tip still engaged.
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Put a disconnected session on its own thread.
pub fn spawn(log_dir: Option<PathBuf>) -> SessionHandle {
    spawn_with(Session::new(log_dir))
}

/// Put an existing session, connected or not, on its own thread.
pub fn spawn_with(session: Session) -> SessionHandle {
    let (commands, command_rx) = crossbeam_channel::unbounded();
    let (update_tx, updates) = crossbeam_channel::unbounded();
    // Seeded from the session, not left at the default until the thread
    // first reports: a `status` asked before then would read a session
    // handed over connected as disconnected.
    let status = Arc::new(Mutex::new(SessionStatus::of(&session)));
    let shared = Arc::clone(&status);
    let thread = thread::Builder::new()
        .name("session".into())
        .spawn(move || run_loop(session, command_rx, update_tx, shared))
        .expect("spawning the session thread");
    SessionHandle {
        remote: SessionRemote { commands, status },
        updates,
        thread: Some(thread),
    }
}

fn run_loop(
    mut session: Session,
    commands: Receiver<SessionCmd>,
    updates: Sender<SessionUpdate>,
    status: Arc<Mutex<SessionStatus>>,
) {
    let report = |update: SessionUpdate| {
        status.lock().apply(&update);
        let _ = updates.send(update);
    };
    report(SessionUpdate::State(session.state()));
    // A session handed over connected has had no connect on this thread to
    // report what it is connected to.
    if session.state() == ConnState::Connected {
        describe_connection(&session, &report);
    }
    let epoch = Instant::now();
    let mut last_tap = epoch;
    let mut tick: u32 = 0;
    loop {
        match commands.recv_timeout(TAP_PERIOD) {
            Ok(SessionCmd::Quit) => break,
            Ok(cmd) => {
                // `Session::run` catches a job's panic; this catches the
                // rest, so one bad command cannot end the thread that every
                // later command needs.
                let caught =
                    panic::catch_unwind(AssertUnwindSafe(|| handle(&mut session, cmd, &report)));
                if let Err(payload) = caught {
                    let message = panic_message(&*payload);
                    log::error!("Session command panicked: {message}");
                    report(SessionUpdate::Error(format!("command panicked: {message}")));
                    report(SessionUpdate::State(session.state()));
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                if session.state() != ConnState::Connected {
                    continue;
                }
                let now = Instant::now();
                if let Some(snapshot) = session.stream_since(last_tap) {
                    report(SessionUpdate::Samples(StreamSamples {
                        at_s: now.duration_since(epoch).as_secs_f64(),
                        snapshot,
                    }));
                }
                last_tap = now;
                tick = tick.wrapping_add(1);
                if tick.is_multiple_of(READOUT_EVERY) {
                    match session.read_readouts() {
                        Ok(readouts) => report(SessionUpdate::Readouts(readouts)),
                        Err(e) => {
                            report(SessionUpdate::Error(format!("readout failed: {e}")));
                            report(SessionUpdate::State(session.state()));
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    session.disconnect();
    report(SessionUpdate::State(ConnState::Disconnected));
}

/// What the session is connected to: its facts, capabilities and files.
fn describe_connection(session: &Session, report: &dyn Fn(SessionUpdate)) {
    if let Some(facts) = session.facts() {
        report(SessionUpdate::Facts(facts.clone()));
    }
    report(SessionUpdate::Capabilities(session.capabilities()));
    report(SessionUpdate::PresetsLoaded {
        layout: session.layout_load().cloned(),
        settings: session.settings_load().cloned(),
    });
}

fn handle(session: &mut Session, cmd: SessionCmd, report: &dyn Fn(SessionUpdate)) {
    let describe = |session: &Session| describe_connection(session, report);
    match cmd {
        SessionCmd::Connect(backend) => {
            report(SessionUpdate::State(ConnState::Connecting));
            match session.connect(&backend) {
                Ok(()) => describe(session),
                Err(e) => report(SessionUpdate::Error(format!("connect failed: {e}"))),
            }
            report(SessionUpdate::State(session.state()));
        }
        SessionCmd::Disconnect => {
            session.disconnect();
            report(SessionUpdate::State(session.state()));
        }
        SessionCmd::Reconnect => {
            if let Err(e) = session.reconnect() {
                report(SessionUpdate::Error(format!("reconnect failed: {e}")));
            }
            report(SessionUpdate::State(session.state()));
        }
        SessionCmd::SetLogDir(dir) => session.set_log_dir(dir),
        SessionCmd::ReloadPresets => {
            match session.reload_presets() {
                Ok(()) => describe(session),
                Err(e) => report(SessionUpdate::Error(format!("reload failed: {e}"))),
            }
            report(SessionUpdate::State(session.state()));
        }
        SessionCmd::Run {
            mut job,
            shutdown,
            events,
        } => {
            report(SessionUpdate::State(ConnState::Running));
            let forwarder: Box<dyn Observer> = Box::new(ChannelForwarder::new(events));
            let result = session.run(&mut *job, &shutdown, vec![forwarder]);
            report(SessionUpdate::JobFinished(
                result.map_err(|e| e.to_string()),
            ));
            report(SessionUpdate::PresetsLoaded {
                layout: session.layout_load().cloned(),
                settings: session.settings_load().cloned(),
            });
            report(SessionUpdate::State(session.state()));
        }
        SessionCmd::Call(call) => {
            call(session);
            // A call that broke the link poisoned the session; the idle
            // loop skips a poisoned session, so say so here.
            report(SessionUpdate::State(session.state()));
        }
        SessionCmd::Quit => unreachable!("Quit is handled by the loop"),
    }
}
