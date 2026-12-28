//! The turn of the rows against the slow axis, measured on scans of the mock
//! whose frame is turned against its band.
//!
//! The mock's image with the loop off is made up, so this shows that the
//! measure reads a turned frame the right way round, not how well it will
//! do on the instrument.

use std::time::Duration;

use rusty_tip::analyzer::row_skew::{RowSkew, row_skew};
use rusty_tip::controllers::ControllerId;
use rusty_tip::line_reader::LineReader;
use rusty_tip::machine_state::TipCondition;
use rusty_tip::mock_controller::{Contrast, MockController, SurfaceScenario};
use rusty_tip::spm_controller::{ScanBuffer, SpmController};
use rusty_tip::{Position, ScanAction, ScanDirection, ScanFrame, Signal, SignalIndex};

const WAIT: Duration = Duration::from_millis(1);
const FREQ_SHIFT: SignalIndex = SignalIndex(2);
const Z: SignalIndex = SignalIndex(3);

/// 0.02 nm between pixels and between lines, four periods along the rows.
const PIXEL_M: f64 = 0.02e-9;
const PIXELS: usize = 350;
const LINES: usize = 72;
const PERIOD: usize = 18;
const ROW_M: f64 = 0.51e-9;
/// The band of the default surface is 3.06 nm wide around the middle of the
/// frame; this leaves 0.3 nm at either edge of it.
const IN_BAND: std::ops::Range<usize> = 114..236;

/// A scan across the band of the default surface.
struct Scan {
    tip: TipCondition,
    contrast: Contrast,
    seed: u64,
    /// How far the frame is turned.
    angle_deg: f32,
    /// How far the rows are turned on the sample.
    rows_deg: f64,
    /// With the loop off, this much nearer than it held; with it on, `None`.
    nearer_m: Option<f64>,
    direction: ScanDirection,
}

impl Default for Scan {
    fn default() -> Self {
        Self {
            tip: TipCondition::Oxygen,
            contrast: Contrast::Clear,
            seed: 1,
            angle_deg: 0.0,
            rows_deg: 0.0,
            nearer_m: Some(250e-12),
            direction: ScanDirection::Up,
        }
    }
}

impl Scan {
    /// The lines in the order they were scanned: the frequency shift with
    /// the loop off, the height with it on.
    fn lines(&self) -> Vec<Vec<f64>> {
        let mut scenario = SurfaceScenario::default()
            .contrast(self.contrast)
            .tip(self.tip);
        scenario.surface.rows_angle_deg += self.rows_deg;
        let mut mock = MockController::builder()
            .freq_shift_index(FREQ_SHIFT)
            .noise_seed(self.seed)
            .surface(Z, scenario)
            .build();
        let (width, height) = (PIXELS as f64 * PIXEL_M, LINES as f64 * PIXEL_M);
        mock.scan_frame_set(ScanFrame::new(
            Position::new(0.0, 0.0),
            width as f32,
            height as f32,
            self.angle_deg,
        ))
        .unwrap();
        mock.scan_buffer_set(&ScanBuffer {
            channels: vec![FREQ_SHIFT, Z],
            pixels: PIXELS as i32,
            lines: LINES as i32,
        })
        .unwrap();
        // Bare Cu at the left edge of the frame, which turns clockwise.
        let (sin, cos) = f64::from(-self.angle_deg).to_radians().sin_cos();
        let left = -width / 2.0 + 0.1e-9;
        mock.set_position(Position::new(left * cos, left * sin), true)
            .unwrap();
        if let Some(nearer_m) = self.nearer_m {
            mock.set_controller_enabled(ControllerId::Z, false).unwrap();
            let held_m = mock.z_position().unwrap();
            mock.set_z_position(held_m - nearer_m).unwrap();
        }

        let signals = [
            Signal::index_only("freq shift", 2),
            Signal::index_only("Z (m)", 3),
        ];
        let mut reader = LineReader::new(&mut mock, &signals).unwrap();
        mock.scan_action(ScanAction::Start, self.direction).unwrap();
        let mut found = Vec::new();
        while let Some(lines) = reader.next_lines(&mut mock, WAIT).unwrap() {
            for line in lines.into_iter().filter(|line| line.forward) {
                let [shift, z] = &line.channels[..] else {
                    panic!("two channels");
                };
                let of = if self.nearer_m.is_some() { shift } else { z };
                found.push(of.iter().copied().map(f64::from).collect());
            }
        }
        found
    }

    fn skew(&self) -> Option<RowSkew> {
        row_skew(&self.lines(), IN_BAND, PERIOD, PIXEL_M, PIXEL_M, ROW_M)
    }
}

const ANGLES: [f32; 7] = [-5.0, -2.0, -1.0, 0.0, 1.0, 2.0, 5.0];

fn tips() -> impl Iterator<Item = (TipCondition, Contrast, u64)> {
    [TipCondition::Oxygen, TipCondition::Sharp]
        .into_iter()
        .flat_map(|tip| [Contrast::Clear, Contrast::Overlapping].map(|contrast| (tip, contrast)))
        .flat_map(|(tip, contrast)| (1..=3).map(move |seed| (tip, contrast, seed)))
}

/// What a scan going up finds on a frame turned by `angle_deg`: the rows
/// move the other way.
#[track_caller]
fn assert_found(scan: &Scan, within_deg: f64, coherence: f64) {
    let found = scan.skew().expect("rows");
    let error = found.angle_deg + f64::from(scan.angle_deg);
    let (tip, contrast, seed, angle) = (scan.tip, scan.contrast, scan.seed, scan.angle_deg);
    let what = format!("{tip:?} {contrast:?} {seed} at {angle}: {found:?}");
    assert!(error.abs() < within_deg, "{what}");
    assert!(found.coherence > coherence, "{what}");
}

#[test]
fn the_height_with_the_loop_on_shows_the_turn_of_any_tip() {
    for (tip, contrast, seed) in tips() {
        for angle_deg in ANGLES {
            let scan = Scan {
                tip,
                contrast,
                seed,
                angle_deg,
                nearer_m: None,
                ..Scan::default()
            };
            assert_found(&scan, 0.5, 0.9);
        }
    }
}

#[test]
fn the_frequency_shift_shows_the_turn_once_the_tip_is_near() {
    for (tip, contrast, seed) in tips() {
        for nearer_m in [200e-12, 320e-12] {
            for angle_deg in ANGLES {
                let scan = Scan {
                    tip,
                    contrast,
                    seed,
                    angle_deg,
                    nearer_m: Some(nearer_m),
                    ..Scan::default()
                };
                assert_found(&scan, 0.5, 0.9);
            }
        }
    }
}

/// Where the loop let go, the rows do not show in the frequency shift, so
/// the warm-up of a fingerprint cannot tell how it lies.
#[test]
fn far_away_the_frequency_shift_says_nothing_and_shows_it() {
    for (tip, contrast, seed) in tips() {
        let scan = Scan {
            tip,
            contrast,
            seed,
            angle_deg: 2.0,
            nearer_m: Some(0.0),
            ..Scan::default()
        };
        let found = scan.skew().expect("a guess");
        assert!(
            found.coherence < 0.5,
            "{tip:?} {contrast:?} {seed}: {found:?}"
        );
    }
}

#[test]
fn a_scan_going_down_sees_the_rows_move_the_other_way() {
    let scan = |direction| Scan {
        angle_deg: 2.0,
        direction,
        ..Scan::default()
    };
    let up = scan(ScanDirection::Up).skew().unwrap();
    let down = scan(ScanDirection::Down).skew().unwrap();
    assert!((up.angle_deg + 2.0).abs() < 0.1, "{up:?}");
    assert!((down.angle_deg - 2.0).abs() < 0.1, "{down:?}");
}

#[test]
fn rows_turned_on_the_sample_read_as_a_frame_turned_by_as_much() {
    let frame = Scan {
        angle_deg: 2.0,
        ..Scan::default()
    };
    let rows = Scan {
        rows_deg: 2.0,
        ..Scan::default()
    };
    let (frame, rows) = (frame.skew().unwrap(), rows.skew().unwrap());
    assert!(
        (frame.angle_deg - rows.angle_deg).abs() < 0.1,
        "{frame:?} {rows:?}"
    );
}
