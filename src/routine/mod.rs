//! The routine harness: the interface automation routines are written against.
//!
//! A routine is a plain Rust struct implementing [`Routine`]. Its `run`
//! method receives an [`Rt`] (the routine runtime), which hands out the
//! controller's subsystems and absorbs the cross-cutting scaffolding every
//! routine otherwise reimplements:
//!
//! - **Subsystem access**: `rt.bias()?`, `rt.z()?`, `rt.signals()?`,
//!   `rt.motor()?`, `rt.scan()?`. Each accessor checks the controller's
//!   capabilities, so running a routine against hardware that lacks a
//!   subsystem fails with a clear `Unsupported` error at the call site.
//!   Every operation is logged to the [`EventBus`] automatically.
//! - **Cancellation**: `rt.settle(ms)` sleeps interruptibly and
//!   `rt.check_shutdown()?` bails between steps; both surface a stop request
//!   as [`SpmError::ShutdownRequested`], which the harness translates to
//!   [`Outcome::StoppedByUser`].
//! - **Budgets**: [`Rt::cycles`] drives the main loop and turns cycle and
//!   time limits into [`Outcome`]s instead of hand-rolled checks.
//! - **Cleanup**: [`Rt::guarded`] runs a body with a cleanup that executes
//!   no matter how the body ends, for hardware that must be restored
//!   (a running scan, a modified scan speed) even when a sweep fails.
//!
//! [`run_routine`] owns the run around a routine: it calls `prepare()`,
//! applies the routine's [`RunSetup`] (Z home, safe-tip), runs the routine,
//! leaves the tip as the routine's [`ExitPolicy`] says, puts safe-tip back
//! and calls `teardown()`, whatever the outcome. It borrows the controller,
//! so one connection can run routine after routine. The shipped tip-prep
//! routine ([`crate::tip_prep::TipPrep`]) is the reference implementation.
//!
//! ```no_run
//! use rusty_tip::event::EventBus;
//! use rusty_tip::guarded::GuardedController;
//! use rusty_tip::routine::{Outcome, Routine, Rt, run_routine};
//! use rusty_tip::spm_error::SpmError;
//! use rusty_tip::ShutdownFlag;
//!
//! struct BiasCheck {
//!     target_v: f64,
//! }
//!
//! impl Routine for BiasCheck {
//!     fn name(&self) -> &str {
//!         "bias_check"
//!     }
//!
//!     fn run(&mut self, rt: &mut Rt) -> Result<Outcome, SpmError> {
//!         rt.bias()?.set(self.target_v)?;
//!         rt.settle(500)?;
//!         let read_back = rt.bias()?.get()?;
//!         log::info!("bias now {read_back} V");
//!         Ok(Outcome::Completed)
//!     }
//! }
//!
//! # fn main() -> Result<(), SpmError> {
//! # let controller: Box<dyn rusty_tip::spm_controller::SpmController> = unimplemented!();
//! let mut controller = GuardedController::new(controller);
//! let events = EventBus::new();
//! let shutdown = ShutdownFlag::new();
//! let outcome = run_routine(&mut controller, &events, &shutdown, &mut BiasCheck { target_v: -0.5 })?;
//! # Ok(())
//! # }
//! ```

mod events;
mod rt;
mod subsystems;

pub use events::{
    CleanupFailedEvent, FinishedEvent, LayoutLoadedEvent, PanickedEvent, SettingsLoadedEvent,
    StreamDumpEvent, log_schema,
};
pub(crate) use rt::require;
pub use rt::{Cycles, Rt};
pub use subsystems::{
    Bias, DipSpec, LandingGate, Motor, Presets, RepositionSpec, Scan, Signals, StableReadSpec, Tip,
    ZCtrl,
};

use std::panic::{self, AssertUnwindSafe};
use std::time::{Duration, Instant};

use crate::event::{Event, EventBus, EventEmitter};
use crate::guarded::GuardedController;
use crate::machine_state::{NotReady, Requirement};
use crate::shutdown::ShutdownFlag;
use crate::spm_controller::{SpmController, ZHomeMode};
use crate::spm_error::SpmError;

/// How a routine run ended.
///
/// Everything here is an expected ending, not an error: a stop request or an
/// exhausted budget is a normal way for lab automation to finish.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The routine reached its goal.
    Completed,
    /// A shutdown was requested (Ctrl+C, GUI stop button).
    StoppedByUser,
    /// The cycle budget ran out first.
    CycleLimit(usize),
    /// The time budget ran out first, the routine's own or the run's.
    TimedOut(Duration),
    /// The routine ended by itself without reaching its goal, for this
    /// reason.
    NotReached(&'static str),
}

/// How the harness leaves the tip when a routine ends, whatever the outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitPolicy {
    /// Withdraw, then back the coarse motor off this many steps.
    ///
    /// A withdraw only parks the tip at the top of the piezo range. Routines
    /// that leave the tip behind for good (tip prep) want real distance
    /// behind it; routines that expect to come back to the same spot keep
    /// the steps at zero.
    Withdraw { retract_steps: u16 },
    /// Leave Z and the coarse motor exactly as the routine left them. For
    /// work done *between* passes with the tip engaged: reconfiguring the
    /// controller, measuring or compensating drift.
    LeaveInPlace,
}

impl Default for ExitPolicy {
    /// Withdraw with no coarse retract, the safe choice for a routine that
    /// has not thought about it.
    fn default() -> Self {
        ExitPolicy::Withdraw { retract_steps: 0 }
    }
}

/// Z-controller home settings a run wants in place.
///
/// The calibrated approach "homes" the tip to get a small distance from the
/// surface before centring the frequency shift. That only makes sense as a
/// move *relative* to wherever the tip is: in [`ZHomeMode::Absolute`] the
/// same call drives Z to a fixed coordinate, which, depending on where the
/// surface sits in the Z range, can be straight into it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZHome {
    pub mode: ZHomeMode,
    /// Home position in metres. With `Relative` mode this is how far the tip
    /// backs off from the surface when homed, positive whichever way Z counts.
    pub position_m: f64,
}

impl ZHome {
    /// What a calibrated approach needs: back off 50 nm from wherever the
    /// tip is.
    pub const APPROACH: ZHome = ZHome {
        mode: ZHomeMode::Relative,
        position_m: 50e-9,
    };
}

/// Safe-tip handling for a run.
///
/// The harness records the safe-tip state before touching it and puts it
/// back when the run ends, however it ends, so the operator's own setting
/// survives every run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SafeTipSetup {
    /// Current threshold in amperes. Applied with auto-recovery off and
    /// auto-pause-scan on, the combination tip prep has always run with.
    pub threshold_a: f64,
    /// Switch safe-tip off for the run. Tip prep does: a pulse is a current
    /// spike by design, and safe-tip would retract on every one.
    pub disable: bool,
}

/// What the harness sets on the controller before a routine runs.
///
/// The default sets a relative 50 nm Z home and leaves safe-tip alone.
/// Z home has a default since every calibrated approach homes the tip, and
/// a routine that forgot to say so would otherwise inherit whatever mode
/// the operator's controller happens to be in. Safe-tip has none since a
/// routine that works between passes should leave it as the operator set
/// it. What is set is put back on exit where that makes sense (safe-tip);
/// Z home is a setting with no meaningful "before", so it stays.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RunSetup {
    pub z_home: Option<ZHome>,
    pub safe_tip: Option<SafeTipSetup>,
}

impl RunSetup {
    /// Touch nothing at all, for a routine that must not move Z home either.
    pub const NONE: RunSetup = RunSetup {
        z_home: None,
        safe_tip: None,
    };
}

impl Default for RunSetup {
    fn default() -> Self {
        RunSetup {
            z_home: Some(ZHome::APPROACH),
            safe_tip: None,
        }
    }
}

impl Outcome {
    /// The ending behind an error of [`ShutdownFlag::check`], and `None` for
    /// any other error.
    pub(crate) fn of_stop(error: &SpmError) -> Option<Self> {
        match error {
            SpmError::ShutdownRequested => Some(Self::StoppedByUser),
            SpmError::RunLimit(limit) => Some(Self::TimedOut(*limit)),
            _ => None,
        }
    }

    /// The outcome as the log spells it (`completed`, `stopped_by_user`,
    /// `cycle_limit`, `timed_out`, `not_reached`), with the detail it carries.
    pub fn log_name(&self) -> (&'static str, Option<String>) {
        match self {
            Outcome::Completed => ("completed", None),
            Outcome::StoppedByUser => ("stopped_by_user", None),
            Outcome::CycleLimit(n) => ("cycle_limit", Some(n.to_string())),
            Outcome::TimedOut(d) => ("timed_out", Some(format!("{:.0}s", d.as_secs_f64()))),
            Outcome::NotReached(reason) => ("not_reached", Some((*reason).to_string())),
        }
    }
}

/// An automation routine, runnable via [`run_routine`].
///
/// Implementations hold their own configuration and mutable state; all
/// hardware access goes through the [`Rt`] passed to `run`.
pub trait Routine {
    /// Short identifier used in logs and events.
    fn name(&self) -> &str;

    /// Execute the routine to one of its endings.
    ///
    /// Return `Err(SpmError::ShutdownRequested)` freely from anywhere inside
    /// (it is what `rt.settle` and `rt.check_shutdown` produce); the harness
    /// converts it to `Ok(Outcome::StoppedByUser)`, and `SpmError::RunLimit`,
    /// from the same two, to `Ok(Outcome::TimedOut)`.
    fn run(&mut self, rt: &mut Rt) -> Result<Outcome, SpmError>;

    /// What has to hold before `run`, and is checked before anything is
    /// touched. A routine that is missing something does not start, and the
    /// run ends with [`SpmError::NotReady`]. The default needs nothing.
    fn requires(&self) -> Vec<Requirement> {
        Vec::new()
    }

    /// What the harness sets on the controller before `run`, and restores
    /// afterwards. The default sets a relative 50 nm Z home and leaves
    /// safe-tip alone; [`RunSetup::NONE`] touches nothing.
    fn run_setup(&self) -> RunSetup {
        RunSetup::default()
    }

    /// How the harness leaves the tip once `run` returns. The default
    /// withdraws without a coarse retract.
    fn exit_policy(&self) -> ExitPolicy {
        ExitPolicy::default()
    }
}

/// Run a routine, owning the run around it.
///
/// Calls `prepare()`, checks what the routine [requires](Routine::requires)
/// and applies its [`RunSetup`]. Afterwards,
/// regardless of how the routine ended, leaves the tip as the routine's
/// [`ExitPolicy`] says (best effort, logged on failure), dumps the stream
/// buffer into the log, restores safe-tip and calls `teardown()`, so an
/// error mid-routine never leaves the tip engaged on the surface. A shutdown
/// request surfaces as `Ok(Outcome::StoppedByUser)`, never as an error, and
/// a time limit on `shutdown` as `Ok(Outcome::TimedOut)`.
///
/// While the routine runs, the [rules](crate::rules) are enforced: a command
/// one of them refuses is not sent, and comes back as
/// [`SpmError::Refused`]. A routine that ends with it withdraws the tip
/// whatever its exit policy says.
///
/// "Regardless" includes panics: the routine runs inside
/// [`catch_unwind`](panic::catch_unwind), so a panicking routine is cleaned
/// up before the panic is re-raised unchanged. This relies on the unwinding
/// panic strategy; under `panic = "abort"` no cleanup can run.
///
/// The log gets a [`FinishedEvent`]. `run_finished`, its last line, is for
/// whoever opened it, since a job can run several routines.
///
/// The controller is borrowed, not consumed: the data stream and the
/// connection outlive the run, and the next routine can start on the same
/// controller straight away. Ending the session is the owner's job, through
/// [`SpmController::disconnect`] or by dropping the controller.
pub fn run_routine(
    controller: &mut GuardedController,
    events: &EventBus,
    shutdown: &ShutdownFlag,
    routine: &mut dyn Routine,
) -> Result<Outcome, SpmError> {
    let started = Instant::now();
    let name = routine.name().to_string();
    let finish = |caught: Caught| {
        let (outcome, detail) = ending(&caught);
        events.emit(Event::typed(&FinishedEvent {
            routine: name.clone(),
            outcome: outcome.into(),
            detail,
            duration_s: started.elapsed().as_secs_f64(),
        }));
        // Hardware is restored; a panic goes back to the caller untouched.
        caught.unwrap_or_else(|payload| panic::resume_unwind(payload))
    };
    controller.prepare()?;

    if let Err(e) = check_ready(controller, routine) {
        log::error!("{e}");
        controller.teardown();
        return finish(Ok(Err(e)));
    }

    let enforced_before = controller.enforce(true);
    let setup = routine.run_setup();
    let mut rt = Rt::new(&mut *controller, events, shutdown);
    let mut safe_tip_before = None;
    if let Err(e) = apply_run_setup(&mut rt, &setup, &mut safe_tip_before) {
        // The run never started: put back what was touched and report.
        log::error!("Run setup failed: {e}");
        restore_safe_tip(&mut rt, safe_tip_before.take());
        controller.enforce(enforced_before);
        controller.teardown();
        return finish(Ok(Err(e)));
    }

    // AssertUnwindSafe is honest here: nothing observes `rt` or `routine`
    // after a panic except the cleanup below, which only restores hardware
    // before re-raising.
    let caught = panic::catch_unwind(AssertUnwindSafe(|| routine.run(&mut rt)));

    if let Err(payload) = &caught {
        let message = panic_message(&**payload);
        log::error!("Routine '{}' panicked: {}", routine.name(), message);
        events.emit(Event::typed(&PanickedEvent {
            routine: routine.name().to_string(),
            message,
        }));
    }

    log::info!("Cleanup starting...");
    // An I/O error mid-run leaves the client refusing every command, the
    // withdraw and the safe-tip restore below included. One reconnect gives
    // them their chance.
    if !rt.controller().is_connected() {
        match rt.controller().reconnect() {
            Ok(()) => log::warn!("Reconnected for cleanup after a lost connection"),
            Err(e) => log::warn!("Cleanup reconnect failed: {e}"),
        }
    }
    let exit = match (&caught, routine.exit_policy()) {
        // A refusal means the tip is not where the routine took it to be.
        (Ok(Err(SpmError::Refused(_))), ExitPolicy::LeaveInPlace) => {
            ExitPolicy::Withdraw { retract_steps: 0 }
        }
        (_, exit) => exit,
    };
    match exit {
        ExitPolicy::Withdraw { retract_steps } => {
            match rt.z() {
                Ok(mut z) => {
                    if let Err(e) = z.withdraw() {
                        log::warn!("Cleanup withdrawal failed: {}", e);
                    }
                }
                Err(e) => log::warn!("Cleanup withdrawal skipped: {}", e),
            }
            if retract_steps > 0 {
                match rt.motor() {
                    Ok(mut motor) => {
                        // Clamped, never cast: past `i16::MAX` a cast wraps
                        // negative and the retract drives toward the surface.
                        let steps = i16::try_from(retract_steps).unwrap_or(i16::MAX);
                        if let Err(e) = motor.move_3d(0, 0, -steps) {
                            log::warn!(
                                "Cleanup retract of {retract_steps} coarse steps failed: {e}"
                            );
                        }
                    }
                    Err(e) => log::warn!("Cleanup retract skipped: {}", e),
                }
            }
        }
        ExitPolicy::LeaveInPlace => log::info!("Leaving the tip in place"),
    }
    // This run's frames only: a buffer that stopped filling still holds
    // whatever it last saw, and that is not this run's stream.
    if let Some(stream) = rt.controller().stream_since(started) {
        events.emit(Event::typed(&StreamDumpEvent { stream }));
    }
    restore_safe_tip(&mut rt, safe_tip_before.take());
    controller.enforce(enforced_before);
    controller.teardown();
    log::info!("Cleanup complete");

    finish(caught.map(|r| match r {
        Err(e) => Outcome::of_stop(&e).ok_or(e),
        ok => ok,
    }))
}

/// What came of a piece of work, with a panic in it caught.
type Caught = std::thread::Result<Result<Outcome, SpmError>>;

/// How the log spells an ending, and its detail.
fn ending(caught: &Caught) -> (&'static str, Option<String>) {
    match caught {
        Ok(Ok(outcome)) => outcome.log_name(),
        Ok(Err(e)) => ("error", Some(e.to_string())),
        Err(payload) => ("panicked", Some(panic_message(&**payload))),
    }
}

/// Do `work` and write `run_finished` after it, even if it panics. For the
/// one who opened the log, and what `work` borrows is as it left it.
pub(crate) fn closing_the_log(
    events: &EventBus,
    work: impl FnOnce() -> Result<Outcome, SpmError>,
) -> Caught {
    let started = Instant::now();
    let caught = panic::catch_unwind(AssertUnwindSafe(work));
    let (outcome, detail) = ending(&caught);
    events.emit(Event::run_finished(outcome, detail, started.elapsed()));
    caught
}

fn check_ready(controller: &mut GuardedController, routine: &dyn Routine) -> Result<(), SpmError> {
    let missing = controller.unmet(&routine.requires())?;
    if missing.is_empty() {
        return Ok(());
    }
    let routine = routine.name().to_string();
    Err(NotReady { routine, missing }.into())
}

/// Safe-tip as it stood before a run touched it.
#[derive(Debug, Clone, Copy)]
struct SafeTipSnapshot {
    enabled: bool,
    auto_recovery: bool,
    auto_pause_scan: bool,
    threshold_a: f64,
}

/// Apply a [`RunSetup`], every step through the event log.
///
/// The snapshot is written through `before` as soon as it is taken, so a
/// failure on a later step still leaves the caller something to restore.
fn apply_run_setup(
    rt: &mut Rt,
    setup: &RunSetup,
    before: &mut Option<SafeTipSnapshot>,
) -> Result<(), SpmError> {
    if let Some(home) = setup.z_home {
        ZCtrl { rt: &mut *rt }.set_home(home)?;
        log::info!(
            "Z home: mode={:?}, pos={:.0} nm",
            home.mode,
            home.position_m * 1e9
        );
    }

    if let Some(safe_tip) = setup.safe_tip {
        // Record safe-tip before touching it, so the exit can put it back.
        let (auto_recovery, auto_pause_scan, threshold_a) = rt.controller().safe_tip_status()?;
        let snapshot = SafeTipSnapshot {
            enabled: rt.controller().safe_tip_enabled()?,
            auto_recovery,
            auto_pause_scan,
            threshold_a,
        };
        log::info!(
            "Safe-tip before run: {}, threshold {:.2e} A",
            if snapshot.enabled { "on" } else { "off" },
            snapshot.threshold_a
        );
        *before = Some(snapshot);

        rt.logged(
            "safe_tip_configure",
            serde_json::json!({
                "auto_recovery": false,
                "auto_pause_scan": true,
                "threshold_a": safe_tip.threshold_a,
            }),
            |c| c.safe_tip_configure(false, true, safe_tip.threshold_a),
        )?;
        log::info!("Safe-tip threshold: {:.2e} A", safe_tip.threshold_a);
        if safe_tip.disable {
            rt.logged(
                "safe_tip_set_enabled",
                serde_json::json!({ "enabled": false }),
                |c| c.safe_tip_set_enabled(false),
            )?;
            log::info!("Safe-tip switched off for the run");
        }
    }
    Ok(())
}

/// Put safe-tip back the way [`apply_run_setup`] found it. Best effort:
/// this runs during cleanup, where nothing may short-circuit.
fn restore_safe_tip(rt: &mut Rt, before: Option<SafeTipSnapshot>) {
    let Some(before) = before else {
        return;
    };
    let restored = rt.logged(
        "safe_tip_restore",
        serde_json::json!({
            "enabled": before.enabled,
            "auto_recovery": before.auto_recovery,
            "auto_pause_scan": before.auto_pause_scan,
            "threshold_a": before.threshold_a,
        }),
        |c| {
            c.safe_tip_configure(
                before.auto_recovery,
                before.auto_pause_scan,
                before.threshold_a,
            )?;
            c.safe_tip_set_enabled(before.enabled)
        },
    );
    match restored {
        Ok(()) => log::info!(
            "Safe-tip restored: {}",
            if before.enabled { "on" } else { "off" }
        ),
        Err(e) => log::warn!("Failed to restore safe-tip: {e}"),
    }
}

/// Best-effort rendering of a caught panic payload, which is a `&str` for
/// `panic!("literal")` and a `String` for formatted messages.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "<non-string panic payload>".to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex as StdMutex};

    use super::*;
    use crate::event::Observer;
    use crate::mock_controller::MockController;

    #[derive(Clone, Default)]
    struct Recorder {
        events: Arc<StdMutex<Vec<Event>>>,
    }

    impl Observer for Recorder {
        fn on_event(&self, event: &Event) {
            self.events.lock().unwrap().push(event.clone());
        }
    }

    fn recording_bus() -> (EventBus, Arc<StdMutex<Vec<Event>>>) {
        let recorder = Recorder::default();
        let handle = Arc::clone(&recorder.events);
        let mut bus = EventBus::new();
        bus.add_observer(Box::new(recorder));
        (bus, handle)
    }

    fn custom_event(events: &[Event], wanted: &str) -> Option<serde_json::Value> {
        events.iter().find_map(|e| match e {
            Event::Custom { kind, data, .. } if kind == wanted => Some(data.clone()),
            _ => None,
        })
    }

    fn started_params(events: &[Event], wanted: &str) -> Option<serde_json::Value> {
        events.iter().find_map(|e| match e {
            Event::ActionStarted { action, params, .. } if action == wanted => Some(params.clone()),
            _ => None,
        })
    }

    struct Panicker;

    impl Routine for Panicker {
        fn name(&self) -> &str {
            "panicker"
        }

        fn run(&mut self, rt: &mut Rt) -> Result<Outcome, SpmError> {
            rt.bias()?.set(-1.0)?;
            panic!("routine blew up");
        }
    }

    #[test]
    fn a_panicking_routine_is_still_withdrawn_and_the_panic_re_raised() {
        let mock = MockController::builder().build();
        let obs = mock.observations();
        let (bus, events) = recording_bus();

        let caught = panic::catch_unwind(AssertUnwindSafe(|| {
            let mut mock = GuardedController::new(Box::new(mock));
            run_routine(&mut mock, &bus, &ShutdownFlag::new(), &mut Panicker)
        }));

        let payload = caught.expect_err("the panic must be re-raised, not swallowed");
        assert_eq!(panic_message(&*payload), "routine blew up");

        let obs = obs.lock();
        assert!(
            obs.withdraw_count >= 1,
            "cleanup must withdraw even when the routine panicked"
        );
        assert!(
            obs.torn_down,
            "teardown must run even when the routine panicked"
        );

        let events = events.lock().unwrap();
        let data =
            custom_event(&events, "routine/panicked").expect("the panic must reach the event log");
        assert_eq!(data["routine"], "panicker");
        assert_eq!(data["message"], "routine blew up");
        let finished = custom_event(&events, "routine/finished").expect("the routine is over");
        assert_eq!(finished["outcome"], "panicked");
        assert_eq!(finished["detail"], "routine blew up");
    }

    #[test]
    fn a_log_is_closed_on_work_that_panicked_too() {
        let (bus, events) = recording_bus();
        let caught = closing_the_log(&bus, || panic!("job blew up"));
        assert!(caught.is_err());
        match events.lock().unwrap().last() {
            Some(Event::RunFinished {
                outcome, detail, ..
            }) => {
                assert_eq!(outcome, "panicked");
                assert_eq!(detail.as_deref(), Some("job blew up"));
            }
            other => panic!("the log must close on run_finished, got {other:?}"),
        }
    }

    #[test]
    fn scan_speed_changes_are_logged_but_scan_reads_are_not() {
        let mock = MockController::builder().build();
        let (bus, events) = recording_bus();
        let shutdown = ShutdownFlag::new();
        let mut mock = GuardedController::new(Box::new(mock));
        let mut rt = Rt::new(&mut mock, &bus, &shutdown);

        let mut config = rt.scan().unwrap().speed_get().unwrap();
        config.forward_linear_speed_m_s = 5e-9;
        rt.scan().unwrap().speed_set(config).unwrap();
        rt.scan().unwrap().status().unwrap();

        let events = events.lock().unwrap();
        let params = started_params(&events, "scan_speed_set")
            .expect("a scan speed change must reach the event log");
        // ScanConfig speeds are f32 on the wire, so the logged value is the
        // widened f32, not the f64 literal.
        assert_eq!(
            params["forward_linear_speed_m_s"].as_f64().unwrap(),
            5e-9f32 as f64
        );
        assert!(
            started_params(&events, "scan_speed_get").is_none(),
            "reads must stay silent: speed_get is not a state change"
        );
        assert!(
            started_params(&events, "scan_status").is_none(),
            "reads must stay silent: status is polled in a loop"
        );
    }

    #[test]
    fn guarded_emits_the_cleanup_error_it_swallows() {
        let mock = MockController::builder().build();
        let (bus, events) = recording_bus();
        let shutdown = ShutdownFlag::new();
        let mut mock = GuardedController::new(Box::new(mock));
        let mut rt = Rt::new(&mut mock, &bus, &shutdown);

        let result: Result<(), SpmError> = rt.guarded(
            |_| Err(SpmError::Workflow("body failed".into())),
            |_| Err(SpmError::Workflow("cleanup failed".into())),
        );

        assert_eq!(
            result.expect_err("the body error wins").to_string(),
            "body failed"
        );

        let events = events.lock().unwrap();
        let data = custom_event(&events, "routine/cleanup_failed")
            .expect("a swallowed cleanup failure must still reach the event log");
        assert_eq!(data["body_error"], "body failed");
        assert_eq!(data["cleanup_error"], "cleanup failed");
    }

    struct Idle {
        setup: RunSetup,
        exit: ExitPolicy,
    }

    impl Routine for Idle {
        fn name(&self) -> &str {
            "idle"
        }

        fn run(&mut self, _rt: &mut Rt) -> Result<Outcome, SpmError> {
            Ok(Outcome::Completed)
        }

        fn run_setup(&self) -> RunSetup {
            self.setup
        }

        fn exit_policy(&self) -> ExitPolicy {
            self.exit
        }
    }

    /// The calibrated approach homes the tip to back off from the surface.
    /// That is only a back-off in relative mode; absolute mode drives Z to a
    /// coordinate, surface or not. 0.3 and 0.4 shipped the wrong default,
    /// so the harness sets relative mode for any routine that says nothing.
    #[test]
    fn the_default_setup_sets_a_relative_home_and_leaves_safe_tip_alone() {
        let mock = MockController::builder().build();
        let obs = mock.observations();
        let (bus, events) = recording_bus();

        let mut mock = GuardedController::new(Box::new(mock));
        run_routine(
            &mut mock,
            &bus,
            &ShutdownFlag::new(),
            &mut Idle {
                setup: RunSetup::default(),
                exit: ExitPolicy::default(),
            },
        )
        .unwrap();

        let obs = obs.lock();
        let events = events.lock().unwrap();
        let home = started_params(&events, "set_z_home").expect("z home is set by default");
        assert_eq!(home["mode"], "Relative");
        assert_eq!(home["position_m"], 50e-9);
        assert!(!obs.called("safe_tip_configure"));
        assert!(!obs.called("safe_tip_set_enabled"));
        assert_eq!(obs.withdraw_count, 1);
        assert!(obs.motor_displacements.is_empty(), "no retract by default");
        assert!(obs.prepared && obs.torn_down);
    }

    #[test]
    fn run_setup_none_touches_nothing() {
        let mock = MockController::builder().build();
        let obs = mock.observations();
        let (bus, _) = recording_bus();

        let mut mock = GuardedController::new(Box::new(mock));
        run_routine(
            &mut mock,
            &bus,
            &ShutdownFlag::new(),
            &mut Idle {
                setup: RunSetup::NONE,
                exit: ExitPolicy::LeaveInPlace,
            },
        )
        .unwrap();

        let obs = obs.lock();
        assert!(!obs.called("set_z_home"));
        assert!(!obs.called("safe_tip_configure"));
        assert_eq!(obs.withdraw_count, 0);
    }

    #[test]
    fn leave_in_place_neither_withdraws_nor_retracts() {
        let mock = MockController::builder().build();
        let obs = mock.observations();
        let (bus, _) = recording_bus();

        let mut mock = GuardedController::new(Box::new(mock));
        run_routine(
            &mut mock,
            &bus,
            &ShutdownFlag::new(),
            &mut Idle {
                setup: RunSetup::NONE,
                exit: ExitPolicy::LeaveInPlace,
            },
        )
        .unwrap();

        let obs = obs.lock();
        assert_eq!(obs.withdraw_count, 0);
        assert_eq!(obs.motor_moves, 0);
        assert!(obs.torn_down, "teardown still brackets the run");
    }

    /// A retract past `i16::MAX` steps would wrap to a move toward the
    /// surface; it retracts as far as one move can instead.
    #[test]
    fn a_huge_retract_still_moves_away_from_the_surface() {
        let mock = MockController::builder().build();
        let obs = mock.observations();
        let (bus, _) = recording_bus();

        let mut mock = GuardedController::new(Box::new(mock));
        run_routine(
            &mut mock,
            &bus,
            &ShutdownFlag::new(),
            &mut Idle {
                setup: RunSetup::NONE,
                exit: ExitPolicy::Withdraw {
                    retract_steps: 40_000,
                },
            },
        )
        .unwrap();

        assert_eq!(obs.lock().motor_displacements, vec![(0, 0, -i16::MAX)]);
    }

    #[test]
    fn safe_tip_is_switched_off_for_the_run_and_put_back_after() {
        let mock = MockController::builder().build();
        let obs = mock.observations();
        {
            let mut obs = obs.lock();
            obs.safe_tip_enabled = true;
            obs.safe_tip_config = (true, false, 5e-9);
        }
        let (bus, events) = recording_bus();

        let mut mock = GuardedController::new(Box::new(mock));
        run_routine(
            &mut mock,
            &bus,
            &ShutdownFlag::new(),
            &mut Idle {
                setup: RunSetup {
                    z_home: Some(ZHome {
                        mode: ZHomeMode::Relative,
                        position_m: 50e-9,
                    }),
                    safe_tip: Some(SafeTipSetup {
                        threshold_a: 1e-9,
                        disable: true,
                    }),
                },
                exit: ExitPolicy::Withdraw { retract_steps: 2 },
            },
        )
        .unwrap();

        let obs = obs.lock();
        assert!(obs.safe_tip_enabled, "restored to on");
        assert_eq!(obs.safe_tip_config, (true, false, 5e-9), "restored");
        // Off during the run: the disable comes after the snapshot and
        // before the restore.
        let off = obs.first_index("safe_tip_set_enabled").unwrap();
        let on = obs.last_index("safe_tip_set_enabled").unwrap();
        let withdraw = obs.last_index("withdraw").unwrap();
        assert!(off < withdraw && withdraw < on, "calls: {:?}", obs.calls);
        assert_eq!(obs.motor_displacements.last(), Some(&(0, 0, -2)));

        let events = events.lock().unwrap();
        let home = started_params(&events, "set_z_home").expect("z home is logged");
        assert_eq!(home["mode"], "Relative");
        assert!(started_params(&events, "safe_tip_configure").is_some());
        assert!(started_params(&events, "safe_tip_restore").is_some());
    }

    #[test]
    fn a_failing_setup_restores_safe_tip_and_never_runs_the_routine() {
        let mock = MockController::builder()
            .fail_on_call(
                "safe_tip_set_enabled",
                1,
                crate::mock_controller::FaultKind::Io,
            )
            .build();
        let obs = mock.observations();
        obs.lock().safe_tip_enabled = true;
        let (bus, _) = recording_bus();

        struct WithSafeTip;
        impl Routine for WithSafeTip {
            fn name(&self) -> &str {
                "with_safe_tip"
            }
            fn run(&mut self, rt: &mut Rt) -> Result<Outcome, SpmError> {
                rt.bias()?.set(-1.0)?;
                Ok(Outcome::Completed)
            }
            fn run_setup(&self) -> RunSetup {
                RunSetup {
                    z_home: None,
                    safe_tip: Some(SafeTipSetup {
                        threshold_a: 1e-9,
                        disable: true,
                    }),
                }
            }
        }

        let mut mock = GuardedController::new(Box::new(mock));
        let result = run_routine(&mut mock, &bus, &ShutdownFlag::new(), &mut WithSafeTip);

        assert!(result.unwrap_err().is_connection_error());
        let obs = obs.lock();
        assert_eq!(obs.bias, 0.0, "the routine body never ran");
        assert!(obs.torn_down);
        assert!(obs.safe_tip_enabled, "restored after the failed disable");
        assert_eq!(
            obs.count("safe_tip_set_enabled"),
            2,
            "the failed disable, then the restore: {:?}",
            obs.calls
        );
    }
}
