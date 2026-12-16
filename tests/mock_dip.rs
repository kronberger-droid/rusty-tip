//! What a dip does to the tip of the mock, and how that shows: in the live
//! signals, in the next scan and on the surface.

mod common;

use std::time::Duration;

use common::{CURRENT, FREQ_SHIFT, WAIT, Z, plain, record};
use nanonis_rs::motor::MotorDisplacement;
use rusty_tip::controllers::ControllerId;
use rusty_tip::machine_state::{TipCondition, TowardSurface};
use rusty_tip::mock_controller::{
    DipOdds, DipRules, MockController, MockControllerBuilder, MockDip, SurfaceScenario, models,
};
use rusty_tip::spm_controller::{SpmController, ZHomeMode};
use rusty_tip::{MotorDirection, Position, ScanFrame, SignalIndex, TipShaperConfig};

/// On the bare Cu between two bands.
const BARE: Position = Position { x: 4.5e-9, y: 0.0 };

/// A dip changes nothing unless a test says so.
fn inert() -> DipRules {
    DipRules {
        pickup: DipOdds::always(0.0),
        damage: DipOdds::always(0.0),
        new_apex: 0.0,
        lose_oxygen: 0.0,
        stays_railed: 0.0,
        ..DipRules::default()
    }
}

fn scenario(dips: DipRules) -> SurfaceScenario {
    plain().dips(dips)
}

fn builder(scenario: SurfaceScenario) -> MockControllerBuilder {
    MockController::builder()
        .freq_shift_index(FREQ_SHIFT)
        .surface(Z, scenario)
}

/// The plan's dip: 300 pm away, then toward the surface until `depth_m` past
/// where it began. `away` is the sign of Z away from the surface.
fn dip_config(depth_m: f64, away: f64) -> TipShaperConfig {
    TipShaperConfig {
        switch_off_delay: Duration::ZERO,
        change_bias: false,
        bias_v: 0.0,
        tip_lift_m: (away * 300e-12) as f32,
        lift_time_1: Duration::ZERO,
        bias_lift_v: 0.0,
        bias_settling_time: Duration::ZERO,
        lift_height_m: (-away * (300e-12 + depth_m)) as f32,
        lift_time_2: Duration::ZERO,
        end_wait_time: Duration::ZERO,
        restore_feedback: true,
    }
}

fn dip(mock: &mut MockController, depth_m: f64) -> MockDip {
    mock.tip_shaper(&dip_config(depth_m, 1.0), true, WAIT)
        .unwrap();
    *mock.observations().lock().dips.last().unwrap()
}

fn tip(mock: &MockController) -> TipCondition {
    mock.observations().lock().tip.unwrap()
}

fn freq_shift(mock: &mut MockController) -> f64 {
    mock.read_signal(FREQ_SHIFT, true).unwrap()
}

fn scan(mock: &mut MockController, signal: SignalIndex) -> Vec<Vec<f32>> {
    record(mock, 256, 256);
    common::scan(mock, signal)
}

fn mean(frame: &[Vec<f32>]) -> f64 {
    let values = frame.iter().flatten();
    values.clone().map(|v| f64::from(*v)).sum::<f64>() / values.count() as f64
}

#[test]
fn oxygen_is_picked_up_from_a_row_and_shows_everywhere() {
    let mut mock = builder(scenario(DipRules {
        pickup: DipOdds::always(1.0),
        ..inert()
    }))
    .build();
    let before = freq_shift(&mut mock);

    let dip = dip(&mut mock, 400e-12);
    assert!(dip.touched && dip.in_band && dip.changed);
    assert!((dip.depth_m - 400e-12).abs() < 1e-15);
    assert_eq!(
        (dip.before, dip.after),
        (TipCondition::Sharp, TipCondition::Oxygen)
    );

    // The scan and the live signal are of one tip.
    let live = freq_shift(&mut mock);
    assert!(live < before, "{live} after {before}");
    let scanned = mean(&scan(&mut mock, FREQ_SHIFT));
    assert!(
        (scanned - live).abs() < 0.1 * live.abs(),
        "{scanned}, {live}"
    );
    let observed = mock.observations();
    let observed = observed.lock();
    assert!(
        observed
            .scanned_tips
            .iter()
            .all(|t| *t == TipCondition::Oxygen)
    );
}

#[test]
fn a_dip_that_stops_short_does_nothing() {
    let mut mock = builder(scenario(DipRules {
        pickup: DipOdds::always(1.0),
        ..inert()
    }))
    .build();
    let dip = dip(&mut mock, 300e-12);
    assert!(!dip.touched && !dip.changed);
    assert_eq!(tip(&mock), TipCondition::Sharp);
}

#[test]
fn bare_copper_gives_no_oxygen_but_may_give_another_apex() {
    let mut mock = builder(scenario(DipRules {
        pickup: DipOdds::always(1.0),
        new_apex: 1.0,
        ..inert()
    }))
    .build();
    mock.set_position(BARE, true).unwrap();
    let before = mock.observations().lock().tip_look;
    let dip = dip(&mut mock, 400e-12);
    assert!(dip.touched && !dip.in_band && dip.changed);
    assert_eq!(tip(&mock), TipCondition::Sharp);
    assert_ne!(mock.observations().lock().tip_look, before);
}

#[test]
fn one_dip_too_many_can_lose_the_oxygen() {
    let rules = DipRules {
        lose_oxygen: 1.0,
        ..inert()
    };
    let mut mock = builder(scenario(rules).tip(TipCondition::Oxygen)).build();
    dip(&mut mock, 400e-12);
    assert_eq!(tip(&mock), TipCondition::Sharp);
}

/// How often one dip of this depth ends in this condition, with the rules a
/// run has by default.
fn share(depth_m: f64, outcome: TipCondition) -> f64 {
    const RUNS: u64 = 1000;
    let hits = (1..=RUNS)
        .filter(|seed| {
            let mut mock = builder(SurfaceScenario::default())
                .noise_seed(*seed)
                .build();
            dip(&mut mock, depth_m).after == outcome
        })
        .count();
    hits as f64 / RUNS as f64
}

#[test]
fn deeper_pays_off_until_it_damages_the_tip() {
    let shallow = share(400e-12, TipCondition::Oxygen);
    assert!((0.15..0.25).contains(&shallow), "{shallow}");
    assert_eq!(share(400e-12, TipCondition::Damaged), 0.0);
    let deep = share(650e-12, TipCondition::Oxygen);
    assert!(deep > 2.0 * shallow, "{deep}");
    let too_deep = share(1000e-12, TipCondition::Oxygen);
    assert!(too_deep < shallow, "{too_deep}");
}

#[test]
fn the_shift_rails_while_the_tip_is_in_and_comes_back_with_it() {
    let mut mock = builder(scenario(inert())).build();
    let limit = mock.pll_limit_hz().unwrap();
    let free = freq_shift(&mut mock);
    mock.set_controller_enabled(ControllerId::Z, false).unwrap();

    mock.set_z_position(-200e-12).unwrap();
    let nearer = freq_shift(&mut mock);
    assert!(nearer < free && nearer > -limit, "{nearer}");
    for z_pm in [-380.0, -450.0, -420.0] {
        mock.set_z_position(z_pm * 1e-12).unwrap();
        assert_eq!(freq_shift(&mut mock).abs(), limit);
    }
    mock.set_controller_enabled(ControllerId::Z, true).unwrap();
    assert!((freq_shift(&mut mock) - free).abs() < 1e-9);

    // However many steps it took, that was one touch.
    let observed = mock.observations();
    let dips = observed.lock().dips.clone();
    assert_eq!(dips.len(), 1);
    assert!((dips[0].depth_m - 450e-12).abs() < 1e-15);

    assert_eq!(
        mock.z_position().unwrap(),
        0.0,
        "back where the loop holds it"
    );
}

fn stuck() -> MockController {
    let mut mock = builder(scenario(DipRules {
        damage: DipOdds::always(1.0),
        stays_railed: 1.0,
        ..inert()
    }))
    .sample_noise_hz(0.2)
    .build();
    dip(&mut mock, 700e-12);
    mock
}

/// The frozen reading the contact guard looks for: no scatter at all.
#[test]
fn a_damaged_tip_can_stay_in_contact() {
    let mut mock = stuck();
    let limit = mock.pll_limit_hz().unwrap();
    let samples = mock.read_signal_samples(FREQ_SHIFT, 50).unwrap();
    assert!(samples.iter().all(|v| v.abs() == limit));
}

#[test]
fn backing_off_or_withdrawing_ends_the_contact() {
    let mut mock = stuck();
    mock.set_controller_enabled(ControllerId::Z, false).unwrap();
    mock.set_z_position(3e-9).unwrap();
    mock.set_controller_enabled(ControllerId::Z, true).unwrap();
    let limit = mock.pll_limit_hz().unwrap();
    assert!(freq_shift(&mut mock).abs() < limit);
    assert_eq!(tip(&mock), TipCondition::Damaged);

    let mut mock = stuck();
    mock.withdraw(true, WAIT).unwrap();
    mock.auto_approach(true, WAIT).unwrap();
    assert!(freq_shift(&mut mock).abs() < limit);
}

/// A depth with the wrong sign is the mistake that costs a tip, so it has to
/// show in the mock.
#[test]
fn z_counts_the_way_it_was_told_to() {
    for (toward, away) in [
        (TowardSurface::Decreasing, 1.0),
        (TowardSurface::Increasing, -1.0),
    ] {
        let mut mock = builder(scenario(inert()))
            .z_toward_surface(toward)
            .loop_model(Z, CURRENT, None)
            .build();
        // Meant for the other kind of instrument: 300 pm in, then out.
        mock.tip_shaper(&dip_config(400e-12, -away), true, WAIT)
            .unwrap();
        let wrong = *mock.observations().lock().dips.last().unwrap();
        assert!(!wrong.touched, "{toward:?}");
        mock.tip_shaper(&dip_config(400e-12, away), true, WAIT)
            .unwrap();
        let right = *mock.observations().lock().dips.last().unwrap();
        assert!(right.touched, "{toward:?}");

        // The same goes for what is read and written.
        let held = mock.z_position().unwrap();
        let read = mock.read_signal(Z, true).unwrap();
        assert!((read - held).abs() < 50e-12, "{read} against {held}");
        mock.withdraw(true, WAIT).unwrap();
        assert!((mock.z_position().unwrap() - held) * away > 1e-7);
        mock.set_z_position(held - away * 400e-12).unwrap();
        assert_eq!(
            freq_shift(&mut mock).abs(),
            mock.pll_limit_hz().unwrap(),
            "{toward:?}"
        );
    }
}

/// The topography turns over with Z: rows stand out toward the tip.
#[test]
fn a_scan_counts_z_the_same_way() {
    let frame = |toward| {
        let mut mock = builder(scenario(inert())).z_toward_surface(toward).build();
        scan(&mut mock, Z)
    };
    let (away, toward) = (
        frame(TowardSurface::Decreasing),
        frame(TowardSurface::Increasing),
    );
    for (a, b) in away.iter().flatten().zip(toward.iter().flatten()) {
        assert_eq!(*a, -b);
    }
}

#[test]
fn a_dip_leaves_a_pit_where_it_hit() {
    let mut mock = builder(scenario(inert())).build();
    mock.scan_frame_set(ScanFrame::new(BARE, 6e-9, 6e-9, 0.0))
        .unwrap();
    let before = scan(&mut mock, Z);
    mock.set_position(BARE, true).unwrap();
    dip(&mut mock, 500e-12);
    let after = scan(&mut mock, Z);

    // 256 pixels on 6 nm: the pit is in the middle, and only there.
    assert!(after[128][128] < before[128][128] - 20e-12);
    for (b, a) in before[10].iter().zip(&after[10]) {
        assert!((b - a).abs() < 1e-13);
    }
}

#[test]
fn a_pit_has_no_oxygen_left_and_a_coarse_step_leaves_it_behind() {
    let mut mock = builder(scenario(inert())).build();
    assert!(dip(&mut mock, 400e-12).in_band);
    assert!(!dip(&mut mock, 400e-12).in_band, "that oxygen is gone");
    mock.set_position(Position { x: 0.0, y: 3e-9 }, true)
        .unwrap();
    assert!(dip(&mut mock, 400e-12).in_band, "further along the rows");

    let before = scan(&mut mock, Z);
    mock.move_motor(MotorDirection::ZMinus, 10, true).unwrap();
    assert_eq!(
        scan(&mut mock, Z),
        before,
        "the same place, from further up"
    );
    mock.move_motor(MotorDirection::XPlus, 10, true).unwrap();
    let beside = scan(&mut mock, Z);
    assert_ne!(beside, before);
    let aside = MotorDisplacement { x: 10, y: 0, z: 0 };
    mock.move_motor_3d(aside, true).unwrap();
    assert_ne!(scan(&mut mock, Z), beside);
}

#[test]
fn pulses_make_the_tip_sharp_and_a_dip_takes_over() {
    let scenario = scenario(DipRules {
        pickup: DipOdds::always(1.0),
        ..inert()
    })
    .conditioned_by_pulses((-2.0, 0.0));
    let mut mock = builder(scenario)
        .freq_shift(models::sharpens_after(2, -40.0, -1.0))
        .build();
    assert_eq!(freq_shift(&mut mock), -40.0);
    assert_eq!(tip(&mock), TipCondition::Damaged);
    for _ in 0..2 {
        mock.bias_pulse(4.0, WAIT, true, true).unwrap();
    }
    assert_eq!(freq_shift(&mut mock), -1.0);
    assert_eq!(tip(&mock), TipCondition::Sharp);

    dip(&mut mock, 400e-12);
    assert_eq!(tip(&mock), TipCondition::Oxygen);
    let oxygen = freq_shift(&mut mock);
    assert_ne!(oxygen, -1.0, "the pulses no longer say what the tip is");
    assert_eq!(tip(&mock), TipCondition::Oxygen);

    mock.bias_pulse(4.0, WAIT, true, true).unwrap();
    assert_eq!(freq_shift(&mut mock), -1.0);
    assert_eq!(tip(&mock), TipCondition::Sharp);
}

/// A scan right after a pulse, with nobody having read the shift.
#[test]
fn a_scan_after_a_pulse_shows_the_tip_the_pulse_made() {
    let scenario = scenario(inert()).conditioned_by_pulses((-2.0, 0.0));
    let mut mock = builder(scenario)
        .freq_shift(models::sharpens_after(1, -40.0, -1.0))
        .build();
    mock.bias_pulse(4.0, WAIT, true, true).unwrap();
    scan(&mut mock, Z);
    let observed = mock.observations();
    assert_eq!(observed.lock().scanned_tips[0], TipCondition::Sharp);
}

/// How the contact guard backs off.
#[test]
fn going_home_frees_a_tip_in_contact() {
    for toward in [TowardSurface::Decreasing, TowardSurface::Increasing] {
        let rules = DipRules {
            damage: DipOdds::always(1.0),
            stays_railed: 1.0,
            ..inert()
        };
        let mut mock = builder(scenario(rules)).z_toward_surface(toward).build();
        let away = match toward {
            TowardSurface::Decreasing => 1.0,
            TowardSurface::Increasing => -1.0,
        };
        mock.tip_shaper(&dip_config(700e-12, away), true, WAIT)
            .unwrap();
        let limit = mock.pll_limit_hz().unwrap();
        assert_eq!(freq_shift(&mut mock).abs(), limit);
        mock.set_z_home(ZHomeMode::Relative, 10e-9).unwrap();
        mock.go_z_home().unwrap();
        assert!(freq_shift(&mut mock).abs() < limit, "{toward:?}");
    }
}

/// Going in by hand right after a pulse, with nobody having read the shift.
#[test]
fn a_dip_after_a_pulse_is_decided_on_the_tip_the_pulse_made() {
    let scenario = scenario(inert()).conditioned_by_pulses((-2.0, 0.0));
    let mut mock = builder(scenario)
        .freq_shift(models::sharpens_after(1, -40.0, -1.0))
        .build();
    freq_shift(&mut mock);
    mock.bias_pulse(4.0, WAIT, true, true).unwrap();
    mock.set_controller_enabled(ControllerId::Z, false).unwrap();
    mock.set_z_position(-400e-12).unwrap();
    mock.set_z_position(0.0).unwrap();
    let observed = mock.observations();
    assert_eq!(observed.lock().dips[0].before, TipCondition::Sharp);
}
