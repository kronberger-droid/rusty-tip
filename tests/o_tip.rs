//! The whole job on the mock: tip prep and pickup in turn.

mod common;

use std::sync::Arc;

use common::{FREQ_SHIFT, Fixed, Z, guarded, inert, middle, plain, recorded};
use rusty_tip::config::AppConfig;
use rusty_tip::controller_types::StabilityConfig;
use rusty_tip::event::{Event, EventAccumulator};
use rusty_tip::guarded::GuardedController;
use rusty_tip::machine_state::TipCondition;
use rusty_tip::mock_controller::{DipOdds, DipRules, MockController, MockObservations, models};
use rusty_tip::o_tip::{OTipConfig, OTipJob, RoundsConfig};
use rusty_tip::pickup::{EndEvent, PickupConfig, PickupEnd};
use rusty_tip::routine::{FinishedEvent, Outcome};
use rusty_tip::session::{Job, JobCx, PresetFiles, Session};
use rusty_tip::shutdown::ShutdownFlag;
use rusty_tip::signal_registry::SignalRegistry;
use rusty_tip::spm_controller::SpmController;
use rusty_tip::spm_error::SpmError;

/// Short waits, two pulses to a sharp tip, and a small scan.
fn config() -> OTipConfig {
    let mut app = AppConfig::default();
    app.tip_prep.sharp_tip_bounds = [-1.5, 0.0];
    app.tip_prep.max_cycles = Some(20);
    app.tip_prep.stability = StabilityConfig {
        check_stability: false,
        bias_steps: 2,
        step_period_ms: 1,
        ..StabilityConfig::default()
    };
    let timing = &mut app.tip_prep.timing;
    timing.post_approach_settle_ms = 0;
    timing.post_reposition_settle_ms = 0;
    timing.post_pulse_settle_ms = 0;
    timing.buffer_clear_wait_ms = 0;
    timing.pulse_width_ms = 0;
    OTipConfig {
        app,
        pickup: PickupConfig {
            scan_pixels: 32,
            max_areas: 1,
            settle_ms: 0,
            ramp_ms: 0,
            ..PickupConfig::default()
        },
        o_tip: RoundsConfig {
            max_rounds: 2,
            max_duration_secs: None,
        },
    }
}

/// Pulses make the tip sharp, and rows are wherever it lands.
fn mock(dips: DipRules) -> MockController {
    let mut scenario = plain().dips(dips).conditioned_by_pulses((-1.5, 0.0));
    scenario.surface.rows_per_band = 18;
    MockController::builder()
        .freq_shift_index(FREQ_SHIFT)
        .freq_shift(models::sharpens_after(2, -40.0, -1.0))
        .surface(Z, scenario)
        .build()
}

struct Run {
    result: Result<Outcome, SpmError>,
    obs: MockObservations,
    log: Arc<EventAccumulator>,
    /// Frame and buffer before and after the job.
    scans: [String; 2],
}

fn run_finished(log: &EventAccumulator) -> usize {
    let finished = |e: &&Event| matches!(e, Event::RunFinished { .. });
    log.all().iter().filter(finished).count()
}

fn scan_settings(controller: &mut GuardedController) -> String {
    let frame = controller.scan_frame_get().unwrap();
    format!("{frame:?} {:?}", controller.scan_buffer_get().unwrap())
}

impl Run {
    /// How the pickup of each round ended.
    fn rounds(&self) -> Vec<PickupEnd> {
        let ends = self.log.custom::<EndEvent>();
        ends.iter().map(|e| e.end).collect()
    }

    /// Which routines ran, in order.
    fn routines(&self) -> Vec<String> {
        let parts = self.log.custom::<FinishedEvent>();
        parts.into_iter().map(|p| p.routine).collect()
    }
}

fn run(dips: DipRules, config: OTipConfig, finder: Box<Fixed>) -> Run {
    let mut mock = mock(dips);
    let obs = mock.observations();
    let registry = SignalRegistry::from_controller(&mut mock).unwrap();
    let mut controller = guarded(mock, &config.app.safety, Some(800e-12));
    let (log, events) = recorded();
    let before = scan_settings(&mut controller);
    let result = OTipJob::new(config).with_finder(finder).run(JobCx {
        controller: &mut controller,
        registry: &registry,
        events: &events,
        shutdown: &ShutdownFlag::new(),
    });
    let obs = obs.lock().clone();
    Run {
        result,
        obs,
        log,
        scans: [before, scan_settings(&mut controller)],
    }
}

/// The tip tip prep made sharp is still known to be when the pickup starts.
#[test]
fn a_blunt_tip_is_sharpened_and_then_picks_up() {
    let mut config = config();
    config.app.tip_prep.stability.check_stability = true;
    let run = run(
        DipRules {
            pickup: DipOdds::always(1.0),
            ..inert()
        },
        config,
        middle(32),
    );
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::Completed);
    assert_eq!(run.rounds(), [PickupEnd::Passed]);
    // The session says that, once, when the job is over.
    assert_eq!(run_finished(&run.log), 0);
    assert_eq!(run.routines(), ["tip_prep", "pickup"]);
    assert_eq!(run.obs.tip, Some(TipCondition::Oxygen));
    assert!(run.obs.last_index("withdraw") > run.obs.last_index("tip_shaper"));
}

#[test]
fn a_tip_the_dip_ruins_goes_back_to_tip_prep() {
    let damaging = DipRules {
        damage: DipOdds::always(1.0),
        ..inert()
    };
    let run = run(damaging, config(), middle(32));
    let Ok(Outcome::NotReached(_)) = run.result else {
        panic!("{:?}", run.result);
    };
    assert_eq!(run.rounds(), [PickupEnd::OutOfRange; 2]);
    let round = ["tip_prep", "pickup"];
    assert_eq!(run.routines(), [round, round].concat());
    // Every round found the tip blunt, and pulsed it sharp again.
    assert!(run.obs.pulses.len() >= 3, "{}", run.obs.pulses.len());
    assert!(run.obs.dips.iter().all(|d| d.before == TipCondition::Sharp));
}

/// The tip is still sharp then, and would come back from tip prep as it was.
#[test]
fn a_tip_no_dip_changes_is_pulsed_once_more() {
    let run = run(inert(), config(), middle(32));
    assert_eq!(run.rounds(), [PickupEnd::NoChange; 2]);
    // Two make the tip sharp, and the third is the one for the second round.
    assert_eq!(run.obs.pulses.len(), 3);
}

/// Tip prep's own range can be wider than the pickup's, and then takes the
/// tip for sharp as it is.
#[test]
fn a_tip_out_of_range_is_pulsed_even_if_tip_prep_finds_it_sharp() {
    let mut config = config();
    config.app.tip_prep.sharp_tip_bounds = [-5.0, 0.0];
    config.pickup.freq_shift_bounds = [-1.5, -0.3];
    let picks_up = DipRules {
        pickup: DipOdds::always(1.0),
        ..inert()
    };
    let run = run(picks_up, config, middle(32));
    assert_eq!(run.rounds(), [PickupEnd::OutOfRange; 2]);
    // Two make the tip sharp, and the third is the one for the second round.
    assert_eq!(run.obs.pulses.len(), 3);
}

/// Tip prep does nothing for a sample without rows. The scan is put back as
/// the operator had it, since tip prep uses it in the rounds there can be.
#[test]
fn without_bands_there_is_no_second_round() {
    let run = run(inert(), config(), Box::new(Fixed(Vec::new())));
    assert_eq!(
        run.result.as_ref().unwrap(),
        &Outcome::NotReached(PickupEnd::NoBands.reason())
    );
    assert_eq!(run.routines(), ["tip_prep", "pickup"]);
    assert_eq!(run.scans[0], run.scans[1]);
    assert!(run.obs.calls.contains(&"scan_frame_set"));
}

#[test]
fn a_tip_prep_that_gives_up_ends_the_job() {
    let mut config = config();
    config.app.tip_prep.max_cycles = Some(1);
    let run = run(inert(), config, middle(32));
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::CycleLimit(1));
    assert_eq!(run.routines(), ["tip_prep"]);
}

/// Over both routines, though neither has a limit of its own.
#[test]
fn the_time_limit_holds_for_the_whole_job() {
    let mut config = config();
    config.o_tip = RoundsConfig {
        max_rounds: 1000,
        max_duration_secs: Some(6),
    };
    let damaging = DipRules {
        damage: DipOdds::always(1.0),
        ..inert()
    };
    let run = run(damaging, config, middle(32));
    let limit = std::time::Duration::from_secs(6);
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::TimedOut(limit));
    assert!(!run.rounds().is_empty());
}

/// A session goes by no limits file here, so no dip is allowed: said before
/// the first pulse. The log ends once, with the job.
#[test]
fn limits_that_forbid_the_dip_end_the_job_before_it_starts() {
    let mut mock = mock(inert());
    let obs = mock.observations();
    let registry = SignalRegistry::from_controller(&mut mock).unwrap();
    let mut session = Session::new(None);
    session
        .connect_with(Box::new(mock), registry, PresetFiles::default())
        .unwrap();
    let log = Arc::new(EventAccumulator::new(usize::MAX));
    let err = session
        .run(
            &mut OTipJob::new(config()),
            &ShutdownFlag::new(),
            vec![Box::new(log.clone())],
        )
        .unwrap_err();
    assert!(err.to_string().contains("max_dip_m"), "{err}");
    assert!(obs.lock().pulses.is_empty());
    assert_eq!(run_finished(&log), 1);
}
