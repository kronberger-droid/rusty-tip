//! The pickup routine on the mock, from landing to its end.

mod common;

use std::cell::Cell;
use std::sync::Arc;

use nanonis_rs::Position;

use common::{CURRENT, FREQ_SHIFT, Fixed, Z, guarded, inert, middle, plain, recorded};
use rusty_tip::analyzer::cuox_mask::CuoxMaskFinder;
use rusty_tip::analyzer::rows::{Band, RowFinder};
use rusty_tip::config::{AppConfig, ContactSignal};
use rusty_tip::event::{Event, EventAccumulator, Observer};
use rusty_tip::fingerprint::{FingerprintConfig, FingerprintEnd};
use rusty_tip::limits::Limits;
use rusty_tip::machine_state::{Requirement, TipCondition, TowardSurface};
use rusty_tip::mock_controller::{
    DipOdds, DipRules, MockController, MockObservations, SurfaceScenario,
};
use rusty_tip::pickup::{
    CloseUpEvent, DipEvent, EndEvent, Pickup, PickupConfig, PickupEnd, PickupSignals, State,
    StateEvent,
};
use rusty_tip::routine::{Outcome, run_routine};
use rusty_tip::shutdown::ShutdownFlag;
use rusty_tip::spm_error::SpmError;

fn config() -> PickupConfig {
    PickupConfig {
        scan_size_m: 20e-9,
        scan_pixels: 64,
        // The band of 20 nm has room for four.
        max_spots: Some(3),
        settle_ms: 0,
        ramp_ms: 0,
        ..PickupConfig::default()
    }
}

struct Run {
    result: Result<Outcome, SpmError>,
    end: Option<PickupEnd>,
    /// What the next routine of the job is told about the tip.
    tip: Option<TipCondition>,
    obs: MockObservations,
    states: Vec<State>,
    log: Arc<EventAccumulator>,
}

struct Setup {
    scenario: SurfaceScenario,
    config: PickupConfig,
    finder: Box<dyn RowFinder>,
    toward: TowardSurface,
    max_dip_m: Option<f64>,
    sharp: bool,
    /// Have the guard go by the current, and take this one for contact.
    contact_current_a: Option<f64>,
    noise_hz: f64,
    /// Ask for a stop once this line of a fingerprint is logged.
    stop_at_line: Option<usize>,
}

/// Asks for a stop when a line of the fingerprint is logged.
struct StopAt {
    line: usize,
    shutdown: ShutdownFlag,
}

impl Observer for StopAt {
    fn on_event(&self, event: &Event) {
        let line = event.read::<rusty_tip::fingerprint::LineEvent>();
        if line.is_some_and(|line| line.line == self.line) {
            self.shutdown.request();
        }
    }
}

impl Setup {
    fn new(dips: DipRules) -> Self {
        Self {
            scenario: plain().dips(dips),
            config: config(),
            finder: middle(64),
            toward: TowardSurface::Decreasing,
            max_dip_m: Some(800e-12),
            sharp: true,
            contact_current_a: None,
            noise_hz: 0.0,
            stop_at_line: None,
        }
    }

    fn run(self) -> Run {
        let mut app = AppConfig::default();
        app.safety.z_toward_surface = self.toward;
        if self.contact_current_a.is_some() {
            app.safety.contact_check = ContactSignal::Current;
            app.safety.contact_current_a = self.contact_current_a;
        }
        // The waits between retries are real time.
        app.tip_prep.signal_stability.read_retry_count = 0;
        let mock = MockController::builder()
            .freq_shift_index(FREQ_SHIFT)
            .surface(Z, self.scenario)
            .sample_noise_hz(self.noise_hz)
            .z_toward_surface(self.toward)
            .build();
        let obs = mock.observations();
        let mut controller = guarded(mock, &app.safety, self.max_dip_m);
        if self.sharp {
            controller.set_tip(TipCondition::Sharp);
        }
        let (log, mut events) = recorded();
        let shutdown = ShutdownFlag::new();
        if let Some(line) = self.stop_at_line {
            let shutdown = shutdown.clone();
            events.add_observer(Box::new(StopAt { line, shutdown }));
        }
        let signals = PickupSignals {
            z: Z,
            freq_shift: FREQ_SHIFT,
            current: CURRENT,
        };
        let mut pickup = Pickup::new(&app, self.config, signals, &*self.finder).unwrap();
        let result = run_routine(&mut controller, &events, &shutdown, &mut pickup);
        let obs = obs.lock().clone();
        Run {
            result,
            end: pickup.end(),
            tip: controller.state().tip,
            obs,
            states: log.custom::<StateEvent>().iter().map(|e| e.state).collect(),
            log,
        }
    }
}

fn depths_pm(obs: &MockObservations) -> Vec<i64> {
    let pm = |m: f64| (m * 1e12).round() as i64;
    obs.dips.iter().map(|dip| pm(dip.depth_m)).collect()
}

/// Whichever way Z counts: the wrong sign would never reach the surface.
#[test]
fn a_dip_that_picks_up_is_checked_and_passes() {
    for toward in [TowardSurface::Decreasing, TowardSurface::Increasing] {
        let run = Setup {
            toward,
            ..Setup::new(DipRules {
                pickup: DipOdds::always(1.0),
                ..inert()
            })
        }
        .run();
        assert_eq!(run.result.unwrap(), Outcome::Completed, "{toward:?}");
        assert_eq!(run.end, Some(PickupEnd::Passed));
        // Not told apart from a Cu tip, so not claimed.
        assert_eq!(run.tip, None);
        let first = State::Dip {
            site: 0,
            of: 3,
            dip: 0,
        };
        assert_eq!(
            run.states,
            [State::Overview { area: 0 }, first, State::Check]
        );
        assert_eq!(depths_pm(&run.obs), [400]);
        assert!(run.obs.dips[0].in_band);
        assert_eq!(run.obs.tip, Some(TipCondition::Oxygen));
        // On the band, 16 of 64 pixels wide, and off the mark in its middle.
        let close_up = &run.log.custom::<CloseUpEvent>()[0];
        assert!((close_up.width_m - 9e-9).abs() < 1e-14, "{close_up:?}");
        assert!(close_up.x_m.abs() < 1e-14 && close_up.angle_deg == 0.0);
        assert!((close_up.y_m - run.obs.dips[0].position.y).abs() >= 4e-9);
    }
}

#[test]
fn misses_go_deeper_then_to_the_next_spot() {
    let run = Setup::new(inert()).run();
    let end = run.end.unwrap();
    assert_eq!(end, PickupEnd::NoChange);
    assert_eq!(run.result.unwrap(), Outcome::NotReached(end.reason()));
    let spot = [400, 500, 600, 700, 800];
    assert_eq!(depths_pm(&run.obs), [spot, spot, spot].concat());
    // Every one into fresh rows, and not into the mark of one before.
    assert!(run.obs.dips.iter().all(|dip| dip.touched && dip.in_band));
}

/// A band that ends in the image. The mock's own goes on past it, so where
/// the dips go is counted here.
#[test]
fn a_short_band_gets_as_many_spots_as_it_has_room_for() {
    let on_band_of = |length_nm: f64| {
        let half = length_nm / 20.0 * 64.0 / 2.0;
        let run = Setup {
            finder: Box::new(Fixed(vec![Band {
                from: (32.0, 32.0 - half),
                to: (32.0, 32.0 + half),
                width: 16.0,
            }])),
            config: PickupConfig {
                max_areas: 1,
                ..config()
            },
            ..Setup::new(inert())
        }
        .run();
        for (i, dip) in run.obs.dips.iter().enumerate() {
            assert!(dip.position.y.abs() < length_nm * 0.5e-9, "{dip:?}");
            assert!(dip.in_band, "into the mark of an earlier one: {i}");
        }
        (run.end.unwrap(), run.obs.dips.len())
    };
    assert_eq!(on_band_of(4.0), (PickupEnd::NoBands, 0));
    assert_eq!(on_band_of(6.0), (PickupEnd::NoChange, 5));
    assert_eq!(on_band_of(11.0), (PickupEnd::NoChange, 10));
    assert_eq!(on_band_of(16.0), (PickupEnd::NoChange, 15));
}

/// The gates let 1.5 Hz of scatter through. An unchanged tip is in range, so
/// nothing after the dip would stop it.
#[test]
fn noise_does_not_pass_for_a_change() {
    for noise_hz in [1.0, 1.4] {
        let run = Setup {
            noise_hz,
            ..Setup::new(inert())
        }
        .run();
        assert_eq!(run.end, Some(PickupEnd::NoChange), "{noise_hz}");
    }
}

#[test]
fn a_damaged_tip_goes_back_to_tip_prep() {
    let damaging = |stays_railed| {
        let run = Setup::new(DipRules {
            damage: DipOdds::always(1.0),
            stays_railed,
            ..inert()
        })
        .run();
        assert!(run.log.custom::<EndEvent>()[0].needs_tip_prep);
        assert!(run.log.custom::<CloseUpEvent>().is_empty());
        assert!(run.obs.withdraw_count > 0);
        assert_eq!(run.tip, Some(TipCondition::Damaged));
        (run.end.unwrap(), run.states.len())
    };
    assert_eq!(damaging(0.0), (PickupEnd::OutOfRange, 3));
    // Contact is noticed right after the dip, without another scan.
    assert_eq!(damaging(1.0), (PickupEnd::Contact, 2));
}

/// The check right before the dip sees what the reading before it did not.
#[test]
fn a_dip_refused_for_contact_is_contact_and_no_error() {
    let run = Setup {
        contact_current_a: Some(1e-12),
        ..Setup::new(inert())
    }
    .run();
    assert_eq!(run.end, Some(PickupEnd::Contact), "{:?}", run.result);
    assert!(run.result.is_ok());
    assert!(run.obs.dips.is_empty());
    assert!(run.log.custom::<DipEvent>().is_empty());
    assert_eq!(run.tip, Some(TipCondition::Damaged));
}

#[test]
fn without_a_band_it_moves_on_and_gives_up() {
    let mut setup = Setup {
        finder: Box::new(Fixed(Vec::new())),
        ..Setup::new(inert())
    };
    setup.config.max_areas = 2;
    let run = setup.run();
    assert_eq!(run.end, Some(PickupEnd::NoBands));
    let areas: Vec<State> = (0..2).map(|area| State::Overview { area }).collect();
    assert_eq!(run.states, areas);
    assert!(run.obs.dips.is_empty());
    assert_eq!(run.tip, Some(TipCondition::Sharp), "nothing was done to it");
}

/// Before it scans, and not at the first dip that goes too far.
#[test]
fn a_limit_tighter_than_the_deepest_dip_ends_it_at_once() {
    for max_dip_m in [None, Some(700e-12)] {
        let run = Setup {
            max_dip_m,
            ..Setup::new(inert())
        }
        .run();
        assert!(matches!(run.result, Err(SpmError::Refused(_))));
        assert!(run.states.is_empty());
        assert!(run.obs.dips.is_empty());
    }
}

#[test]
fn it_does_not_start_without_a_sharp_tip() {
    let run = Setup {
        sharp: false,
        ..Setup::new(inert())
    }
    .run();
    let Err(SpmError::NotReady(missing)) = run.result else {
        panic!("{:?}", run.result);
    };
    assert_eq!(missing.missing, [Requirement::TipSharp]);
}

#[test]
fn the_log_has_every_dip_with_the_shift_around_it() {
    let run = Setup::new(DipRules {
        pickup: DipOdds::always(1.0),
        ..inert()
    })
    .run();
    let dips = run.log.custom::<DipEvent>();
    assert_eq!(dips.len(), 1);
    assert!((dips[0].depth_m - 400e-12).abs() < 1e-15);
    // Cu and O tips of the plain scenario.
    assert!(dips[0].before_hz.iter().all(|hz| *hz > -0.7));
    assert!(dips[0].after_hz.iter().all(|hz| *hz < -1.9));
}

/// With the finder `o-tip` uses, on rows that run at an angle: a mix-up of the
/// axes would miss the band. Where Z counts toward the surface the image is
/// upside down, and the Cu between two bands would look like one.
#[test]
fn a_found_band_is_where_the_tip_dips() {
    for toward in [TowardSurface::Decreasing, TowardSurface::Increasing] {
        let mut scenario = SurfaceScenario::default().dips(inert());
        scenario.surface.rows_angle_deg = 60.0;
        let mut setup = Setup {
            scenario,
            finder: Box::new(CuoxMaskFinder::default()),
            toward,
            ..Setup::new(inert())
        };
        setup.config.scan_pixels = 256;
        let run = setup.run();
        assert!(!run.obs.dips.is_empty(), "{toward:?}: {:?}", run.end);
        for dip in &run.obs.dips {
            assert!(dip.in_band, "{toward:?}: {dip:?}");
        }
        // One band runs through the origin, where a mix-up would not show.
        let off_axes = |p: &Position| p.x.abs() > 1e-9 && p.y.abs() > 1e-9;
        assert!(run.obs.dips.iter().any(|dip| off_axes(&dip.position)));
    }
}

/// Finds the band in the overview, and fails on the scan after the dip.
struct FailsLater(Cell<bool>);

impl RowFinder for FailsLater {
    fn find(&self, rows: &[Vec<f32>], m_per_px: f64) -> Result<Vec<Band>, SpmError> {
        if self.0.replace(true) {
            return Err(SpmError::Workflow("no rows today".into()));
        }
        middle(64).find(rows, m_per_px)
    }
}

/// Its place is only logged so far, so it may not cost the tip.
#[test]
fn a_tip_that_passed_stays_passed_without_a_place_for_the_close_up() {
    let run = Setup {
        finder: Box::new(FailsLater(Cell::new(false))),
        ..Setup::new(DipRules {
            pickup: DipOdds::always(1.0),
            ..inert()
        })
    }
    .run();
    assert_eq!(run.result.unwrap(), Outcome::Completed);
    assert_eq!(run.end, Some(PickupEnd::Passed));
    assert!(run.log.custom::<CloseUpEvent>().is_empty());
}

#[test]
fn the_scans_go_at_the_speed_set_and_the_old_one_is_put_back() {
    let speeds = |scan_speed_m_s| {
        let run = Setup {
            config: PickupConfig {
                scan_speed_m_s,
                max_areas: 1,
                ..config()
            },
            finder: Box::new(Fixed(vec![])),
            ..Setup::new(inert())
        }
        .run();
        let set = run.log.all().into_iter().filter_map(|event| match event {
            Event::ActionStarted { action, params, .. } if action == "scan_speed_set" => {
                params["forward_linear_speed_m_s"].as_f64()
            }
            _ => None,
        });
        let set: Vec<f64> = set.map(|m_s| (m_s * 1e9).round()).collect();
        assert!(run.obs.first_index("scan_speed_set") < run.obs.first_index("scan_action"));
        set
    };
    assert_eq!(speeds(Some(50e-9)), [50.0, 5.0]);
    assert!(speeds(None).is_empty());
}

/// For a job that has hours of tip prep to do first.
#[test]
fn every_limit_it_would_run_into_is_known_beforehand() {
    let app = AppConfig::default();
    let signals = PickupSignals {
        z: Z,
        freq_shift: FREQ_SHIFT,
        current: CURRENT,
    };
    let finder = middle(64);
    let pickup = Pickup::new(&app, config(), signals, &*finder).unwrap();
    let mut controller = guarded(MockController::builder().build(), &app.safety, None);
    let enough = Limits {
        max_dip_m: Some(800e-12),
        ..Limits::default()
    };
    let mut allowed = |limits: Limits| {
        controller.set_limits(limits, TowardSurface::Decreasing);
        pickup.check_limits(&controller).is_ok()
    };
    assert!(allowed(enough.clone()));
    let too_tight: [fn(&mut Limits); 6] = [
        |l| l.max_dip_m = Some(700e-12),
        |l| l.max_bias_v = Some(0.1),
        |l| l.min_bias_v = Some(0.3),
        |l| l.max_pulse_v = Some(0.1),
        |l| l.z_setpoint = Some([1e-12, 50e-12]),
        |l| l.max_coarse_steps = Some(2),
    ];
    for tighten in too_tight {
        let mut limits = enough.clone();
        tighten(&mut limits);
        assert!(!allowed(limits.clone()), "{limits:?}");
    }
}

/// Takes a fingerprint of a tip the check passed, in a close-up long enough
/// for every step. As short a one as there is, a step every period to
/// 320 pm, so that the band of 20 nm has room for dips beside it.
fn with_fingerprint(dips: DipRules) -> Setup {
    let mut setup = Setup::new(dips);
    setup.config.close_up_height_m = 8.4e-9;
    setup.config.fingerprint = Some(FingerprintConfig {
        max_approach_m: 320e-12,
        rest_periods: 1,
        settle_ms: 0,
        ..FingerprintConfig::default()
    });
    setup
}

/// Two spots, since one end of the band is kept for the close-up.
const PICKED_UP: [State; 4] = [
    State::Overview { area: 0 },
    State::Dip {
        site: 0,
        of: 2,
        dip: 0,
    },
    State::Check,
    State::Fingerprint,
];

fn picks_up() -> DipRules {
    DipRules {
        pickup: DipOdds::always(1.0),
        ..inert()
    }
}

#[test]
fn a_tip_the_oxygen_repels_passes_as_an_oxygen_tip() {
    let run = with_fingerprint(picks_up()).run();
    assert_eq!(run.result.unwrap(), Outcome::Completed);
    assert_eq!(run.end, Some(PickupEnd::Passed));
    assert_eq!(run.states, PICKED_UP);
    assert_eq!(run.tip, Some(TipCondition::Oxygen));
    // Taken where the close-up was placed, with the tip still landed.
    let close_up = &run.log.custom::<CloseUpEvent>()[0];
    assert!((close_up.height_m - 8.4e-9).abs() < 1e-14, "{close_up:?}");
    let check = run.obs.last_index("auto_approach");
    assert!(check < run.obs.last_index("scan_action"));
}

/// Another metal tip, which the dip changed all the same.
#[test]
fn a_metal_tip_is_told_apart_and_stays_sharp() {
    // The mock's dips make no metal tip on a band, so the O atom is lost
    // right before the check scan.
    let mut setup = with_fingerprint(picks_up());
    setup.scenario = setup.scenario.tip_change(1, 0, TipCondition::Sharp);
    let run = setup.run();
    let end = PickupEnd::NotOxygen;
    assert_eq!(run.end, Some(end));
    assert_eq!(run.result.unwrap(), Outcome::NotReached(end.reason()));
    assert_eq!(run.states.last(), Some(&State::Fingerprint));
    assert_eq!(run.obs.tip, Some(TipCondition::Sharp));
    assert_eq!(run.tip, Some(TipCondition::Sharp));
    assert!(end.dips_again() && !end.needs_tip_prep());
    assert!(run.obs.dips[0].in_band);
}

/// Picks up at 800 pm, the fifth dip of a spot.
fn picks_up_deep() -> DipRules {
    DipRules {
        pickup: DipOdds {
            from: (700e-12, 0.0),
            to: (800e-12, 1.0),
        },
        ..inert()
    }
}

/// The new tip is scanned again, and its fingerprint taken somewhere else
/// if the band has room for that: beside one dip it has, beside five not.
#[test]
fn a_tip_that_changes_in_its_fingerprint_is_checked_again() {
    a_tip_changes_in_its_fingerprint(picks_up(), true);
    a_tip_changes_in_its_fingerprint(picks_up_deep(), false);
}

fn a_tip_changes_in_its_fingerprint(dips: DipRules, elsewhere: bool) {
    let mut setup = with_fingerprint(dips);
    // Overview, check, and then the fingerprint.
    setup.scenario = setup.scenario.tip_change(2, 102, TipCondition::Oxygen);
    let run = setup.run();
    assert_eq!(run.end, Some(PickupEnd::Passed));
    let again = [State::Check, State::Fingerprint];
    assert!(
        run.states.ends_with(&[again, again].concat()),
        "{:?}",
        run.states
    );
    let ends = run.log.custom::<rusty_tip::fingerprint::EndEvent>();
    let ends: Vec<_> = ends.iter().map(|e| e.end).collect();
    assert_eq!(ends, [FingerprintEnd::TipChange, FingerprintEnd::Repulsion]);
    let [first, second] = &run.log.custom::<CloseUpEvent>()[..] else {
        panic!("two close-ups");
    };
    let moved = (first.y_m - second.y_m).abs() > 1e-10;
    assert_eq!(moved, elsewhere, "{first:?} {second:?}");
}

#[test]
fn a_tip_that_changes_in_every_fingerprint_needs_tip_prep() {
    let mut setup = with_fingerprint(picks_up());
    setup.config.max_fingerprints = 1;
    setup.scenario = setup.scenario.tip_change(2, 102, TipCondition::Oxygen);
    let run = setup.run();
    assert_eq!(run.end, Some(PickupEnd::Unstable));
    assert!(PickupEnd::Unstable.needs_pulse());
    assert_eq!(run.tip, Some(TipCondition::Damaged));
}

#[test]
fn a_stop_request_in_the_fingerprint_closes_the_loop_before_the_withdraw() {
    let mut setup = with_fingerprint(picks_up());
    setup.stop_at_line = Some(120);
    let run = setup.run();
    assert_eq!(run.result.unwrap(), Outcome::StoppedByUser);
    assert_eq!(run.end, None);
    assert!(!run.obs.scan_running);
    let back = run.obs.last_index("set_z_position");
    let closed = run.obs.last_index("set_controller_enabled");
    assert!(back < closed && closed < run.obs.last_index("withdraw"));
    assert_eq!(run.obs.bias, -0.2);
}

#[test]
fn a_close_up_too_short_for_the_fingerprint_is_refused() {
    let mut setup = with_fingerprint(inert());
    setup.config.close_up_height_m = 6e-9;
    let error = setup.config.validate().unwrap_err();
    assert!(error.contains("8.3 nm"), "{error}");
}

/// The deepest dip of a spot is the fifth, 4 nm along the band from the
/// first. The close-up still has a stretch of the band no dip has marked.
#[test]
fn every_dip_of_a_spot_leaves_room_for_the_fingerprint() {
    let run = with_fingerprint(picks_up_deep()).run();
    assert_eq!(depths_pm(&run.obs), [400, 500, 600, 700, 800]);
    assert_eq!(run.end, Some(PickupEnd::Passed));
    assert_eq!(run.tip, Some(TipCondition::Oxygen));
}

/// The bands of the check scan are not found, so there is no place for it.
#[test]
fn a_tip_without_a_place_for_its_fingerprint_is_unverified() {
    let mut setup = with_fingerprint(picks_up());
    setup.finder = Box::new(FailsLater(Cell::new(false)));
    let run = setup.run();
    assert_eq!(run.end, Some(PickupEnd::Unverified));
    // Finished all the same: the tip is left as it is.
    assert_eq!(run.result.unwrap(), Outcome::Completed);
    assert_eq!(run.tip, None, "nothing is claimed about it");
    assert_eq!(run.obs.count("scan_action"), 2, "overview and check");
}
