//! What the guarded controller remembers about the tip, and how it looks for
//! contact.

use std::time::Duration;

use nanonis_rs::motor::MotorDisplacement;
use rusty_tip::SignalIndex;
use rusty_tip::controllers::ControllerId;
use rusty_tip::guarded::{Contact, CurrentContact, FreqShiftContact, GuardedController};
use rusty_tip::machine_state::{Engagement, TipCondition};
use rusty_tip::mock_controller::{FaultKind, MockController, MockControllerBuilder, models};
use rusty_tip::spm_controller::{SpmController, ZControllerStatus, ZHomeMode};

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
    assert_eq!(controller.state().contact_suspected, None);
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
    controller.refresh(Some(FREQ_SHIFT)).unwrap();
    assert!(controller.state().last_feedback_z_m.is_some());
    controller.withdraw(true, WAIT).unwrap();
    assert_eq!(controller.state().last_feedback_z_m, None);

    let mut controller = engaged();
    controller.refresh(Some(FREQ_SHIFT)).unwrap();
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
    assert_eq!(controller.state().contact_suspected, Some(true));

    let mut controller = freq_shift_says(mock(-1.0));
    assert_eq!(controller.check_contact().unwrap(), Contact::Clear);
    assert_eq!(controller.state().contact_suspected, Some(false));
}

/// With the PLL off the shift is a number without a meaning.
#[test]
fn a_shift_without_the_pll_says_nothing() {
    let mut controller = freq_shift_says(mock(-1.0));
    controller
        .set_controller_enabled(ControllerId::PllPhase { modulator: 1 }, false)
        .unwrap();
    assert_eq!(controller.check_contact().unwrap(), Contact::Unknown);
    assert_eq!(controller.state().contact_suspected, None);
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
    assert_eq!(controller.state().contact_suspected, None);

    let mut controller = freq_shift_says(mock(-100.0));
    controller.check_contact().unwrap();
    controller.withdraw(true, WAIT).unwrap();
    assert_eq!(controller.state().contact_suspected, Some(true));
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
        |c| c.refresh(Some(FREQ_SHIFT)).unwrap(),
        |c| assert_eq!(c.z_controller_status().unwrap(), ZControllerStatus::SafeTip),
    ];
    for look in look {
        let mock = mock(-1.0).build();
        let obs = mock.observations();
        let mut controller = GuardedController::new(Box::new(mock));
        controller.auto_approach(true, WAIT).unwrap();
        controller.refresh(Some(FREQ_SHIFT)).unwrap();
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
    controller.refresh(Some(FREQ_SHIFT)).unwrap();
    assert_eq!(controller.state().last_feedback_z_m, None);

    while controller.auto_approach_running().unwrap() {}
    controller.refresh(Some(FREQ_SHIFT)).unwrap();
    assert!(controller.state().last_feedback_z_m.is_some());
}
