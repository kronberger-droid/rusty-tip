//! The fingerprint routine on the mock, behind the guard, from landing to
//! the tip back at the height the loop held.
//!
//! The mock's image with the loop off is made up, so this shows that the
//! routine does what it should with a verdict, not that the verdict is right.

mod common;

use std::panic::{self, AssertUnwindSafe};
use std::sync::Arc;

use common::{CURRENT, FREQ_SHIFT, Z, guarded, recorded};
use rusty_tip::config::{AppConfig, ContactSignal};
use rusty_tip::event::{Event, EventAccumulator, Observer};
use rusty_tip::fingerprint::{
    EndEvent, Fingerprint, FingerprintConfig, FingerprintEnd, LineEvent, Taken,
};
use rusty_tip::machine_state::{TipCondition, TowardSurface};
use rusty_tip::mock_controller::{
    Contrast, CuOxSurface, FaultKind, MockController, MockObservations, SurfaceScenario,
};
use rusty_tip::pickup::PickupSignals;
use rusty_tip::routine::{Outcome, run_routine};
use rusty_tip::shutdown::ShutdownFlag;
use rusty_tip::spm_controller::{ScanBuffer, SpmController};
use rusty_tip::spm_error::SpmError;
use rusty_tip::{Position, ScanFrame};

/// Lines in one period along the rows.
const PERIOD: usize = 18;
/// The frame the operator left, which has to be there again afterwards.
const OPERATORS: (f32, i32) = (30e-9, 128);

fn config() -> FingerprintConfig {
    FingerprintConfig {
        settle_ms: 0,
        // Where the mock's oxygen tips have turned.
        max_approach_m: 320e-12,
        ..FingerprintConfig::default()
    }
}

/// The band of the default surface, 3.06 nm wide around the origin with its
/// rows along Y, and 2 nm of bare Cu to either side.
fn on_the_band() -> ScanFrame {
    ScanFrame::new(Position::new(0.0, 0.0), 7e-9, 11.2e-9, 0.0)
}

struct Setup {
    scenario: SurfaceScenario,
    config: FingerprintConfig,
    frame: ScanFrame,
    seed: u64,
    toward: TowardSurface,
    max_dip_m: Option<f64>,
    /// Ask for a stop once this line is logged.
    stop_at_line: Option<usize>,
    /// Panic once this line is logged.
    panic_at_line: Option<usize>,
    /// Lose the connection in this call for a Z position.
    lost_at_step: Option<usize>,
    /// The PLL does not say where its limit is.
    no_pll_limit: bool,
}

impl Setup {
    fn new(tip: TipCondition, contrast: Contrast) -> Self {
        Self {
            scenario: SurfaceScenario::default().contrast(contrast).tip(tip),
            config: config(),
            frame: on_the_band(),
            seed: 1,
            toward: TowardSurface::Decreasing,
            max_dip_m: Some(800e-12),
            stop_at_line: None,
            panic_at_line: None,
            lost_at_step: None,
            no_pll_limit: false,
        }
    }

    fn run(self) -> Run {
        let mut app = AppConfig::default();
        app.safety.z_toward_surface = self.toward;
        app.tip_prep.signal_stability.read_retry_count = 0;
        let mut builder = MockController::builder()
            .freq_shift_index(FREQ_SHIFT)
            .noise_seed(self.seed)
            .surface(Z, self.scenario)
            .z_toward_surface(self.toward);
        if let Some(nth) = self.lost_at_step {
            builder = builder.fail_on_call("set_z_position", nth, FaultKind::Disconnect);
        }
        if self.no_pll_limit {
            builder = builder.fail_every("pll_limit_hz", FaultKind::Protocol);
            app.safety.contact_check = ContactSignal::None;
        }
        let mut mock = builder.build();
        let (size, pixels) = OPERATORS;
        mock.scan_frame_set(ScanFrame::new(Position::new(1e-9, 2e-9), size, size, 0.0))
            .unwrap();
        mock.scan_buffer_set(&ScanBuffer {
            channels: vec![CURRENT],
            pixels,
            lines: pixels,
        })
        .unwrap();
        let obs = mock.observations();
        let mut controller = guarded(mock, &app.safety, self.max_dip_m);
        let (log, mut events) = recorded();
        let shutdown = ShutdownFlag::new();
        if let Some(line) = self.stop_at_line {
            events.add_observer(Box::new(StopAt {
                line,
                shutdown: shutdown.clone(),
            }));
        }
        if let Some(line) = self.panic_at_line {
            events.add_observer(Box::new(PanicAt(line)));
        }
        let signals = PickupSignals {
            z: Z,
            freq_shift: FREQ_SHIFT,
            current: CURRENT,
        };
        let mut routine = Fingerprint::new(&app, self.config, signals, self.frame).unwrap();
        let run = || run_routine(&mut controller, &events, &shutdown, &mut routine);
        let result = panic::catch_unwind(AssertUnwindSafe(run))
            .unwrap_or_else(|_| Err(SpmError::Workflow("panicked".into())));
        let frame = controller.scan_frame_get().unwrap();
        let buffer = controller.scan_buffer_get().unwrap();
        let obs = obs.lock().clone();
        Run {
            result,
            taken: routine.taken(),
            tip: controller.state().tip,
            frame,
            buffer,
            obs,
            log,
        }
    }
}

/// Asks for a stop when a line of the fingerprint is logged.
struct StopAt {
    line: usize,
    shutdown: ShutdownFlag,
}

impl Observer for StopAt {
    fn on_event(&self, event: &Event) {
        if (event.read::<LineEvent>()).is_some_and(|line| line.line == self.line) {
            self.shutdown.request();
        }
    }
}

/// A bug in the middle of a fingerprint.
struct PanicAt(usize);

impl Observer for PanicAt {
    fn on_event(&self, event: &Event) {
        let line = event.read::<LineEvent>();
        assert!(line.is_none_or(|line| line.line != self.0), "a bug");
    }
}

struct Run {
    result: Result<Outcome, SpmError>,
    taken: Option<Taken>,
    /// What the next routine is told about the tip.
    tip: Option<TipCondition>,
    frame: ScanFrame,
    buffer: ScanBuffer,
    obs: MockObservations,
    log: Arc<EventAccumulator>,
}

impl Run {
    /// Where in the order of all calls the mock got this one.
    fn places(&self, name: &str) -> Vec<usize> {
        let calls = self.obs.calls.iter().enumerate();
        calls
            .filter(|(_, c)| **c == name)
            .map(|(at, _)| at)
            .collect()
    }

    fn end(&self) -> FingerprintEnd {
        self.taken.expect("an end").end
    }

    /// Everything is as it was before the loop was let go, and the tip never
    /// stayed nearer than that.
    #[track_caller]
    fn assert_put_back(&self) {
        let (size, pixels) = OPERATORS;
        assert_eq!((self.frame.width_m, self.frame.height_m), (size, size));
        assert_eq!(self.frame.center, Position::new(1e-9, 2e-9));
        assert_eq!(self.buffer.channels, [CURRENT]);
        assert_eq!((self.buffer.pixels, self.buffer.lines), (pixels, pixels));
        assert!(!self.obs.scan_running);
        // Once a scan has started the tip goes back to the height the loop
        // held, and then the loop closes, before the harness withdraws.
        if let Some(&started) = self.places("scan_action").first() {
            let back = *self.places("set_z_position").last().expect("a way back");
            let on = *self.places("set_controller_enabled").last().unwrap();
            let withdrawn = *self.places("withdraw").last().expect("a withdraw");
            assert!(started < back && back < on && on < withdrawn);
        }
    }
}

fn both_contrasts(seeds: u64) -> impl Iterator<Item = (Contrast, u64)> {
    [Contrast::Clear, Contrast::Overlapping]
        .into_iter()
        .flat_map(move |contrast| (1..=seeds).map(move |seed| (contrast, seed)))
}

#[test]
fn an_oxygen_tip_is_stopped_where_the_oxygen_repels_it() {
    for (contrast, seed) in both_contrasts(4) {
        let run = Setup {
            seed,
            ..Setup::new(TipCondition::Oxygen, contrast)
        }
        .run();
        assert_eq!(run.result.as_ref().unwrap(), &Outcome::Completed, "{seed}");
        assert_eq!(run.end(), FingerprintEnd::Repulsion);
        let turn_m = run.obs.tip_look.unwrap().turn_depth_m.unwrap();
        let past_pm = (run.taken.unwrap().depth_m - turn_m) * 1e12;
        assert!(
            (-30.0..=70.0).contains(&past_pm),
            "{contrast:?} {seed}: {past_pm}"
        );
        assert_eq!(run.tip, Some(TipCondition::Oxygen));
        run.assert_put_back();
    }
}

#[test]
fn a_metal_tip_goes_as_near_as_it_may_and_no_nearer() {
    for (contrast, seed) in both_contrasts(3) {
        let run = Setup {
            seed,
            ..Setup::new(TipCondition::Sharp, contrast)
        }
        .run();
        let reason = FingerprintEnd::NoStop.reason();
        assert_eq!(run.result.as_ref().unwrap(), &Outcome::NotReached(reason));
        assert!((run.taken.unwrap().depth_m - 320e-12).abs() < 1e-15);
        assert!(!run.obs.scan_running);
        let deepest = run.obs.scanned_depths_m.iter().copied().fold(0.0, f64::max);
        assert!((deepest - 320e-12).abs() < 1e-15, "{deepest}");
        assert_eq!(run.tip, None);
        run.assert_put_back();
    }
}

/// The band is in sight from the fifth period on, and not a step before.
#[test]
fn the_tip_stays_where_the_loop_held_it_until_the_band_shows() {
    let run = Setup::new(TipCondition::Sharp, Contrast::Clear).run();
    let lines = run.log.custom::<LineEvent>();
    for line in &lines[..4 * PERIOD] {
        assert_eq!(line.depth_m, 0.0, "line {}", line.line);
        assert!(line.line >= 3 * PERIOD || line.correlation.is_none());
    }
    assert!((lines[4 * PERIOD].depth_m - 20e-12).abs() < 1e-15);
    // The log says what the mock did.
    for line in &lines {
        let truth = run.obs.scanned_depths_m[line.line];
        assert!((line.depth_m - truth).abs() < 1e-15, "line {}", line.line);
    }
}

#[test]
fn where_z_counts_toward_the_surface_the_tip_still_goes_nearer() {
    let run = Setup {
        toward: TowardSurface::Increasing,
        ..Setup::new(TipCondition::Oxygen, Contrast::Clear)
    }
    .run();
    assert_eq!(run.end(), FingerprintEnd::Repulsion);
    assert!(run.obs.dips.is_empty());
    run.assert_put_back();
}

/// The tip rests from line 90 to line 107.
#[test]
fn a_tip_that_changes_ends_it() {
    let mut setup = Setup::new(TipCondition::Oxygen, Contrast::Clear);
    setup.scenario = setup.scenario.tip_change(0, 102, TipCondition::Sharp);
    let run = setup.run();
    assert_eq!(run.end(), FingerprintEnd::TipChange);
    assert!((102..106).contains(&run.taken.unwrap().line.unwrap()));
    run.assert_put_back();
}

#[test]
fn a_frame_beside_the_band_is_given_up_without_a_step() {
    let run = Setup {
        frame: ScanFrame::new(Position::new(4.5e-9, 0.0), 2e-9, 11.2e-9, 0.0),
        ..Setup::new(TipCondition::Oxygen, Contrast::Clear)
    }
    .run();
    assert_eq!(run.end(), FingerprintEnd::NoBand);
    assert_eq!(run.taken.unwrap().depth_m, 0.0);
    assert_eq!(run.obs.count("set_z_position"), 1, "only the way back");
    run.assert_put_back();
}

/// The mock's surface is 350 pm past the height the loop holds.
#[test]
fn a_tip_that_touches_is_taken_back_and_counts_as_damaged() {
    let run = Setup {
        config: FingerprintConfig {
            step_m: 50e-12,
            max_approach_m: 400e-12,
            ..config()
        },
        ..Setup::new(TipCondition::Sharp, Contrast::Clear)
    }
    .run();
    assert_eq!(run.end(), FingerprintEnd::Contact);
    assert_eq!(run.tip, Some(TipCondition::Damaged));
    assert_eq!(run.obs.dips.len(), 1);
    run.assert_put_back();
}

/// A PLL out of lock streams one value, which need not be at its limit.
#[test]
fn a_shift_that_freezes_is_contact_wherever_it_sits() {
    let run = Setup {
        config: FingerprintConfig {
            step_m: 50e-12,
            max_approach_m: 400e-12,
            ..config()
        },
        no_pll_limit: true,
        ..Setup::new(TipCondition::Sharp, Contrast::Clear)
    }
    .run();
    assert_eq!(run.end(), FingerprintEnd::Contact);
    assert_eq!(run.tip, Some(TipCondition::Damaged));
    run.assert_put_back();
}

/// The bias is 0 V by then, and the tip nearer than the loop held it.
#[test]
fn a_lost_connection_or_a_panic_puts_everything_back_too() {
    let new = || Setup::new(TipCondition::Sharp, Contrast::Clear);
    for setup in [
        Setup {
            lost_at_step: Some(3),
            ..new()
        },
        Setup {
            panic_at_line: Some(150),
            ..new()
        },
    ] {
        let run = setup.run();
        assert!(run.result.is_err(), "{:?}", run.result);
        assert!(run.taken.is_none());
        assert_eq!(run.obs.bias, -0.2);
        run.assert_put_back();
    }
}

#[test]
fn a_stop_request_in_the_middle_takes_the_tip_back_too() {
    let run = Setup {
        stop_at_line: Some(150),
        ..Setup::new(TipCondition::Sharp, Contrast::Clear)
    }
    .run();
    assert_eq!(run.result.as_ref().unwrap(), &Outcome::StoppedByUser);
    assert!(run.taken.is_none());
    assert!(run.log.custom::<EndEvent>().is_empty());
    assert!(run.log.custom::<LineEvent>().len() <= 152);
    run.assert_put_back();
}

#[test]
fn limits_that_forbid_the_approach_end_it_before_the_loop_is_let_go() {
    let run = Setup {
        max_dip_m: Some(200e-12),
        ..Setup::new(TipCondition::Oxygen, Contrast::Clear)
    }
    .run();
    assert!(
        matches!(run.result, Err(SpmError::Refused(_))),
        "{:?}",
        run.result
    );
    assert!(!run.obs.called("auto_approach"));
    assert!(!run.obs.called("scan_action"));
}

#[test]
fn a_frame_too_short_for_every_step_is_refused() {
    let run = Setup {
        frame: ScanFrame::new(Position::new(0.0, 0.0), 7e-9, 6e-9, 0.0),
        ..Setup::new(TipCondition::Oxygen, Contrast::Clear)
    }
    .run();
    let error = run.result.as_ref().unwrap_err().to_string();
    assert!(error.contains("11.2 nm"), "{error}");
    assert!(!run.obs.called("scan_action"));
    run.assert_put_back();
}

#[test]
fn the_bias_of_the_scan_is_set_with_the_loop_off_and_put_back_before_it_closes() {
    let run = Setup {
        config: FingerprintConfig {
            scan_bias_v: Some(0.01),
            ..config()
        },
        ..Setup::new(TipCondition::Oxygen, Contrast::Clear)
    }
    .run();
    assert_eq!(run.end(), FingerprintEnd::Repulsion);
    // The last two times the loop was switched, and the bias set.
    let [.., off, on] = run.places("set_controller_enabled")[..] else {
        panic!("the loop was not switched twice");
    };
    let [.., for_the_scan, back] = run.places("set_bias")[..] else {
        panic!("the bias was not set twice");
    };
    let started = run.places("scan_action")[0];
    assert!(off < for_the_scan && for_the_scan < started);
    assert!(started < back && back < on);
    assert_eq!(run.obs.bias, -0.2);
    run.assert_put_back();
}

/// The frame lies along the band as well as the band was found. Each edge of
/// the band is sorted into oxygen and copper lines by itself, so the rows may
/// run a few degrees off the frame.
#[test]
fn rows_three_degrees_off_the_frame_are_stopped_the_same() {
    for seed in 1..=3 {
        let mut setup = Setup::new(TipCondition::Oxygen, Contrast::Overlapping);
        setup.seed = seed;
        setup.scenario.surface = CuOxSurface {
            rows_angle_deg: 93.0,
            ..CuOxSurface::default()
        };
        let run = setup.run();
        assert_eq!(run.end(), FingerprintEnd::Repulsion, "{seed}");
        let turn_m = run.obs.tip_look.unwrap().turn_depth_m.unwrap();
        let past_pm = (run.taken.unwrap().depth_m - turn_m) * 1e12;
        assert!((-30.0..=70.0).contains(&past_pm), "{seed}: {past_pm}");
    }
}

/// One of the mock's O tips that turn too near the limit for the stop to see
/// it in time. Its lines are growing apart by then, which a metal tip's
/// seldom are.
#[test]
fn an_oxygen_tip_short_of_repelling_is_not_taken_for_a_metal_tip() {
    let mut setup = Setup::new(TipCondition::Oxygen, Contrast::Overlapping);
    setup.seed = 10;
    let run = setup.run();
    assert_eq!(run.end(), FingerprintEnd::Turning);
    let taken = run.taken.unwrap();
    assert!((taken.depth_m - 320e-12).abs() < 1e-15);
    assert_eq!(run.tip, None, "nothing is claimed about it");
    run.assert_put_back();
}

/// The frame is laid along the band as an overview shows it, which is never
/// exact. Turned, the repulsion is seen later: on a straight frame it is at
/// most 70 pm past the turn.
#[test]
fn a_frame_turned_a_little_against_the_rows_ends_the_same_a_little_later() {
    for angle in [-5.0, 5.0] {
        let turned = |tip, contrast, seed| {
            let mut setup = Setup::new(tip, contrast);
            setup.seed = seed;
            setup.frame = ScanFrame::new(Position::new(0.0, 0.0), 7e-9, 16.3e-9, angle);
            let run = setup.run();
            let turn_m = run.obs.tip_look.unwrap().turn_depth_m;
            let past_pm = turn_m.map(|turn_m| (run.taken.unwrap().depth_m - turn_m) * 1e12);
            (run.end(), past_pm)
        };
        for (contrast, seed) in both_contrasts(2) {
            let (oxygen, past_pm) = turned(TipCondition::Oxygen, contrast, seed);
            assert_eq!(oxygen, FingerprintEnd::Repulsion, "{angle} {seed}");
            assert!(past_pm.unwrap() <= 90.0, "{angle} {seed}: {past_pm:?}");
            let (metal, _) = turned(TipCondition::Sharp, contrast, seed);
            assert_eq!(metal, FingerprintEnd::NoStop, "{angle} {seed}");
        }
    }
}

/// On recorded fingerprints the oxygen turned over periods after the last
/// step. A step every period ends up to 70 pm past the turn.
#[test]
fn once_the_oxygen_begins_to_tell_the_tip_rests_at_every_height() {
    for (contrast, seed) in both_contrasts(4) {
        let run = Setup {
            seed,
            ..Setup::new(TipCondition::Oxygen, contrast)
        }
        .run();
        assert_eq!(run.end(), FingerprintEnd::Repulsion, "{contrast:?} {seed}");
        let lines = run.log.custom::<LineEvent>();
        let steps = lines.windows(2).filter(|w| w[1].depth_m > w[0].depth_m);
        let steps: Vec<usize> = steps.map(|w| w[1].line).collect();
        let gaps: Vec<usize> = steps.windows(2).map(|w| (w[1] - w[0]) / PERIOD).collect();
        assert_eq!(gaps[0], 1, "{contrast:?} {seed}: {gaps:?}");
        assert_eq!(gaps.last(), Some(&3), "{contrast:?} {seed}: {gaps:?}");
        let turn_m = run.obs.tip_look.unwrap().turn_depth_m.unwrap();
        let past_pm = (run.taken.unwrap().depth_m - turn_m) * 1e12;
        assert!(past_pm <= 45.0, "{contrast:?} {seed}: {past_pm}");
    }
}

/// Where its rows first show, a metal tip's lines are unlike for a moment
/// too. The frame has four slow steps to spare.
#[test]
fn a_metal_tip_loses_little_to_the_rests_and_gets_all_the_way() {
    let run = Setup::new(TipCondition::Sharp, Contrast::Overlapping).run();
    let lines = run.log.custom::<LineEvent>();
    let steps = lines.windows(2).filter(|w| w[1].depth_m > w[0].depth_m);
    let steps: Vec<usize> = steps.map(|w| w[1].line).collect();
    let periods = (steps[steps.len() - 1] - steps[0]) / PERIOD;
    assert!(periods <= steps.len() - 1 + 4, "{steps:?}");
    assert!(run.taken.unwrap().reached);
}
