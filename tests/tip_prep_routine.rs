//! End-to-end tests for the tip-prep routine driven by the mock controller.
//!
//! Each test wires a [`MockController`] with a chosen tip model (and sometimes
//! injected faults) into [`run_tip_prep`] and asserts on the resulting
//! [`Outcome`] plus the recorded [`MockObservations`]. No hardware involved —
//! these are the dress rehearsals before touching the real machine.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use rusty_tip::SignalIndex;
use rusty_tip::action::signals::Measurement;
use rusty_tip::config::{AppConfig, ContactSignal};
use rusty_tip::controller_types::{
    BiasSweepPolarity, PolaritySign, PulseMethod, RandomPolaritySwitch,
};
use rusty_tip::controllers::{
    ControllerAppliedEvent, ControllerId, ControllerParams, Preset, PresetStore, TomlPresetStore,
    TunedAt, ZControllerParams,
};
use rusty_tip::event::{Event, EventAccumulator, EventBus, Observer};
use rusty_tip::experiment_log::LogEvent;
use rusty_tip::guarded::GuardedController;
use rusty_tip::mock_controller::{
    FaultKind, MockController, MockControllerBuilder, MockObservations, models,
};
use rusty_tip::routine::run_routine;
use rusty_tip::shutdown::ShutdownFlag;
use rusty_tip::tip_prep::{
    ConfigReload, ConfigReloadedEvent, Outcome, TipPrep, TipPrepParams, run_tip_prep,
};

const FREQ_SHIFT_INDEX: SignalIndex = SignalIndex(2);
/// `Current (A)` in the mock's signal table.
const CURRENT_INDEX: SignalIndex = SignalIndex(0);

/// A config tuned for fast tests: zero settle times, a handful of samples,
/// sharp-tip window of `[-2, 0]` Hz. Mutate the returned value per scenario.
fn fast_config() -> AppConfig {
    let mut cfg = AppConfig::default();

    // The frequency shifts are scripted by the read, and the check before a
    // pulse would use up some of them. `contact_guard.rs` runs with it.
    cfg.safety.contact_check = ContactSignal::None;
    cfg.tip_prep.sharp_tip_bounds = [-2.0, 0.0];
    cfg.tip_prep.max_cycles = Some(5);
    cfg.tip_prep.max_duration_secs = None;

    let t = &mut cfg.tip_prep.timing;
    t.pulse_width_ms = 0;
    t.post_approach_settle_ms = 0;
    t.post_reposition_settle_ms = 0;
    t.buffer_clear_wait_ms = 0;
    t.post_pulse_settle_ms = 0;
    t.reposition_steps = [1, 1];
    t.status_interval = 100;

    cfg.data_acquisition.stable_signal_samples = 16;

    // 20 Hz/s is the old 0.01 Hz/sample gate restated at the 2 kHz default
    // sample rate, so these tests keep judging drift exactly as before.
    let ss = &mut cfg.tip_prep.signal_stability;
    ss.max_std_dev_hz = 1.0;
    ss.max_slope_hz_per_s = 20.0;
    ss.read_retry_count = 0;

    // Default: stability checking OFF so most tests stop at "sharp confirmed".
    // Tests that exercise the sweep turn it back on explicitly.
    cfg.tip_prep.stability.check_stability = false;
    cfg.tip_prep.stability.scan_speed_m_s = None;
    cfg.tip_prep.stability.bias_steps = 2;
    cfg.tip_prep.stability.step_period_ms = 0;
    cfg.tip_prep.stability.stable_tip_allowed_change = 0.05;

    cfg
}

/// Observer that records every event into a shared vec, so a test can inspect
/// the emitted action / state-snapshot stream (what the GUI consumes).
#[derive(Clone, Default)]
struct RecordingObserver {
    events: Arc<StdMutex<Vec<Event>>>,
}

impl Observer for RecordingObserver {
    fn on_event(&self, event: &Event) {
        self.events.lock().unwrap().push(event.clone());
    }
}

/// `true` if any recorded event is a `Custom { kind }` carrying the given phase.
fn saw_phase(events: &[Event], phase: &str) -> bool {
    events.iter().any(|e| match e {
        Event::Custom { kind, data, .. } if kind == "tip_prep/phase" => {
            data.get("phase").and_then(|p| p.as_str()) == Some(phase)
        }
        _ => false,
    })
}

// ============================================================================
// Happy paths
// ============================================================================

#[test]
fn already_sharp_completes_when_stability_disabled() {
    // Tip reads -1 Hz (inside [-2, 0]) from the very first measurement.
    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-1.0))
        .build();
    let obs = mock.observations();

    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &fast_config(),
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    assert!(matches!(outcome, Outcome::Completed));

    let obs = obs.lock();
    assert!(obs.prepared, "prepare() must run before the loop");
    assert!(obs.torn_down, "teardown() must run during cleanup");
    assert!(
        obs.pulses.is_empty(),
        "an already-sharp tip should never be pulsed, got {:?}",
        obs.pulses
    );
    assert!(obs.withdraw_count >= 1, "cleanup must withdraw");
}

#[test]
fn already_sharp_and_stable_completes_through_full_sweep() {
    // Constant -1 Hz => baseline == final => change 0 => stable.
    let mut cfg = fast_config();
    cfg.tip_prep.stability.check_stability = true;
    cfg.tip_prep.stability.polarity_mode = BiasSweepPolarity::Both; // 2 sweeps
    cfg.tip_prep.stability.scan_speed_m_s = Some(5e-9); // exercise scan_speed_*

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-1.0))
        .build();
    let obs = mock.observations();

    let recorder = RecordingObserver::default();
    let events_handle = recorder.events.clone();
    let mut bus = EventBus::new();
    bus.add_observer(Box::new(recorder));

    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &bus,
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    assert!(matches!(outcome, Outcome::Completed));

    let obs = obs.lock();
    assert!(obs.called("scan_speed_get"), "scan speed should be read");
    assert!(obs.called("scan_speed_set"), "scan speed should be set");
    assert!(obs.called("scan_action"), "stability sweep should scan");

    let events = events_handle.lock().unwrap();
    assert!(
        saw_phase(&events, "stability_check"),
        "should emit stability_check"
    );
    assert!(
        saw_phase(&events, "stable"),
        "should emit a stable snapshot"
    );
}

#[test]
fn tip_sharpens_after_pulses_then_completes() {
    // Blunt (-40 Hz) until 3 pulses land, then sharp (-1 Hz).
    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::sharpens_after(3, -40.0, -1.0))
        .build();
    let obs = mock.observations();

    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &fast_config(),
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    assert!(matches!(outcome, Outcome::Completed));

    let obs = obs.lock();
    assert!(
        obs.pulses.len() >= 3,
        "needed at least 3 pulses to sharpen, fired {}",
        obs.pulses.len()
    );
    assert!(obs.torn_down);
}

// ============================================================================
// Non-success outcomes
// ============================================================================

#[test]
fn blunt_tip_hits_cycle_limit() {
    let mut cfg = fast_config();
    cfg.tip_prep.max_cycles = Some(3);

    // Never sharp: -40 Hz forever.
    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-40.0))
        .build();
    let obs = mock.observations();

    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    match outcome {
        Outcome::CycleLimit(n) => assert_eq!(n, 3),
        other => {
            panic!("expected CycleLimit(3), got {:?}", outcome_name(&other))
        }
    }

    let obs = obs.lock();
    assert_eq!(obs.pulses.len(), 3, "one pulse per cycle for 3 cycles");
    assert!(obs.torn_down);
}

/// Sends a config into the run once the first cycle is logged, the way
/// the workbench's reload button does while a run is going.
struct ReloadAfterFirstCycle {
    reload: ConfigReload,
    config: StdMutex<Option<AppConfig>>,
}

impl Observer for ReloadAfterFirstCycle {
    fn on_event(&self, event: &Event) {
        if let Event::Custom { kind, .. } = event
            && kind == "tip_prep/cycle"
            && let Some(config) = self.config.lock().unwrap().take()
        {
            self.reload.send(config);
        }
    }
}

/// A config sent mid-run lands between cycles: a lowered cycle limit ends
/// the run before another pulse, and the setpoint the run approached on is
/// kept and reported as kept.
#[test]
fn a_config_sent_mid_run_lands_at_the_next_cycle() {
    let mut cfg = fast_config();
    cfg.tip_prep.max_cycles = Some(10);
    let mut sent = cfg.clone();
    sent.tip_prep.max_cycles = Some(1);
    sent.tip_prep.initial_z_setpoint_a = cfg.tip_prep.initial_z_setpoint_a * 2.0;

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-40.0))
        .build();
    let obs = mock.observations();
    let reload = ConfigReload::new();
    let mut events = EventBus::new();
    let recorder = RecordingObserver::default();
    events.add_observer(Box::new(recorder.clone()));
    events.add_observer(Box::new(ReloadAfterFirstCycle {
        reload: reload.clone(),
        config: StdMutex::new(Some(sent)),
    }));

    let mut routine =
        TipPrep::new(&cfg, FREQ_SHIFT_INDEX, CURRENT_INDEX).with_reload(reload.clone());
    let mut mock = GuardedController::new(Box::new(mock));
    let outcome = run_routine(&mut mock, &events, &ShutdownFlag::new(), &mut routine)
        .expect("routine should not error");

    assert_eq!(outcome, Outcome::CycleLimit(1));
    assert_eq!(obs.lock().pulses.len(), 1, "no pulse after the reload");
    let events = recorder.events.lock().unwrap();
    let reloaded: Vec<ConfigReloadedEvent> = events
        .iter()
        .filter_map(|e| match e {
            Event::Custom { kind, data, .. } if kind == ConfigReloadedEvent::KIND => {
                serde_json::from_value(data.clone()).ok()
            }
            _ => None,
        })
        .collect();
    assert_eq!(reloaded.len(), 1);
    assert_eq!(reloaded[0].after_cycle, 1);
    assert_eq!(reloaded[0].kept, vec!["tip_prep.initial_z_setpoint_a"]);
    assert_eq!(
        reloaded[0].config["tip_prep"]["initial_z_setpoint_a"].as_f64(),
        Some(cfg.tip_prep.initial_z_setpoint_a)
    );
}

/// The GUI plots the voltage from the `tip_prep/cycle` event, so it must
/// be the signed voltage that was fired, not the magnitude the pulse method
/// tracks. Before this was pinned, every polarity switch showed positive in
/// the GUI while the log and the instrument both saw the negative pulse.
#[test]
fn snapshot_reports_the_signed_pulse_voltage() {
    let mut cfg = fast_config();
    cfg.tip_prep.max_cycles = Some(4);
    cfg.pulse_method = PulseMethod::Fixed {
        voltage: 3.0,
        polarity: PolaritySign::Positive,
        random_polarity_switch: Some(RandomPolaritySwitch {
            enabled: true,
            switch_every_n_pulses: 2,
        }),
    };

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-40.0))
        .build();
    let obs = mock.observations();

    let recorder = RecordingObserver::default();
    let events = Arc::clone(&recorder.events);
    let mut bus = EventBus::new();
    bus.add_observer(Box::new(recorder));

    run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &bus,
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    let fired = obs.lock().pulses.clone();
    assert_eq!(fired, vec![3.0, -3.0, 3.0, -3.0]);

    let reported: Vec<f64> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::Custom { kind, data, .. } if kind == "tip_prep/cycle" => {
                data.get("pulse_voltage").and_then(|v| v.as_f64())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        reported, fired,
        "the snapshot must carry the pulse as fired, sign included"
    );
}

/// The initial approach can take minutes. A stop pressed during it must end
/// the run within a poll interval, switch the approach off first, and then
/// run the normal cleanup. Found on the LT system, where a stop during the
/// first approach did nothing until the approach finished by itself.
#[test]
fn shutdown_during_the_initial_approach_stops_promptly_and_cleans_up() {
    let shutdown = ShutdownFlag::new();
    let flag = shutdown.clone();
    let requester = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        flag.request();
    });

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-40.0))
        .approach_takes_polls(10_000) // far longer than the test may run
        .build();
    let obs = mock.observations();

    let started = Instant::now();
    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &shutdown,
            config: &fast_config(),
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("a stop is an outcome, not an error");
    requester.join().unwrap();

    assert!(matches!(outcome, Outcome::StoppedByUser));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the run must end within a poll interval of the stop, not after the \
         approach finishes on its own"
    );

    let obs = obs.lock();
    assert_eq!(obs.approach_count, 1, "only the first approach was started");
    let stop = obs
        .calls
        .iter()
        .position(|c| *c == "auto_approach_stop")
        .expect("the approach must be switched off");
    let withdraw = obs
        .calls
        .iter()
        .rposition(|c| *c == "withdraw")
        .expect("cleanup withdraws");
    assert!(
        stop < withdraw,
        "the approach is switched off before the cleanup withdraws, calls: {:?}",
        obs.calls
    );
    assert_eq!(obs.motor_displacements.last(), Some(&(0, 0, -2)));
    assert!(obs.torn_down);
}

#[test]
fn shutdown_before_loop_stops_by_user() {
    let shutdown = ShutdownFlag::new();
    shutdown.request(); // pre-requested: loop bails on its first iteration

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-40.0)) // blunt => routine reaches the loop
        .build();
    let obs = mock.observations();

    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &shutdown,
            config: &fast_config(),
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    assert!(matches!(outcome, Outcome::StoppedByUser));
    let obs = obs.lock();
    assert!(obs.torn_down, "cleanup must still run on shutdown");

    // A withdraw alone leaves the tip within piezo reach of the surface.
    // 0.2.3 backed the coarse motor off after it; so does this, by the
    // default two steps.
    let last_withdraw = obs
        .calls
        .iter()
        .rposition(|c| *c == "withdraw")
        .expect("cleanup withdraws");
    let last_move = obs
        .calls
        .iter()
        .rposition(|c| *c == "move_motor_3d")
        .expect("cleanup retracts the coarse motor");
    assert!(
        last_move > last_withdraw,
        "the retract must follow the withdraw, calls: {:?}",
        &obs.calls[last_withdraw..]
    );
    assert_eq!(
        obs.motor_displacements.last(),
        Some(&(0, 0, -2)),
        "the retract is two coarse steps in Z-minus, nothing lateral"
    );
}

// ============================================================================
// Edge cases: faults
// ============================================================================

#[test]
fn io_fault_mid_run_propagates_but_still_cleans_up() {
    // Every auto_approach fails => the initial CalibratedApproach errors out.
    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-1.0))
        .fail_every("auto_approach", FaultKind::Io)
        .build();
    let obs = mock.observations();

    let result = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &fast_config(),
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    );

    let spm = match result {
        Err(e) => e,
        Ok(o) => panic!(
            "auto_approach fault should surface as an error, got {}",
            outcome_name(&o)
        ),
    };
    assert!(
        spm.is_connection_error(),
        "expected a connection-class error"
    );

    // The crucial safety property: even though the run aborted, cleanup ran.
    let obs = obs.lock();
    assert!(obs.torn_down, "teardown must run even after a fault");
    assert!(
        obs.withdraw_count >= 1,
        "cleanup must withdraw the tip even after a fault"
    );
    // And the withdraw happened after the failed approach.
    assert!(
        obs.last_index("withdraw") > obs.first_index("auto_approach"),
        "cleanup withdraw should come after the failing approach"
    );
}

#[test]
fn a_sweep_that_fails_midway_still_puts_the_bias_back() {
    let mut cfg = fast_config();
    cfg.tip_prep.stability.check_stability = true;
    cfg.tip_prep.stability.polarity_mode = BiasSweepPolarity::Positive;
    cfg.tip_prep.stability.bias_steps = 4;
    cfg.tip_prep.stability.step_period_ms = 0;
    let starting_bias = cfg.tip_prep.stability.bias_range.1;
    let build = || {
        MockController::builder()
            .freq_shift_index(FREQ_SHIFT_INDEX)
            .freq_shift(models::always(-1.0))
    };
    let run = |mock: MockController| {
        run_tip_prep(
            Box::new(mock),
            TipPrepParams {
                events: &EventBus::new(),
                shutdown: &ShutdownFlag::new(),
                config: &cfg,
                freq_shift: FREQ_SHIFT_INDEX,
                current: CURRENT_INDEX,
            },
        )
    };

    // A clean run finds which `set_bias` call is the sweep's third step:
    // the first step sets the starting bias again, the third does not.
    let mock = build().build();
    let obs = mock.observations();
    run(mock).unwrap();
    let calls = obs.lock().calls.clone();
    let sweep_start = calls.iter().position(|c| *c == "scan_action").unwrap();
    let before = calls[..sweep_start]
        .iter()
        .filter(|c| **c == "set_bias")
        .count();

    let mock = build()
        .fail_on_call("set_bias", before + 3, FaultKind::Hardware(1))
        .build();
    let obs = mock.observations();
    assert!(run(mock).is_err(), "the failed step surfaces as an error");
    assert_eq!(
        obs.lock().bias,
        starting_bias,
        "bias put back after the sweep"
    );
}

#[test]
fn a_dropped_connection_is_reconnected_so_cleanup_can_withdraw() {
    // The first approach drops the connection; like the real client, the
    // mock then refuses everything until reconnected.
    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-1.0))
        .fail_on_call("auto_approach", 1, FaultKind::Disconnect)
        .build();
    let obs = mock.observations();

    let result = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &fast_config(),
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    );
    assert!(
        result.is_err(),
        "the dropped connection surfaces as an error"
    );

    let obs = obs.lock();
    assert_eq!(obs.count("reconnect"), 1);
    assert_eq!(obs.withdraw_count, 1, "withdrawn after the reconnect");
    assert!(obs.last_index("withdraw") > obs.first_index("reconnect"));
    assert!(
        obs.called("safe_tip_set_enabled"),
        "safe-tip was put back after the reconnect"
    );
}

/// Drop the connection on the first approach and fail the reconnects `faults`
/// adds, then return what the mock saw.
fn drop_the_connection(
    faults: impl FnOnce(MockControllerBuilder) -> MockControllerBuilder,
) -> Arc<parking_lot::Mutex<MockObservations>> {
    let mock = faults(
        MockController::builder()
            .freq_shift_index(FREQ_SHIFT_INDEX)
            .freq_shift(models::always(-1.0))
            .fail_on_call("auto_approach", 1, FaultKind::Disconnect),
    )
    .build();
    let obs = mock.observations();
    let result = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &fast_config(),
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    );
    assert!(result.is_err(), "the lost connection ends the run");
    obs
}

#[test]
fn a_failed_reconnect_is_tried_again_so_cleanup_can_withdraw() {
    let obs = drop_the_connection(|mock| {
        (1..=3).fold(mock, |mock, nth| {
            mock.fail_on_call("reconnect", nth, FaultKind::Disconnect)
        })
    });
    let obs = obs.lock();
    assert_eq!(obs.count("reconnect"), 4, "the last try works");
    assert_eq!(obs.withdraw_count, 1);
}

#[test]
fn reconnecting_for_cleanup_gives_up_after_four_tries() {
    let obs = drop_the_connection(|mock| mock.fail_every("reconnect", FaultKind::Disconnect));
    let obs = obs.lock();
    assert_eq!(obs.count("reconnect"), 4);
    assert_eq!(obs.withdraw_count, 0, "nothing reaches the instrument");
}

#[test]
fn withdraw_fault_during_cleanup_is_swallowed() {
    // With a blunt tip and max_cycles=1 the withdraws are, in order:
    //   #1 the Reposition inside cycle 1  (must succeed, else the loop aborts)
    //   #2 the cleanup withdraw           (faulted here)
    // cleanup() logs withdraw errors instead of propagating, so the run should
    // still report CycleLimit(1) rather than surfacing the I/O error.
    let mut cfg = fast_config();
    cfg.tip_prep.max_cycles = Some(1);

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-40.0))
        .fail_on_call("withdraw", 2, FaultKind::Io)
        .build();
    let obs = mock.observations();

    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("a failing cleanup withdraw must not turn into a routine error");

    assert!(matches!(outcome, Outcome::CycleLimit(1)));
    let obs = obs.lock();
    assert!(obs.torn_down, "teardown still runs after a withdraw fault");
    assert!(
        obs.count("withdraw") >= 2,
        "the cleanup withdraw should have been attempted"
    );
}

// ============================================================================
// Edge case: sharp-but-unstable triggers the max-pulse recovery branch
// ============================================================================

#[test]
fn sharp_but_unstable_fires_max_pulse_then_cycle_limit() {
    let mut cfg = fast_config();
    cfg.tip_prep.max_cycles = Some(2);
    cfg.tip_prep.stability.check_stability = true;
    cfg.tip_prep.stability.polarity_mode = BiasSweepPolarity::Positive; // 1 sweep
    cfg.tip_prep.stability.stable_tip_allowed_change = 0.05;
    // Stepping so the max-voltage pulse (6 V) is distinct from a normal one (2 V).
    cfg.pulse_method = PulseMethod::Stepping {
        voltage_bounds: (2.0, 6.0),
        voltage_steps: 4,
        cycles_before_step: 10,
        threshold_value: 0.1,
        polarity: PolaritySign::Positive,
        random_polarity_switch: None,
    };

    // Freq-shift read sequence (see runner trace):
    //   [0] pre-loop initial  -> blunt, skip initial stability
    //   [1] cycle-1 measure   -> sharp, enters stability check
    //   [2..4] confirm reads  -> sharp; baseline = read[4]
    //   [5] post-sweep final  -> still in-bounds but drifted 0.8 Hz => UNSTABLE
    //   [6+] cycle-2 measure  -> blunt again => no second stability check
    let scripted = models::scripted(vec![-40.0, -1.0, -1.0, -1.0, -1.0, -1.8, -40.0]);

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(scripted)
        .build();
    let obs = mock.observations();

    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    assert!(matches!(outcome, Outcome::CycleLimit(2)));

    let obs = obs.lock();
    assert!(
        obs.called("scan_action"),
        "the stability sweep must have run"
    );
    let max_pulse = obs
        .pulses
        .iter()
        .position(|&v| (v - 6.0).abs() < 1e-9)
        .unwrap_or_else(|| {
            panic!(
                "instability should trigger a max-voltage (6 V) pulse, got {:?}",
                obs.pulses
            )
        });

    // The max pulse only reshapes the apex if the apex is near the surface.
    // Find that pulse in the call sequence and check nothing withdrew the tip
    // between the approach that took the final reading and the pulse itself.
    let pulse_call = obs
        .calls
        .iter()
        .enumerate()
        .filter(|(_, name)| **name == "bias_pulse")
        .nth(max_pulse)
        .map(|(i, _)| i)
        .expect("the pulse must appear in the call log");
    let last_approach = obs.calls[..pulse_call]
        .iter()
        .rposition(|name| *name == "auto_approach")
        .expect("an approach must precede the max pulse");
    assert!(
        !obs.calls[last_approach..pulse_call].contains(&"withdraw"),
        "the max pulse must fire with the tip engaged; calls between the last \
         approach and the pulse: {:?}",
        &obs.calls[last_approach..pulse_call]
    );
}

/// The `realistic` tip model must drive the routine end to end, and each stable
/// read must reach observers as one measurement — this is what the GUI's
/// "Simulate" mode and the poster figure plot.
///
/// The sharp band is widened well beyond the real `[-2, 0]` here on purpose.
/// Conditioning is a random search, so with a realistic band a run needs O(100)
/// pulses and its length swings by an order of magnitude — fine for a demo,
/// far too slow and seed-sensitive for a test. A wide band makes a hit likely
/// within a few cycles, which is all this test needs to exercise the plumbing.
/// The statistics of the process itself are asserted in the mock's unit tests.
#[test]
fn realistic_model_completes_and_publishes_measurements() {
    let mut cfg = fast_config();
    cfg.tip_prep.max_cycles = Some(200);
    cfg.tip_prep.sharp_tip_bounds = [-14.0, -9.0];
    cfg.tip_prep.stability.check_stability = true;
    cfg.tip_prep.stability.bias_steps = 2;
    cfg.tip_prep.stability.step_period_ms = 1;
    cfg.data_acquisition.stable_signal_samples = 64;
    // Mirror `configs/mock_demo.toml` — the config the GUI's Simulate mode runs.
    cfg.pulse_method = PulseMethod::Linear {
        voltage_bounds: (2.0, 7.0),
        linear_clamp: (-20.0, 0.0),
        polarity: PolaritySign::Positive,
        random_polarity_switch: None,
    };

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::realistic(models::RealisticParams::default()))
        .sample_noise_hz(0.25)
        .build();
    let obs = mock.observations();

    /// One captured `stable_read`: the measured value and its batch statistics.
    #[derive(Default)]
    struct Reads(StdMutex<Vec<(f64, f64, usize)>>);
    impl Observer for Reads {
        fn on_event(&self, event: &Event) {
            if let Event::DataCollected { label, value, .. } = event
                && label == Measurement::StableRead.label()
                && let (Some(v), Some(sd), Some(n)) = (
                    value.get("value").and_then(|v| v.as_f64()),
                    value.get("std_dev").and_then(|v| v.as_f64()),
                    value.get("n").and_then(|v| v.as_u64()),
                )
            {
                self.0.lock().unwrap().push((v, sd, n as usize));
            }
        }
    }

    let reads = Arc::new(Reads::default());
    let mut events = EventBus::new();
    events.add_observer(Box::new(ArcObserver(Arc::clone(&reads))));

    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &events,
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    assert!(
        matches!(outcome, Outcome::Completed),
        "realistic model should reach a sharp, stable tip, got {}",
        outcome_name(&outcome)
    );

    let captured = reads.0.lock().unwrap();

    // One event per stable read — not one per sample.
    assert_eq!(
        captured.len(),
        obs.lock().freq_reads,
        "every stable read should publish exactly one measurement"
    );
    assert!(captured.len() >= 5, "expected several measurements");
    // A stable read lasts the configured time at the stream's rate; the
    // mock streams at none, so the configured rate stands in, and a signal
    // off the stream is polled, which caps the batch at 100 round trips.
    let expected = ((cfg.tip_prep.signal_stability.data_collection_duration_ms as f64 / 1000.0
        * cfg.data_acquisition.sample_rate as f64)
        .round() as usize)
        .min(100);
    assert!(
        captured.iter().all(|&(_, _, n)| n == expected),
        "each measurement should report the configured batch of {expected} samples"
    );

    // The uncertainty must be real — a constant batch would mean the noise never
    // reached the statistics, and the trace would be a step function again.
    let widest_sd = captured.iter().map(|&(_, sd, _)| sd).fold(0.0, f64::max);
    assert!(
        widest_sd > 0.1,
        "batches look constant, widest std_dev was {widest_sd}"
    );

    // Values must land in the physical range: negative, and in the band the
    // process wanders through rather than pinned at one value.
    let obs = obs.lock();
    assert!(
        obs.freq_values.iter().all(|&v| v < 5.0),
        "shift should stay negative apart from rare insulating events"
    );
}

/// Lets an `Arc`-shared observer be registered without giving up the handle.
struct ArcObserver<T>(Arc<T>);
impl<T: Observer> Observer for ArcObserver<T> {
    fn on_event(&self, event: &Event) {
        self.0.on_event(event);
    }
}

/// The first pulse of a run is chosen from the reading taken after the
/// first approach, not fired at the method's floor. With the linear method
/// a shift of −2 Hz inside a clamp of [−3, −1] Hz maps to the middle of
/// [3, 8] V, so the first pulse is 5.5 V and not 3 V.
#[test]
fn the_first_pulse_is_chosen_from_the_initial_reading() {
    let mut cfg = fast_config();
    cfg.tip_prep.max_cycles = Some(1);
    // −2 Hz has to count as blunt, or nothing is pulsed at all.
    cfg.tip_prep.sharp_tip_bounds = [-1.0, 0.0];
    cfg.pulse_method = PulseMethod::Linear {
        voltage_bounds: (3.0, 8.0),
        linear_clamp: (-3.0, -1.0),
        polarity: PolaritySign::Positive,
        random_polarity_switch: None,
    };
    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-2.0))
        .build();
    let obs = mock.observations();

    let _ = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    let pulses = &obs.lock().pulses;
    assert_eq!(pulses.len(), 1);
    assert!(
        (pulses[0] - 5.5).abs() < 1e-9,
        "the first pulse follows the −2 Hz reading, got {} V",
        pulses[0]
    );
}

#[test]
fn after_an_unstable_check_the_next_pulse_follows_the_new_site() {
    let mut cfg = fast_config();
    cfg.tip_prep.max_cycles = Some(1);
    cfg.tip_prep.sharp_tip_bounds = [-1.0, 0.0];
    cfg.tip_prep.stability.check_stability = true;
    cfg.tip_prep.stability.polarity_mode = BiasSweepPolarity::Positive;
    cfg.pulse_method = PulseMethod::Linear {
        voltage_bounds: (3.0, 8.0),
        linear_clamp: (-3.0, -1.0),
        polarity: PolaritySign::Positive,
        random_polarity_switch: None,
    };
    // [0] initial, sharp: straight into the stability check
    // [1..3] confirm reads, sharp; baseline = read[3]
    // [4] final after the sweep, drifted 0.4 Hz: unstable, max pulse
    // [5] the site the max pulse moved on to, −2 Hz
    // [6] after the cycle's pulse, blunt
    let scripted = models::scripted(vec![-0.5, -0.5, -0.5, -0.5, -0.9, -2.0, -40.0]);
    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(scripted)
        .build();
    let obs = mock.observations();
    let recorder = RecordingObserver::default();
    let events = Arc::clone(&recorder.events);
    let mut bus = EventBus::new();
    bus.add_observer(Box::new(recorder));

    let _ = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &bus,
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");

    // The reset drops the voltage to its 3 V floor; the reading at the new
    // site has to lift it again, not be lost to the reset.
    assert_eq!(obs.lock().pulses, vec![8.0, 5.5]);

    // And the run says it is pulsing again, not stuck on "unstable".
    let phases: Vec<String> = events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            Event::Custom { kind, data, .. } if kind == "tip_prep/phase" => {
                data["phase"].as_str().map(str::to_string)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        phases,
        vec!["confirming", "stability_check", "unstable", "pulsing"]
    );
}

// Tiny helper so panic messages name the outcome (Outcome has no Debug).
fn outcome_name(o: &Outcome) -> &'static str {
    match o {
        Outcome::Completed => "Completed",
        Outcome::StoppedByUser => "StoppedByUser",
        Outcome::CycleLimit(_) => "CycleLimit",
        Outcome::TimedOut(_) => "TimedOut",
        Outcome::NotReached(_) => "NotReached",
    }
}

/// A preset file with one Z preset, in a directory of its own.
fn preset_file(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "rusty-tip-routine-presets-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("controllers.toml");
    let mut store = TomlPresetStore::new(&path);
    store
        .put(Preset {
            name: name.into(),
            id: ControllerId::Z,
            params: ControllerParams::Z(ZControllerParams {
                active: "log Current".into(),
                setpoint: 50e-12,
                p_gain_m: 1.5e-12,
                time_constant_s: 50e-6,
                ..Default::default()
            }),
            tuned_at: TunedAt::default(),
        })
        .unwrap();
    (dir, path)
}

/// A configured preset is written before the first approach, with the
/// run's setpoint rather than the preset's, and the write is in the log.
#[test]
fn a_configured_z_preset_is_written_before_the_first_approach() {
    let (dir, path) = preset_file("tip-prep");
    let mut cfg = fast_config();
    cfg.controllers.presets_file = path.display().to_string();
    cfg.tip_prep.z_controller_preset = Some("Tip-Prep".into());
    cfg.tip_prep.initial_z_setpoint_a = 100e-12;

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::sharpens_after(1, -40.0, -1.0))
        .build();
    let obs = mock.observations();
    let recorder = Arc::new(EventAccumulator::new(usize::MAX));
    let mut events = EventBus::new();
    events.add_observer(Box::new(recorder.clone()));

    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &events,
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("routine should not error");
    assert!(
        matches!(outcome, Outcome::Completed),
        "{}",
        outcome_name(&outcome)
    );

    let calls = &obs.lock().calls;
    let write = calls.iter().position(|c| *c == "write_controller");
    let approach = calls.iter().position(|c| *c == "auto_approach");
    assert!(
        matches!((write, approach), (Some(w), Some(a)) if w < a),
        "the preset is written before the first approach: {write:?} vs {approach:?}"
    );
    let applied = recorder.custom::<ControllerAppliedEvent>();
    assert_eq!(applied.len(), 1, "one write, in the log");
    match &applied[0].after {
        ControllerParams::Z(p) => {
            assert_eq!(
                p.setpoint, 100e-12,
                "the run's setpoint, not the preset's 50 pA"
            );
            assert_eq!(p.p_gain_m, 1.5e-12);
        }
        other => panic!("not Z parameters: {other:?}"),
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A preset the file does not have ends the run before the tip moves.
#[test]
fn a_missing_z_preset_fails_before_the_tip_moves() {
    let (dir, path) = preset_file("tip-prep");
    let mut cfg = fast_config();
    cfg.controllers.presets_file = path.display().to_string();
    cfg.tip_prep.z_controller_preset = Some("imaging".into());

    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .build();
    let obs = mock.observations();
    let err = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect_err("an unknown preset is an error");
    assert!(err.to_string().contains("imaging"), "{err}");
    let obs = obs.lock();
    assert_eq!(obs.approach_count, 0, "no approach was started");
    assert!(!obs.calls.contains(&"write_controller"));
    let _ = std::fs::remove_dir_all(dir);
}

// ============================================================================
// The run limit
// ============================================================================

/// A blunt tip with no budget of its own, run under `shutdown`.
fn endless_run(shutdown: &ShutdownFlag) -> (Outcome, bool) {
    let mut cfg = fast_config();
    cfg.tip_prep.max_cycles = None;
    let mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT_INDEX)
        .freq_shift(models::always(-40.0))
        .build();
    let obs = mock.observations();
    let outcome = run_tip_prep(
        Box::new(mock),
        TipPrepParams {
            events: &EventBus::new(),
            shutdown,
            config: &cfg,
            freq_shift: FREQ_SHIFT_INDEX,
            current: CURRENT_INDEX,
        },
    )
    .expect("a limit is an ending, not an error");
    let obs = obs.lock();
    let withdrawn = obs.last_index("withdraw") > obs.last_index("auto_approach");
    (outcome, withdrawn)
}

/// The limit belongs to whoever runs the routines, so it ends a routine
/// that has no budget of its own, and says it was the time.
#[test]
fn a_run_limit_ends_a_routine_without_a_budget() {
    let limit = Duration::from_millis(1500);
    let started = Instant::now();
    let (outcome, withdrawn) = endless_run(&ShutdownFlag::new().with_deadline(limit));
    assert_eq!(outcome, Outcome::TimedOut(limit));
    assert!(withdrawn, "the tip is withdrawn at the limit");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_stop_by_the_user_is_told_apart_from_the_run_limit() {
    let stop = ShutdownFlag::new();
    let limited = stop.with_deadline(Duration::from_secs(60));
    let presser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        stop.request();
    });
    let (outcome, _) = endless_run(&limited);
    presser.join().unwrap();
    assert_eq!(outcome, Outcome::StoppedByUser);
}
