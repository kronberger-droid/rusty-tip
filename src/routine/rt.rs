use std::panic::{self, AssertUnwindSafe};
use std::time::{Duration, Instant};

use crate::action::{Action, ActionContext, ActionOutput, run_action};
use crate::event::{Event, EventBus, EventEmitter};
use crate::guarded::GuardedController;
use crate::shutdown::ShutdownFlag;
use crate::spm_controller::{Capability, SpmController};
use crate::spm_error::SpmError;

use super::events::CleanupFailedEvent;
use super::subsystems::{Bias, Drift, Motor, MultiPass, Presets, Scan, Signals, Tip, ZCtrl};
use super::{Outcome, panic_message};

/// `Unsupported` unless the controller has `cap`.
pub(crate) fn require(controller: &dyn SpmController, cap: Capability) -> Result<(), SpmError> {
    if controller.capabilities().contains(&cap) {
        Ok(())
    } else {
        Err(SpmError::Unsupported(format!(
            "controller does not support the {cap:?} subsystem"
        )))
    }
}

/// Waits between the attempts to reconnect for a cleanup, the same three a
/// stable read backs off by.
const RECONNECT_WAITS: [Duration; 3] = [
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
];

/// The routine runtime: what a [`super::Routine`] runs against.
///
/// Hands out capability-checked subsystem handles and provides the
/// cross-cutting pieces (interruptible waits, cycle budgets, guaranteed
/// cleanup, event emission). Subsystem handles are cheap and short-lived by
/// design: fetch one per statement (`rt.bias()?.set(v)?`) rather than
/// binding it across other `rt` calls, so borrows never overlap.
pub struct Rt<'a> {
    controller: &'a mut GuardedController,
    events: &'a EventBus,
    shutdown: &'a ShutdownFlag,
}

impl<'a> Rt<'a> {
    pub fn new(
        controller: &'a mut GuardedController,
        events: &'a EventBus,
        shutdown: &'a ShutdownFlag,
    ) -> Self {
        Self {
            controller,
            events,
            shutdown,
        }
    }

    // -- Subsystems --

    /// Bias voltage control. Errors if the controller lacks [`Capability::Bias`].
    pub fn bias(&mut self) -> Result<Bias<'_, 'a>, SpmError> {
        self.require(Capability::Bias)?;
        Ok(Bias { rt: self })
    }

    /// Z-controller operations. Errors if the controller lacks [`Capability::ZController`].
    pub fn z(&mut self) -> Result<ZCtrl<'_, 'a>, SpmError> {
        self.require(Capability::ZController)?;
        Ok(ZCtrl { rt: self })
    }

    /// Signal reading. Errors if the controller lacks [`Capability::Signals`].
    pub fn signals(&mut self) -> Result<Signals<'_, 'a>, SpmError> {
        self.require(Capability::Signals)?;
        Ok(Signals { rt: self })
    }

    /// Coarse motor positioning. Errors if the controller lacks [`Capability::Motor`].
    pub fn motor(&mut self) -> Result<Motor<'_, 'a>, SpmError> {
        self.require(Capability::Motor)?;
        Ok(Motor { rt: self })
    }

    /// Scan control. Errors if the controller lacks [`Capability::Scanning`].
    pub fn scan(&mut self) -> Result<Scan<'_, 'a>, SpmError> {
        self.require(Capability::Scanning)?;
        Ok(Scan { rt: self })
    }

    /// Moving the tip over the surface and shaping it. Requires
    /// [`Capability::PiezoPosition`] and [`Capability::TipShaper`].
    pub fn tip(&mut self) -> Result<Tip<'_, 'a>, SpmError> {
        self.require(Capability::PiezoPosition)?;
        self.require(Capability::TipShaper)?;
        Ok(Tip { rt: self })
    }

    /// Piezo drift compensation. Requires [`Capability::DriftCompensation`].
    pub fn drift(&mut self) -> Result<Drift<'_, 'a>, SpmError> {
        self.require(Capability::DriftCompensation)?;
        Ok(Drift { rt: self })
    }

    /// Multi-pass scanning. Requires [`Capability::MultiPass`].
    pub fn multi_pass(&mut self) -> Result<MultiPass<'_, 'a>, SpmError> {
        self.require(Capability::MultiPass)?;
        Ok(MultiPass { rt: self })
    }

    /// Settings and layout files. Requires [`Capability::Presets`].
    pub fn presets(&mut self) -> Result<Presets<'_, 'a>, SpmError> {
        self.require(Capability::Presets)?;
        Ok(Presets { rt: self })
    }

    /// Escape hatch: the controller itself, for operations the subsystem
    /// handles don't cover, and for what is known about the tip. Calls made
    /// through this bypass event logging, not the rules.
    pub fn controller(&mut self) -> &mut GuardedController {
        self.controller
    }

    /// The bare controller and the event bus together, for a library call
    /// that writes the controller and reports what it did itself, such as
    /// applying a controller preset.
    pub fn controller_with_events(&mut self) -> (&mut dyn SpmController, &EventBus) {
        (self.controller, self.events)
    }

    // -- Cross-cutting --

    /// Wait for `ms` milliseconds, waking early on a shutdown request
    /// (which surfaces as `Err(SpmError::ShutdownRequested)`).
    pub fn settle(&self, ms: u64) -> Result<(), SpmError> {
        self.shutdown.settle(ms)
    }

    /// Bail out with `Err(SpmError::ShutdownRequested)` if a stop was requested.
    pub fn check_shutdown(&self) -> Result<(), SpmError> {
        self.shutdown.check()
    }

    /// The shutdown flag itself, e.g. for handing to a spawned thread.
    pub fn shutdown(&self) -> &ShutdownFlag {
        self.shutdown
    }

    /// Emit an event to all observers (GUI, JSONL log, console).
    pub fn emit(&self, event: Event) {
        self.events.emit(event);
    }

    /// Start a budgeted main loop. `None` means unlimited.
    ///
    /// The returned [`Cycles`] is independent of `rt` (it snapshots the
    /// shutdown flag), so the loop body can use `rt` freely:
    ///
    /// ```ignore
    /// let mut cycles = rt.cycles(cfg.max_cycles, cfg.max_duration);
    /// while let Some(cycle) = cycles.next() {
    ///     // ... may `return Ok(Outcome::Completed)` early ...
    /// }
    /// Ok(cycles.outcome())
    /// ```
    pub fn cycles(&self, max_cycles: Option<usize>, max_duration: Option<Duration>) -> Cycles {
        Cycles {
            shutdown: self.shutdown.clone(),
            started: Instant::now(),
            max_cycles,
            max_duration,
            completed: 0,
            ending: None,
        }
    }

    /// Run `body`, then always run `cleanup`, whichever way `body` ended.
    ///
    /// Use this wherever hardware must be restored (stop a scan, restore a
    /// speed, withdraw) even if the work in between fails. Error precedence:
    /// the body's error wins and a subsequent cleanup failure is logged and
    /// emitted as a `cleanup_failed` event (so a swallowed failure still
    /// reaches the event log); if the body succeeded, a cleanup failure is
    /// propagated. Cleanup that should be best-effort only (log, don't fail
    /// the run) handles its own errors and returns `Ok(())`.
    ///
    /// A panic in `body` is raised again after `cleanup`. A connection that
    /// `body` lost is opened again before it, since every command of the
    /// cleanup would be refused otherwise.
    pub fn guarded<T>(
        &mut self,
        body: impl FnOnce(&mut Rt<'a>) -> Result<T, SpmError>,
        cleanup: impl FnOnce(&mut Rt<'a>) -> Result<(), SpmError>,
    ) -> Result<T, SpmError> {
        // Nothing looks at what a panic left half done but the cleanup,
        // which puts the hardware back.
        let caught = panic::catch_unwind(AssertUnwindSafe(|| body(self)));
        self.reconnect_if_lost();
        let cleaned = cleanup(self);
        let body_error = match &caught {
            Ok(Ok(_)) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(payload) => Some(panic_message(&**payload)),
        };
        if let (Some(body_error), Err(cleanup_err)) = (body_error, &cleaned) {
            log::error!("Cleanup after a failure also failed: {cleanup_err}");
            self.events.emit(Event::typed(&CleanupFailedEvent {
                body_error,
                cleanup_error: cleanup_err.to_string(),
            }));
        }
        let value = caught.unwrap_or_else(|payload| panic::resume_unwind(payload))?;
        cleaned.map(|()| value)
    }

    /// Reconnect if the connection is lost, for a cleanup. An I/O error
    /// leaves the client refusing every command. A failed attempt is tried
    /// again after each of [`RECONNECT_WAITS`].
    pub(super) fn reconnect_if_lost(&mut self) {
        if self.controller.is_connected() {
            return;
        }
        let mut waits = RECONNECT_WAITS.into_iter();
        loop {
            match self.controller.reconnect() {
                Ok(()) => {
                    log::warn!("Reconnected for cleanup after a lost connection");
                    return;
                }
                Err(e) => log::warn!("Cleanup reconnect failed: {e}"),
            }
            let Some(wait) = waits.next() else {
                log::error!(
                    "No connection for the cleanup: the tip may still be engaged, and \
                     safe-tip off. Withdraw it by hand"
                );
                return;
            };
            // Not `settle`: a stop request must not cut the cleanup short.
            std::thread::sleep(wait);
        }
    }

    // -- Internal --

    fn require(&self, cap: Capability) -> Result<(), SpmError> {
        require(self.controller, cap)
    }

    /// Emit the same started/completed/failed triple as [`exec`] around a
    /// direct controller call, for mutations that have no [`Action`] behind
    /// them.
    ///
    /// Handle methods that *change* instrument state go through this or
    /// [`exec`], so every state change is in the event log; handle methods
    /// that only observe (`scan().status()` in a poll loop) call the
    /// controller directly and stay silent. Reads whose value is scientific
    /// data (`signals().read()`) are measurements, not observations, and go
    /// through [`exec`].
    ///
    /// [`exec`]: Self::exec
    pub(crate) fn logged<T>(
        &mut self,
        name: &str,
        params: serde_json::Value,
        op: impl FnOnce(&mut dyn SpmController) -> Result<T, SpmError>,
    ) -> Result<T, SpmError> {
        let start = Instant::now();
        self.events.emit(Event::action_started(name, params, 0));
        match op(&mut *self.controller) {
            Ok(value) => {
                self.events.emit(Event::action_completed(
                    name,
                    &ActionOutput::Unit,
                    0,
                    start.elapsed(),
                ));
                Ok(value)
            }
            Err(e) => {
                self.events.emit(Event::action_failed(
                    name,
                    &e.to_string(),
                    0,
                    start.elapsed(),
                ));
                Err(e)
            }
        }
    }

    /// Execute an action at depth 0 with capability checking and
    /// start/complete/fail events. All subsystem handle methods funnel
    /// through here; actions that run other actions go through
    /// [`ActionContext::run`], which is the same executor one level deeper.
    pub(crate) fn exec<A: Action + serde::Serialize>(
        &mut self,
        action: &A,
    ) -> Result<ActionOutput, SpmError> {
        let mut ctx = ActionContext {
            controller: self.controller,
            events: self.events,
            shutdown: self.shutdown,
            depth: 0,
        };
        run_action(&mut ctx, action)
    }
}

/// Budget-aware driver for a routine's main loop, created by [`Rt::cycles`].
///
/// `next()` returns the 1-based cycle number until a stop condition is hit
/// (shutdown request, time budget, cycle budget), after which [`outcome`]
/// says which one it was.
///
/// [`outcome`]: Cycles::outcome
pub struct Cycles {
    shutdown: ShutdownFlag,
    started: Instant,
    max_cycles: Option<usize>,
    max_duration: Option<Duration>,
    completed: usize,
    ending: Option<Outcome>,
}

impl Cycles {
    /// The next cycle number, or `None` once a stop condition is reached.
    #[allow(clippy::should_implement_trait)] // deliberate: not an Iterator, so
    // `for` can't consume it and `outcome()` stays reachable after the loop
    pub fn next(&mut self) -> Option<usize> {
        if self.ending.is_some() {
            return None;
        }
        if let Err(stop) = self.shutdown.check() {
            self.ending = Outcome::of_stop(&stop);
            return None;
        }
        if let Some(max) = self.max_duration
            && self.started.elapsed() > max
        {
            self.ending = Some(Outcome::TimedOut(max));
            return None;
        }
        if let Some(max) = self.max_cycles
            && self.completed >= max
        {
            self.ending = Some(Outcome::CycleLimit(max));
            return None;
        }
        self.completed += 1;
        Some(self.completed)
    }

    /// Change the budgets of a running loop. The clock and the count carry
    /// on, so a limit already passed ends the loop at the next `next()`.
    pub fn set_limits(&mut self, max_cycles: Option<usize>, max_duration: Option<Duration>) {
        self.max_cycles = max_cycles;
        self.max_duration = max_duration;
    }

    /// Time since the loop started.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Why the loop stopped. Call after `next()` has returned `None`.
    ///
    /// # Panics
    ///
    /// Panics if the loop has not ended yet (i.e. `next()` never returned
    /// `None`), since there is no outcome to report at that point.
    pub fn outcome(&self) -> Outcome {
        self.ending
            .expect("Cycles::outcome() called before next() returned None")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_counts_up_to_the_limit() {
        let shutdown = ShutdownFlag::new();
        let mut cycles = Cycles {
            shutdown,
            started: Instant::now(),
            max_cycles: Some(3),
            max_duration: None,
            completed: 0,
            ending: None,
        };
        let mut seen = Vec::new();
        while let Some(c) = cycles.next() {
            seen.push(c);
        }
        assert_eq!(seen, vec![1, 2, 3]);
        assert_eq!(cycles.outcome(), Outcome::CycleLimit(3));
    }

    #[test]
    fn cycles_stops_on_shutdown() {
        let shutdown = ShutdownFlag::new();
        let mut cycles = Cycles {
            shutdown: shutdown.clone(),
            started: Instant::now(),
            max_cycles: None,
            max_duration: None,
            completed: 0,
            ending: None,
        };
        assert_eq!(cycles.next(), Some(1));
        shutdown.request();
        assert_eq!(cycles.next(), None);
        assert_eq!(cycles.outcome(), Outcome::StoppedByUser);
    }

    #[test]
    fn cycles_times_out() {
        let shutdown = ShutdownFlag::new();
        let mut cycles = Cycles {
            shutdown,
            started: Instant::now() - Duration::from_secs(10),
            max_cycles: None,
            max_duration: Some(Duration::from_secs(1)),
            completed: 0,
            ending: None,
        };
        assert_eq!(cycles.next(), None);
        assert_eq!(cycles.outcome(), Outcome::TimedOut(Duration::from_secs(1)));
    }

    #[test]
    fn a_lowered_limit_ends_the_loop_at_the_next_cycle() {
        let shutdown = ShutdownFlag::new();
        let mut cycles = Cycles {
            shutdown,
            started: Instant::now(),
            max_cycles: Some(10),
            max_duration: None,
            completed: 0,
            ending: None,
        };
        assert_eq!(cycles.next(), Some(1));
        assert_eq!(cycles.next(), Some(2));
        cycles.set_limits(Some(1), None);
        assert_eq!(cycles.next(), None);
        assert_eq!(cycles.outcome(), Outcome::CycleLimit(1));
    }

    #[test]
    #[should_panic(expected = "before next() returned None")]
    fn outcome_before_the_loop_ends_panics() {
        let shutdown = ShutdownFlag::new();
        let cycles = Cycles {
            shutdown,
            started: Instant::now(),
            max_cycles: Some(3),
            max_duration: None,
            completed: 0,
            ending: None,
        };
        let _ = cycles.outcome();
    }
}
