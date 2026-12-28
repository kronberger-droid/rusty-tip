//! The whole job on the mock: tip prep and pickup in turn.

mod common;

use std::sync::Arc;

use common::{FREQ_SHIFT, Fixed, Z, guarded, inert, middle, plain, recorded};
use rusty_tip::config::AppConfig;
use rusty_tip::controller_types::StabilityConfig;
use rusty_tip::event::{Event, EventAccumulator, Observer};
use rusty_tip::fingerprint::{self, FingerprintConfig, FingerprintEnd};
use rusty_tip::guarded::GuardedController;
use rusty_tip::machine_state::TipCondition;
use rusty_tip::mock_controller::{DipOdds, DipRules, MockController, MockObservations, models};
use rusty_tip::o_tip::{OTipConfig, OTipJob, RoundsConfig, TipEvent};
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
            tips: 1,
            max_rounds: 2,
            max_duration_secs: None,
        },
    }
}

/// A tip that turns into this one right before a line of a scan.
type Change = (usize, usize, TipCondition);

/// Pulses make the tip sharp, and rows are wherever it lands.
fn mock(dips: DipRules, change: Option<Change>, fingerprints: bool) -> MockController {
    let mut scenario = plain().dips(dips).conditioned_by_pulses((-1.5, 0.0));
    if let Some((scan, line, to)) = change {
        scenario = scenario.tip_change(scan, line, to);
    }
    // A fingerprint needs bare Cu beside its band, so the band it is.
    if !fingerprints {
        scenario.surface.rows_per_band = 18;
    }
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
    run_changing(dips, config, finder, None)
}

fn run_changing(
    dips: DipRules,
    config: OTipConfig,
    finder: Box<Fixed>,
    change: Option<Change>,
) -> Run {
    let narrow = config.pickup.fingerprint.is_some();
    run_on(mock(dips, change, narrow), config, finder)
}

fn run_on(mock: MockController, config: OTipConfig, finder: Box<Fixed>) -> Run {
    run_until(mock, config, finder, None)
}

/// Asks for a stop once the job is done with this tip.
struct StopAfter {
    tip: u64,
    shutdown: ShutdownFlag,
}

impl Observer for StopAfter {
    fn on_event(&self, event: &Event) {
        if let Event::Custom { kind, data, .. } = event
            && kind == "o_tip/tip"
            && data["tip"].as_u64() == Some(self.tip)
        {
            self.shutdown.request();
        }
    }
}

fn run_until(
    mut mock: MockController,
    config: OTipConfig,
    finder: Box<Fixed>,
    stop_after_tip: Option<u64>,
) -> Run {
    let obs = mock.observations();
    let registry = SignalRegistry::from_controller(&mut mock).unwrap();
    let mut controller = guarded(mock, &config.app.safety, Some(800e-12));
    let (log, mut events) = recorded();
    let shutdown = ShutdownFlag::new();
    if let Some(tip) = stop_after_tip {
        let shutdown = shutdown.clone();
        events.add_observer(Box::new(StopAfter { tip, shutdown }));
    }
    let before = scan_settings(&mut controller);
    let result = OTipJob::new(config).with_finder(finder).run(JobCx {
        controller: &mut controller,
        registry: &registry,
        events: &events,
        shutdown: &shutdown,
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
    config.pickup.freq_shift_bounds = [-1.5, 0.0];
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
        tips: 1,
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
    let mut mock = mock(inert(), None, false);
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

/// Takes a fingerprint of every tip the check passes.
fn with_fingerprint() -> OTipConfig {
    let mut config = config();
    config.pickup.close_up_height_m = 8.4e-9;
    config.pickup.fingerprint = Some(FingerprintConfig {
        settle_ms: 0,
        ..FingerprintConfig::default()
    });
    config
}

fn picks_up() -> DipRules {
    DipRules {
        pickup: DipOdds::always(1.0),
        ..inert()
    }
}

#[test]
fn a_tip_the_oxygen_repels_ends_the_job_as_an_oxygen_tip() {
    let run = run(picks_up(), with_fingerprint(), middle(32));
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::Completed);
    assert_eq!(run.rounds(), [PickupEnd::Passed]);
    assert_eq!(run.routines(), ["tip_prep", "pickup"]);
    assert_eq!(run.obs.tip, Some(TipCondition::Oxygen));
    let ends = run.log.custom::<fingerprint::EndEvent>();
    assert_eq!(ends.len(), 1);
    assert_eq!(ends[0].end, FingerprintEnd::Repulsion);
    assert_eq!(run.scans[0], run.scans[1]);
    assert!(!run.obs.scan_running);
}

/// A tip the oxygen never repelled is a clean metal tip: no pulse, but a new
/// place, since its dips left their marks here.
#[test]
fn a_metal_tip_dips_again_without_tip_prep() {
    // The O atom is lost right before the first check scan.
    let lost = (1, 0, TipCondition::Sharp);
    let run = run_changing(picks_up(), with_fingerprint(), middle(32), Some(lost));
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::Completed);
    assert_eq!(run.rounds(), [PickupEnd::NotOxygen, PickupEnd::Passed]);
    assert_eq!(run.routines(), ["tip_prep", "pickup", "pickup"]);
    assert_eq!(run.obs.pulses.len(), 2, "only those that made it sharp");
    assert_eq!(run.obs.tip, Some(TipCondition::Oxygen));
    // Overview, check and fingerprint, then the overview of the next round:
    // between them the tip moves on, and nothing pulses it.
    let calls = &run.obs.calls;
    let scans: Vec<_> = (0..calls.len())
        .filter(|at| calls[*at] == "scan_action")
        .collect();
    let between = &calls[scans[2]..scans[3]];
    assert!(between.contains(&"move_motor_3d"), "{between:?}");
    assert!(!between.contains(&"bias_pulse"), "{between:?}");
    // It lands once there, and not where it dipped before.
    let landings = between.iter().filter(|call| **call == "auto_approach");
    assert_eq!(landings.count(), 1, "{between:?}");
}

fn tips(run: &Run) -> Vec<TipEvent> {
    run.log.custom::<TipEvent>()
}

/// A finished tip is pulsed away for the next, and the last one stays.
#[test]
fn tip_after_tip_each_pulsed_away_but_the_last() {
    let mut config = with_fingerprint();
    config.o_tip.tips = 3;
    let run = run(picks_up(), config, middle(32));
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::Completed);
    let made = tips(&run);
    assert_eq!(made.len(), 3);
    for (at, tip) in made.iter().enumerate() {
        assert_eq!(tip.tip, at + 1);
        assert_eq!(tip.end, Some(PickupEnd::Passed));
        assert_eq!(tip.rounds, 1);
        assert_eq!(tip.fingerprint, Some(FingerprintEnd::Repulsion));
        assert!(tip.depth_m.unwrap() > 0.0);
    }
    let round = ["tip_prep", "pickup"];
    assert_eq!(run.routines(), [round, round, round].concat());
    // Two pulses make the first tip sharp, and one takes each O tip away.
    assert_eq!(run.obs.pulses.len(), 4);
    assert!(run.obs.dips.iter().all(|d| d.before == TipCondition::Sharp));
    // Each on a band no dip has marked.
    assert_eq!(run.obs.dips.len(), 3);
    assert!(run.obs.dips.iter().all(|d| d.in_band));
    // Nothing after the last fingerprint but the withdraw.
    assert_eq!(run.obs.tip, Some(TipCondition::Oxygen));
    assert!(run.obs.last_index("bias_pulse") < run.obs.last_index("scan_action"));
    assert_eq!(run.scans[0], run.scans[1]);
}

/// A tip nobody vouches for is finished too, and the next one follows.
#[test]
fn an_unverified_tip_counts_and_the_next_follows() {
    let mut config = with_fingerprint();
    config.o_tip.tips = 2;
    // A band wider than the close-up, so no fingerprint sees it as one.
    let run = run_on(mock(picks_up(), None, false), config, middle(32));
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::Completed);
    let made = tips(&run);
    assert_eq!(made.len(), 2);
    for tip in &made {
        assert_eq!(tip.end, Some(PickupEnd::Unverified));
        assert_eq!(tip.fingerprint, Some(FingerprintEnd::NoBand));
    }
    // The first was an O tip all the same, and is gone.
    assert_eq!(run.obs.pulses.len(), 3);
    assert_eq!(run.obs.dips.len(), 2);
}

#[test]
fn one_tip_is_what_the_job_makes_unless_told() {
    let run = run(picks_up(), with_fingerprint(), middle(32));
    let made = tips(&run);
    assert_eq!(made.len(), 1);
    assert_eq!(run.obs.pulses.len(), 2);
}

/// Two tips in a row that no round finishes: more rounds would not help.
#[test]
fn tips_that_keep_running_out_of_rounds_end_the_job() {
    let mut config = config();
    config.o_tip.tips = 5;
    let run = run(inert(), config, middle(32));
    let Ok(Outcome::NotReached(_)) = run.result else {
        panic!("{:?}", run.result);
    };
    let made = tips(&run);
    assert_eq!(made.len(), 2);
    assert!(made.iter().all(|tip| tip.end.is_none() && tip.rounds == 2));
}

/// The tip the job is stopped with is not pulsed away for a next one.
#[test]
fn a_stop_between_two_tips_leaves_the_finished_one() {
    let mut config = with_fingerprint();
    config.o_tip.tips = 3;
    let run = run_until(mock(picks_up(), None, true), config, middle(32), Some(1));
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::StoppedByUser);
    assert_eq!(tips(&run).len(), 1);
    assert_eq!(run.obs.pulses.len(), 2, "only those that made it sharp");
    assert_eq!(run.obs.tip, Some(TipCondition::Oxygen));
    assert_eq!(run.scans[0], run.scans[1]);
    assert!(!run.obs.scan_running);
}
