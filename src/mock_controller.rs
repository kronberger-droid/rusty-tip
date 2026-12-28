//! In-memory [`SpmController`] for exercising the tip-prep routine without a
//! real Nanonis system.
//!
//! The mock lets you drive the full [`run_tip_prep`](crate::tip_prep::run_tip_prep)
//! algorithm — and the edge cases that are dangerous or impossible to provoke
//! on real hardware — entirely in software:
//!
//! * **Tip model** — a closure that decides what `freq_shift` the (virtual)
//!   tip currently exhibits. Because the routine's branching is driven almost
//!   entirely by this one signal, the model is what selects the outcome. See
//!   [`models`] for ready-made models and [`MockControllerBuilder::freq_shift`]
//!   to supply your own.
//! * **Surface** — what a scan shows: Cu(110) with CuOx bands, drawn line by
//!   line by a tip that is clean, carries an O atom or is damaged. See
//!   [`surface`] and [`MockControllerBuilder::surface`].
//! * **Recorded scans** — real `.sxm` frames in place of that surface. See
//!   [`replay`].
//! * **Dips** — what going into that surface does to the tip. See [`dip`].
//! * **Fault injection** — make any controller method fail on its Nth call (or
//!   every call) with a chosen [`FaultKind`], including a connection drop. This
//!   is how you test that the routine cleans up (withdraws, tears down) when an
//!   I/O error strikes mid-run.
//! * **Observations** — every method call, plus running counters (pulses,
//!   approaches, withdraws, last bias, …), are recorded behind a shared handle
//!   you can read *after* the routine finishes (it consumes the controller).
//!
//! ```no_run
//! use rusty_tip::mock_controller::{MockController, models};
//! use rusty_tip::event::EventBus;
//! use rusty_tip::shutdown::ShutdownFlag;
//! use rusty_tip::config::AppConfig;
//! use rusty_tip::tip_prep::{TipPrepParams, run_tip_prep};
//!
//! // `freq shift` is index 2 in the mock's signal table; index 0 is the
//! // current, which a landing is judged on.
//! let freq_shift_index = rusty_tip::SignalIndex(2);
//! // Tip is blunt (-40 Hz) until 3 pulses land, then sharp (-1 Hz). Conditioning
//! // drives the shift *up* toward the sharp window; see [`models::realistic`]
//! // for a model that follows real conditioning statistics.
//! let mock = MockController::builder()
//!     .freq_shift_index(freq_shift_index)
//!     .freq_shift(models::sharpens_after(3, -40.0, -1.0))
//!     .build();
//! let obs = mock.observations(); // clone the handle BEFORE moving the mock
//!
//! let outcome = run_tip_prep(
//!     Box::new(mock),
//!     TipPrepParams {
//!         events: &EventBus::new(),
//!         shutdown: &ShutdownFlag::new(),
//!         config: &AppConfig::default(),
//!         freq_shift: freq_shift_index,
//!         current: rusty_tip::SignalIndex(0),
//!     },
//! );
//!
//! println!("pulses fired: {}", obs.lock().pulses.len());
//! ```

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

use nanonis_rs::Position;
use nanonis_rs::motor::{MotorDirection, MotorDisplacement, MovementMode, Position3D};
use nanonis_rs::oscilloscope::OsciData;
use nanonis_rs::scan::{
    AutopasteMode, AutosaveMode, ScanAction, ScanConfig, ScanDirection, ScanFrame, ScanProps,
    ScanPropsBuilder,
};
use nanonis_rs::tcplog::TCPLogStatus;
use nanonis_rs::tip_recovery::TipShaperConfig;

use crate::controllers::{
    ControllerId, ControllerParams, ControllerReading, PllAmplitudeParams, PllPhaseParams,
    ZControllerParams, ZLoopInput,
};
use crate::loop_model::{Sample, ZLoop};

pub mod dip;
pub mod replay;
pub mod sim;
pub mod surface;
use crate::machine_state::{TipCondition, TowardSurface};
use crate::signal_registry::SignalIndex;
pub use dip::{DipOdds, DipRules, MockDip};
use nanonis_rs::scan::{ScanLineEnd, ScanLineMovement};
pub use replay::Recording;
pub use sim::{DriftScenario, FreqShiftNoise, ZNoise};
use sim::{FreqShiftState, ZState};
pub use surface::{Contrast, CuOxSurface, SurfaceScenario, TipLook};
use surface::{Instrument, RETRACE_OFFSET_M, SurfaceSignals, SurfaceSim, frame_size};

use crate::spm_controller::{
    AcquisitionMode, Capability, DataStreamStatus, DriftComp, Result, ScanBuffer, SpmController,
    StreamSnapshot, TriggerSetup, ZControllerStatus, ZHomeMode,
};
use crate::spm_error::SpmError;

/// A scriptable freq-shift model: given the current [`MockObservations`],
/// return the frequency shift (Hz) the virtual tip exhibits on this read.
///
/// `FnMut` (not `Fn`) so models may carry their own evolving state.
pub type FreqShiftModel = Box<dyn FnMut(&MockObservations) -> f64 + Send>;

/// The kind of error a [scheduled fault](MockControllerBuilder::fail_on_call)
/// produces when it fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultKind {
    /// Network/IO failure (`SpmError::Io`). Considered a connection error.
    Io,
    /// Operation timed out (`SpmError::Timeout`). Considered a connection error.
    Timeout,
    /// Malformed response / type mismatch (`SpmError::Protocol`).
    Protocol,
    /// Hardware/server-reported error with the given code (`SpmError::Hardware`).
    Hardware(i32),
    /// Like [`Io`](FaultKind::Io), but also flips the mock to "disconnected"
    /// so [`is_connected`](SpmController::is_connected) returns `false` until
    /// [`reconnect`](SpmController::reconnect) is called.
    Disconnect,
}

impl FaultKind {
    fn to_error(self) -> SpmError {
        match self {
            FaultKind::Io | FaultKind::Disconnect => SpmError::Io {
                source: std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "mock: injected I/O fault",
                ),
                context: "mock controller".into(),
            },
            FaultKind::Timeout => SpmError::Timeout("mock: injected timeout".into()),
            FaultKind::Protocol => SpmError::Protocol("mock: injected protocol error".into()),
            FaultKind::Hardware(code) => SpmError::Hardware {
                code,
                message: "mock: injected hardware error".into(),
            },
        }
    }
}

/// Everything observable about a [`MockController`] run, recorded live behind a
/// shared handle so it can be inspected after the routine consumes the mock.
#[derive(Debug, Clone)]
pub struct MockObservations {
    /// Ordered log of every controller method invoked, by name. Use this to
    /// assert on *sequence* — e.g. that `withdraw` ran during cleanup after a
    /// mid-run fault.
    pub calls: Vec<&'static str>,
    /// Per-method invocation counts (drives fault scheduling too).
    pub call_counts: HashMap<&'static str, usize>,
    /// Most recent voltage passed to `set_bias`.
    pub bias: f64,
    /// Every voltage passed to `bias_pulse`, in order. `len()` is the pulse count.
    pub pulses: Vec<f64>,
    /// Most recent z-controller setpoint.
    pub z_setpoint: f64,
    /// Current safe-tip enable state.
    pub safe_tip_enabled: bool,
    /// Safe-tip settings as `safe_tip_configure` last left them:
    /// `(auto_recovery, auto_pause_scan, threshold_a)`.
    pub safe_tip_config: (bool, bool, f64),
    /// Whether a scan is currently running.
    pub scan_running: bool,
    /// `prepare()` has been called.
    pub prepared: bool,
    /// `teardown()` has been called.
    pub torn_down: bool,
    /// `disconnect()` has been called.
    pub disconnected: bool,
    /// Every path passed to `load_settings`, in order.
    pub settings_loaded: Vec<String>,
    /// Every path passed to `load_layout`, in order.
    pub layouts_loaded: Vec<String>,
    /// Number of `auto_approach` calls.
    pub approach_count: usize,
    /// Number of `withdraw` calls.
    pub withdraw_count: usize,
    /// Number of coarse-motor moves (`move_motor` + `move_motor_3d`).
    pub motor_moves: usize,
    /// Every `move_motor_3d` displacement as `(x, y, z)` steps, in order.
    pub motor_displacements: Vec<(i16, i16, i16)>,
    /// Number of freq-shift reads served by the tip model.
    pub freq_reads: usize,
    /// Every value the tip model returned, in order. `len()` equals
    /// [`freq_reads`](Self::freq_reads); useful for asserting on (or plotting)
    /// the trajectory a model produced.
    pub freq_values: Vec<f64>,
    /// Connection health; flipped to `false` by a [`FaultKind::Disconnect`].
    pub connected: bool,
    /// Every path passed to `multi_pass_load`, in order.
    pub multi_pass_loaded: Vec<String>,
    /// Latest state passed to `multi_pass_activate`, if it was ever called.
    pub multi_pass_active: Option<bool>,
    /// The scan buffer, as `scan_buffer_set` last left it.
    pub scan_buffer: ScanBuffer,
    /// Line ends `scan_wait_end_of_line` will hand out, in order, before any
    /// of a scanned [`CuOxSurface`]. Once these run out it reports a timeout,
    /// so a loop that never checks `timed_out` spins forever here rather than
    /// on the machine.
    pub scan_line_ends: VecDeque<ScanLineEnd>,
    /// Whether the Z controller reports itself on. Tests that care about the
    /// feedback loop being closed flip this.
    pub z_controller_on: bool,
    /// Where `set_z_position` or `go_z_home` last put the tip, m; zero, the
    /// surface, after an approach. With a loop model the model holds the
    /// position instead.
    pub z_position_m: f64,
    /// The Z home position, as `set_z_home` last left it. `go_z_home` takes
    /// it as a change of Z.
    pub z_home_m: f64,
    /// Whether the Z controller reports safe-tip protection as having fired.
    /// Takes precedence over `z_controller_on`, as it does on the machine:
    /// a tripped safe-tip has already switched the controller off.
    pub safe_tip_tripped: bool,
    /// Drift compensation, as `drift_comp_set` last left it.
    pub drift_comp: DriftComp,
    /// Every set of velocities written, in order.
    pub drift_comp_writes: Vec<DriftComp>,
    /// Simulated time since the Z move, s, as far as the drifting Z has
    /// streamed: the clock a [`DriftScenario`]'s truth is read on.
    pub z_sim_time_s: f64,
    /// What the tip really is, whatever a classifier says. `None` without a
    /// [`SurfaceScenario`].
    pub tip: Option<TipCondition>,
    /// How that tip images the surface.
    /// Over a [`Recording`] only its frequency shift counts.
    pub tip_look: Option<TipLook>,
    /// Name of the [`Recording`] that scans show of that tip, if it is not
    /// drawn.
    pub recording: Option<String>,
    /// What the tip was for every line of the latest scan, in the order
    /// scanned.
    pub scanned_tips: Vec<TipCondition>,
    /// How far past the height the loop held the tip was for each of those
    /// lines, toward the surface. All 0 while the loop is on.
    pub scanned_depths_m: Vec<f64>,
    /// Every dip of the Tip Shaper, and every other time the tip went into
    /// the surface, once it was out again.
    pub dips: Vec<MockDip>,
}

impl Default for MockObservations {
    fn default() -> Self {
        Self {
            calls: Vec::new(),
            call_counts: HashMap::new(),
            bias: 0.0,
            pulses: Vec::new(),
            z_setpoint: 0.0,
            safe_tip_enabled: false,
            safe_tip_config: (false, true, 1e-9),
            scan_running: false,
            prepared: false,
            torn_down: false,
            disconnected: false,
            settings_loaded: Vec::new(),
            layouts_loaded: Vec::new(),
            approach_count: 0,
            withdraw_count: 0,
            motor_moves: 0,
            motor_displacements: Vec::new(),
            freq_reads: 0,
            freq_values: Vec::new(),
            connected: true,
            multi_pass_loaded: Vec::new(),
            multi_pass_active: None,
            z_controller_on: true,
            z_position_m: 0.0,
            z_home_m: 0.0,
            safe_tip_tripped: false,
            drift_comp: DriftComp {
                enabled: false,
                vx: 0.0,
                vy: 0.0,
                vz: 0.0,
                saturation_limit_percent: 10.0,
                x_saturated: false,
                y_saturated: false,
                z_saturated: false,
            },
            drift_comp_writes: Vec::new(),
            z_sim_time_s: 0.0,
            tip: None,
            tip_look: None,
            recording: None,
            scanned_tips: Vec::new(),
            scanned_depths_m: Vec::new(),
            dips: Vec::new(),
            scan_line_ends: VecDeque::new(),
            scan_buffer: ScanBuffer {
                channels: vec![SignalIndex(0), SignalIndex(30)],
                pixels: 256,
                lines: 256,
            },
        }
    }
}

impl MockObservations {
    /// How many times `method` was called.
    pub fn count(&self, method: &str) -> usize {
        self.call_counts.get(method).copied().unwrap_or(0)
    }

    /// `true` if `method` was ever called.
    pub fn called(&self, method: &str) -> bool {
        self.count(method) > 0
    }

    /// Index of the first call to `method` in [`calls`](Self::calls), if any.
    pub fn first_index(&self, method: &str) -> Option<usize> {
        self.calls.iter().position(|&m| m == method)
    }

    /// Index of the last call to `method` in [`calls`](Self::calls), if any.
    pub fn last_index(&self, method: &str) -> Option<usize> {
        self.calls.iter().rposition(|&m| m == method)
    }
}

/// Small deterministic PRNG (xorshift64\*) so mock runs are reproducible —
/// a figure generated from a mock run can be regenerated exactly.
///
/// Deliberately not `rand`: the crate isn't a dependency, and a fixed-seed
/// generator is the property we actually want here.
#[derive(Debug, Clone, Copy)]
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Guard the all-zero state, which xorshift can never escape.
        Rng(if seed == 0 {
            0x9E37_79B9_7F4A_7C15
        } else {
            seed
        })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform in `[0, 1)`.
    fn uniform(&mut self) -> f64 {
        // Top 53 bits land exactly in an f64 mantissa, so no rounding bias.
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    /// Standard normal, via Box-Muller.
    fn normal(&mut self) -> f64 {
        let u1 = self.uniform().max(f64::MIN_POSITIVE);
        let u2 = self.uniform();
        (-2.0 * u1.ln()).sqrt() * (std::f64::consts::TAU * u2).cos()
    }
}

/// A fault scheduled to fire on a specific call number of a method.
#[derive(Debug, Clone, Copy)]
struct ScheduledFault {
    /// 1-based call ordinal at which to fire.
    on_call: usize,
    kind: FaultKind,
}

/// An in-memory [`SpmController`] for tests and dry-runs. Build via
/// [`MockController::builder`].
pub struct MockController {
    obs: Arc<Mutex<MockObservations>>,
    freq_shift_index: SignalIndex,
    /// The current channel, `Current (A)` in the signal table, when no
    /// loop model owns it.
    current_index: SignalIndex,
    model: FreqShiftModel,
    /// Value returned for any non-freq-shift signal index.
    default_signal: f64,
    /// Within-batch scatter added by `read_signal_samples` on the
    /// freq-shift channel. `None` keeps the legacy constant batches.
    df_noise: Option<FreqShiftNoise>,
    df_state: FreqShiftState,
    /// Where the PLL rails: freq-shift samples are clamped to `±rail`.
    df_rail_hz: Option<f64>,
    /// The stream rate the mock reports when no simulation sets one.
    stream_rate_hz: Option<f64>,
    /// PRNG state for the noise models.
    noise_rng: Rng,
    /// Faults that fire on a specific call ordinal, keyed by method name.
    faults_once: HashMap<&'static str, Vec<ScheduledFault>>,
    /// Faults that fire on *every* call, keyed by method name.
    faults_always: HashMap<&'static str, FaultKind>,
    capabilities: HashSet<Capability>,
    position: Position,
    scan_config: ScanConfig,
    scan_frame: ScanFrame,
    /// How many `auto_approach_running` polls each approach stays "running"
    /// for. Zero means an approach is over as soon as it starts.
    approach_polls: usize,
    approach_polls_left: usize,
    /// A drifting Z signal, when [`MockControllerBuilder::z_drift`] set one up.
    z_drift: Option<ZDriftSim>,
    /// The feedback controllers, as written.
    loops: BTreeMap<ControllerId, MockLoop>,
    /// A Z loop that answers to the Z-controller's parameters and drives
    /// the Z and current signals, when
    /// [`MockControllerBuilder::loop_model`] set one up.
    loop_sim: Option<LoopSim>,
    line_time: Duration,
    /// What a scan shows, when [`MockControllerBuilder::surface`] set it up.
    surface: Option<SurfaceSim>,
    /// `1.0` where Z grows away from the surface, `-1.0` toward it. Inside
    /// the mock Z grows away; this is applied to what goes in and out.
    z_sign: f64,
    /// The height the loop last held, grown away from the surface.
    held_z_m: f64,
}

/// The Z loop model behind the mock's Z-controller: which signal indices
/// it owns, and when it was last streamed from.
#[derive(Debug, Clone)]
struct LoopSim {
    z_index: SignalIndex,
    current_index: SignalIndex,
    /// The frequency-shift index, when the model owns it rather than the
    /// tip model.
    freq_shift_index: Option<SignalIndex>,
    rate_hz: f64,
    /// Relative scatter on the current and absolute on Z, per sample.
    current_noise: f64,
    z_noise_m: f64,
    /// As [`MockController::z_sign`].
    z_sign: f64,
    model: ZLoop,
    last_tap: Option<Instant>,
}

impl MockController {
    /// After anything changed the Z-controller's entry in `loops`: the
    /// observations and the loop model, if there is one, follow it.
    fn sync_z_loop(&mut self) {
        let Some(l) = self.loops.get(&ControllerId::Z) else {
            return;
        };
        {
            let mut obs = self.obs.lock();
            obs.z_controller_on = l.enabled;
            if let ControllerParams::Z(p) = &l.params {
                obs.z_setpoint = p.setpoint;
            }
        }
        if let Some(sim) = &mut self.loop_sim {
            sim.adopt(l);
        }
    }

    /// Whether the loop holds the tip.
    fn loop_closed(&self) -> bool {
        let obs = self.obs.lock();
        obs.z_controller_on && !obs.safe_tip_tripped
    }

    /// Where the tip is, grown away from the surface.
    fn z_m(&self) -> f64 {
        match &self.loop_sim {
            Some(sim) => sim.model.z_m,
            None => self.z_sign * self.obs.lock().z_position_m,
        }
    }

    /// Put the tip somewhere with the loop open.
    fn place_z(&mut self, z_m: f64) {
        self.obs.lock().z_position_m = self.z_sign * z_m;
        if let Some(sim) = &mut self.loop_sim {
            sim.model.place(z_m);
        }
        self.follow_tip();
    }

    /// Remember the height depths are counted from, while the loop holds it.
    fn note_held_z(&mut self) {
        if self.loop_closed() {
            self.held_z_m = self.z_m();
        }
    }

    /// Open or close the loop, everywhere that is kept. Opened, depths count
    /// from the height it held; closed, it brings the tip back there.
    fn switch_z_loop(&mut self, closed: bool) {
        if !closed {
            self.note_held_z();
        }
        self.obs.lock().z_controller_on = closed;
        if let Some(l) = self.loops.get_mut(&ControllerId::Z) {
            l.enabled = closed;
        }
        match &mut self.loop_sim {
            Some(sim) => sim.switch(closed),
            None if closed => self.obs.lock().z_position_m = self.z_sign * self.held_z_m,
            None => {}
        }
        self.follow_tip();
    }

    fn instrument(&self) -> Instrument {
        let closed = self.loop_closed();
        Instrument {
            open: !closed,
            depth_m: if closed {
                0.0
            } else {
                self.held_z_m - self.z_m()
            },
            position: self.position,
            pll_limit_hz: self.df_rail_hz.unwrap_or(MOCK_PLL_LIMIT_HZ),
            current_a: match &self.loop_sim {
                Some(sim) => sim.model.sample().current_a,
                // No loop model: the current is on the setpoint whenever the
                // loop is closed, and zero when it is open, which is what a
                // landing gate needs to see.
                None if closed => self.obs.lock().z_setpoint,
                None => 0.0,
            },
        }
    }

    /// Let the surface know where the tip is. Called wherever that matters
    /// and not only where it moves, so no way of moving it can be missed.
    fn follow_tip(&mut self) -> Instrument {
        let at = self.instrument();
        if self
            .surface
            .as_ref()
            .is_some_and(|sim| sim.touches(at.depth_m))
        {
            self.settle_tip();
        }
        if let Some(sim) = &mut self.surface {
            sim.follow(at, &mut self.obs.lock());
        }
        at
    }

    /// Ask the tip model for the shift of the tip there is.
    fn ask_tip_model(&mut self) -> f64 {
        let mut obs = self.obs.lock();
        let value = (self.model)(&obs);
        obs.freq_reads += 1;
        obs.freq_values.push(value);
        value
    }

    /// Have the tip model say what the tip is.
    fn condition_tip(&mut self) {
        let value = self.ask_tip_model();
        if let Some(sim) = &mut self.surface {
            sim.condition(value, &mut self.obs.lock());
        }
    }

    /// Have the tip ready that the last pulse made, before it is used.
    fn settle_tip(&mut self) {
        if self.surface.as_ref().is_some_and(|sim| sim.pulse_pending) {
            self.condition_tip();
        }
    }

    /// The frequency shift over a surface, or `None` without one.
    fn surface_freq_shift(&mut self) -> Option<f64> {
        let at = self.follow_tip();
        if self.surface.as_ref()?.from_pulses {
            self.condition_tip();
        }
        Some(self.surface.as_ref()?.freq_shift_hz(at, &self.obs.lock()))
    }
}

impl LoopSim {
    fn owns(&self, index: SignalIndex) -> bool {
        index == self.z_index || index == self.current_index || self.freq_shift_index == Some(index)
    }

    /// Bring the model's parameters up to date with the Z-controller's.
    /// Only what the parameters say changes, so the loop keeps its state
    /// across a write.
    fn adopt(&mut self, loop_state: &MockLoop) {
        if let ControllerParams::Z(p) = &loop_state.params {
            let input = ZLoopInput::from_name(&p.active);
            let model = &mut self.model;
            model.law = input.law;
            model.quantity = input.quantity;
            model.slope = if input.negative { -1.0 } else { 1.0 };
            model.setpoint = p.setpoint;
            model.p_gain_m = p.p_gain_m;
            model.time_constant_s = p.time_constant_s;
        }
        self.switch(loop_state.enabled);
    }

    /// Engaging anew would start the PI terms over, so only on a change.
    fn switch(&mut self, on: bool) {
        match (on, self.model.enabled) {
            (true, false) => self.model.engage(),
            (false, true) => self.model.disengage(),
            _ => {}
        }
    }

    /// One sample of the owned signal, with scatter.
    fn value(&self, index: SignalIndex, sample: Sample, rng: &mut Rng) -> f64 {
        if index == self.z_index {
            self.z_sign * (sample.z_m + rng.normal() * self.z_noise_m)
        } else if index == self.current_index {
            sample.current_a * (1.0 + rng.normal() * self.current_noise)
        } else {
            sample.freq_shift_hz
        }
    }
}

/// A Z signal that drifts the way its [`DriftScenario`] says and answers to
/// the drift compensation, streamed at a fixed rate. Time only advances as
/// samples are read and compensation is written, so a five-second burst
/// costs a test nothing.
#[derive(Debug, Clone)]
struct ZDriftSim {
    index: SignalIndex,
    scenario: DriftScenario,
    state: ZState,
}

impl MockController {
    /// Start building a mock controller.
    pub fn builder() -> MockControllerBuilder {
        MockControllerBuilder::new()
    }

    /// A clone of the shared observation handle. Call this *before* moving the
    /// mock into [`run_tip_prep`](crate::tip_prep::run_tip_prep) — the routine
    /// consumes the controller, so this handle is the only way to read state
    /// afterward.
    pub fn observations(&self) -> Arc<Mutex<MockObservations>> {
        Arc::clone(&self.obs)
    }

    /// Record a method call, bump its counter, and fire any scheduled fault.
    ///
    /// Every trait method funnels through here first, so the call log reflects
    /// the *attempt* even when a fault makes the call fail.
    fn enter(&mut self, method: &'static str) -> Result<()> {
        let n = {
            let mut obs = self.obs.lock();
            obs.calls.push(method);
            let c = obs.call_counts.entry(method).or_insert(0);
            *c += 1;
            *c
        };

        // As the real client does: after an I/O error it refuses everything
        // until reconnected.
        if !self.obs.lock().connected && !matches!(method, "reconnect" | "disconnect") {
            return Err(FaultKind::Io.to_error());
        }
        if let Some(kind) = self.faults_always.get(method).copied() {
            return Err(self.fire(kind));
        }
        let once = self
            .faults_once
            .get(method)
            .and_then(|faults| faults.iter().find(|f| f.on_call == n).map(|f| f.kind));
        if let Some(kind) = once {
            return Err(self.fire(kind));
        }
        Ok(())
    }

    /// Turn a [`FaultKind`] into an error, applying its side effects.
    fn fire(&mut self, kind: FaultKind) -> SpmError {
        if matches!(kind, FaultKind::Disconnect) {
            self.obs.lock().connected = false;
        }
        kind.to_error()
    }

    /// Evaluate the tip model for the freq-shift channel; constant otherwise.
    fn signal_value(&mut self, index: SignalIndex) -> f64 {
        if let Some(sim) = &self.z_drift
            && sim.index == index
        {
            return sim.state.z;
        }
        if let Some(sim) = &mut self.loop_sim
            && sim.owns(index)
        {
            let sample = sim.model.step(1.0 / sim.rate_hz);
            return sim.value(index, sample, &mut self.noise_rng);
        }
        if index == self.current_index && index != self.freq_shift_index {
            return self.instrument().current_a;
        }
        if index != self.freq_shift_index {
            return self.default_signal;
        }
        if let Some(value) = self.surface_freq_shift() {
            return value;
        }
        self.ask_tip_model()
    }
}

impl SpmController for MockController {
    fn capabilities(&self) -> HashSet<Capability> {
        self.capabilities.clone()
    }

    // -- Lifecycle --

    fn prepare(&mut self) -> Result<()> {
        self.enter("prepare")?;
        self.obs.lock().prepared = true;
        Ok(())
    }

    fn teardown(&mut self) {
        // teardown must not short-circuit; a fault here is recorded but ignored.
        let _ = self.enter("teardown");
        self.obs.lock().torn_down = true;
    }

    fn disconnect(&mut self) {
        let _ = self.enter("disconnect");
        self.obs.lock().disconnected = true;
    }

    fn is_connected(&self) -> bool {
        self.obs.lock().connected
    }

    fn reconnect(&mut self) -> Result<()> {
        self.enter("reconnect")?;
        self.obs.lock().connected = true;
        Ok(())
    }

    // -- Presets --

    fn load_settings(&mut self, path: &Path) -> Result<()> {
        self.enter("load_settings")?;
        self.obs
            .lock()
            .settings_loaded
            .push(path.display().to_string());
        Ok(())
    }

    fn load_layout(&mut self, path: &Path) -> Result<()> {
        self.enter("load_layout")?;
        self.obs
            .lock()
            .layouts_loaded
            .push(path.display().to_string());
        Ok(())
    }

    // -- Signals --

    fn read_signal(&mut self, index: SignalIndex, _wait: bool) -> Result<f64> {
        self.enter("read_signal")?;
        Ok(self.signal_value(index))
    }

    fn read_signals(&mut self, indices: &[SignalIndex], _wait: bool) -> Result<Vec<f64>> {
        self.enter("read_signals")?;
        Ok(indices.iter().map(|&i| self.signal_value(i)).collect())
    }

    fn signal_names(&mut self) -> Result<Vec<String>> {
        self.enter("signal_names")?;
        Ok(vec![
            "Current (A)".into(),
            "Bias (V)".into(),
            "freq shift".into(),
            "Z (m)".into(),
        ])
    }

    fn stream_rate_hz(&mut self) -> Option<f64> {
        self.z_drift
            .as_ref()
            .map(|sim| sim.scenario.rate_hz)
            .or_else(|| self.loop_sim.as_ref().map(|sim| sim.rate_hz))
            .or(self.stream_rate_hz)
    }

    fn streams_signal(&mut self, index: SignalIndex) -> bool {
        (self.stream_rate_hz.is_some() && index == self.freq_shift_index)
            || self.z_drift.as_ref().is_some_and(|sim| sim.index == index)
            || self.loop_sim.as_ref().is_some_and(|sim| sim.owns(index))
    }

    /// The loop model's signals for the wall-clock time since the last
    /// tap, at most two seconds of it, so a chart on the mock moves in
    /// real time.
    fn stream_since(&mut self, since: Instant) -> Option<StreamSnapshot> {
        let sim = self.loop_sim.as_mut()?;
        let now = Instant::now();
        let from = match sim.last_tap {
            Some(last) if last > since => last,
            _ => since,
        };
        sim.last_tap = Some(now);
        let elapsed = now.saturating_duration_since(from).as_secs_f64().min(2.0);
        let n = (elapsed * sim.rate_hz) as usize;
        if n == 0 {
            return None;
        }
        let dt = 1.0 / sim.rate_hz;
        let mut indices = vec![sim.z_index, sim.current_index];
        indices.extend(sim.freq_shift_index);
        let mut columns: Vec<Vec<f32>> = vec![Vec::with_capacity(n); indices.len()];
        for _ in 0..n {
            let sample = sim.model.step(dt);
            for (column, index) in columns.iter_mut().zip(&indices) {
                column.push(sim.value(*index, sample, &mut self.noise_rng) as f32);
            }
        }
        Some(StreamSnapshot {
            signals: indices.iter().map(|i| i.0).collect(),
            t_s: (0..n).map(|i| -((n - 1 - i) as f64) * dt).collect(),
            columns,
        })
    }

    fn read_signal_samples(&mut self, index: SignalIndex, num_samples: usize) -> Result<Vec<f64>> {
        self.enter("read_signal_samples")?;
        if num_samples == 0 {
            return Err(SpmError::Protocol(
                "read_signal_samples: num_samples must be > 0".into(),
            ));
        }
        if let Some(sim) = &mut self.loop_sim
            && sim.owns(index)
        {
            let dt = 1.0 / sim.rate_hz;
            let samples = (0..num_samples)
                .map(|_| {
                    let sample = sim.model.step(dt);
                    sim.value(index, sample, &mut self.noise_rng)
                })
                .collect();
            return Ok(samples);
        }
        if let Some(sim) = &mut self.z_drift
            && sim.index == index
        {
            let mut obs = self.obs.lock();
            let comp = obs.drift_comp;
            let vz_now =
                (sim.scenario.latency_s == 0.0).then_some(if comp.enabled { comp.vz } else { 0.0 });
            let mut saturated = comp.z_saturated;
            let mut rng = self.noise_rng;
            let samples = (0..num_samples)
                .map(|_| {
                    let (value, hit) = sim.state.sample(&sim.scenario, saturated, vz_now, &mut rng);
                    saturated |= hit;
                    value
                })
                .collect();
            obs.drift_comp.z_saturated = saturated;
            obs.z_sim_time_s = sim.state.t_s;
            self.noise_rng = rng;
            return Ok(samples);
        }

        // One model call per *batch*, not per sample: the tip model owns the
        // slow behavior (pulse response, drift), and scatter is layered on top.
        // Keeping drift out of the within-batch samples matters — it would show
        // up as a regression slope and trip `ReadStableSignal`'s `max_slope`
        // (0.5 Hz/s by default), stalling the routine in retry backoff.
        let value = self.signal_value(index);
        // In contact the PLL streams its limit, with no scatter at all.
        if index == self.freq_shift_index
            && self.surface.is_some()
            && value.abs() >= self.instrument().pll_limit_hz
        {
            return Ok(vec![value; num_samples]);
        }

        if index == self.freq_shift_index && (self.df_noise.is_some() || self.df_rail_hz.is_some())
        {
            let mut rng = self.noise_rng;
            let samples = (0..num_samples)
                .map(|_| {
                    let deviation = match &self.df_noise {
                        Some(noise) => self.df_state.next(noise, &mut rng),
                        None => 0.0,
                    };
                    // A railed PLL streams the rail itself, sample after
                    // sample, with no scatter at all.
                    match self.df_rail_hz {
                        Some(rail) => (value + deviation).clamp(-rail, rail),
                        None => value + deviation,
                    }
                })
                .collect();
            self.noise_rng = rng;
            return Ok(samples);
        }

        // Default: the model's value with nanohertz of jitter on the
        // freq-shift channel, four levels in turn so no value is more than
        // a quarter of the batch. std_dev and slope are nil, so
        // ReadStableSignal returns on the first attempt with no backoff
        // sleeps, keeping the suite fast and deterministic. Not exactly
        // constant: a batch of one exact value is what a railed PLL streams,
        // and the stable read refuses it. Other channels stay constant; a
        // current of 1e-10 A has no room for a fixed jitter.
        if index == self.freq_shift_index {
            const JITTER_HZ: [f64; 4] = [1e-9, -1e-9, 2e-9, -2e-9];
            return Ok((0..num_samples)
                .map(|k| value + JITTER_HZ[k % JITTER_HZ.len()])
                .collect());
        }
        Ok(vec![value; num_samples])
    }

    // -- Bias --

    fn get_bias(&mut self) -> Result<f64> {
        self.enter("get_bias")?;
        Ok(self.obs.lock().bias)
    }

    fn set_bias(&mut self, voltage: f64) -> Result<()> {
        self.enter("set_bias")?;
        self.obs.lock().bias = voltage;
        Ok(())
    }

    fn bias_pulse(
        &mut self,
        voltage: f64,
        _width: Duration,
        _z_hold: bool,
        _absolute: bool,
    ) -> Result<()> {
        self.enter("bias_pulse")?;
        self.obs.lock().pulses.push(voltage);
        if let Some(sim) = &mut self.surface {
            sim.pulsed();
        }
        Ok(())
    }

    // -- Z-Controller --

    fn withdraw(&mut self, _wait: bool, _timeout: Duration) -> Result<()> {
        self.enter("withdraw")?;
        {
            let mut obs = self.obs.lock();
            obs.withdraw_count += 1;
            obs.scan_running = false;
        }
        self.switch_z_loop(false);
        self.place_z(self.held_z_m + WITHDRAWN_Z_M);
        Ok(())
    }

    fn auto_approach(&mut self, _wait: bool, _timeout: Duration) -> Result<()> {
        self.enter("auto_approach")?;
        {
            let mut obs = self.obs.lock();
            obs.approach_count += 1;
            obs.z_position_m = 0.0;
        }
        self.approach_polls_left = self.approach_polls;
        if let Some(sim) = &mut self.loop_sim {
            sim.model.place(APPROACHED_Z_M);
        }
        // An approach closes the loop, as the module does.
        self.switch_z_loop(true);
        Ok(())
    }

    fn auto_approach_running(&mut self) -> Result<bool> {
        self.enter("auto_approach_running")?;
        if self.approach_polls_left > 0 {
            self.approach_polls_left -= 1;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn auto_approach_stop(&mut self) -> Result<()> {
        self.enter("auto_approach_stop")?;
        self.approach_polls_left = 0;
        Ok(())
    }

    fn set_z_setpoint(&mut self, setpoint: f64) -> Result<()> {
        self.enter("set_z_setpoint")?;
        self.obs.lock().z_setpoint = setpoint;
        if let Some(l) = self.loops.get_mut(&ControllerId::Z)
            && let ControllerParams::Z(p) = &mut l.params
        {
            p.setpoint = setpoint;
        }
        self.sync_z_loop();
        Ok(())
    }

    fn set_z_home(&mut self, _mode: ZHomeMode, position: f64) -> Result<()> {
        self.enter("set_z_home")?;
        self.obs.lock().z_home_m = position;
        Ok(())
    }

    fn go_z_home(&mut self) -> Result<()> {
        self.enter("go_z_home")?;
        self.switch_z_loop(false);
        let home_m = self.obs.lock().z_home_m;
        self.place_z(self.z_m() + self.z_sign * home_m);
        Ok(())
    }

    fn z_position(&mut self) -> Result<f64> {
        self.enter("z_position")?;
        Ok(self.z_sign * self.z_m())
    }

    fn set_z_position(&mut self, z_m: f64) -> Result<()> {
        self.enter("set_z_position")?;
        if self.loop_closed() {
            return Err(SpmError::Workflow(
                "the tip can only be placed in Z with the Z-controller off; it is on".into(),
            ));
        }
        self.place_z(self.z_sign * z_m);
        Ok(())
    }

    fn z_controller_status(&mut self) -> Result<ZControllerStatus> {
        self.enter("z_controller_status")?;
        let obs = self.obs.lock();
        Ok(match (obs.safe_tip_tripped, obs.z_controller_on) {
            (true, _) => ZControllerStatus::SafeTip,
            (false, true) => ZControllerStatus::On,
            (false, false) => ZControllerStatus::Off,
        })
    }

    // -- Feedback controllers --

    fn controllers(&mut self) -> Result<Vec<ControllerId>> {
        self.enter("controllers")?;
        Ok(self.loops.keys().copied().collect())
    }

    fn read_controller(&mut self, id: ControllerId) -> Result<ControllerReading> {
        self.enter("read_controller")?;
        let l = self
            .loops
            .get(&id)
            .ok_or_else(|| SpmError::Workflow(format!("the mock has no controller {id}")))?;
        Ok(ControllerReading {
            id,
            params: l.params.clone(),
            enabled: l.enabled,
            status: if l.enabled { "on" } else { "off" }.into(),
            available: match id {
                ControllerId::Z => MOCK_Z_CONTROLLERS.iter().map(|s| s.to_string()).collect(),
                _ => Vec::new(),
            },
        })
    }

    fn write_controller(&mut self, id: ControllerId, params: &ControllerParams) -> Result<()> {
        self.enter("write_controller")?;
        if !params.fits(id) {
            return Err(SpmError::Workflow(format!(
                "the parameters given for {id} are of another kind"
            )));
        }
        if let ControllerParams::Z(z) = params
            && !z.active.is_empty()
            && !MOCK_Z_CONTROLLERS.contains(&z.active.as_str())
        {
            return Err(SpmError::Workflow(format!(
                "no Z-controller called {:?}",
                z.active
            )));
        }
        let l = self
            .loops
            .get_mut(&id)
            .ok_or_else(|| SpmError::Workflow(format!("the mock has no controller {id}")))?;
        let previous_active = match &l.params {
            ControllerParams::Z(p) => p.active.clone(),
            _ => String::new(),
        };
        l.params = params.clone();
        // An empty `active` leaves the active controller as it was, as
        // on the real module.
        if let (ControllerParams::Z(written), ControllerParams::Z(held)) = (params, &mut l.params)
            && written.active.is_empty()
        {
            held.active = if previous_active.is_empty() {
                MOCK_Z_CONTROLLERS[0].into()
            } else {
                previous_active
            };
        }
        if id == ControllerId::Z {
            self.sync_z_loop();
        }
        Ok(())
    }

    fn set_controller_enabled(&mut self, id: ControllerId, on: bool) -> Result<()> {
        self.enter("set_controller_enabled")?;
        // The Z loop can always be switched, defined or not: a routine's
        // second landing is made on it.
        if id == ControllerId::Z {
            self.switch_z_loop(on);
            self.sync_z_loop();
            return Ok(());
        }
        match self.loops.get_mut(&id) {
            Some(l) => {
                l.enabled = on;
                Ok(())
            }
            None => Err(SpmError::Workflow(format!(
                "the mock has no controller {id}"
            ))),
        }
    }

    // -- Piezo Positioning --

    fn get_position(&mut self, _wait: bool) -> Result<Position> {
        self.enter("get_position")?;
        Ok(self.position)
    }

    fn set_position(&mut self, pos: Position, _wait: bool) -> Result<()> {
        self.enter("set_position")?;
        self.position = pos;
        Ok(())
    }

    // -- Motor --

    fn move_motor(&mut self, direction: MotorDirection, _steps: u16, _wait: bool) -> Result<()> {
        self.enter("move_motor")?;
        self.obs.lock().motor_moves += 1;
        if !matches!(direction, MotorDirection::ZPlus | MotorDirection::ZMinus)
            && let Some(sim) = &mut self.surface
        {
            sim.new_area(&mut self.obs.lock());
        }
        Ok(())
    }

    fn move_motor_3d(&mut self, displacement: MotorDisplacement, _wait: bool) -> Result<()> {
        self.enter("move_motor_3d")?;
        let mut obs = self.obs.lock();
        obs.motor_moves += 1;
        obs.motor_displacements
            .push((displacement.x, displacement.y, displacement.z));
        if (displacement.x, displacement.y) != (0, 0)
            && let Some(sim) = &mut self.surface
        {
            sim.new_area(&mut obs);
        }
        Ok(())
    }

    fn move_motor_closed_loop(&mut self, _target: Position3D, _mode: MovementMode) -> Result<()> {
        self.enter("move_motor_closed_loop")?;
        self.obs.lock().motor_moves += 1;
        if let Some(sim) = &mut self.surface {
            sim.new_area(&mut self.obs.lock());
        }
        Ok(())
    }

    fn stop_motor(&mut self) -> Result<()> {
        self.enter("stop_motor")?;
        Ok(())
    }

    // -- Scanning --

    fn scan_action(&mut self, action: ScanAction, direction: ScanDirection) -> Result<()> {
        self.enter("scan_action")?;
        let mut obs = self.obs.lock();
        if matches!(action, ScanAction::Start)
            && let Some(sim) = &mut self.surface
        {
            let up = matches!(direction, ScanDirection::Up);
            sim.start(self.scan_frame, up, &mut obs);
        }
        match action {
            ScanAction::Start | ScanAction::Resume => obs.scan_running = true,
            ScanAction::Stop | ScanAction::Pause => obs.scan_running = false,
            // Freeze/Unfreeze/GoToCenter don't change the running flag.
            _ => {}
        }
        Ok(())
    }

    fn scan_status(&mut self) -> Result<bool> {
        self.enter("scan_status")?;
        Ok(self.obs.lock().scan_running)
    }

    fn scan_props_get(&mut self) -> Result<ScanProps> {
        self.enter("scan_props_get")?;
        Ok(mock_scan_props())
    }

    fn scan_props_set(&mut self, _props: ScanPropsBuilder) -> Result<()> {
        self.enter("scan_props_set")?;
        Ok(())
    }

    fn scan_speed_get(&mut self) -> Result<ScanConfig> {
        self.enter("scan_speed_get")?;
        Ok(self.scan_config)
    }

    fn scan_speed_set(&mut self, config: ScanConfig) -> Result<()> {
        self.enter("scan_speed_set")?;
        self.scan_config = config;
        Ok(())
    }

    fn scan_frame_get(&mut self) -> Result<ScanFrame> {
        self.enter("scan_frame_get")?;
        Ok(self.scan_frame)
    }

    fn scan_frame_set(&mut self, frame: ScanFrame) -> Result<()> {
        self.enter("scan_frame_set")?;
        self.scan_frame = frame;
        if let Some(sim) = &mut self.surface {
            sim.set_up_anew(frame, &mut self.obs.lock());
        }
        Ok(())
    }

    fn scan_buffer_get(&mut self) -> Result<ScanBuffer> {
        self.enter("scan_buffer_get")?;
        Ok(self.obs.lock().scan_buffer.clone())
    }

    fn scan_buffer_set(&mut self, buffer: &ScanBuffer) -> Result<()> {
        self.enter("scan_buffer_set")?;
        let mut obs = self.obs.lock();
        obs.scan_buffer = buffer.clone();
        if let Some(sim) = &mut self.surface {
            sim.set_up_anew(self.scan_frame, &mut obs);
        }
        Ok(())
    }

    fn scan_wait_end_of_line(&mut self, _timeout: Duration) -> Result<ScanLineEnd> {
        self.enter("scan_wait_end_of_line")?;
        self.settle_tip();
        let at = self.follow_tip();
        let mut obs = self.obs.lock();
        if let Some(scripted) = obs.scan_line_ends.pop_front() {
            return Ok(scripted);
        }
        if obs.scan_running
            && let Some(sim) = &mut self.surface
            && let Some(end) = sim.next_line(at, &mut obs)
        {
            drop(obs);
            // The time the line took, for whoever watches it come in.
            std::thread::sleep(self.line_time);
            return Ok(end);
        }
        Ok(ScanLineEnd {
            timed_out: true,
            line: -1,
            movement: ScanLineMovement::Forward,
            pass: -1,
        })
    }

    fn scan_frame_data_grab(
        &mut self,
        signal: SignalIndex,
        forward: bool,
    ) -> Result<(String, Vec<Vec<f32>>, bool)> {
        self.enter("scan_frame_data_grab")?;
        let buffer = &self.obs.lock().scan_buffer;
        // A surface has its frames from its first scan on. Until then the
        // buffer holds the stand-in below, as without a surface, so that
        // reading a frame needs no scan first.
        if let Some(sim) = &self.surface {
            let (pixels, up) = sim.pixels(signal, forward, buffer).ok_or_else(|| {
                SpmError::Protocol(format!("the scan does not record signal {}", signal.0))
            })?;
            if sim.has_scanned() {
                return Ok(("mock_channel".into(), pixels, up));
            }
        }
        // A frame the size of the buffer: a tilt along the fast axis and
        // a retrace sitting 1 pm above the trace, so whatever reads the
        // frame has a slope to remove and a difference to find.
        let (pixels, lines) = frame_size(buffer);
        let offset = if forward {
            0.0
        } else {
            RETRACE_OFFSET_M as f32
        };
        let frame = (0..lines)
            .map(|_| {
                (0..pixels)
                    .map(|c| 1e-10 * c as f32 / pixels as f32 + offset)
                    .collect()
            })
            .collect();
        Ok(("mock_channel".into(), frame, forward))
    }

    // -- Drift compensation --

    fn drift_comp_get(&mut self) -> Result<DriftComp> {
        self.enter("drift_comp_get")?;
        Ok(self.obs.lock().drift_comp)
    }

    fn drift_comp_set(&mut self, comp: &DriftComp) -> Result<()> {
        self.enter("drift_comp_set")?;
        let mut obs = self.obs.lock();
        obs.drift_comp_writes.push(*comp);
        // Saturation is status, not a setting, so a write cannot clear it.
        // Switching compensation off does, which is the documented re-arm.
        let cleared = !comp.enabled;
        obs.drift_comp = DriftComp {
            x_saturated: obs.drift_comp.x_saturated && !cleared,
            y_saturated: obs.drift_comp.y_saturated && !cleared,
            z_saturated: obs.drift_comp.z_saturated && !cleared,
            ..*comp
        };
        drop(obs);
        if let Some(sim) = &mut self.z_drift {
            let vz = if comp.enabled { comp.vz } else { 0.0 };
            sim.state.on_set(&sim.scenario, vz, comp.enabled);
        }
        Ok(())
    }

    // -- Multi-pass --

    fn multi_pass_load(&mut self, host_path: &str) -> Result<()> {
        self.enter("multi_pass_load")?;
        self.obs
            .lock()
            .multi_pass_loaded
            .push(host_path.to_string());
        Ok(())
    }

    fn multi_pass_save(&mut self, _host_path: &str) -> Result<()> {
        self.enter("multi_pass_save")?;
        Ok(())
    }

    fn multi_pass_activate(&mut self, on: bool) -> Result<()> {
        self.enter("multi_pass_activate")?;
        let mut obs = self.obs.lock();
        obs.multi_pass_active = Some(on);
        // Activating multi-pass stops a running scan, as it does on hardware.
        if on {
            obs.scan_running = false;
        }
        Ok(())
    }

    // -- Oscilloscope --

    fn osci_read(
        &mut self,
        _channel: i32,
        _trigger: Option<&TriggerSetup>,
        _mode: AcquisitionMode,
    ) -> Result<OsciData> {
        self.enter("osci_read")?;
        Ok(OsciData::new(0.0, 1e-3, 4, vec![0.0; 4]))
    }

    // -- Tip Shaper --

    fn tip_shaper(
        &mut self,
        config: &TipShaperConfig,
        _wait: bool,
        _timeout: Duration,
    ) -> Result<()> {
        self.enter("tip_shaper")?;
        if self.surface.is_none() {
            return Ok(());
        }
        self.settle_tip();
        let was_closed = self.loop_closed();
        if was_closed && let Some(sim) = &mut self.loop_sim {
            // The loop has long settled by the time anyone dips.
            sim.model.settle(1e-3, 0.01, 5e-3, 0.1);
        }
        self.switch_z_loop(false);
        if let Some(sim) = &mut self.loop_sim {
            sim.model.disengage();
        }
        // Two ramps, each from where the last one ended.
        let mut deepest = self.instrument().depth_m;
        for lift_m in [config.tip_lift_m, config.lift_height_m] {
            self.place_z(self.z_m() + self.z_sign * f64::from(lift_m));
            deepest = deepest.max(self.instrument().depth_m);
        }
        let position = self.position;
        if let Some(sim) = &mut self.surface
            && !sim.touches(deepest)
        {
            sim.dipped(deepest, position, &mut self.obs.lock());
        }
        if config.restore_feedback && was_closed {
            self.place_z(self.held_z_m);
            self.switch_z_loop(true);
        }
        Ok(())
    }

    // -- PLL --

    fn pll_center_freq_shift(&mut self) -> Result<()> {
        self.enter("pll_center_freq_shift")?;
        Ok(())
    }

    fn pll_limit_hz(&mut self) -> Result<f64> {
        self.enter("pll_limit_hz")?;
        Ok(self.instrument().pll_limit_hz)
    }

    // -- Safe Tip --

    fn safe_tip_configure(
        &mut self,
        auto_recovery: bool,
        auto_pause_scan: bool,
        threshold: f64,
    ) -> Result<()> {
        self.enter("safe_tip_configure")?;
        self.obs.lock().safe_tip_config = (auto_recovery, auto_pause_scan, threshold);
        Ok(())
    }

    fn safe_tip_status(&mut self) -> Result<(bool, bool, f64)> {
        self.enter("safe_tip_status")?;
        Ok(self.obs.lock().safe_tip_config)
    }

    fn safe_tip_set_enabled(&mut self, enabled: bool) -> Result<()> {
        self.enter("safe_tip_set_enabled")?;
        self.obs.lock().safe_tip_enabled = enabled;
        Ok(())
    }

    fn safe_tip_enabled(&mut self) -> Result<bool> {
        self.enter("safe_tip_enabled")?;
        Ok(self.obs.lock().safe_tip_enabled)
    }

    // -- Data Stream --

    fn data_stream_configure(&mut self, _channels: &[i32], _oversampling: i32) -> Result<()> {
        self.enter("data_stream_configure")?;
        Ok(())
    }

    fn data_stream_start(&mut self) -> Result<()> {
        self.enter("data_stream_start")?;
        Ok(())
    }

    fn data_stream_stop(&mut self) -> Result<()> {
        self.enter("data_stream_stop")?;
        Ok(())
    }

    fn data_stream_status(&mut self) -> Result<DataStreamStatus> {
        self.enter("data_stream_status")?;
        Ok(TCPLogStatus::Running)
    }

    fn clear_data_buffer(&mut self) {
        let _ = self.enter("clear_data_buffer");
    }
}

/// Builder for [`MockController`].
pub struct MockControllerBuilder {
    freq_shift_index: SignalIndex,
    current_index: SignalIndex,
    model: FreqShiftModel,
    default_signal: f64,
    df_noise: Option<FreqShiftNoise>,
    df_rail_hz: Option<f64>,
    stream_rate_hz: Option<f64>,
    noise_seed: u64,
    faults_once: HashMap<&'static str, Vec<ScheduledFault>>,
    faults_always: HashMap<&'static str, FaultKind>,
    capabilities: HashSet<Capability>,
    start_connected: bool,
    approach_polls: usize,
    z_drift: Option<(SignalIndex, DriftScenario)>,
    loop_sim: Option<LoopSim>,
    line_time: Duration,
    surface: Option<(SignalIndex, SurfaceScenario)>,
    toward: TowardSurface,
}

impl MockControllerBuilder {
    fn new() -> Self {
        Self {
            freq_shift_index: SignalIndex(0),
            // `Current (A)` is first in the signal table.
            current_index: SignalIndex(0),
            // Default: an obstinately blunt tip (+100 Hz, far outside any sane
            // sharp-tip bound) so a forgotten model yields CycleLimit, not a
            // spurious success.
            model: models::always(100.0),
            default_signal: 0.0,
            df_noise: None,
            df_rail_hz: None,
            stream_rate_hz: None,
            noise_seed: 0x5EED_5EED,
            z_drift: None,
            loop_sim: None,
            line_time: Duration::ZERO,
            surface: None,
            toward: TowardSurface::Decreasing,
            faults_once: HashMap::new(),
            faults_always: HashMap::new(),
            capabilities: all_capabilities(),
            start_connected: true,
            approach_polls: 0,
        }
    }

    /// Set which signal index the tip model answers for. Must match the
    /// freq-shift index you pass to `run_tip_prep`.
    pub fn freq_shift_index(mut self, index: SignalIndex) -> Self {
        self.freq_shift_index = index;
        self
    }

    /// Which signal index is the current. Without a loop model it reads
    /// the Z setpoint while the loop is closed and zero while it is open.
    /// `Current (A)` is index 0 in the mock's signal table, the default.
    pub fn current_index(mut self, index: SignalIndex) -> Self {
        self.current_index = index;
        self
    }

    /// Supply the tip model — the closure that decides the freq-shift returned
    /// on each read. See [`models`] for ready-made ones.
    pub fn freq_shift(mut self, model: FreqShiftModel) -> Self {
        self.model = model;
        self
    }

    /// Value returned for every non-freq-shift signal index (default `0.0`).
    pub fn default_signal(mut self, value: f64) -> Self {
        self.default_signal = value;
        self
    }

    /// Add per-sample scatter (Hz std dev) to `read_signal_samples` batches on
    /// the freq-shift channel. Default `0.0` = constant batches.
    ///
    /// This is *within-batch* noise, distinct from
    /// [`models::RealisticParams::noise_hz`], which jitters the batch mean read-to-read.
    /// Non-zero scatter is what makes `ReadStableSignal`'s std-dev check do real
    /// work — keep it comfortably under the configured `max_std_dev` or the
    /// routine will spend its time in retry backoff.
    pub fn sample_noise_hz(mut self, sigma: f64) -> Self {
        self.df_noise = (sigma > 0.0).then_some(FreqShiftNoise::White { sigma_hz: sigma });
        self
    }

    /// Within-batch noise on the freq-shift channel of any colour, including
    /// recorded noise replayed. See [`FreqShiftNoise`].
    pub fn freq_shift_noise(mut self, noise: FreqShiftNoise) -> Self {
        self.df_noise = Some(noise);
        self
    }

    /// Clamp freq-shift samples to `±rail_hz`, as a PLL at the end of its
    /// range streams them: a tip model beyond the rail reads as the rail,
    /// exactly, with no scatter.
    pub fn pll_rail(mut self, rail_hz: f64) -> Self {
        self.df_rail_hz = Some(rail_hz);
        self
    }

    /// Stream the freq-shift channel at `hz`: the rate to report when no
    /// drift or loop simulation sets one, so a stable read sizes its batch
    /// and turns its slope into Hz/s at the rate under test. Without it the
    /// channel counts as polled.
    pub fn stream_rate(mut self, hz: f64) -> Self {
        self.stream_rate_hz = Some(hz);
        self
    }

    /// Seed for the [`sample_noise_hz`](Self::sample_noise_hz) generator. Fixed
    /// by default, so a mock run is reproducible.
    pub fn noise_seed(mut self, seed: u64) -> Self {
        self.noise_seed = seed;
        self
    }

    /// Schedule `method` to fail on its `nth` call (1-based) with `kind`.
    ///
    /// `method` is the [`SpmController`] method name, e.g. `"auto_approach"`,
    /// `"withdraw"`, `"read_signal_samples"`, `"scan_action"`.
    pub fn fail_on_call(mut self, method: &'static str, nth: usize, kind: FaultKind) -> Self {
        self.faults_once
            .entry(method)
            .or_default()
            .push(ScheduledFault { on_call: nth, kind });
        self
    }

    /// Make `method` fail on *every* call with `kind`.
    pub fn fail_every(mut self, method: &'static str, kind: FaultKind) -> Self {
        self.faults_always.insert(method, kind);
        self
    }

    /// Restrict the capabilities the mock reports (default: all of them).
    pub fn capabilities(mut self, caps: HashSet<Capability>) -> Self {
        self.capabilities = caps;
        self
    }

    /// Start in the disconnected state (`is_connected()` returns `false` until
    /// `reconnect()` is called).
    pub fn start_disconnected(mut self) -> Self {
        self.start_connected = false;
        self
    }

    /// Finish building.
    pub fn build(self) -> MockController {
        let mut obs = MockObservations {
            connected: self.start_connected,
            ..Default::default()
        };
        let z_sign = match self.toward {
            TowardSurface::Decreasing => 1.0,
            TowardSurface::Increasing => -1.0,
        };
        let mut loop_sim = self.loop_sim;
        if let Some(sim) = &mut loop_sim {
            sim.z_sign = z_sign;
            // Over a surface the shift is the tip's, not the loop model's.
            if self.surface.is_some() {
                sim.freq_shift_index = None;
            }
        }
        let held_z_m = loop_sim.as_ref().map_or(0.0, |sim| sim.model.z_m);
        let surface = self.surface.map(|(z, scenario)| {
            let signals = SurfaceSignals {
                z,
                current: self.current_index,
                freq_shift: self.freq_shift_index,
                other: self.default_signal,
                z_sign,
            };
            SurfaceSim::new(scenario, signals, self.noise_seed, &mut obs)
        });
        MockController {
            obs: Arc::new(Mutex::new(obs)),
            freq_shift_index: self.freq_shift_index,
            current_index: self.current_index,
            model: self.model,
            default_signal: self.default_signal,
            df_noise: self.df_noise,
            df_state: FreqShiftState::default(),
            df_rail_hz: self.df_rail_hz,
            stream_rate_hz: self.stream_rate_hz,
            noise_rng: Rng::new(self.noise_seed),
            faults_once: self.faults_once,
            faults_always: self.faults_always,
            capabilities: self.capabilities,
            position: Position::new(0.0, 0.0),
            scan_config: mock_scan_config(),
            scan_frame: ScanFrame::new(Position::new(0.0, 0.0), 50e-9, 50e-9, 0.0),
            approach_polls: self.approach_polls,
            approach_polls_left: 0,
            z_drift: self.z_drift.map(|(index, scenario)| ZDriftSim {
                index,
                state: ZState::new(&scenario),
                scenario,
            }),
            loops: mock_controllers(),
            loop_sim,
            line_time: self.line_time,
            surface,
            z_sign,
            held_z_m,
        }
    }

    /// Stream `index` as a Z position drifting at `drift_m_s`, where one m/s
    /// of compensation velocity adds `response` m/s to that drift. `response`
    /// is the sign convention the drift actions have to find out: -1 for a
    /// controller whose positive `vz` cancels positive drift, +1 for one
    /// where it adds to it. Streams at 1 kHz with no scatter; see
    /// [`z_drift_noise`](Self::z_drift_noise), and
    /// [`z_drift_scenario`](Self::z_drift_scenario) for creep, latency and
    /// saturation.
    pub fn z_drift(self, index: SignalIndex, drift_m_s: f64, response: f64) -> Self {
        self.z_drift_scenario(index, DriftScenario::constant(drift_m_s, response))
    }

    /// Scatter on each streamed Z sample, std dev in metres. Call after
    /// [`z_drift`](Self::z_drift).
    pub fn z_drift_noise(mut self, sigma_m: f64) -> Self {
        if let Some((_, scenario)) = &mut self.z_drift {
            scenario.noise = ZNoise::White { sigma_m };
        }
        self
    }

    /// Stream `index` as a Z position drifting the way `scenario` says. Its
    /// [`drift_at`](DriftScenario::drift_at) and
    /// [`residual_at`](DriftScenario::residual_at) are the truth a test
    /// judges a compensation by, read at
    /// [`MockObservations::z_sim_time_s`].
    pub fn z_drift_scenario(mut self, index: SignalIndex, scenario: DriftScenario) -> Self {
        self.z_drift = Some((index, scenario));
        self
    }

    /// Run a Z loop behind the Z-controller: `z` and `current` are then the
    /// model's, streamed at 1 kHz, and answer to the Z-controller's
    /// parameters, to `set_z_setpoint`, to withdraw and to approach. With
    /// `freq_shift` the model owns that signal too; without it the tip
    /// model keeps it. The loop starts engaged on `log Current` at 50 pA.
    pub fn loop_model(
        mut self,
        z: SignalIndex,
        current: SignalIndex,
        freq_shift: Option<SignalIndex>,
    ) -> Self {
        let mut model = ZLoop::for_name(MOCK_Z_CONTROLLERS[0], APPROACHED_Z_M);
        model.engage();
        self.loop_sim = Some(LoopSim {
            z_index: z,
            current_index: current,
            freq_shift_index: freq_shift,
            rate_hz: 1000.0,
            current_noise: 0.02,
            z_noise_m: 1e-12,
            z_sign: 1.0,
            model,
            last_tap: None,
        });
        self
    }

    /// Scan a [`CuOxSurface`] with a tip whose condition shows, its height on
    /// the signal `z`. Without this a frame is a tilted plane.
    ///
    /// A scan advances by one line in one direction with every
    /// `scan_wait_end_of_line`, and by nothing else: no time passes while
    /// nobody waits. Until the first one starts, a frame reads NaN.
    ///
    /// The frequency shift is the tip's own, live and in a scan, and the tip
    /// changes with dips as [`DipRules`] say. The tip model only counts with
    /// [`SurfaceScenario::conditioned_by_pulses`]. The true tip is in
    /// [`MockObservations::tip`].
    pub fn surface(mut self, z: SignalIndex, scenario: SurfaceScenario) -> Self {
        self.surface = Some((z, scenario));
        self
    }

    /// Have every line of a [`surface`](Self::surface) scan take this long,
    /// each way, so a scan can be watched as it comes in. Nothing by
    /// default: a test wants its lines at once.
    pub fn line_time(mut self, line_time: Duration) -> Self {
        self.line_time = line_time;
        self
    }

    /// Which way Z counts, in and out. It grows away from the surface unless
    /// this says otherwise; the lab notes have it the other way round. Holds
    /// for the Z of a [`loop_model`](Self::loop_model), of a
    /// [`surface`](Self::surface), of `z_position` and of the Tip Shaper, but
    /// not for [`z_drift`](Self::z_drift), whose sign is its own.
    pub fn z_toward_surface(mut self, toward: TowardSurface) -> Self {
        self.toward = toward;
        self
    }

    /// Keep each approach "running" for `polls` status queries, so a test
    /// can interrupt one in flight. Default zero: approaches finish at once.
    pub fn approach_takes_polls(mut self, polls: usize) -> Self {
        self.approach_polls = polls;
        self
    }
}

/// Ready-made [`FreqShiftModel`]s for common scenarios.
///
/// Need behavior these don't cover? A `freq_shift` model is just
/// `Box::new(move |obs| ...)` — read whatever you need off [`MockObservations`]
/// (pulse count, last bias, read count) and return the Hz value.
pub mod models {
    use super::{FreqShiftModel, MockObservations};

    /// The tip always reads `value` Hz, no matter what.
    ///
    /// Pick `value` inside your `sharp_tip_bounds` to test the "already sharp"
    /// path, or far outside to drive `CycleLimit`.
    pub fn always(value: f64) -> FreqShiftModel {
        Box::new(move |_| value)
    }

    /// Blunt (`blunt` Hz) until `pulses` bias pulses have landed, then sharp
    /// (`sharp` Hz) forever after. The classic "conditioning works" trajectory.
    pub fn sharpens_after(pulses: usize, blunt: f64, sharp: f64) -> FreqShiftModel {
        Box::new(move |obs: &MockObservations| {
            if obs.pulses.len() >= pulses {
                sharp
            } else {
                blunt
            }
        })
    }

    /// Return a pre-scripted value per freq-shift read: `values[i]` on read `i`,
    /// clamping to the last entry once exhausted.
    ///
    /// Total control over the trajectory — handy for the unstable branch, where
    /// you want the confirmation reads in-bounds but the post-sweep "final"
    /// read to have drifted past the stability threshold.
    pub fn scripted(values: Vec<f64>) -> FreqShiftModel {
        Box::new(move |obs: &MockObservations| {
            if values.is_empty() {
                return 0.0;
            }
            let i = obs.freq_reads.min(values.len() - 1);
            values[i]
        })
    }

    /// Tunables for [`realistic`]. Start from `Default` and override what you
    /// care about:
    ///
    /// ```
    /// use rusty_tip::mock_controller::models::{RealisticParams, realistic};
    ///
    /// let model = realistic(RealisticParams {
    ///     spread: 6.0, // a wilder tip
    ///     ..Default::default()
    /// });
    /// ```
    ///
    /// Defaults are read off a real 287-pulse conditioning run: shift wandering
    /// in roughly `[-20, -4]` Hz about a mean near `-11.5`, a handful of
    /// excursions past `-25`, and the sharp band reached twice in the whole run.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct RealisticParams {
        /// Mean frequency shift (Hz) the apex reverts to over many pulses.
        /// This is *not* a target the tip converges on — it is the centre of the
        /// distribution each pulse redraws from.
        pub baseline: f64,
        /// Standard deviation (Hz) of that stationary distribution. Together with
        /// `baseline` this sets how often a pulse happens to land in the sharp
        /// band, and so how many pulses a run takes.
        pub spread: f64,
        /// Correlation between consecutive pulses, in `[0, 1)`. `0` makes every
        /// pulse an independent draw; higher values make the shift wander in
        /// slow excursions, which is what the real traces look like.
        pub persistence: f64,
        /// Pulse voltage at which `persistence` applies. Stronger pulses
        /// randomise the apex more (lower effective persistence), weaker ones
        /// less.
        pub reference_voltage: f64,
        /// Probability that a pulse throws a large negative excursion — the
        /// occasional deep outlier in a real trace.
        pub excursion_chance: f64,
        /// Magnitude range (Hz) of an excursion below `baseline`.
        pub excursion_depth: (f64, f64),
        /// Probability a pulse lands the tip on an insulating patch, the one case
        /// where the shift goes *positive*. Real but uncommon.
        pub insulating_chance: f64,
        /// Read-to-read jitter (Hz std dev) on the batch mean. Distinct from
        /// [`super::MockControllerBuilder::sample_noise_hz`], which scatters the
        /// samples *within* one batch.
        pub noise_hz: f64,
        /// Std dev of each random-walk drift step, applied once per read.
        pub drift_hz_per_read: f64,
        /// PRNG seed — fixed, so the trajectory is reproducible.
        pub seed: u64,
    }

    impl Default for RealisticParams {
        /// Matched to a real conditioning run (see the struct docs). With these
        /// values a pulse lands in a `[-2, 0]` Hz sharp band under 1 % of the
        /// time, so runs are long and their length varies a lot — which is the
        /// behaviour being reproduced, not a shortcoming.
        ///
        /// `cargo run --example tip-prep-mock -- realistic <seed>` prints the
        /// trajectory a given seed produces, so a scenario can be judged without
        /// a GUI.
        fn default() -> Self {
            Self {
                baseline: -11.5,
                spread: 4.0,
                persistence: 0.82,
                reference_voltage: 4.0,
                excursion_chance: 0.015,
                excursion_depth: (12.0, 30.0),
                insulating_chance: 0.004,
                noise_hz: 0.08,
                drift_hz_per_read: 0.012,
                seed: 2026,
            }
        }
    }

    impl RealisticParams {
        /// The same tip with far better luck: about one pulse in four lands
        /// in a `[-2, 0]` Hz sharp band. For rehearsing what follows tip
        /// preparation without waiting through hundreds of pulses first.
        pub fn eager() -> Self {
            Self {
                baseline: -3.0,
                spread: 2.5,
                persistence: 0.3,
                ..Self::default()
            }
        }
    }

    /// A tip whose apex each pulse *re-rolls at random*, rather than gradually
    /// improving.
    ///
    /// This is the shape real conditioning data takes: the frequency shift
    /// wanders in a band well below the sharp window, mean-reverting with
    /// short-term persistence so consecutive pulses are correlated, and the run
    /// ends when a draw happens to land inside the window. There is no
    /// convergence — a long run and a lucky 9-pulse run are the same process
    /// with different luck.
    ///
    /// Concretely, each pulse advances an AR(1) process
    ///
    /// ```text
    /// Δf ← baseline + φ·(Δf − baseline) + ε,   ε ~ N(0, spread·√(1 − φ²))
    /// ```
    ///
    /// whose stationary distribution is `N(baseline, spread)`. `φ` comes from
    /// [`persistence`](RealisticParams::persistence), damped by pulse strength so
    /// a harder pulse scrambles the apex more. On top of that sit rare deep
    /// excursions and rarer insulating (positive-shift) events, plus measurement
    /// noise and slow drift on every read.
    ///
    /// Contrast [`sharpens_after`] and [`scripted`], which are deterministic and
    /// meant for tests that need a specific outcome. Pair this with
    /// [`super::MockControllerBuilder::sample_noise_hz`] for within-batch scatter.
    ///
    /// Seeded, so the same params always produce the same run.
    pub fn realistic(params: RealisticParams) -> FreqShiftModel {
        let mut rng = super::Rng::new(params.seed);
        let mut seen_pulses = 0usize;
        let mut drift = 0.0f64;
        // A one-read outlier (deep excursion or insulating patch) awaiting report.
        let mut outlier: Option<f64> = None;
        // Start from a draw of the stationary distribution rather than exactly
        // at the mean, so run-to-run starting points differ the way they do in
        // practice.
        let mut state = params.baseline + rng.normal() * params.spread;

        Box::new(move |obs: &MockObservations| {
            // Apply every pulse that landed since the previous read. Reading
            // `obs.pulses` rather than a counter means the model sees the actual
            // voltages the routine chose.
            for &voltage in obs.pulses.iter().skip(seen_pulses) {
                seen_pulses += 1;

                // Excursions and insulating events are *transient outliers*, not
                // state changes: in a real trace a deep point sits alone, with
                // its neighbours back in the normal band. So they are reported
                // for one read and deliberately do not feed into `state` —
                // folding them in would drag the whole distribution down as the
                // AR process reverted from them over the following pulses.
                if rng.uniform() < params.insulating_chance {
                    outlier = Some((0.5 + 3.0 * rng.uniform()).max(0.1));
                    continue;
                }

                if rng.uniform() < params.excursion_chance {
                    let (lo, hi) = params.excursion_depth;
                    outlier = Some(params.baseline - (lo + (hi - lo) * rng.uniform()));
                    continue;
                }

                // A harder pulse scrambles the apex more, so it retains less of
                // the previous state. `phi^strength` decays smoothly with
                // voltage and stays inside [0, 1).
                let strength = (voltage.abs() / params.reference_voltage).clamp(0.25, 4.0);
                let phi = params.persistence.clamp(0.0, 0.999).powf(strength);
                let innovation = params.spread * (1.0 - phi * phi).sqrt();

                state =
                    params.baseline + phi * (state - params.baseline) + rng.normal() * innovation;
            }

            // Random walk, not white noise: consecutive reads stay correlated
            // the way real thermal drift does.
            drift += rng.normal() * params.drift_hz_per_read;

            let level = outlier.take().unwrap_or(state);
            level + drift + rng.normal() * params.noise_hz
        })
    }
}

/// The full capability set (matches `NanonisController`).
fn all_capabilities() -> HashSet<Capability> {
    HashSet::from([
        Capability::Signals,
        Capability::Bias,
        Capability::ZController,
        Capability::PiezoPosition,
        Capability::Motor,
        Capability::Scanning,
        Capability::Oscilloscope,
        Capability::TipShaper,
        Capability::Pll,
        Capability::DataStream,
        Capability::SafeTip,
        Capability::MultiPass,
        Capability::DriftCompensation,
        Capability::Presets,
        Capability::Controllers,
    ])
}

/// What the mock's controllers hold to begin with: a Z-controller with the
/// loops a lab machine defines, `log Current` active, and the first
/// modulator's PLL loops, all on.
fn mock_controllers() -> BTreeMap<ControllerId, MockLoop> {
    let mut loops = BTreeMap::new();
    loops.insert(
        ControllerId::Z,
        MockLoop {
            params: ControllerParams::Z(ZControllerParams {
                active: "log Current".into(),
                ..ZControllerParams::default()
            }),
            enabled: true,
        },
    );
    loops.insert(
        ControllerId::PllAmplitude { modulator: 1 },
        MockLoop {
            params: ControllerParams::PllAmplitude(PllAmplitudeParams::default()),
            enabled: true,
        },
    );
    loops.insert(
        ControllerId::PllPhase { modulator: 1 },
        MockLoop {
            params: ControllerParams::PllPhase(PllPhaseParams::default()),
            enabled: true,
        },
    );
    loops
}

/// Where the loop model parks the tip on a withdraw and starts it after an
/// approach: a micron out, and half a nanometre in.
const WITHDRAWN_Z_M: f64 = 1e-6;
/// The limit the mock reports without [`MockControllerBuilder::pll_rail`].
const MOCK_PLL_LIMIT_HZ: f64 = 100.0;
const APPROACHED_Z_M: f64 = 0.5e-9;

/// The Z-controllers the mock says Nanonis has defined: the list from a
/// lab machine, law and signal in the name.
const MOCK_Z_CONTROLLERS: [&str; 9] = [
    "log Current",
    "abs Current",
    "log Conductance",
    "abs Conductance",
    "Frequency (neg)",
    "Frequency (pos)",
    "Phase",
    "Excitation",
    "Amplitude",
];

/// One feedback loop as the mock holds it.
#[derive(Debug, Clone)]
struct MockLoop {
    params: ControllerParams,
    enabled: bool,
}

fn mock_scan_config() -> ScanConfig {
    ScanConfig {
        forward_linear_speed_m_s: 5e-9,
        backward_linear_speed_m_s: 5e-9,
        forward_time_per_line_s: 1.0,
        backward_time_per_line_s: 1.0,
        keep_parameter_constant: 0,
        speed_ratio: 1.0,
    }
}

fn mock_scan_props() -> ScanProps {
    ScanProps {
        continuous_scan: false,
        bouncy_scan: false,
        autosave: AutosaveMode::Off,
        series_name: String::new(),
        comment: String::new(),
        modules_names: Vec::new(),
        num_params_per_module: Vec::new(),
        parameters: Vec::new(),
        autopaste: AutopasteMode::Off,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_drives_freq_shift_channel_only() {
        let mut mock = MockController::builder()
            .freq_shift_index(SignalIndex(7))
            .freq_shift(models::always(-1.5))
            .default_signal(42.0)
            .build();

        assert_eq!(mock.read_signal(SignalIndex(7), true).unwrap(), -1.5);
        assert_eq!(mock.read_signal(SignalIndex(3), true).unwrap(), 42.0);
    }

    #[test]
    fn sharpens_after_tracks_pulse_count() {
        let mut mock = MockController::builder()
            .freq_shift_index(SignalIndex(0))
            .freq_shift(models::sharpens_after(2, 40.0, -1.0))
            .build();

        assert_eq!(mock.read_signal(SignalIndex(0), true).unwrap(), 40.0); // 0 pulses
        mock.bias_pulse(5.0, Duration::ZERO, true, true).unwrap();
        assert_eq!(mock.read_signal(SignalIndex(0), true).unwrap(), 40.0); // 1 pulse
        mock.bias_pulse(5.0, Duration::ZERO, true, true).unwrap();
        assert_eq!(mock.read_signal(SignalIndex(0), true).unwrap(), -1.0); // 2 pulses
    }

    #[test]
    fn scripted_advances_per_read_and_clamps() {
        let mut mock = MockController::builder()
            .freq_shift(models::scripted(vec![10.0, -1.0, -5.0]))
            .build();
        assert_eq!(mock.read_signal(SignalIndex(0), true).unwrap(), 10.0);
        assert_eq!(mock.read_signal(SignalIndex(0), true).unwrap(), -1.0);
        assert_eq!(mock.read_signal(SignalIndex(0), true).unwrap(), -5.0);
        assert_eq!(mock.read_signal(SignalIndex(0), true).unwrap(), -5.0); // clamped
    }

    #[test]
    fn fail_on_call_fires_once_at_the_right_ordinal() {
        let mut mock = MockController::builder()
            .fail_on_call("withdraw", 2, FaultKind::Timeout)
            .build();

        assert!(mock.withdraw(true, Duration::ZERO).is_ok()); // 1st
        let err = mock.withdraw(true, Duration::ZERO).unwrap_err(); // 2nd
        assert!(matches!(err, SpmError::Timeout(_)));
        assert!(mock.withdraw(true, Duration::ZERO).is_ok()); // 3rd
    }

    #[test]
    fn read_signal_samples_are_steady_but_never_frozen() {
        let mut mock = MockController::builder()
            .freq_shift(models::always(-1.0))
            .build();
        let samples = mock.read_signal_samples(SignalIndex(0), 64).unwrap();
        assert_eq!(samples.len(), 64);
        assert!(samples.iter().all(|&v| (v + 1.0).abs() < 3e-9));
        // A batch of one exact value is a railed PLL to the stable read.
        assert!(!crate::action::signals::is_frozen(&samples));
    }

    #[test]
    fn sample_noise_scatters_within_a_batch() {
        let mut mock = MockController::builder()
            .freq_shift(models::always(-1.0))
            .sample_noise_hz(0.3)
            .build();

        let samples = mock.read_signal_samples(SignalIndex(0), 512).unwrap();
        let (mean, std_dev, _) = crate::action::signals::compute_stability_metrics(&samples);

        // Scattered, but centered on the model value.
        assert!(std_dev > 0.2 && std_dev < 0.4, "std_dev was {std_dev}");
        assert!((mean - -1.0).abs() < 0.05, "mean was {mean}");
    }

    #[test]
    fn sample_noise_leaves_other_channels_constant() {
        let mut mock = MockController::builder()
            .freq_shift_index(SignalIndex(2))
            .default_signal(7.0)
            .sample_noise_hz(0.5)
            .build();

        // Index 1, the bias: index 0 is the current, which follows the
        // Z setpoint rather than the default.
        let samples = mock.read_signal_samples(SignalIndex(1), 32).unwrap();
        assert!(samples.iter().all(|&v| v == 7.0));
    }

    /// The current channel is the Z setpoint while the loop is closed and
    /// zero while it is open, so a landing gate has something to wait on.
    #[test]
    fn the_current_follows_the_setpoint_while_the_loop_is_closed() {
        let mut mock = MockController::builder()
            .freq_shift_index(SignalIndex(2))
            .build();
        mock.set_z_setpoint(100e-12).unwrap();
        assert_eq!(mock.read_signal(SignalIndex(0), true).unwrap(), 100e-12);
        mock.set_controller_enabled(ControllerId::Z, false).unwrap();
        assert_eq!(mock.read_signal(SignalIndex(0), true).unwrap(), 0.0);
        mock.auto_approach(false, Duration::from_secs(1)).unwrap();
        assert_eq!(
            mock.read_signal(SignalIndex(0), true).unwrap(),
            100e-12,
            "an approach closes the loop"
        );
    }

    #[test]
    fn realistic_is_reproducible_for_a_seed() {
        let params = models::RealisticParams::default();
        let run = || {
            let mut mock = MockController::builder()
                .freq_shift(models::realistic(params))
                .build();
            (0..5)
                .map(|_| {
                    mock.bias_pulse(4.0, Duration::ZERO, true, true).unwrap();
                    mock.read_signal(SignalIndex(0), true).unwrap()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn realistic_wanders_without_converging() {
        // The defining property: many pulses in, the shift is still wandering
        // about `baseline` rather than settling near the sharp window.
        let params = models::RealisticParams::default();
        let mut mock = MockController::builder()
            .freq_shift(models::realistic(params))
            .build();

        let mut values = Vec::new();
        for _ in 0..600 {
            mock.bias_pulse(4.0, Duration::ZERO, true, true).unwrap();
            values.push(mock.read_signal(SignalIndex(0), true).unwrap());
        }

        // Robust statistics, not mean/sd: the deep excursions are a heavy
        // negative tail that drags the mean well below `baseline` (each one
        // persists for several pulses as the AR process reverts). The median and
        // the IQR describe the band the shift actually wanders in, which is what
        // `baseline` and `spread` are meant to set.
        let mut sorted = values.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let quantile = |q: f64| sorted[((sorted.len() - 1) as f64 * q) as usize];
        let median = quantile(0.5);
        // IQR / 1.349 estimates the sd of a normal.
        let robust_spread = (quantile(0.75) - quantile(0.25)) / 1.349;

        assert!(
            (median - params.baseline).abs() < 1.5,
            "median {median:.2} should be near baseline {:.2}",
            params.baseline
        );
        assert!(
            (robust_spread - params.spread).abs() < 1.5,
            "spread {robust_spread:.2} should be near {:.2}",
            params.spread
        );

        // No convergence: the last quarter must be just as spread out as the
        // first. A model that homed in on a target would fail this.
        let quarter = values.len() / 4;
        let spread_of = |xs: &[f64]| {
            let m = xs.iter().sum::<f64>() / xs.len() as f64;
            (xs.iter().map(|v| (v - m).powi(2)).sum::<f64>() / xs.len() as f64).sqrt()
        };
        let early = spread_of(&values[..quarter]);
        let late = spread_of(&values[values.len() - quarter..]);
        assert!(
            late > early * 0.5,
            "late spread {late:.2} collapsed vs early {early:.2} — model is converging"
        );
    }

    #[test]
    fn realistic_shows_persistence_between_consecutive_pulses() {
        // Consecutive pulses must be correlated, otherwise the trace is white
        // noise rather than the slow excursions real data shows.
        let mut mock = MockController::builder()
            .freq_shift(models::realistic(models::RealisticParams {
                excursion_chance: 0.0,
                insulating_chance: 0.0,
                ..Default::default()
            }))
            .build();

        let mut values = Vec::new();
        for _ in 0..800 {
            mock.bias_pulse(4.0, Duration::ZERO, true, true).unwrap();
            values.push(mock.read_signal(SignalIndex(0), true).unwrap());
        }

        let n = values.len();
        let mean = values.iter().sum::<f64>() / n as f64;
        let var = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n as f64;
        let cov = values
            .windows(2)
            .map(|w| (w[0] - mean) * (w[1] - mean))
            .sum::<f64>()
            / (n - 1) as f64;
        let lag1 = cov / var;

        assert!(
            lag1 > 0.3,
            "lag-1 correlation {lag1:.2} too low — pulses look independent"
        );
    }

    #[test]
    fn realistic_produces_occasional_deep_excursions() {
        let params = models::RealisticParams::default();
        let mut mock = MockController::builder()
            .freq_shift(models::realistic(params))
            .build();

        let mut deepest = 0.0f64;
        for _ in 0..2000 {
            mock.bias_pulse(4.0, Duration::ZERO, true, true).unwrap();
            deepest = deepest.min(mock.read_signal(SignalIndex(0), true).unwrap());
        }

        let threshold = params.baseline - params.excursion_depth.0;
        assert!(
            deepest <= threshold,
            "deepest {deepest:.1} never reached excursion range (<= {threshold:.1})"
        );
    }

    #[test]
    fn realistic_stays_negative_without_insulating_events() {
        // With the insulating branch disabled, the shift must never go positive.
        let mut mock = MockController::builder()
            .freq_shift(models::realistic(models::RealisticParams {
                insulating_chance: 0.0,
                ..Default::default()
            }))
            .build();

        for _ in 0..500 {
            mock.bias_pulse(5.0, Duration::ZERO, true, true).unwrap();
            let v = mock.read_signal(SignalIndex(0), true).unwrap();
            assert!(v < 0.5, "shift should stay negative, got {v}");
        }
    }

    #[test]
    fn disconnect_fault_flips_connection_until_reconnect() {
        let mut mock = MockController::builder()
            .fail_on_call("auto_approach", 1, FaultKind::Disconnect)
            .build();

        assert!(mock.is_connected());
        let err = mock.auto_approach(true, Duration::ZERO).unwrap_err();
        assert!(err.is_connection_error());
        assert!(!mock.is_connected());
        mock.reconnect().unwrap();
        assert!(mock.is_connected());
    }

    #[test]
    fn observations_handle_records_calls_and_counters() {
        let mock = MockController::builder().build();
        let obs = mock.observations();
        let mut mock = mock;

        mock.set_bias(-0.5).unwrap();
        mock.bias_pulse(4.0, Duration::ZERO, true, true).unwrap();
        mock.withdraw(true, Duration::ZERO).unwrap();

        let obs = obs.lock();
        assert_eq!(obs.bias, -0.5);
        assert_eq!(obs.pulses, vec![4.0]);
        assert_eq!(obs.withdraw_count, 1);
        assert!(obs.called("set_bias"));
        assert_eq!(obs.count("bias_pulse"), 1);
    }
}
