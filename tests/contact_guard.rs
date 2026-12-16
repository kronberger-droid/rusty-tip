//! What tip prep does when the frequency shift says the tip is in contact.
//!
//! The tip models here tell on and off the surface apart by the Z loop, which
//! the mock opens on a withdraw and on going home and closes on landing.

use std::sync::Arc;

use rusty_tip::SignalIndex;
use rusty_tip::config::{AppConfig, ContactSignal};
use rusty_tip::controller_types::BiasSweepPolarity;
use rusty_tip::controllers::ControllerId;
use rusty_tip::event::{EventAccumulator, EventBus};
use rusty_tip::guarded::{ContactCheck, GuardedController};
use rusty_tip::machine_state::TipCondition;
use rusty_tip::mock_controller::{
    FaultKind, FreqShiftModel, MockController, MockControllerBuilder, MockObservations, models,
};
use rusty_tip::routine::{Outcome, Routine, Rt, run_routine};
use rusty_tip::shutdown::ShutdownFlag;
use rusty_tip::spm_controller::SpmController;
use rusty_tip::spm_error::SpmError;
use rusty_tip::tip_prep::{ContactEvent, TipPrep};

const FREQ_SHIFT: SignalIndex = SignalIndex(2);
const CURRENT: SignalIndex = SignalIndex(0);
/// Where the PLL railed on the instrument.
const RAIL_HZ: f64 = 76.293_945_312_5;
/// Blunt, but a reading.
const BLUNT: f64 = -10.0;

fn config() -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.tip_prep.max_cycles = Some(1);
    cfg.tip_prep.max_duration_secs = None;
    cfg.tip_prep.stability.check_stability = false;
    cfg.tip_prep.signal_stability.read_retry_count = 0;
    cfg.tip_prep.contact_guard.max_contacts = 1;
    cfg.tip_prep.contact_guard.relock_wait_ms = 0;
    let t = &mut cfg.tip_prep.timing;
    t.pulse_width_ms = 0;
    t.post_approach_settle_ms = 0;
    t.post_reposition_settle_ms = 0;
    t.buffer_clear_wait_ms = 0;
    t.post_pulse_settle_ms = 0;
    cfg
}

fn mock(model: impl FnMut(&MockObservations) -> f64 + Send + 'static) -> MockControllerBuilder {
    let model: FreqShiftModel = Box::new(model);
    MockController::builder()
        .freq_shift_index(FREQ_SHIFT)
        .freq_shift(model)
        .pll_rail(RAIL_HZ)
        .sample_noise_hz(0.1)
}

/// In contact wherever it lands, a reading as soon as it is off the surface.
fn always_in_contact(obs: &MockObservations) -> f64 {
    if obs.z_controller_on { -100.0 } else { BLUNT }
}

struct Run {
    result: Result<Outcome, SpmError>,
    obs: MockObservations,
    contacts: Vec<ContactEvent>,
    controller: GuardedController,
}

fn run(mock: MockControllerBuilder, cfg: &AppConfig) -> Run {
    let mock = mock.build();
    let obs = mock.observations();
    let log = Arc::new(EventAccumulator::new(usize::MAX));
    let mut events = EventBus::new();
    events.add_observer(Box::new(log.clone()));
    let mut routine = TipPrep::new(cfg, FREQ_SHIFT, CURRENT);
    let mut controller = GuardedController::new(Box::new(mock));
    controller
        .configure(&cfg.safety, Some(FREQ_SHIFT), Some(CURRENT))
        .unwrap();
    let result = run_routine(&mut controller, &events, &ShutdownFlag::new(), &mut routine);
    let obs = obs.lock().clone();
    Run {
        result,
        obs,
        contacts: log.custom::<ContactEvent>(),
        controller,
    }
}

impl Run {
    /// For each pulse, whether the tip had gone home and not landed since.
    fn pulses_off_the_surface(&self) -> Vec<bool> {
        let calls = &self.obs.calls;
        let pulses = calls
            .iter()
            .enumerate()
            .filter(|(_, c)| **c == "bias_pulse");
        pulses
            .map(|(at, _)| {
                let moved = ["go_z_home", "auto_approach", "set_controller_enabled"];
                let last = calls[..at].iter().rfind(|c| moved.contains(c));
                last == Some(&"go_z_home")
            })
            .collect()
    }
}

#[test]
fn three_contacts_in_a_row_back_off_pulse_and_spend_a_cycle() {
    let mut cfg = config();
    cfg.tip_prep.max_cycles = Some(2);
    cfg.tip_prep.contact_guard.max_contacts = 3;
    let run = run(mock(always_in_contact), &cfg);

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(2));
    assert_eq!(run.pulses_off_the_surface(), [true, true]);
    let in_a_row: Vec<usize> = run.contacts.iter().map(|c| c.in_a_row).collect();
    assert_eq!(in_a_row, [1, 2, 3, 1, 2, 3, 1, 2, 3]);
    assert!(run.contacts[0].frozen);
    assert_eq!(run.contacts[0].freq_shift, -RAIL_HZ);
    assert_eq!(run.contacts[0].limit_hz, Some(RAIL_HZ));
    assert_eq!(run.obs.z_home_m, 50e-9, "every approach homes by this");
}

#[test]
fn one_contact_moves_the_tip_on_without_a_pulse() {
    let mut cfg = config();
    cfg.tip_prep.contact_guard.max_contacts = 3;
    let run = run(mock(models::scripted(vec![-100.0, -1.0])), &cfg);

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::Completed);
    assert!(run.obs.pulses.is_empty(), "{:?}", run.obs.pulses);
    assert_eq!(run.contacts.len(), 1);
    // For whichever routine comes next.
    assert_eq!(run.controller.state().tip, Some(TipCondition::Sharp));
}

/// A shift at the limit that jitters a little passes the noise and drift
/// gates: the rail has to be looked for before the reading is believed.
#[test]
fn a_jittering_rail_is_contact_too() {
    // The mock's limit without `pll_rail` is 100 Hz, and nothing is clamped.
    let model: FreqShiftModel = Box::new(|obs| if obs.z_controller_on { -99.0 } else { BLUNT });
    let builder = MockController::builder()
        .freq_shift_index(FREQ_SHIFT)
        .freq_shift(model)
        .sample_noise_hz(0.03);
    let run = run(builder, &config());

    assert_eq!(run.pulses_off_the_surface(), [true]);
    assert!(run.contacts.iter().all(|c| !c.frozen), "{:?}", run.contacts);
}

/// A controller that cannot say where its PLL ends still has the frozen
/// reading to go by, and fires a pulse if the operator says not to check.
#[test]
fn without_a_limit_a_frozen_reading_is_still_contact() {
    let mock = || mock(always_in_contact).fail_every("pll_limit_hz", FaultKind::Protocol);
    let mut cfg = config();
    // The check before a pulse has nothing to compare the shift to, so it
    // cannot rule contact out.
    assert!(matches!(
        run(mock(), &cfg).result,
        Err(SpmError::Refused(_))
    ));

    cfg.safety.contact_check = ContactSignal::None;
    let run = run(mock(), &cfg);

    assert_eq!(run.pulses_off_the_surface(), [true]);
    assert_eq!(run.contacts[0].limit_hz, None);
}

/// After the final reading of a stability check the routine fires its
/// hardest pulse where the tip stands. Not when it stands in contact.
#[test]
fn contact_after_the_sweeps_is_not_pulsed_on_the_spot() {
    let mut cfg = config();
    cfg.tip_prep.stability.check_stability = true;
    cfg.tip_prep.stability.polarity_mode = BiasSweepPolarity::Positive;
    cfg.tip_prep.stability.bias_steps = 2;
    cfg.tip_prep.stability.step_period_ms = 0;
    cfg.tip_prep.max_cycles = Some(1);
    // Sharp until it has scanned, in contact at every landing after.
    let model = |obs: &MockObservations| match obs.called("scan_action") {
        true => always_in_contact(obs),
        false => -1.0,
    };
    let run = run(mock(model), &cfg);

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(1));
    assert_eq!(run.pulses_off_the_surface(), [true]);
}

// -- No reading off the surface either ---------------------------------------

#[test]
fn a_pll_that_locks_again_by_itself_gets_the_pulse() {
    // The first reading off the surface is still at the rail.
    let mut off = 0;
    let model = move |obs: &MockObservations| {
        if obs.z_controller_on {
            return -100.0;
        }
        off += 1;
        if off == 1 { -100.0 } else { BLUNT }
    };
    let run = run(mock(model), &config());

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(1));
    assert_eq!(run.pulses_off_the_surface(), [true]);
}

#[test]
fn a_tip_free_only_once_withdrawn_moves_on_without_a_pulse() {
    // Home is not far enough: only a withdraw gives a reading.
    let model = |obs: &MockObservations| {
        let home = obs.last_index("go_z_home") > obs.last_index("withdraw");
        if obs.z_controller_on || home {
            -100.0
        } else {
            BLUNT
        }
    };
    let run = run(mock(model), &config());

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(1));
    assert!(run.obs.pulses.is_empty(), "{:?}", run.obs.pulses);
}

#[test]
fn a_pll_out_of_lock_is_restarted_with_the_tip_withdrawn() {
    // Off the surface only switching the loops brings a reading back.
    let model = |obs: &MockObservations| {
        let withdrawn = obs.last_index("withdraw");
        // A landing switches the Z loop on, so only switching after the
        // withdraw is the PLL's.
        let restarted = withdrawn > obs.last_index("go_z_home")
            && obs.last_index("set_controller_enabled") > withdrawn;
        if restarted { BLUNT } else { -100.0 }
    };
    let run = run(mock(model), &config());

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(1));
    assert!(run.obs.pulses.is_empty(), "{:?}", run.obs.pulses);
}

#[test]
fn no_reading_anywhere_ends_the_run_with_the_pll_left_on() {
    let mut run = run(mock(|_| -100.0), &config());

    let err = run.result.unwrap_err().to_string();
    assert!(err.contains("not contact"), "{err}");
    assert!(run.obs.pulses.is_empty(), "{:?}", run.obs.pulses);
    for id in [
        ControllerId::PllAmplitude { modulator: 1 },
        ControllerId::PllPhase { modulator: 1 },
    ] {
        assert!(run.controller.read_controller(id).unwrap().enabled, "{id}");
    }
}

/// Somebody switched it off; that is not for a routine to undo. With it off
/// at the start the run does not begin, and one switched off later is found
/// when the shift does not come back, which takes going around the start.
#[test]
fn a_pll_that_is_switched_off_is_left_off() {
    let amplitude = ControllerId::PllAmplitude { modulator: 1 };
    let cfg = config();
    let mock = mock(|_| -100.0).build();
    let obs = mock.observations();
    let mut controller = GuardedController::new(Box::new(mock));
    controller.set_controller_enabled(amplitude, false).unwrap();
    let (events, stop) = (EventBus::new(), ShutdownFlag::new());
    let mut routine = TipPrep::new(&cfg, FREQ_SHIFT, CURRENT);

    let err = run_routine(&mut controller, &events, &stop, &mut routine).unwrap_err();
    assert!(matches!(err, SpmError::NotReady(_)), "{err}");
    assert_eq!(obs.lock().approach_count, 0);

    let err = routine
        .run(&mut Rt::new(&mut controller, &events, &stop))
        .unwrap_err();
    assert!(err.to_string().contains("switched off"), "{err}");
    assert!(!controller.read_controller(amplitude).unwrap().enabled);
}

// -- Contact that only the check before a pulse sees -------------------------

/// The tip can touch between the reading and the pulse. That costs the pulse
/// and not the run.
#[test]
fn contact_right_before_a_pulse_does_not_end_the_run() {
    let mut cfg = config();
    cfg.tip_prep.max_cycles = Some(2);
    cfg.tip_prep.contact_guard.max_contacts = 3;
    // The reading of the site, the check with it, the check at the pulse.
    let shifts = vec![BLUNT, BLUNT, -100.0, BLUNT];
    let run = run(mock(models::scripted(shifts)), &cfg);

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(2));
    assert!(run.contacts.is_empty(), "no reading saw it");
    assert_eq!(run.obs.pulses.len(), 1);
}

/// A check that sees contact wherever the tip lands, while the frequency
/// shift looks fine.
fn current_says_contact() -> AppConfig {
    let mut cfg = config();
    cfg.safety.contact_check = ContactSignal::Current;
    cfg.safety.contact_current_a = Some(1e-12);
    cfg.tip_prep.contact_guard.max_contacts = 3;
    cfg
}

/// Not even a shift in the sharp window makes it a tip to scan with.
#[test]
fn contact_only_the_check_sees_counts_like_any_other() {
    for shift in [BLUNT, -1.0] {
        let run = run(mock(move |_| shift), &current_says_contact());

        assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(1));
        assert_eq!(run.pulses_off_the_surface(), [true]);
        let in_a_row: Vec<usize> = run.contacts.iter().map(|c| c.in_a_row).collect();
        assert_eq!(in_a_row, [1, 2, 3, 1, 2, 3]);
        assert_eq!(run.contacts[0].freq_shift.round(), shift);
    }
}

/// Sees contact wherever the tip is, like one with its limit set too low.
struct AlwaysContact;

impl ContactCheck for AlwaysContact {
    fn name(&self) -> &str {
        "always"
    }

    fn in_contact(&self, _: &mut dyn SpmController) -> Result<bool, SpmError> {
        Ok(true)
    }
}

#[test]
fn a_check_that_sees_contact_with_the_tip_withdrawn_ends_the_run() {
    let cfg = config();
    let mock = mock(|_| BLUNT).build();
    let obs = mock.observations();
    let mut controller = GuardedController::new(Box::new(mock));
    controller.set_contact_check(Some(Box::new(AlwaysContact)));
    let mut routine = TipPrep::new(&cfg, FREQ_SHIFT, CURRENT);
    let (events, stop) = (EventBus::new(), ShutdownFlag::new());

    let err = run_routine(&mut controller, &events, &stop, &mut routine).unwrap_err();
    assert!(err.to_string().contains("safety.contact_check"), "{err}");
    assert!(obs.lock().pulses.is_empty());
}

#[test]
fn switched_off_a_refused_pulse_ends_the_run() {
    let mut cfg = current_says_contact();
    cfg.tip_prep.contact_guard.enabled = false;
    let run = run(mock(|_| BLUNT), &cfg);

    assert!(matches!(run.result, Err(SpmError::Refused(_))));
    assert!(run.obs.pulses.is_empty());
}

// -- Config -------------------------------------------------------------------

#[test]
fn switched_off_a_frozen_reading_ends_the_run() {
    let mut cfg = config();
    cfg.tip_prep.contact_guard.enabled = false;
    let run = run(mock(always_in_contact), &cfg);

    assert!(run.result.unwrap_err().to_string().contains("frozen"));
    assert!(run.obs.pulses.is_empty());
    assert!(run.contacts.is_empty());
}

/// Home counts away from the surface, so a negative distance is a crash.
#[test]
fn a_back_off_toward_the_surface_is_refused() {
    for bad in [-10.0, 0.0, f64::NAN, f64::INFINITY] {
        let mut cfg = config();
        cfg.tip_prep.contact_guard.back_off_nm = bad;
        assert!(cfg.validate().is_err(), "{bad}");
    }
}

/// What cannot work is said before the tip moves, not at the first pulse.
#[test]
fn a_run_whose_hardest_pulse_is_over_the_limit_ends_before_the_approach() {
    let dir = std::env::temp_dir().join(format!("rusty-tip-limits-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("limits.toml");
    std::fs::write(&path, "max_pulse_v = 0.5\n").unwrap();
    let mut cfg = config();
    cfg.safety.limits_file = Some(path.display().to_string());
    let run = run(mock(models::always(BLUNT)), &cfg);

    assert!(matches!(run.result, Err(SpmError::Refused(_))));
    assert_eq!(run.obs.approach_count, 0);
    assert!(run.obs.withdraw_count > 0);
}

/// On a current loop the sweep may not come near 0 V.
#[test]
fn a_sweep_down_to_no_bias_is_refused_before_the_first_pulse() {
    let mut cfg = config();
    cfg.tip_prep.stability.check_stability = true;
    cfg.tip_prep.stability.bias_range = (0.01, 2.0);
    cfg.tip_prep.stability.bias_steps = 1000;
    let run = run(mock(models::always(BLUNT)), &cfg);

    assert!(matches!(run.result, Err(SpmError::Refused(_))));
    assert!(run.obs.pulses.is_empty());
}
