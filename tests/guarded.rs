//! What the guarded controller remembers about the tip, and how it looks for
//! contact.

use std::time::Duration;

use nanonis_rs::motor::{MotorDirection, MotorDisplacement};
use rusty_tip::SignalIndex;
use rusty_tip::TipShaperConfig;
use rusty_tip::config::{ContactSignal, SafetyConfig};
use rusty_tip::control::Limits;
use rusty_tip::controllers::{ControllerId, ControllerParams};
use rusty_tip::event::EventBus;
use rusty_tip::guarded::{CurrentContact, FreqShiftContact, GuardedController};
use rusty_tip::machine_state::{
    Contact, Engagement, NotReady, Requirement, TipCondition, TowardSurface,
};
use rusty_tip::mock_controller::{FaultKind, MockController, MockControllerBuilder, models};
use rusty_tip::routine::{ExitPolicy, Outcome, Routine, Rt, run_routine};
use rusty_tip::shutdown::ShutdownFlag;
use rusty_tip::spm_controller::{Result, SpmController, ZControllerStatus, ZHomeMode};
use rusty_tip::spm_error::SpmError;

const FREQ_SHIFT: SignalIndex = SignalIndex(2);
const CURRENT: SignalIndex = SignalIndex(0);
const RAIL_HZ: f64 = 76.0;
const WAIT: Duration = Duration::from_secs(1);

fn mock(freq_shift_hz: f64) -> MockControllerBuilder {
    MockController::builder()
        .freq_shift_index(FREQ_SHIFT)
        .freq_shift(models::always(freq_shift_hz))
        .pll_rail(RAIL_HZ)
        .sample_noise_hz(0.1)
}

fn guarded(mock: MockControllerBuilder) -> GuardedController {
    GuardedController::new(Box::new(mock.build()))
}

/// Landed, with a relative home as every run sets it.
fn engaged() -> GuardedController {
    let mut controller = guarded(mock(-1.0));
    controller.set_z_home(ZHomeMode::Relative, 50e-9).unwrap();
    controller.auto_approach(true, WAIT).unwrap();
    controller
}

#[test]
fn nothing_is_assumed_about_a_tip_nobody_moved() {
    let controller = guarded(mock(-1.0));
    assert_eq!(controller.state().engagement, None);
    assert_eq!(controller.state().contact, Contact::NotChecked);
    let controller = freq_shift_says(mock(-1.0));
    assert_eq!(controller.state().contact, Contact::Unknown);
}

#[test]
fn the_tip_is_followed_through_a_landing_and_back() {
    let mut controller = engaged();
    assert_eq!(controller.state().engagement, Some(Engagement::Engaged));
    controller.go_z_home().unwrap();
    assert_eq!(controller.state().engagement, Some(Engagement::Homed));
    controller
        .set_controller_enabled(ControllerId::Z, true)
        .unwrap();
    assert_eq!(controller.state().engagement, Some(Engagement::Engaged));
    controller.withdraw(true, WAIT).unwrap();
    assert_eq!(controller.state().engagement, Some(Engagement::Withdrawn));
}

/// Routines start the approach and poll it, so it has not landed until the
/// poll says so.
#[test]
fn a_polled_approach_lands_when_it_stops_running() {
    let mut controller = guarded(mock(-1.0).approach_takes_polls(1));
    controller.auto_approach(false, WAIT).unwrap();
    assert!(controller.auto_approach_running().unwrap());
    assert_eq!(controller.state().engagement, Some(Engagement::Approaching));
    assert!(!controller.auto_approach_running().unwrap());
    assert_eq!(controller.state().engagement, Some(Engagement::Engaged));
}

#[test]
fn an_approach_switched_off_has_not_landed() {
    let mut controller = guarded(mock(-1.0).approach_takes_polls(5));
    controller.auto_approach(false, WAIT).unwrap();
    controller.auto_approach_stop().unwrap();
    assert!(!controller.auto_approach_running().unwrap());
    assert_eq!(controller.state().engagement, None);
}

/// An absolute home is a fixed Z, surface or not.
#[test]
fn only_a_relative_home_is_known_to_be_off_the_surface() {
    let mut controller = engaged();
    controller.set_z_home(ZHomeMode::Absolute, 50e-9).unwrap();
    controller.go_z_home().unwrap();
    assert_eq!(controller.state().engagement, None);
}

/// Which way that is depends on how Z counts, and changes with it.
#[test]
fn a_home_toward_the_surface_does_not_back_off() {
    let mut controller = engaged();
    let backs_off = |c: &mut GuardedController, position| {
        c.set_z_home(ZHomeMode::Relative, position).unwrap();
        c.state().home_backs_off
    };
    assert_eq!(backs_off(&mut controller, 50e-9), Some(true));
    assert_eq!(backs_off(&mut controller, -50e-9), Some(false));

    controller.set_limits(Limits::default(), TowardSurface::Increasing);
    assert_eq!(controller.state().home_backs_off, None);
    assert_eq!(backs_off(&mut controller, 50e-9), Some(false));
    assert_eq!(backs_off(&mut controller, -50e-9), Some(true));
}

/// Lands, and goes home as every calibrated approach does.
struct GoesHome {
    z_m: [f64; 2],
}

impl Routine for GoesHome {
    fn name(&self) -> &str {
        "goes_home"
    }

    fn run(&mut self, rt: &mut Rt) -> Result<Outcome> {
        rt.z()?.auto_approach()?;
        let landed = rt.controller().z_position()?;
        rt.z()?.go_home()?;
        self.z_m = [landed, rt.controller().z_position()?];
        Ok(Outcome::Completed)
    }
}

/// With the wrong sign the tip would go 50 nm into the surface.
#[test]
fn the_step_home_retracts_whichever_way_z_counts() {
    for toward in [TowardSurface::Decreasing, TowardSurface::Increasing] {
        let mock = mock(-1.0).z_toward_surface(toward).build();
        let mut controller = GuardedController::new(Box::new(mock));
        controller.set_limits(Limits::default(), toward);
        controller.set_bias(0.5).unwrap();
        let mut routine = GoesHome { z_m: [0.0; 2] };
        let stop = ShutdownFlag::new();
        run_routine(&mut controller, &EventBus::new(), &stop, &mut routine).unwrap();
        let [landed, home] = routine.z_m;
        let nearer = toward.nearer_by(home - landed);
        assert!((nearer + 50e-9).abs() < 1e-12, "{toward:?}: {nearer:e}");
    }
}

#[test]
fn a_failed_withdraw_leaves_the_tip_unknown() {
    let mut controller = guarded(mock(-1.0).fail_on_call("withdraw", 1, FaultKind::Protocol));
    controller.auto_approach(true, WAIT).unwrap();
    controller.withdraw(true, WAIT).unwrap_err();
    assert_eq!(controller.state().engagement, None);
}

#[test]
fn the_feedback_height_does_not_outlive_a_withdraw_or_a_coarse_step() {
    let mut controller = engaged();
    controller.refresh().unwrap();
    assert!(controller.state().last_feedback_z_m.is_some());
    controller.withdraw(true, WAIT).unwrap();
    assert_eq!(controller.state().last_feedback_z_m, None);

    let mut controller = engaged();
    controller.refresh().unwrap();
    let step = MotorDisplacement { x: 1, y: 0, z: 0 };
    controller.move_motor_3d(step, true).unwrap();
    assert_eq!(controller.state().last_feedback_z_m, None);
    assert_eq!(controller.state().engagement, None);
}

#[test]
fn a_pulse_makes_another_tip() {
    let mut controller = engaged();
    controller.set_tip(TipCondition::Sharp);
    controller.bias_pulse(4.0, WAIT, true, true).unwrap();
    assert_eq!(controller.state().tip, None);
}

#[test]
fn settings_and_a_new_run_leave_nothing_remembered() {
    let mut controller = engaged();
    controller.load_settings("x.ini".as_ref()).unwrap();
    assert_eq!(controller.state().engagement, None);

    let mut controller = engaged();
    controller.forget();
    assert_eq!(controller.state().engagement, None);
}

fn freq_shift_says(mock: MockControllerBuilder) -> GuardedController {
    let mut controller = guarded(mock);
    controller.set_contact_check(Some(Box::new(FreqShiftContact::new(FREQ_SHIFT))));
    controller
}

#[test]
fn a_shift_at_the_limit_is_contact_and_a_normal_one_is_not() {
    let mut controller = freq_shift_says(mock(-100.0));
    assert_eq!(controller.check_contact().unwrap(), Contact::Suspected);
    assert_eq!(controller.state().contact, Contact::Suspected);

    let mut controller = freq_shift_says(mock(-1.0));
    assert_eq!(controller.check_contact().unwrap(), Contact::Clear);
    assert_eq!(controller.state().contact, Contact::Clear);
}

/// With the PLL off the shift is a number without a meaning.
#[test]
fn a_shift_without_the_pll_says_nothing() {
    let mut controller = freq_shift_says(mock(-1.0));
    controller
        .set_controller_enabled(ControllerId::PllPhase { modulator: 1 }, false)
        .unwrap();
    assert_eq!(controller.check_contact().unwrap(), Contact::Unknown);
    assert_eq!(controller.state().contact, Contact::Unknown);
}

/// The mock holds the current on its setpoint while the loop is closed.
#[test]
fn a_current_at_its_limit_is_contact() {
    let says = |limit_a: f64| {
        let mut controller = guarded(mock(-1.0).current_index(CURRENT));
        controller.auto_approach(true, WAIT).unwrap();
        controller.set_z_setpoint(1e-10).unwrap();
        let check = CurrentContact::new(CURRENT, limit_a).unwrap();
        controller.set_contact_check(Some(Box::new(check)));
        controller.check_contact().unwrap()
    };
    assert_eq!(says(5e-11), Contact::Suspected);
    assert_eq!(says(1e-9), Contact::Clear);
    for limit_a in [0.0, -1e-9, f64::NAN] {
        assert!(CurrentContact::new(CURRENT, limit_a).is_err());
    }
}

#[test]
fn a_machine_without_a_check_is_not_one_whose_check_failed() {
    let mut controller = guarded(mock(-1.0));
    assert_eq!(controller.check_contact().unwrap(), Contact::NotChecked);
    let mut controller =
        freq_shift_says(mock(-1.0).fail_on_call("read_signal_samples", 1, FaultKind::Protocol));
    assert_eq!(controller.check_contact().unwrap(), Contact::Unknown);
}

/// A clear reading is of one site and one moment; a suspicion stays until a
/// reading clears it.
#[test]
fn moving_on_ends_a_clear_reading_but_not_a_suspicion() {
    let mut controller = freq_shift_says(mock(-1.0));
    controller.check_contact().unwrap();
    controller.auto_approach(true, WAIT).unwrap();
    assert_eq!(controller.state().contact, Contact::Unknown);

    let mut controller = freq_shift_says(mock(-100.0));
    controller.check_contact().unwrap();
    controller.withdraw(true, WAIT).unwrap();
    assert_eq!(controller.state().contact, Contact::Suspected);
}

/// The steps may have taken the tip anywhere, so the approach ending later
/// is no landing.
#[test]
fn a_coarse_step_during_an_approach_leaves_the_tip_unknown() {
    let mut controller = guarded(mock(-1.0).approach_takes_polls(1));
    controller.auto_approach(false, WAIT).unwrap();
    let step = MotorDisplacement { x: 0, y: 0, z: -1 };
    controller.move_motor_3d(step, true).unwrap();
    while controller.auto_approach_running().unwrap() {}
    assert_eq!(controller.state().engagement, None);
}

/// Safe-tip pulls the tip back without a command to follow.
#[test]
fn a_tripped_safe_tip_is_noticed_by_a_refresh_and_by_a_status_read() {
    let look: [fn(&mut GuardedController); 2] = [
        |c| c.refresh().unwrap(),
        |c| assert_eq!(c.z_controller_status().unwrap(), ZControllerStatus::SafeTip),
    ];
    for look in look {
        let mock = mock(-1.0).build();
        let obs = mock.observations();
        let mut controller = GuardedController::new(Box::new(mock));
        controller.auto_approach(true, WAIT).unwrap();
        controller.refresh().unwrap();
        obs.lock().safe_tip_tripped = true;
        look(&mut controller);
        assert_eq!(controller.state().engagement, Some(Engagement::Withdrawn));
        assert_eq!(controller.state().last_feedback_z_m, None);
    }
}

/// The loop is on all the way down, and a dip is counted from this height.
#[test]
fn the_height_during_an_approach_is_not_the_surface() {
    let mut controller = guarded(mock(-1.0).approach_takes_polls(1));
    controller.auto_approach(false, WAIT).unwrap();
    controller.refresh().unwrap();
    assert_eq!(controller.state().last_feedback_z_m, None);

    while controller.auto_approach_running().unwrap() {}
    controller.refresh().unwrap();
    assert!(controller.state().last_feedback_z_m.is_some());
}

/// Landed at half a volt on a current loop, with the rules enforced as in a
/// routine.
fn in_a_routine(mock: MockControllerBuilder) -> GuardedController {
    let mut controller = freq_shift_says(mock);
    controller.set_bias(0.5).unwrap();
    controller.set_z_home(ZHomeMode::Relative, 50e-9).unwrap();
    controller.auto_approach(true, WAIT).unwrap();
    controller.enforce(true);
    controller
}

/// The rule that refused, if one did.
#[track_caller]
fn refused_by(result: Result<()>) -> Option<String> {
    match result {
        Ok(()) => None,
        Err(SpmError::Refused(refusal)) => Some(refusal.rule),
        Err(e) => panic!("not a refusal: {e}"),
    }
}

/// The reading is taken for the pulse, whatever was known before.
#[test]
fn a_pulse_in_contact_is_not_sent() {
    let touching = mock(-100.0).build();
    let obs = touching.observations();
    let mut controller = GuardedController::new(Box::new(touching));
    controller.set_contact_check(Some(Box::new(FreqShiftContact::new(FREQ_SHIFT))));
    controller.report_contact(false);
    controller.enforce(true);
    let result = controller.bias_pulse(4.0, WAIT, true, true);
    assert_eq!(refused_by(result).as_deref(), Some("contact"));
    assert!(obs.lock().pulses.is_empty());

    let mut controller = in_a_routine(mock(-1.0));
    controller.bias_pulse(4.0, WAIT, true, true).unwrap();
}

#[test]
fn a_pulse_with_the_pll_off_is_refused_and_one_bad_reading_is_not_enough_to() {
    let mut controller = in_a_routine(mock(-1.0));
    let pll = ControllerId::PllPhase { modulator: 1 };
    controller.set_controller_enabled(pll, false).unwrap();
    let result = controller.bias_pulse(4.0, WAIT, true, true);
    assert_eq!(refused_by(result).as_deref(), Some("contact"));
    // Still a way out, and the loop can come back on.
    controller.go_z_home().unwrap();
    controller
        .set_controller_enabled(ControllerId::Z, true)
        .unwrap();
    controller.withdraw(true, WAIT).unwrap();

    let failing = mock(-1.0).fail_on_call("read_signal_samples", 1, FaultKind::Protocol);
    let mut controller = in_a_routine(failing);
    controller.bias_pulse(4.0, WAIT, true, true).unwrap();
}

/// Without a check the operator answers for contact, unless the routine
/// itself says otherwise.
#[test]
fn without_a_check_a_pulse_goes_by_what_the_routine_reports() {
    let mut controller = in_a_routine(mock(-100.0));
    controller.set_contact_check(None);
    controller.bias_pulse(4.0, WAIT, true, true).unwrap();
    controller.report_contact(true);
    let result = controller.bias_pulse(4.0, WAIT, true, true);
    assert_eq!(refused_by(result).as_deref(), Some("contact"));
    controller.report_contact(false);
    controller.withdraw(true, WAIT).unwrap();
    controller.bias_pulse(4.0, WAIT, true, true).unwrap();
}

/// The operator's own commands are warned about and sent.
#[test]
fn outside_a_routine_nothing_is_refused() {
    let mut controller = in_a_routine(mock(-100.0));
    controller.enforce(false);
    controller.bias_pulse(4.0, WAIT, true, true).unwrap();
    controller.set_bias(0.0).unwrap();
}

/// A relative pulse ends up at the bias plus its voltage.
#[test]
fn every_way_to_a_voltage_or_setpoint_is_held_to_the_limits() {
    let mut controller = in_a_routine(mock(-1.0));
    let limits = Limits {
        max_bias_v: Some(2.0),
        max_pulse_v: Some(4.0),
        z_setpoint: Some([1e-11, 1e-9]),
        ..Default::default()
    };
    controller.set_limits(limits, TowardSurface::Decreasing);
    controller.bias_pulse(3.8, WAIT, true, true).unwrap();
    let relative = controller.bias_pulse(3.8, WAIT, true, false);
    assert_eq!(refused_by(relative).as_deref(), Some("limits"));
    let bias = controller.set_bias(2.5);
    assert_eq!(refused_by(bias).as_deref(), Some("limits"));

    let setpoint = controller.set_z_setpoint(1e-8);
    assert_eq!(refused_by(setpoint).as_deref(), Some("limits"));
    let reading = controller.read_controller(ControllerId::Z).unwrap();
    let ControllerParams::Z(mut params) = reading.params else {
        panic!("the Z loop has Z parameters");
    };
    params.setpoint = 1e-8;
    let written = controller.write_controller(ControllerId::Z, &ControllerParams::Z(params));
    assert_eq!(refused_by(written).as_deref(), Some("limits"));
}

#[test]
fn gains_change_at_the_surface_and_the_loop_input_does_not() {
    let mut controller = in_a_routine(mock(-1.0));
    let reading = controller.read_controller(ControllerId::Z).unwrap();
    let ControllerParams::Z(mut params) = reading.params else {
        panic!("the Z loop has Z parameters");
    };
    params.setpoint = 1e-10;
    params.p_gain_m *= 2.0;
    let mut write = |params: &rusty_tip::controllers::ZControllerParams| {
        controller.write_controller(ControllerId::Z, &ControllerParams::Z(params.clone()))
    };
    write(&params).unwrap();
    let active = reading
        .available
        .iter()
        .find(|name| name.to_lowercase().contains("frequency"))
        .expect("the mock has a frequency loop");
    params.active.clone_from(active);
    assert_eq!(refused_by(write(&params)).as_deref(), Some("loop_at_rest"));
}

/// Down is toward the surface here, and the second move starts where the
/// first one ended.
#[test]
fn the_tip_shaper_is_held_to_the_dip_limit() {
    let shape = |first: f32, second: f32| TipShaperConfig {
        switch_off_delay: Duration::ZERO,
        change_bias: false,
        bias_v: 0.0,
        tip_lift_m: first,
        lift_time_1: Duration::ZERO,
        bias_lift_v: 0.1,
        bias_settling_time: Duration::ZERO,
        lift_height_m: second,
        lift_time_2: Duration::ZERO,
        end_wait_time: Duration::ZERO,
        restore_feedback: true,
    };
    let mut controller = in_a_routine(mock(-1.0));
    let limits = Limits {
        max_dip_m: Some(5e-10),
        ..Default::default()
    };
    controller.set_limits(limits, TowardSurface::Decreasing);
    let mut dip = |config| refused_by(controller.tip_shaper(&config, true, WAIT));
    assert_eq!(dip(shape(-4e-10, 5e-9)), None);
    assert_eq!(dip(shape(-6e-10, 5e-9)).as_deref(), Some("dip_limit"));
    assert_eq!(dip(shape(-4e-10, -4e-10)).as_deref(), Some("dip_limit"));
}

#[test]
fn a_coarse_step_aside_needs_a_withdrawn_tip_by_either_call() {
    let mut controller = in_a_routine(mock(-1.0));
    let aside = MotorDisplacement { x: 3, y: 0, z: -3 };
    let back = MotorDisplacement { x: 0, y: 0, z: -3 };
    let by = Some("coarse_withdrawn");
    assert_eq!(
        refused_by(controller.move_motor_3d(aside, true)).as_deref(),
        by
    );
    for direction in [MotorDirection::XMinus, MotorDirection::ZMinus] {
        let step = controller.move_motor(direction, 1, true);
        assert_eq!(refused_by(step).as_deref(), by);
    }
    controller.move_motor_3d(back, true).unwrap();
    controller.withdraw(true, WAIT).unwrap();
    controller.move_motor_3d(aside, true).unwrap();
}

#[test]
fn a_machine_is_set_up_as_its_config_says() {
    let configured = |safety: &SafetyConfig, freq_shift, current| {
        let mut controller = guarded(mock(-1.0).current_index(CURRENT));
        controller.configure(safety, freq_shift, current)?;
        controller.check_contact()
    };
    let mut safety = SafetyConfig::default();
    let says = |safety: &_| configured(safety, Some(FREQ_SHIFT), Some(CURRENT)).unwrap();
    assert_eq!(says(&safety), Contact::Clear);
    // Meant to be checked and cannot be: not the same as not checked.
    let no_signal = configured(&safety, None, Some(CURRENT)).unwrap();
    assert_eq!(no_signal, Contact::Unknown);

    safety.contact_check = ContactSignal::None;
    assert_eq!(says(&safety), Contact::NotChecked);

    safety.contact_check = ContactSignal::Current;
    configured(&safety, None, Some(CURRENT)).unwrap_err();
    safety.contact_current_a = Some(1e-9);
    assert_eq!(says(&safety), Contact::Clear);

    safety.limits_file = Some("/nowhere/limits.toml".into());
    configured(&safety, None, Some(CURRENT)).unwrap_err();
}

/// A refusal means the tip is not where the routine took it to be.
#[test]
fn a_refused_routine_withdraws_even_if_it_leaves_the_tip_in_place() {
    struct Aside;
    impl Routine for Aside {
        fn name(&self) -> &str {
            "aside"
        }
        fn exit_policy(&self) -> ExitPolicy {
            ExitPolicy::LeaveInPlace
        }
        fn run(&mut self, rt: &mut Rt) -> Result<Outcome> {
            rt.motor()?.move_3d(3, 0, 0)?;
            Ok(Outcome::Completed)
        }
    }
    let mock = mock(-1.0).build();
    let obs = mock.observations();
    let mut controller = GuardedController::new(Box::new(mock));
    let (events, stop) = (EventBus::new(), ShutdownFlag::new());
    let result = run_routine(&mut controller, &events, &stop, &mut Aside);
    assert!(matches!(result, Err(SpmError::Refused(_))));
    assert_eq!(obs.lock().withdraw_count, 1);
    assert_eq!(obs.lock().motor_moves, 0);

    // The rules hold for the run only.
    controller.set_bias(0.5).unwrap();
    controller.auto_approach(true, WAIT).unwrap();
    let aside = MotorDisplacement { x: 3, y: 0, z: 0 };
    controller.move_motor_3d(aside, true).unwrap();
}

/// Every read is a round trip, and a sweep sets the bias a thousand times.
#[test]
fn a_bias_step_reads_no_more_than_the_rules_need() {
    let mock = mock(-1.0).build();
    let obs = mock.observations();
    let mut controller = GuardedController::new(Box::new(mock));
    obs.lock().calls.clear();
    controller.set_bias(0.5).unwrap();
    assert_eq!(
        obs.lock().calls,
        ["z_controller_status", "z_position", "set_bias"]
    );
}

/// Does nothing but need something, and count its starts.
struct Needs {
    requires: Vec<Requirement>,
    started: bool,
}

impl Routine for Needs {
    fn name(&self) -> &str {
        "needs"
    }
    fn requires(&self) -> Vec<Requirement> {
        self.requires.clone()
    }
    fn run(&mut self, _: &mut Rt) -> Result<Outcome> {
        self.started = true;
        Ok(Outcome::Completed)
    }
}

/// What a routine needing `requires` was missing; empty if it ran.
fn missing(controller: &mut GuardedController, requires: &[Requirement]) -> Vec<Requirement> {
    let mut routine = Needs {
        requires: requires.to_vec(),
        started: false,
    };
    let (events, stop) = (EventBus::new(), ShutdownFlag::new());
    let missing = match run_routine(controller, &events, &stop, &mut routine) {
        Ok(_) => Vec::new(),
        Err(SpmError::NotReady(NotReady { missing, .. })) => missing,
        Err(e) => panic!("{e}"),
    };
    assert_eq!(routine.started, missing.is_empty());
    missing
}

#[test]
fn a_routine_missing_something_does_not_start_and_touches_nothing() {
    let mock = mock(-1.0).build();
    let obs = mock.observations();
    let mut controller = GuardedController::new(Box::new(mock));
    let needs = [Requirement::ScanIdle, Requirement::TipSharp];
    assert_eq!(missing(&mut controller, &needs), [Requirement::TipSharp]);
    let obs = obs.lock();
    for touching in ["set_z_home", "withdraw", "set_bias", "auto_approach"] {
        assert!(!obs.called(touching), "{touching}");
    }
}

#[test]
fn a_tip_is_sharp_until_something_is_done_to_it() {
    let mut controller = guarded(mock(-1.0));
    controller.set_tip(TipCondition::Sharp);
    assert_eq!(missing(&mut controller, &[Requirement::TipSharp]), []);
    // The withdraw at the end of that run left it sharp.
    assert_eq!(missing(&mut controller, &[Requirement::TipSharp]), []);
    controller.bias_pulse(4.0, WAIT, true, true).unwrap();
    let needs = [Requirement::TipSharp];
    assert_eq!(missing(&mut controller, &needs), needs);
}

/// Tip prep can work its way out of contact, but not switch on a PLL that
/// somebody switched off.
#[test]
fn a_pll_that_is_on_may_still_be_in_contact() {
    let needs = [Requirement::PllOn, Requirement::NoContact];
    let mut controller = freq_shift_says(mock(-1.0));
    assert_eq!(missing(&mut controller, &needs), []);

    let mut controller = freq_shift_says(mock(-100.0));
    assert_eq!(missing(&mut controller, &needs), [Requirement::NoContact]);
    let pll = ControllerId::PllPhase { modulator: 1 };
    controller.set_controller_enabled(pll, false).unwrap();
    assert_eq!(missing(&mut controller, &needs), needs);
}

#[test]
fn a_requirement_costs_only_the_reads_it_needs() {
    let mock = mock(-1.0).build();
    let obs = mock.observations();
    let mut controller = GuardedController::new(Box::new(mock));
    controller.unmet(&[Requirement::FeedbackOn]).unwrap();
    // The mock reads whether a loop is on through `read_controller` too.
    for read in ["read_controller", "get_bias", "scan_status"] {
        assert!(!obs.lock().called(read), "{read}");
    }
    controller.unmet(&[Requirement::ScanIdle]).unwrap();
    assert!(obs.lock().called("scan_status"));
    assert!(!obs.lock().called("read_controller"));
}

#[test]
fn a_tip_that_touched_the_surface_is_not_known_to_be_sharp() {
    let look: [fn(&mut GuardedController); 2] = [
        |c| assert_eq!(c.check_contact().unwrap(), Contact::Suspected),
        |c| c.report_contact(true),
    ];
    for look in look {
        let mut controller = freq_shift_says(mock(-100.0));
        controller.set_tip(TipCondition::Sharp);
        look(&mut controller);
        // Coming free again does not make it sharp.
        controller.report_contact(false);
        assert_eq!(controller.state().tip, None);
    }

    let mut controller = freq_shift_says(mock(-1.0));
    controller.set_tip(TipCondition::Sharp);
    controller.check_contact().unwrap();
    assert_eq!(controller.state().tip, Some(TipCondition::Sharp));
}
