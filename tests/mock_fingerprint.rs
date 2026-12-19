//! A fingerprint on the mock: a close-up of a band with the Z loop off while
//! the tip comes nearer, read line by line and judged by the stop conditions.
//!
//! The mock's image with the loop off is made up to look like one recorded
//! fingerprint, so this shows that the parts fit together, not that the
//! conditions are right.

use std::time::Duration;

use rusty_tip::analyzer::fingerprint::{Stop, StopCheck, StopConfig};
use rusty_tip::controllers::ControllerId;
use rusty_tip::line_reader::LineReader;
use rusty_tip::machine_state::TipCondition;
use rusty_tip::mock_controller::{Contrast, MockController, MockObservations, SurfaceScenario};
use rusty_tip::spm_controller::{ScanBuffer, SpmController};
use rusty_tip::{Position, ScanAction, ScanDirection, ScanFrame, Signal, SignalIndex};

const WAIT: Duration = Duration::from_millis(1);
const FREQ_SHIFT: SignalIndex = SignalIndex(2);
const Z: SignalIndex = SignalIndex(3);

/// 0.02 nm between pixels and between lines: the band of the default surface,
/// 3.06 nm wide around the origin, and 2 nm of bare Cu to either side.
const PIXELS: usize = 350;
const LINES: usize = 300;
const WIDTH_M: f64 = 7e-9;
const HEIGHT_M: f64 = 6e-9;
/// Lines in one period along the rows.
const PERIOD: usize = 18;
/// Where the loop is switched off: bare Cu at the corner the scan starts in.
const START: Position = Position {
    x: -3.4e-9,
    y: -2.9e-9,
};

/// How a fingerprint is taken.
struct Fingerprint {
    scenario: SurfaceScenario,
    seed: u64,
    /// How much nearer the tip goes after every period.
    step_m: f64,
    /// The nearest it goes.
    limit_m: f64,
}

impl Default for Fingerprint {
    fn default() -> Self {
        Self {
            scenario: SurfaceScenario::default().contrast(Contrast::Clear),
            seed: 1,
            step_m: 20e-12,
            limit_m: 320e-12,
        }
    }
}

/// Tips that are plainly what they are and tips as they come, some of each.
fn both_contrasts(seeds: u64) -> impl Iterator<Item = (Contrast, u64)> {
    [Contrast::Clear, Contrast::Overlapping]
        .into_iter()
        .flat_map(move |contrast| (1..=seeds).map(move |seed| (contrast, seed)))
}

/// How it ended.
struct Taken {
    /// The line it stopped at and why, if it did.
    stop: Option<(usize, Stop)>,
    truth: MockObservations,
}

impl Taken {
    /// How far past the height the loop held the tip was on this line.
    fn depth_m(&self, line: usize) -> f64 {
        self.truth.scanned_depths_m[line]
    }
}

impl Fingerprint {
    fn of(tip: TipCondition, contrast: Contrast) -> Self {
        Self {
            scenario: SurfaceScenario::default().contrast(contrast).tip(tip),
            ..Self::default()
        }
    }

    /// Scan upward with the loop off, a step nearer after both directions of
    /// every eighteenth line, until a condition says stop.
    fn take(self) -> Taken {
        let mut mock = MockController::builder()
            .freq_shift_index(FREQ_SHIFT)
            .noise_seed(self.seed)
            .surface(Z, self.scenario)
            .build();
        let observed = mock.observations();
        mock.scan_frame_set(ScanFrame::new(
            Position::new(0.0, 0.0),
            WIDTH_M as f32,
            HEIGHT_M as f32,
            0.0,
        ))
        .unwrap();
        mock.scan_buffer_set(&ScanBuffer {
            channels: vec![FREQ_SHIFT, Z],
            pixels: PIXELS as i32,
            lines: LINES as i32,
        })
        .unwrap();
        mock.set_position(START, true).unwrap();
        mock.set_controller_enabled(ControllerId::Z, false).unwrap();
        let held_m = mock.z_position().unwrap();

        let signals = [
            Signal::index_only("freq shift", 2),
            Signal::index_only("Z (m)", 3),
        ];
        let mut reader = LineReader::new(&mut mock, &signals).unwrap();
        let context = reader.context().clone();
        let config = StopConfig::default();
        let mut check = StopCheck::new(config, context.pixel_m, context.line_spacing_m).unwrap();
        mock.scan_action(ScanAction::Start, ScanDirection::Up)
            .unwrap();

        let mut stop = None;
        let mut forward: Option<Vec<f32>> = None;
        'scan: while let Some(lines) = reader.next_lines(&mut mock, WAIT).unwrap() {
            for line in lines {
                let [shift, z] = &line.channels[..] else {
                    panic!("two channels");
                };
                if line.forward {
                    forward = Some(shift.clone());
                    continue;
                }
                let there = forward.take().expect("the trace before the retrace");
                let both = there.iter().zip(shift);
                let mean = both.map(|(f, b)| f64::from(f + b) / 2.0).collect();
                let z_m = z.iter().copied().map(f64::from).sum::<f64>() / z.len() as f64;
                if let Some(why) = check.push(mean, z_m).unwrap() {
                    stop = Some((line.index, why));
                    break 'scan;
                }
                if (line.index + 1).is_multiple_of(PERIOD) {
                    let steps = ((line.index + 1) / PERIOD) as f64;
                    let nearer = (steps * self.step_m).min(self.limit_m);
                    mock.set_z_position(held_m - nearer).unwrap();
                }
            }
        }
        mock.scan_action(ScanAction::Stop, ScanDirection::Up)
            .unwrap();
        let truth = observed.lock().clone();
        Taken { stop, truth }
    }
}

#[test]
fn an_oxygen_tip_stops_where_the_oxygen_begins_to_repel_it() {
    for (contrast, seed) in both_contrasts(8) {
        let taken = Fingerprint {
            seed,
            ..Fingerprint::of(TipCondition::Oxygen, contrast)
        }
        .take();
        let turn_m = taken.truth.tip_look.unwrap().turn_depth_m.unwrap();
        match taken.stop {
            Some((line, Stop::Repulsion { correlation })) => {
                assert!(correlation < 0.0);
                // The sample is tilted by 20 pm over the band, and three
                // periods pass before the turn is believed.
                let past_pm = (taken.depth_m(line) - turn_m) * 1e12;
                assert!(
                    (-30.0..=70.0).contains(&past_pm),
                    "{contrast:?} {seed}: {past_pm}"
                );
            }
            other => panic!("{contrast:?} {seed}: {other:?}"),
        }
    }
}

#[test]
fn a_metal_tip_goes_all_the_way_without_a_stop() {
    for (contrast, seed) in both_contrasts(8) {
        let taken = Fingerprint {
            seed,
            ..Fingerprint::of(TipCondition::Sharp, contrast)
        }
        .take();
        assert_eq!(taken.stop, None, "{contrast:?} {seed}");
        assert_eq!(taken.truth.scanned_depths_m.len(), LINES);
        assert!((taken.depth_m(LINES - 1) - 320e-12).abs() < 1e-15);
    }
}

#[test]
fn an_oxygen_tip_that_turns_too_late_reaches_the_limit() {
    let taken = Fingerprint {
        limit_m: 120e-12,
        ..Fingerprint::of(TipCondition::Oxygen, Contrast::Clear)
    }
    .take();
    assert_eq!(taken.stop, None);
    assert!((taken.depth_m(LINES - 1) - 120e-12).abs() < 1e-15);
}

/// A fingerprint of an oxygen tip that turns into a metal one at this line.
fn changing_at(line: usize, contrast: Contrast) -> Taken {
    let scenario = SurfaceScenario::default()
        .contrast(contrast)
        .tip(TipCondition::Oxygen)
        .tip_change(0, line, TipCondition::Sharp);
    Fingerprint {
        scenario,
        ..Fingerprint::default()
    }
    .take()
}

/// The tip steps nearer after lines 89 and 107.
#[test]
fn a_tip_that_changes_while_it_rests_ends_the_fingerprint() {
    for contrast in [Contrast::Clear, Contrast::Overlapping] {
        for change in [98, 100, 104, 107] {
            let taken = changing_at(change, contrast);
            match taken.stop {
                Some((line, Stop::TipChange { .. })) => {
                    assert!((change..change + 4).contains(&line), "{change}: {line}");
                }
                other => panic!("{contrast:?} {change}: {other:?}"),
            }
            assert_eq!(taken.truth.tip, Some(TipCondition::Sharp));
        }
    }
}

/// A gap of the stop conditions as they are, kept here so that it is seen:
/// a jump counts only with nine lines at one height before it and three
/// after, so with a step every period half of the changes pass unseen, and
/// the fingerprint goes on with another tip.
#[test]
fn a_tip_that_changes_close_to_a_step_is_not_seen() {
    for change in [90, 95, 108] {
        let taken = changing_at(change, Contrast::Clear);
        assert_eq!(taken.stop, None, "{change}");
        assert_eq!(taken.truth.tip, Some(TipCondition::Sharp));
    }
}

#[test]
fn the_height_of_every_line_is_what_the_tip_was_told() {
    let taken = Fingerprint::of(TipCondition::Sharp, Contrast::Overlapping).take();
    for (line, depth_m) in taken.truth.scanned_depths_m.iter().enumerate() {
        let told = ((line / PERIOD) as f64 * 20e-12).min(320e-12);
        assert!((depth_m - told).abs() < 1e-15, "line {line}: {depth_m}");
    }
}
