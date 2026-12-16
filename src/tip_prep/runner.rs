use std::borrow::Cow;
use std::time::Duration;

use crate::action::scan::ScanDirectionParam;
use crate::action::signals::StableRead;
use crate::action::z_controller::ZHome as GoZHome;
use crate::config::{AppConfig, TipPrepConfig};
use crate::controller_types::{BiasSweepPolarity, PolaritySign};
use crate::controllers::{ApplyPreset, ControllerId, PresetStore, TomlPresetStore};
use crate::event::{Event, EventBus};
use crate::machine_state::railed;
use crate::routine::{
    Cycles, ExitPolicy, LandingGate, RepositionSpec, Routine, Rt, RunSetup, SafeTipSetup,
    StableReadSpec, ZHome, run_routine,
};
use crate::shutdown::ShutdownFlag;
use crate::signal_registry::{SignalIndex, SignalRegistry};
use crate::spm_controller::{Capability, SpmController, ZHomeMode};
use crate::spm_error::SpmError;

use nanonis_rs::scan::ScanPropsBuilder;

use super::PulseState;
use super::events::{ConfigReloadedEvent, ContactEvent, CycleEvent, MaxPulseEvent, PhaseEvent};
use super::reload::{ConfigReload, differs, keep_frozen};

pub use crate::routine::Outcome;

// ============================================================================
// Public types
// ============================================================================

/// Everything a tip-preparation run needs besides the controller.
pub struct TipPrepParams<'a> {
    /// Event sink for observers (console, file log, GUI).
    pub events: &'a EventBus,
    /// Cooperative cancellation flag (Ctrl+C, GUI stop button).
    pub shutdown: &'a ShutdownFlag,
    pub config: &'a AppConfig,
    /// The frequency-shift signal driving sharpness decisions.
    pub freq_shift: SignalIndex,
    /// The Z loop's input, the current, which a landing is judged on.
    pub current: SignalIndex,
}

/// The two signals tip prep reads, found by the names the registry gives
/// them: the frequency shift it judges the tip on, and the current its
/// landings wait on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TipPrepSignals {
    pub freq_shift: SignalIndex,
    pub current: SignalIndex,
}

impl TipPrepSignals {
    pub fn resolve(registry: &SignalRegistry) -> Result<Self, SpmError> {
        let find = |name: &str| {
            registry
                .get_by_name(name)
                .map(|s| s.signal_index())
                .ok_or_else(|| SpmError::Workflow(format!("the controller has no {name} signal")))
        };
        Ok(Self {
            freq_shift: find("freq shift")?,
            current: find("current")?,
        })
    }
}

/// Run the full tip preparation algorithm on a controller of its own.
///
/// Convenience wrapper that builds a [`TipPrep`] routine and hands it to
/// [`run_routine`], which owns the run (prepare, Z home and safe-tip,
/// withdraw and retract on exit, teardown). The controller is consumed:
/// dropping it at the end is what stops the data stream. To run tip prep as
/// one of several routines on a persistent connection, build the
/// [`TipPrep`] yourself and call [`run_routine`] with a borrowed controller.
///
/// A shutdown request (Ctrl+C, GUI stop) is an expected way for a run to
/// end, so it surfaces as `Ok(Outcome::StoppedByUser)`, never as an error.
pub fn run_tip_prep(
    mut controller: Box<dyn SpmController>,
    params: TipPrepParams<'_>,
) -> Result<Outcome, SpmError> {
    let TipPrepParams {
        events,
        shutdown,
        config,
        freq_shift,
        current,
    } = params;
    let mut routine = TipPrep::new(config, freq_shift, current);
    run_routine(&mut *controller, events, shutdown, &mut routine)
}

// ============================================================================
// The routine
// ============================================================================

/// The tip-preparation routine: pulse, reposition, measure the frequency
/// shift, repeat until the tip is sharp and provably stable.
///
/// The reference implementation of [`Routine`]; see
/// `docs/tip-prep/algorithm.md` for the cycle-by-cycle description.
pub struct TipPrep<'a> {
    /// Borrowed from the caller until a reload hands the run its own.
    config: Cow<'a, AppConfig>,
    freq_shift: SignalIndex,
    pulse: PulseState,
    bounds: (f64, f64),
    read_spec: StableReadSpec,
    /// What "landed" means for every approach of the run.
    landing: LandingGate,
    /// Largest shift the PLL can follow, read at the start of the run.
    /// `None` leaves only the frozen reading to tell contact by.
    pll_limit_hz: Option<f64>,
    /// Where a new config for the running loop arrives, if anyone can send
    /// one.
    reload: Option<ConfigReload>,
}

/// How a stability check ended. The two that carry on pulsing carry the
/// reading at the site the tip now sits over, since the check moved it and
/// the next pulse fires there.
enum StabilityOutcome {
    Stable,
    NotSharp(Reading),
    Unstable(Reading),
}

/// What tip prep learned at the site the tip is on.
#[derive(Debug, Clone, Copy)]
enum Reading {
    /// A frequency shift to decide by, in Hz.
    Shift(f64),
    /// The tip is in contact, and was at the sites before this one. What the
    /// frequency shift said, in Hz, is for the log: no pulse may be chosen
    /// from it, and none fired until the tip has backed off.
    Contact(f64),
}

/// Z home for every calibrated approach: back off 50 nm from wherever the
/// tip is. Absolute mode would make it "go to Z = +50 nm", surface or not.
const APPROACH_HOME: ZHome = ZHome {
    mode: ZHomeMode::Relative,
    position_m: 50e-9,
};

/// What the PLL gets to follow the tip off the surface, as the calibrated
/// approach gives it.
const HOME_SETTLE_MS: u64 = 500;

/// The PLL's two loops, in the order they are switched on.
const PLL_LOOPS: [ControllerId; 2] = [
    ControllerId::PllAmplitude { modulator: 1 },
    ControllerId::PllPhase { modulator: 1 },
];

struct SweepPlan {
    starting_bias: f64,
    bias_range: (f64, f64),
    index: usize,
    total: usize,
}

impl<'a> TipPrep<'a> {
    /// `current` is the Z loop's input, which every landing of the run is
    /// judged on against `tip_prep.initial_z_setpoint_a`.
    pub fn new(config: &'a AppConfig, freq_shift: SignalIndex, current: SignalIndex) -> Self {
        let (bounds, read_spec, landing) = gates(config, current);
        Self {
            config: Cow::Borrowed(config),
            freq_shift,
            pulse: PulseState::new(&config.pulse_method),
            bounds,
            read_spec,
            landing,
            pll_limit_hz: None,
            reload: None,
        }
    }

    /// Take a new config from `reload` at the top of every cycle. See
    /// [`crate::tip_prep::reload`] for what changes and what the run keeps.
    pub fn with_reload(mut self, reload: ConfigReload) -> Self {
        self.reload = Some(reload);
        self
    }

    /// Switch to the config waiting in the mailbox, if there is one, between
    /// cycles, before the budgets are checked for the next. Writes nothing
    /// to the controller.
    fn take_reload(&mut self, rt: &mut Rt, after_cycle: usize, cycles: &mut Cycles) {
        let Some(incoming) = self.reload.as_ref().and_then(ConfigReload::take) else {
            return;
        };
        let (config, kept) = keep_frozen(&self.config, incoming);
        if !kept.is_empty() {
            log::warn!(
                "Config reload: kept the run's {} until the next run",
                kept.join(", ")
            );
        }
        if differs(&self.config.pulse_method, &config.pulse_method) {
            // A new method starts from its own first voltage; the count
            // carries on, since the random polarity switch counts pulses.
            let count = self.pulse.pulse_count;
            self.pulse = PulseState::new(&config.pulse_method);
            self.pulse.pulse_count = count;
        }
        (self.bounds, self.read_spec, self.landing) = gates(&config, self.landing.index);
        cycles.set_limits(
            config.tip_prep.max_cycles,
            config.tip_prep.max_duration_secs.map(Duration::from_secs),
        );
        log::info!("Config reloaded after cycle {after_cycle}");
        rt.emit(Event::typed(&ConfigReloadedEvent {
            after_cycle,
            config: serde_json::to_value(&config).unwrap_or(serde_json::Value::Null),
            kept,
        }));
        self.config = Cow::Owned(config);
    }

    fn is_sharp(&self, freq_shift: f64) -> bool {
        freq_shift >= self.bounds.0 && freq_shift <= self.bounds.1
    }

    /// A reading to decide by, from the first site that gives one.
    ///
    /// - **Contact** (see [`in_contact`](Self::in_contact)) never gets a
    ///   pulse here, which would short the bias through the tip. The tip
    ///   moves to a fresh site, and after `contact_guard.max_contacts` in a
    ///   row the caller gets [`Reading::Contact`], to back off with
    ///   [`recover`](Self::recover) in a cycle of its own: a loop in here
    ///   would be out of reach of the run's budget.
    /// - **A noisy reading** is not one: its mean is whatever the noise made
    ///   it, and a pulse chosen from it is chosen at random. The tip moves
    ///   on too. After `signal_stability.max_unstable_sites` such sites the
    ///   tip is taken for a bad one, and the hardest pulse is what tip prep
    ///   has for that. It fires once, and only a second round of noisy sites
    ///   stops the run, since by then the PLL or the Z loop is the more
    ///   likely culprit.
    ///
    /// With the contact guard off, a frozen reading counts as a noisy one,
    /// except that it stops the run in place of the pulse.
    fn read_stable(&mut self, rt: &mut Rt) -> Result<Reading, SpmError> {
        let sites = self.config.tip_prep.signal_stability.max_unstable_sites;
        let guard = &self.config.tip_prep.contact_guard;
        let (guarded, max_contacts) = (guard.enabled, guard.max_contacts);
        let mut contacts = 0;
        let mut site = 1;
        let mut frozen = false;
        let mut shaken = false;
        loop {
            let read = rt
                .signals()?
                .read_stable(self.freq_shift, &self.read_spec)?;

            // Before the gates: a rail that jitters a little passes them.
            if guarded && self.in_contact(&read) {
                contacts += 1;
                log::warn!(
                    "Tip in contact at {contacts} site(s) in a row: frequency shift {:.3} Hz{}",
                    read.value,
                    if read.frozen { ", frozen" } else { "" }
                );
                rt.emit(Event::typed(&ContactEvent {
                    freq_shift: read.value,
                    limit_hz: self.pll_limit_hz,
                    frozen: read.frozen,
                    in_a_row: contacts,
                }));
                if contacts >= max_contacts {
                    return Ok(Reading::Contact(read.value));
                }
                rt.check_shutdown()?;
                self.reposition(rt)?;
                continue;
            }
            contacts = 0;

            if read.stable {
                return Ok(Reading::Shift(read.value));
            }
            frozen |= read.frozen;
            log::warn!(
                "Frequency shift {} at site {site}/{sites} after {} batches \
                 (mean {:.3} Hz, std_dev {:.3} Hz, drift {:.3} Hz/s); not deciding by it",
                if read.frozen { "frozen" } else { "unstable" },
                read.attempts,
                read.value,
                read.std_dev,
                read.drift_hz_s
            );
            rt.check_shutdown()?;
            if site < sites {
                site += 1;
                self.reposition(rt)?;
                continue;
            }
            if frozen {
                return Err(SpmError::Workflow(format!(
                    "the frequency shift read frozen at one of {sites} sites in a row, the \
                     signature of a PLL at its rail or out of lock, most likely the tip in \
                     contact; no pulse was fired. Check the PLL and the Z loop before running \
                     again"
                )));
            }
            if shaken {
                return Err(SpmError::Workflow(format!(
                    "the frequency shift read unstable at {sites} sites, then again at {sites} \
                     more after the hardest pulse; check the PLL (in lock) and the Z loop \
                     before running again"
                )));
            }
            shaken = true;
            site = 1;
            let pulse_voltage = self.fire_max_pulse(rt, "unstable readings")?;
            rt.emit(Event::typed(&MaxPulseEvent { pulse_voltage }));
            self.reposition(rt)?;
        }
    }

    /// Whether a frequency shift says the PLL has lost the resonance, with
    /// the tip on the surface most likely by touching it: the shift sits at
    /// the PLL's limit, or is one exact value over and over.
    fn in_contact(&self, read: &StableRead) -> bool {
        read.frozen || self.pll_limit_hz.is_some_and(|hz| railed(read.value, hz))
    }

    /// Read the PLL's limit, and say what contact will be judged by.
    fn read_pll_limit(&mut self, rt: &mut Rt) -> Result<(), SpmError> {
        self.pll_limit_hz = match rt.controller().pll_limit_hz() {
            Ok(hz) if hz.is_finite() && hz > 0.0 => {
                log::info!("PLL limit: ±{hz:.2} Hz; a shift within 2 % of it counts as contact");
                Some(hz)
            }
            Ok(hz) => {
                log::warn!("PLL limit reads {hz} Hz; only a frozen shift counts as contact");
                None
            }
            Err(e) if e.is_connection_error() => return Err(e),
            Err(e) => {
                log::warn!("PLL limit unknown ({e}); only a frozen shift counts as contact");
                None
            }
        };
        Ok(())
    }

    /// Get out of contact, and pulse if the tip is near enough to the
    /// surface for that to do anything. `Some` is the pulse fired. Leaves
    /// the tip off the surface, so the caller repositions next.
    ///
    /// Off the surface the shift has to come back, or it was not contact.
    /// What is tried for that, in order: back off by
    /// `contact_guard.back_off_nm`, wait, withdraw, switch the PLL's loops
    /// off and on.
    fn recover(&mut self, rt: &mut Rt) -> Result<Option<f64>, SpmError> {
        let guard = self.config.tip_prep.contact_guard.clone();
        // Home counts away from the surface. `AppConfig::validate` refuses
        // this too, but a config built in code may not have been through it.
        if guard.back_off_nm <= 0.0 || !guard.back_off_nm.is_finite() {
            return Err(SpmError::Workflow(format!(
                "cannot back off by {} nm",
                guard.back_off_nm
            )));
        }
        log::info!("Backing off {} nm from contact", guard.back_off_nm);
        rt.guarded(
            |rt| {
                set_z_home(rt, guard.back_off_nm * 1e-9)?;
                rt.exec(&GoZHome)?;
                rt.settle(HOME_SETTLE_MS)
            },
            |rt| set_z_home(rt, APPROACH_HOME.position_m),
        )?;
        let mut free = self.shift_is_back(rt)?;
        if !free {
            log::warn!(
                "No frequency shift {} nm off the surface either; giving the PLL {} ms",
                guard.back_off_nm,
                guard.relock_wait_ms
            );
            rt.settle(guard.relock_wait_ms)?;
            free = self.shift_is_back(rt)?;
        }
        if free {
            return self.fire_max_pulse(rt, "contact").map(Some);
        }

        log::warn!("Still none; withdrawing");
        rt.z()?.withdraw()?;
        rt.settle(guard.relock_wait_ms)?;
        if self.shift_is_back(rt)? {
            return Ok(None);
        }
        if rt
            .controller()
            .capabilities()
            .contains(&Capability::Controllers)
        {
            log::warn!("Still none; switching the PLL's loops off and on");
            restart_pll(rt)?;
            rt.settle(guard.relock_wait_ms)?;
            if self.shift_is_back(rt)? {
                return Ok(None);
            }
        }
        Err(SpmError::Workflow(
            "the frequency shift stays at the PLL's limit or frozen with the tip withdrawn, so \
             this is not contact but the PLL or the sensor; check them before running again"
                .into(),
        ))
    }

    /// Whether the PLL follows the tip again, read off the surface.
    fn shift_is_back(&self, rt: &mut Rt) -> Result<bool, SpmError> {
        rt.signals()?.clear_buffer();
        let read = rt
            .signals()?
            .read_stable(self.freq_shift, &self.read_spec)?;
        Ok(!self.in_contact(&read))
    }

    /// The method's hardest pulse, where the tip is now. Returns it as fired.
    fn fire_max_pulse(&mut self, rt: &mut Rt, reason: &str) -> Result<f64, SpmError> {
        let signed_max = self.pulse.fire_max_pulse_voltage(&self.config.pulse_method);
        log::info!(
            "Executing MAX pulse #{} after {reason}: {signed_max:.3}V",
            self.pulse.pulse_count,
        );
        rt.bias()?
            .pulse(signed_max, self.config.tip_prep.timing.pulse_width_ms)?;
        Ok(signed_max)
    }

    /// The cycle's pulse, at the voltage the reading before it chose.
    /// Returns it as fired.
    fn fire_pulse(&mut self, rt: &mut Rt) -> Result<f64, SpmError> {
        let voltage = self.pulse.signed_voltage();
        log::info!(
            "Executing pulse #{}: {:.3}V ({} method, {:?}{})",
            self.pulse.pulse_count,
            voltage,
            self.config.pulse_method.method_name(),
            self.pulse.base_polarity,
            if self.pulse.should_use_opposite_polarity() {
                " - SWITCHED"
            } else {
                ""
            }
        );
        rt.bias()?
            .pulse(voltage, self.config.tip_prep.timing.pulse_width_ms)?;
        Ok(voltage)
    }

    /// Choose the next pulse from the reading at its site. Contact is no
    /// reading to choose by, and leaves the voltage as it was.
    fn choose_voltage(&mut self, site: Reading) {
        if let Reading::Shift(fs) = site {
            self.pulse
                .update_voltage(&self.config.pulse_method, Some(fs));
        }
    }

    /// Write the configured Z-controller preset, if there is one, with
    /// the run's setpoint kept. Before the first approach, and after the
    /// setpoint is set, so the loop lands on the gains it will run on.
    /// A preset tuned elsewhere than this run's bias and setpoint gets a
    /// warning when its gains depend on that, and none when they do not.
    fn apply_z_preset(&self, rt: &mut Rt) -> Result<(), SpmError> {
        let tp = &self.config.tip_prep;
        let Some(name) = tp.z_controller_preset.as_deref() else {
            return Ok(());
        };
        let path = &self.config.controllers.presets_file;
        let store = TomlPresetStore::new(path);
        let preset = store
            .get(name)
            .map_err(SpmError::Workflow)?
            .ok_or_else(|| {
                SpmError::Workflow(format!("no controller preset called {name:?} in {path}"))
            })?;
        if preset.id != ControllerId::Z {
            return Err(SpmError::Workflow(format!(
                "preset {name:?} is for the {}, not the Z-controller",
                preset.id
            )));
        }
        let (controller, events) = rt.controller_with_events();
        if preset.depends_on_operating_point() {
            let differs = |tuned: Option<f64>, run: Option<f64>| match (tuned, run) {
                (Some(t), Some(r)) => (t - r).abs() > 0.1 * t.abs().max(r.abs()),
                _ => false,
            };
            // The run sets no amplitude, so the one to compare is the
            // amplitude loop's, as the pane records it when saving.
            let amplitude_m = controller
                .read_controller(ControllerId::PllAmplitude { modulator: 1 })
                .ok()
                .and_then(|r| r.params.setpoint());
            if differs(preset.tuned_at.setpoint, Some(tp.initial_z_setpoint_a))
                || differs(preset.tuned_at.bias_v, Some(tp.initial_bias_v))
                || differs(preset.tuned_at.amplitude_m, amplitude_m)
            {
                log::warn!(
                    "preset {name:?} was tuned at setpoint {:?}, bias {:?} V, amplitude {:?} m; \
                     this run uses {:.3e}, {:.3} V and {:?} m, and this loop's gains depend \
                     on that",
                    preset.tuned_at.setpoint,
                    preset.tuned_at.bias_v,
                    preset.tuned_at.amplitude_m,
                    tp.initial_z_setpoint_a,
                    tp.initial_bias_v,
                    amplitude_m
                );
            }
        }
        log::info!("Applying Z-controller preset {name:?} from {path}");
        ApplyPreset::apply(&preset, controller, events)?;
        Ok(())
    }

    /// Move to a fresh surface spot: withdraw, step the motors, re-approach.
    ///
    /// The landing gate stands where 0.2.3 had fixed settles; what is left
    /// of them, `post_reposition_settle_ms`, is an extra wait after the
    /// gate and none by default.
    fn reposition(&self, rt: &mut Rt) -> Result<(), SpmError> {
        let t = &self.config.tip_prep.timing;
        rt.motor()?.reposition(&RepositionSpec {
            x_steps: t.reposition_steps[0],
            y_steps: t.reposition_steps[1],
            post_approach_settle_ms: t.post_reposition_settle_ms,
            approach_timeout_ms: t.reposition_approach_timeout_ms,
            landing: Some(self.landing.clone()),
            ..Default::default()
        })
    }

    /// `None` once the tip is confirmed stable, otherwise the reading the
    /// next pulse is to be chosen from.
    fn handle_stability(&mut self, rt: &mut Rt) -> Result<Option<Reading>, SpmError> {
        let reading = match self.check_stability(rt)? {
            StabilityOutcome::Stable => {
                log::info!("Tip confirmed stable!");
                return Ok(None);
            }
            StabilityOutcome::NotSharp(reading) => {
                log::info!("Tip not confirmed sharp - continuing");
                reading
            }
            StabilityOutcome::Unstable(reading) => {
                log::info!("Stability check failed - reset to blunt, continuing");
                self.pulse.reset(&self.config.pulse_method);
                reading
            }
        };
        // Back to pulsing, or whoever shows the phase keeps showing the
        // check's last step for the rest of the run.
        rt.emit(Event::typed(&PhaseEvent::Pulsing));
        Ok(Some(reading))
    }

    // ------------------------------------------------------------------
    // Confirm sharpness
    // ------------------------------------------------------------------

    /// Whether every read held sharp, and the last reading taken, which is
    /// the one at the site the tip now sits over.
    fn confirm_sharp(&mut self, rt: &mut Rt) -> Result<(bool, Reading), SpmError> {
        const CONFIRMATION_READS: usize = 3;
        let mut last = Reading::Shift(f64::NAN);

        for i in 0..CONFIRMATION_READS {
            rt.check_shutdown()?;
            self.reposition(rt)?;
            rt.check_shutdown()?;

            last = self.read_stable(rt)?;
            let Reading::Shift(fs) = last else {
                return Ok((false, last));
            };
            let in_bounds = self.is_sharp(fs);
            log::info!(
                "Confirmation {}/{}: freq_shift={:.3} Hz, in_bounds={}",
                i + 1,
                CONFIRMATION_READS,
                fs,
                in_bounds
            );
            if !in_bounds {
                return Ok((false, last));
            }
        }

        Ok((true, last))
    }

    // ------------------------------------------------------------------
    // Stability check
    // ------------------------------------------------------------------

    fn check_stability(&mut self, rt: &mut Rt) -> Result<StabilityOutcome, SpmError> {
        rt.emit(Event::typed(&PhaseEvent::Confirming));

        // Step 1: Confirm sharpness with repositioning (3 reads)
        let baseline = match self.confirm_sharp(rt)? {
            (true, Reading::Shift(baseline)) => baseline,
            (_, reading) => {
                log::info!("Tip not confirmed sharp during pre-check");
                return Ok(StabilityOutcome::NotSharp(reading));
            }
        };

        let stability = &self.config.tip_prep.stability;
        if !stability.check_stability {
            log::info!("Stability checking disabled - accepting sharp tip");
            return Ok(StabilityOutcome::Stable);
        }

        log::info!("Baseline freq_shift: {:.3} Hz", baseline);

        // Step 2: Save and set scan speed
        let original_speed = if stability.scan_speed_m_s.is_some() {
            match rt.scan()?.speed_get() {
                Ok(speed) => Some(speed),
                Err(e) => {
                    log::warn!("Could not read scan speed: {}", e);
                    None
                }
            }
        } else {
            None
        };

        if let Some(target_speed) = stability.scan_speed_m_s
            && let Some(ref orig) = original_speed
        {
            let mut new_config = *orig;
            // ScanConfig is the nanonis-rs wire format, which carries f32 speeds.
            new_config.forward_linear_speed_m_s = target_speed as f32;
            new_config.backward_linear_speed_m_s = target_speed as f32;
            new_config.keep_parameter_constant = 1;
            if let Err(e) = rt.scan()?.speed_set(new_config) {
                log::warn!("Failed to set scan speed: {}", e);
            } else {
                log::info!(
                    "Set scan speed to {:.2e} m/s for stability check",
                    target_speed
                );
            }
        }

        // Step 3: Run sweep plans, restoring the scan speed however they end
        let sweep_plans = build_sweep_plans(&self.config.tip_prep);

        rt.emit(Event::typed(&PhaseEvent::StabilityCheck {
            baseline_freq_shift: baseline,
        }));

        log::info!(
            "Starting stability check: {:?} polarity, {} sweep(s)",
            stability.polarity_mode,
            sweep_plans.len()
        );

        rt.guarded(
            |rt| {
                for plan in &sweep_plans {
                    rt.check_shutdown()?;
                    self.prepare_for_sweep(rt, plan)?;
                    self.execute_stability_sweep(rt, plan)?;
                }
                Ok(())
            },
            |rt| {
                if let Some(config) = original_speed
                    && let Err(e) = rt.scan().and_then(|mut s| s.speed_set(config))
                {
                    log::error!("Failed to restore scan speed: {}", e);
                }
                Ok(())
            },
        )?;

        // Step 4: Measure final freq_shift
        let threshold = stability.stable_tip_allowed_change;
        let final_fs = match self.measure_final_freq_shift(rt)? {
            Reading::Shift(fs) => fs,
            // Nothing to compare, and the max pulse below would fire in
            // contact. The next cycle backs off and pulses.
            contact @ Reading::Contact(_) => {
                log::warn!("Tip in contact after the sweeps - not stable");
                return Ok(StabilityOutcome::Unstable(contact));
            }
        };

        // Step 5: Compare
        let change = (final_fs - baseline).abs();
        let is_stable = change <= threshold;

        log::info!(
            "Stability: baseline={:.3} Hz, final={:.3} Hz, change={:.3} Hz, threshold={:.3} Hz, stable={}",
            baseline,
            final_fs,
            change,
            threshold,
            is_stable
        );

        if is_stable {
            rt.emit(Event::typed(&PhaseEvent::Stable {
                final_freq_shift: final_fs,
            }));
            Ok(StabilityOutcome::Stable)
        } else {
            rt.emit(Event::typed(&PhaseEvent::Unstable {
                final_freq_shift: final_fs,
                change,
                threshold,
            }));
            // The tip is engaged here: `measure_final_freq_shift` approached
            // it to take the reading being compared. That is the point. A
            // pulse is a field at the apex, and the apex is only in a field
            // when it is near the surface, so a max pulse fired withdrawn
            // reshapes nothing and the next cycle inherits the same unstable
            // apex. 0.2.3 fired engaged; an earlier v2 revision withdrew
            // first and turned this branch into a no-op.
            //
            // Fire max pulse and reset to blunt. `fire_max_pulse_voltage` bumps
            // pulse_count and may flip polarity, so capture the effective sign
            // from the returned voltage rather than re-reading base_polarity.
            let signed_max = self.pulse.fire_max_pulse_voltage(&self.config.pulse_method);
            let effective_polarity = if signed_max >= 0.0 {
                PolaritySign::Positive
            } else {
                PolaritySign::Negative
            };
            log::info!(
                "Executing MAX pulse #{} due to stability failure: {:.3}V ({:?}{})",
                self.pulse.pulse_count,
                signed_max,
                effective_polarity,
                if effective_polarity != self.pulse.base_polarity {
                    " - SWITCHED"
                } else {
                    ""
                },
            );
            rt.bias()?
                .pulse(signed_max, self.config.tip_prep.timing.pulse_width_ms)?;
            rt.emit(Event::typed(&MaxPulseEvent {
                pulse_voltage: signed_max,
            }));

            self.reposition(rt)?;
            Ok(StabilityOutcome::Unstable(self.read_stable(rt)?))
        }
    }

    // ------------------------------------------------------------------
    // Stability sweep
    // ------------------------------------------------------------------

    fn prepare_for_sweep(&self, rt: &mut Rt, plan: &SweepPlan) -> Result<(), SpmError> {
        let t = &self.config.tip_prep.timing;

        rt.z()?.withdraw()?;
        rt.motor()?
            .move_3d(t.reposition_steps[0], t.reposition_steps[1], -3)?;
        rt.settle(200)?;
        rt.bias()?.set(plan.starting_bias)?;
        rt.z()?
            .calibrated_approach_within(self.approach_timeout(), Some(self.landing.clone()))?;
        rt.settle(t.post_approach_settle_ms)?;

        Ok(())
    }

    /// Budget for an approach that starts from a full withdraw.
    fn approach_timeout(&self) -> Duration {
        Duration::from_millis(self.config.tip_prep.timing.approach_timeout_ms)
    }

    fn execute_stability_sweep(&self, rt: &mut Rt, plan: &SweepPlan) -> Result<(), SpmError> {
        log::info!(
            "Sweep {}/{}: bias {:.2}V -> {:.2}V",
            plan.index,
            plan.total,
            plan.bias_range.0,
            plan.bias_range.1
        );

        // Configure scan for stability check: continuous + bouncy
        let original_props = rt.scan()?.props_get()?;
        rt.scan()?.props_set(
            ScanPropsBuilder::new()
                .continuous_scan(true)
                .bouncy_scan(true),
        )?;

        rt.guarded(
            |rt| self.sweep_inner(rt, plan),
            // Always stop the scan, restore properties, withdraw and put the
            // bias back to the sweep's start, not the last stepped value near
            // 0 V: the tip is on the surface after the sweep whether it
            // completed or was interrupted, and none of this may shadow the
            // sweep's own error.
            |rt| {
                match rt.scan() {
                    Ok(mut scan) => {
                        if let Err(e) = scan.stop() {
                            log::error!("Failed to stop the scan after the sweep: {}", e);
                        }
                        if let Err(e) = scan.props_set(original_props.to_builder()) {
                            log::error!("Failed to restore scan properties: {}", e);
                        }
                    }
                    Err(e) => log::error!("Post-sweep scan cleanup skipped: {}", e),
                }
                if let Err(e) = rt.z().and_then(|mut z| z.withdraw()) {
                    log::error!("Post-sweep withdraw failed: {}", e);
                }
                if let Err(e) = rt.bias().and_then(|mut b| b.set(plan.starting_bias)) {
                    log::error!("Failed to restore the bias after the sweep: {}", e);
                }
                Ok(())
            },
        )?;

        rt.settle(200)?;

        Ok(())
    }

    fn sweep_inner(&self, rt: &mut Rt, plan: &SweepPlan) -> Result<(), SpmError> {
        let sc = &self.config.tip_prep.stability;

        rt.scan()?.start(ScanDirectionParam::Down)?;

        // Wait for the scan to actually start (max 5 seconds)
        let mut scan_started = false;
        for _ in 0..50 {
            rt.settle(100)?;
            if rt.scan()?.status()? {
                scan_started = true;
                break;
            }
        }

        if !scan_started {
            return Err(SpmError::Timeout(
                "scan failed to start within 5 seconds".into(),
            ));
        }

        // Step bias through range
        let bias_step_size = (plan.bias_range.1 - plan.bias_range.0) / sc.bias_steps as f64;
        let mut current_bias = plan.bias_range.0;

        for step in 0..sc.bias_steps {
            rt.check_shutdown()?;
            rt.bias()?.set(current_bias)?;

            log::debug!(
                "Step {}/{}: bias={:.3}V",
                step + 1,
                sc.bias_steps,
                current_bias
            );

            rt.settle(sc.step_period_ms)?;
            current_bias += bias_step_size;
        }

        log::info!("Bias sweep completed");
        Ok(())
    }

    fn measure_final_freq_shift(&mut self, rt: &mut Rt) -> Result<Reading, SpmError> {
        log::info!("Measuring final freq_shift after sweeps");

        rt.z()?.withdraw()?;
        rt.settle(200)?;
        rt.bias()?.set(self.config.tip_prep.initial_bias_v)?;
        rt.z()?
            .calibrated_approach_within(self.approach_timeout(), Some(self.landing.clone()))?;
        rt.settle(self.config.tip_prep.timing.post_approach_settle_ms)?;

        self.read_stable(rt)
    }
}

impl Routine for TipPrep<'_> {
    fn name(&self) -> &str {
        "tip_prep"
    }

    fn run_setup(&self) -> RunSetup {
        RunSetup {
            // Spelled out rather than defaulted, since backing off from
            // contact changes it and has to put the same one back.
            z_home: Some(APPROACH_HOME),
            // Off for the run, restored on exit. A pulse is a current spike
            // by design, and safe-tip would retract on every one.
            safe_tip: Some(SafeTipSetup {
                threshold_a: self.config.tip_prep.safe_tip_threshold,
                disable: true,
            }),
        }
    }

    fn exit_policy(&self) -> ExitPolicy {
        ExitPolicy::Withdraw {
            retract_steps: self.config.tip_prep.timing.exit_retract_steps,
        }
    }

    fn run(&mut self, rt: &mut Rt) -> Result<Outcome, SpmError> {
        // Read off `self.config` where used, never held: a reload replaces
        // it between cycles.

        // The stable read judges drift at the rate the controller measured
        // on its stream and falls back to the config value; say which.
        match rt.controller().stream_rate_hz() {
            Some(hz) => {
                let configured = self.read_spec.sample_rate_hz;
                if (hz - configured).abs() > 0.1 * configured {
                    log::warn!(
                        "data_acquisition.sample_rate says {configured:.0} Hz but the stream \
                         delivers {hz:.0} Hz; using the measured rate for the drift gate"
                    );
                }
            }
            None => log::warn!(
                "Stream rate unknown; drift gate uses data_acquisition.sample_rate = {:.0} Hz",
                self.read_spec.sample_rate_hz
            ),
        }

        log::info!("Initializing...");
        self.read_pll_limit(rt)?;
        rt.bias()?.set(self.config.tip_prep.initial_bias_v)?;
        rt.z()?
            .set_setpoint(self.config.tip_prep.initial_z_setpoint_a)?;
        self.apply_z_preset(rt)?;
        rt.z()?
            .calibrated_approach_within(self.approach_timeout(), Some(self.landing.clone()))?;

        // Clear the stream buffer to discard stale pre-approach data
        let timing = &self.config.tip_prep.timing;
        let waits = [timing.buffer_clear_wait_ms, timing.post_approach_settle_ms];
        rt.signals()?.clear_buffer();
        for ms in waits {
            rt.settle(ms)?;
        }

        // The budget clock starts here, before the initial measurement, so
        // an initial stability check already counts against max_duration.
        let mut cycles = rt.cycles(
            self.config.tip_prep.max_cycles,
            self.config
                .tip_prep
                .max_duration_secs
                .map(Duration::from_secs),
        );

        // Check if tip is already sharp after initial approach
        let mut site = self.read_stable(rt)?;
        let initial_sharp = matches!(site, Reading::Shift(fs) if self.is_sharp(fs));
        log::info!("Initial tip state: {site:?}, sharp={initial_sharp}");

        if initial_sharp {
            log::info!("Tip already sharp after approach - running stability check");
            match self.handle_stability(rt)? {
                None => return Ok(Outcome::Completed),
                Some(reading) => site = reading,
            }
        }
        // The first pulse fires at this site, so it is chosen from this
        // reading like every later one is from the reading before it.
        self.choose_voltage(site);
        if !initial_sharp {
            rt.emit(Event::typed(&PhaseEvent::Pulsing));
        }

        // Main loop: pulse -> settle -> reposition -> measure -> check sharp
        // Matches V1 ordering: minimize time at pulsed position to avoid
        // unintended tip changes from continued surface interaction.
        let mut last_cycle = 0;
        loop {
            // A config sent while running lands here, between cycles and
            // before the budgets are checked, so a lowered limit holds.
            self.take_reload(rt, last_cycle, &mut cycles);
            let Some(cycle) = cycles.next() else { break };
            last_cycle = cycle;
            let timing = self.config.tip_prep.timing.clone();

            if cycle % timing.status_interval == 0 {
                log::info!(
                    "Status: cycle={}, pulse_v={:.2}V, elapsed={:.1}s",
                    cycle,
                    self.pulse.current_voltage,
                    cycles.elapsed().as_secs_f64()
                );
            }

            let fired = match site {
                Reading::Shift(_) => Some(self.fire_pulse(rt)?),
                Reading::Contact(_) => self.recover(rt)?,
            };
            if fired.is_some() {
                rt.settle(timing.post_pulse_settle_ms)?;
            }

            // Reposition immediately: get away from pulse site
            self.reposition(rt)?;

            // Measure at new position (after reposition)
            site = self.read_stable(rt)?;
            let (Reading::Shift(freq_shift) | Reading::Contact(freq_shift)) = site;
            let is_sharp = matches!(site, Reading::Shift(fs) if self.is_sharp(fs));

            // Getting out of contact can take a cycle without a pulse, and
            // that is none to report.
            if let Some(pulse_voltage) = fired {
                rt.emit(Event::typed(&CycleEvent {
                    cycle,
                    elapsed_secs: cycles.elapsed().as_secs_f64(),
                    freq_shift,
                    // The voltage that was fired, sign included. The pulse
                    // state's `current_voltage` is a magnitude, and reporting
                    // it hid every polarity switch from the GUI.
                    pulse_voltage,
                    is_sharp,
                }));
            }

            if is_sharp {
                log::info!(
                    "Tip sharp at cycle {} (freq_shift={:.3} Hz)",
                    cycle,
                    freq_shift
                );
                match self.handle_stability(rt)? {
                    None => return Ok(Outcome::Completed),
                    // The check moved the tip, and the next pulse fires
                    // where it left it.
                    Some(reading) => site = reading,
                }
            }

            // Update voltage strategy for next cycle (uses post-reposition measurement)
            self.choose_voltage(site);
        }

        Ok(cycles.outcome())
    }
}

/// Set how far going home backs the tip off from where it is.
fn set_z_home(rt: &mut Rt, position_m: f64) -> Result<(), SpmError> {
    let mode = APPROACH_HOME.mode;
    rt.logged(
        "set_z_home",
        serde_json::json!({ "mode": format!("{mode:?}"), "position_m": position_m }),
        |c| c.set_z_home(mode, position_m),
    )
}

/// Switch the PLL's loops off and on, to have it look for the resonance
/// again. Only with the tip withdrawn. A loop found off is somebody's
/// doing, so it stays off and is the error.
fn restart_pll(rt: &mut Rt) -> Result<(), SpmError> {
    for id in PLL_LOOPS {
        if !rt.controller().read_controller(id)?.enabled {
            return Err(SpmError::Workflow(format!(
                "no frequency shift to go by: the {id} loop is switched off"
            )));
        }
    }
    let switch = |rt: &mut Rt, id: ControllerId, on: bool| {
        rt.logged(
            "set_controller_enabled",
            serde_json::json!({ "id": id, "on": on }),
            |c| c.set_controller_enabled(id, on),
        )
    };
    rt.guarded(
        |rt| {
            for id in PLL_LOOPS.into_iter().rev() {
                switch(rt, id, false)?;
            }
            rt.settle(200)
        },
        |rt| {
            // Both, even if the first fails.
            let switched = PLL_LOOPS.map(|id| switch(rt, id, true));
            switched.into_iter().collect()
        },
    )
}

/// The sharp window, the stable-read gate and the landing gate a config
/// asks for, landings judged on `current`.
fn gates(config: &AppConfig, current: SignalIndex) -> ((f64, f64), StableReadSpec, LandingGate) {
    let tp = &config.tip_prep;
    let samples = config.data_acquisition.stable_signal_samples;
    let rate = config.data_acquisition.sample_rate as f64;
    (
        (tp.sharp_tip_bounds[0], tp.sharp_tip_bounds[1]),
        StableReadSpec {
            num_samples: samples,
            max_std_dev: tp.signal_stability.max_std_dev_hz,
            max_slope: tp.signal_stability.max_slope_hz_per_s,
            max_retries: tp.signal_stability.read_retry_count as usize,
            sample_rate_hz: rate,
            duration_ms: Some(tp.signal_stability.data_collection_duration_ms),
        },
        LandingGate {
            index: current,
            setpoint: tp.initial_z_setpoint_a,
            tolerance: tp.timing.landing_tolerance,
            num_samples: samples,
            timeout_ms: tp.timing.landing_timeout_ms,
            sample_rate_hz: rate,
        },
    )
}

// ============================================================================
// Sweep planning
// ============================================================================

fn build_sweep_plans(tip_prep: &TipPrepConfig) -> Vec<SweepPlan> {
    let sc = &tip_prep.stability;
    let range = sc.bias_range;

    match sc.polarity_mode {
        BiasSweepPolarity::Positive => vec![SweepPlan {
            starting_bias: range.1,
            bias_range: (range.1, range.0),
            index: 1,
            total: 1,
        }],
        BiasSweepPolarity::Negative => vec![SweepPlan {
            starting_bias: -range.1,
            bias_range: (-range.1, -range.0),
            index: 1,
            total: 1,
        }],
        BiasSweepPolarity::Both => vec![
            SweepPlan {
                starting_bias: range.1,
                bias_range: (range.1, range.0),
                index: 1,
                total: 2,
            },
            SweepPlan {
                starting_bias: -range.1,
                bias_range: (-range.1, -range.0),
                index: 2,
                total: 2,
            },
        ],
    }
}
