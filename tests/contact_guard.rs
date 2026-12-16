//! What tip prep does when the frequency shift says the tip is in contact.
//!
//! The tip models here tell on and off the surface apart by the Z loop, which
//! the mock opens on a withdraw and on going home and closes on landing.

use std::sync::{Arc, Mutex};

use rusty_tip::SignalIndex;
use rusty_tip::config::AppConfig;
use rusty_tip::controller_types::BiasSweepPolarity;
use rusty_tip::controllers::ControllerId;
use rusty_tip::event::{Event, EventBus, Observer};
use rusty_tip::experiment_log::LogEvent;
use rusty_tip::mock_controller::{
    FaultKind, FreqShiftModel, MockController, MockControllerBuilder, MockObservations,
};
use rusty_tip::routine::{Outcome, run_routine};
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
    cfg.tip_prep.max_cycles = Some(2);
    cfg.tip_prep.max_duration_secs = None;
    cfg.tip_prep.stability.check_stability = false;
    cfg.tip_prep.signal_stability.read_retry_count = 0;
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

#[derive(Clone, Default)]
struct Contacts(Arc<Mutex<Vec<ContactEvent>>>);

impl Observer for Contacts {
    fn on_event(&self, event: &Event) {
        if let Event::Custom { kind, data, .. } = event
            && kind == ContactEvent::KIND
        {
            let contact = serde_json::from_value(data.clone()).unwrap();
            self.0.lock().unwrap().push(contact);
        }
    }
}

struct Run {
    result: Result<Outcome, SpmError>,
    obs: MockObservations,
    contacts: Vec<ContactEvent>,
    controller: MockController,
}

fn run(mock: MockControllerBuilder, cfg: &AppConfig) -> Run {
    let mut controller = mock.build();
    let contacts = Contacts::default();
    let mut events = EventBus::new();
    events.add_observer(Box::new(contacts.clone()));
    let mut routine = TipPrep::new(cfg, FREQ_SHIFT, CURRENT);
    let result = run_routine(&mut controller, &events, &ShutdownFlag::new(), &mut routine);
    let obs = controller.observations().lock().clone();
    let contacts = contacts.0.lock().unwrap().clone();
    Run {
        result,
        obs,
        contacts,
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
    let run = run(mock(always_in_contact), &config());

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
    let mut reads = 0;
    let model = move |_: &MockObservations| {
        reads += 1;
        if reads == 1 { -100.0 } else { -1.0 }
    };
    let run = run(mock(model), &config());

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::Completed);
    assert!(run.obs.pulses.is_empty(), "{:?}", run.obs.pulses);
    assert_eq!(run.contacts.len(), 1);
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

    assert_eq!(run.pulses_off_the_surface(), [true, true]);
    assert!(run.contacts.iter().all(|c| !c.frozen), "{:?}", run.contacts);
}

/// A controller that cannot say where its PLL ends still has the frozen
/// reading to go by.
#[test]
fn without_a_limit_a_frozen_reading_is_still_contact() {
    let builder = mock(always_in_contact).fail_every("pll_limit_hz", FaultKind::Protocol);
    let run = run(builder, &config());

    assert_eq!(run.pulses_off_the_surface(), [true, true]);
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

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(2));
    assert_eq!(run.pulses_off_the_surface(), [true, true]);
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

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(2));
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

    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(2));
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

/// Somebody switched it off; that is not for a routine to undo.
#[test]
fn a_pll_that_is_switched_off_is_left_off() {
    let amplitude = ControllerId::PllAmplitude { modulator: 1 };
    let cfg = config();
    let mut controller = mock(|_| -100.0).build();
    controller.set_controller_enabled(amplitude, false).unwrap();
    let err = run_routine(
        &mut controller,
        &EventBus::new(),
        &ShutdownFlag::new(),
        &mut TipPrep::new(&cfg, FREQ_SHIFT, CURRENT),
    )
    .unwrap_err();

    assert!(err.to_string().contains("switched off"), "{err}");
    assert!(!controller.read_controller(amplitude).unwrap().enabled);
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
