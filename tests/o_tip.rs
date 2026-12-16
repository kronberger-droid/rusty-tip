//! The whole job on the mock: tip prep and pickup in turn.

mod common;

use std::sync::Arc;

use common::{CURRENT, FREQ_SHIFT, Z, inert, plain};
use rusty_tip::analyzer::rows::{Band, RowFinder};
use rusty_tip::config::AppConfig;
use rusty_tip::controller_types::StabilityConfig;
use rusty_tip::event::{Event, EventAccumulator, EventBus};
use rusty_tip::guarded::GuardedController;
use rusty_tip::limits::Limits;
use rusty_tip::machine_state::{TipCondition, TowardSurface};
use rusty_tip::mock_controller::{DipOdds, DipRules, MockController, MockObservations, models};
use rusty_tip::o_tip::{OTipConfig, OTipJob, RoundEvent, RoundsConfig};
use rusty_tip::pickup::{PickupConfig, PickupEnd};
use rusty_tip::routine::{FinishedEvent, Outcome};
use rusty_tip::session::{Job, JobCx, PresetFiles, Session};
use rusty_tip::shutdown::ShutdownFlag;
use rusty_tip::signal_registry::SignalRegistry;
use rusty_tip::spm_controller::SpmController;
use rusty_tip::spm_error::SpmError;

struct Bands(Vec<Band>);

impl RowFinder for Bands {
    fn find(&self, _: &[Vec<f32>], _: f64) -> Result<Vec<Band>, SpmError> {
        Ok(self.0.clone())
    }
}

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
    OTipConfig {
        app,
        pickup: PickupConfig {
            scan_pixels: 32,
            settle_ms: 0,
            ramp_ms: 0,
            ..PickupConfig::default()
        },
        o_tip: RoundsConfig {
            max_rounds: 3,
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

fn registry(mock: &mut MockController) -> SignalRegistry {
    SignalRegistry::builder()
        .with_standard_map()
        .from_controller(mock)
        .unwrap()
        .create_aliases()
        .build()
}

fn job(config: OTipConfig, bands: Vec<Band>) -> OTipJob {
    OTipJob::new(config).with_finder(Arc::new(Bands(bands)))
}

fn one_band() -> Vec<Band> {
    vec![Band {
        from: (16.0, 0.0),
        to: (16.0, 32.0),
    }]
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
    fn rounds(&self) -> Vec<PickupEnd> {
        let rounds = self.log.custom::<RoundEvent>();
        rounds.iter().map(|r| r.pickup).collect()
    }

    /// Which routines ran, in order.
    fn routines(&self) -> Vec<String> {
        let parts = self.log.custom::<FinishedEvent>();
        parts.into_iter().map(|p| p.routine).collect()
    }
}

fn run(dips: DipRules, config: OTipConfig, bands: Vec<Band>) -> Run {
    let mut mock = mock(dips);
    let obs = mock.observations();
    let registry = registry(&mut mock);
    let mut controller = GuardedController::new(Box::new(mock));
    controller
        .configure(&config.app.safety, Some(FREQ_SHIFT), Some(CURRENT))
        .unwrap();
    let limits = Limits {
        max_dip_m: Some(800e-12),
        ..Limits::default()
    };
    controller.set_limits(limits, TowardSurface::Decreasing);
    let log = Arc::new(EventAccumulator::new(usize::MAX));
    let mut events = EventBus::new();
    events.add_observer(Box::new(log.clone()));
    let before = scan_settings(&mut controller);
    let result = job(config, bands).run(JobCx {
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
        one_band(),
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
    let run = run(damaging, config(), one_band());
    let Ok(Outcome::NotReached(_)) = run.result else {
        panic!("{:?}", run.result);
    };
    assert_eq!(run.rounds(), [PickupEnd::OutOfRange; 3]);
    let round = ["tip_prep", "pickup"];
    assert_eq!(run.routines(), [round, round, round].concat());
    // Every round found the tip blunt, and pulsed it sharp again.
    assert!(run.obs.pulses.len() >= 4, "{}", run.obs.pulses.len());
    assert!(run.obs.dips.iter().all(|d| d.before == TipCondition::Sharp));
}

/// Tip prep does nothing for a sample without rows.
#[test]
fn without_bands_there_is_no_second_round() {
    let run = run(inert(), config(), Vec::new());
    assert_eq!(
        run.result.as_ref().unwrap(),
        &Outcome::NotReached(PickupEnd::NoBands.reason())
    );
    assert_eq!(run.routines(), ["tip_prep", "pickup"]);
}

#[test]
fn a_tip_prep_that_gives_up_ends_the_job() {
    let mut config = config();
    config.app.tip_prep.max_cycles = Some(1);
    let run = run(inert(), config, one_band());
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
    let run = run(damaging, config, one_band());
    let limit = std::time::Duration::from_secs(6);
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::TimedOut(limit));
    assert!(!run.rounds().is_empty());
}

/// Tip prep may check the tip on a scan, and that is the operator's.
#[test]
fn the_scan_is_put_back_for_the_next_round() {
    let run = run(inert(), config(), Vec::new());
    assert_eq!(run.scans[0], run.scans[1]);
    assert!(run.obs.calls.contains(&"scan_frame_set"));
}

/// A session goes by no limits file here, so no dip is allowed: said before
/// the first pulse. The log ends once, with the job.
#[test]
fn limits_that_forbid_the_dip_end_the_job_before_it_starts() {
    let mut mock = mock(inert());
    let obs = mock.observations();
    let registry = registry(&mut mock);
    let mut session = Session::new(None);
    session
        .connect_with(Box::new(mock), registry, PresetFiles::default())
        .unwrap();
    let log = Arc::new(EventAccumulator::new(usize::MAX));
    let err = session
        .run(
            &mut job(config(), one_band()),
            &ShutdownFlag::new(),
            vec![Box::new(log.clone())],
        )
        .unwrap_err();
    assert!(err.to_string().contains("max_dip_m"), "{err}");
    assert!(obs.lock().pulses.is_empty());
    assert_eq!(run_finished(&log), 1);
}
