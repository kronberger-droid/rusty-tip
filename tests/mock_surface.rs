//! What a scan on the mock shows: Cu(110) with CuOx bands, seen by a tip
//! whose true state the mock records.

use std::time::Duration;

use rusty_tip::machine_state::TipCondition;
use rusty_tip::mock_controller::{Contrast, CuOxSurface, MockController, SurfaceScenario, TipLook};
use rusty_tip::spm_controller::{ScanBuffer, SpmController};
use rusty_tip::{
    Position, ScanAction, ScanDirection, ScanFrame, ScanLineEnd, ScanLineMovement, SignalIndex,
};

const CURRENT: SignalIndex = SignalIndex(0);
const FREQ_SHIFT: SignalIndex = SignalIndex(2);
const Z: SignalIndex = SignalIndex(3);

const PIXELS: usize = 400;
const LINES: usize = 100;

/// A mock looking at a 4 nm by 2 nm frame in the middle of a band: 10 pm per
/// pixel, 20 pm per line.
fn mock(scenario: SurfaceScenario) -> MockController {
    let mut mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT)
        .surface(Z, scenario)
        .build();
    mock.scan_frame_set(ScanFrame::new(Position::new(0.0, 0.0), 4e-9, 2e-9, 0.0))
        .unwrap();
    mock.scan_buffer_set(&ScanBuffer {
        channels: vec![CURRENT, FREQ_SHIFT, Z],
        pixels: PIXELS as i32,
        lines: LINES as i32,
    })
    .unwrap();
    mock
}

/// No noise and no tilt, and a tip that is plainly what it is.
fn plain(tip: TipCondition) -> SurfaceScenario {
    SurfaceScenario {
        surface: CuOxSurface {
            tilt: (0.0, 0.0),
            noise_m: 0.0,
            ..CuOxSurface::default()
        },
        ..SurfaceScenario::default()
    }
    .tip(tip)
    .contrast(Contrast::Clear)
}

fn grab(mock: &mut MockController, signal: SignalIndex) -> Vec<Vec<f32>> {
    mock.scan_frame_data_grab(signal, true).unwrap().1
}

fn start(mock: &mut MockController, direction: ScanDirection) {
    mock.scan_action(ScanAction::Start, direction).unwrap();
}

fn wait(mock: &mut MockController) -> ScanLineEnd {
    mock.scan_wait_end_of_line(Duration::from_millis(1))
        .unwrap()
}

fn scan_to_the_end(mock: &mut MockController) {
    while mock.scan_status().unwrap() {
        assert!(!wait(mock).timed_out);
    }
}

/// A whole scan of this signal.
fn scan(mock: &mut MockController, signal: SignalIndex) -> Vec<Vec<f32>> {
    start(mock, ScanDirection::Down);
    scan_to_the_end(mock);
    grab(mock, signal)
}

/// Positions of the local maxima.
fn peaks(values: &[f64]) -> Vec<usize> {
    (1..values.len() - 1)
        .filter(|&i| values[i] > values[i - 1] && values[i] >= values[i + 1])
        .collect()
}

fn mean_spacing(peaks: &[usize]) -> f64 {
    (peaks[peaks.len() - 1] - peaks[0]) as f64 / (peaks.len() - 1) as f64
}

fn column(frame: &[Vec<f32>], c: usize) -> Vec<f64> {
    frame.iter().map(|row| f64::from(row[c])).collect()
}

fn span(values: impl IntoIterator<Item = f64>) -> f64 {
    let (low, high) = values
        .into_iter()
        .fold((f64::MAX, f64::MIN), |(l, h), v| (l.min(v), h.max(v)));
    high - low
}

#[test]
fn a_band_has_the_lattice_of_cuox() {
    let mut mock = mock(plain(TipCondition::Oxygen));
    let frame = scan(&mut mock, Z);

    let profile: Vec<f64> = (0..PIXELS)
        .map(|c| column(&frame, c).iter().sum::<f64>() * 1e12)
        .collect();
    // The bare Cu beside the band is flat, so every maximum is a row.
    let rows = peaks(&profile);
    assert!(rows.len() >= 4, "{rows:?}");
    let across_nm = mean_spacing(&rows) * 0.01;
    assert!((across_nm - 0.51).abs() < 0.01, "{across_nm}");

    let spots = peaks(&column(&frame, rows[1]));
    let along_nm = mean_spacing(&spots) * 0.02;
    assert!((along_nm - 0.36).abs() < 0.01, "{along_nm}");
}

#[test]
fn bands_stay_where_they_are_on_the_surface() {
    let mut mock = mock(plain(TipCondition::Oxygen));
    let before = scan(&mut mock, Z);
    // 0.5 nm to the right is 50 pixels.
    mock.scan_frame_set(ScanFrame::new(Position::new(5e-10, 0.0), 4e-9, 2e-9, 0.0))
        .unwrap();
    let after = scan(&mut mock, Z);
    for c in 0..PIXELS - 50 {
        assert!((after[10][c] - before[10][c + 50]).abs() < 1e-14, "{c}");
    }
}

#[test]
fn a_scan_fills_line_by_line_and_the_lines_stay() {
    let mut mock = mock(SurfaceScenario::default());
    start(&mut mock, ScanDirection::Down);
    assert!(grab(&mut mock, Z).iter().flatten().all(|v| v.is_nan()));

    for _ in 0..10 {
        assert_eq!(wait(&mut mock).movement, ScanLineMovement::Forward);
        assert_eq!(wait(&mut mock).movement, ScanLineMovement::Backward);
    }
    let partial = grab(&mut mock, Z);
    assert!(partial[..10].iter().flatten().all(|v| v.is_finite()));
    assert!(partial[10..].iter().flatten().all(|v| v.is_nan()));

    scan_to_the_end(&mut mock);
    let finished = grab(&mut mock, Z);
    assert_eq!(finished[..10], partial[..10]);
    assert!(finished.iter().flatten().all(|v| v.is_finite()));
    assert!(wait(&mut mock).timed_out, "nothing is scanning any more");
}

#[test]
fn a_forward_line_is_there_before_its_backward_one() {
    let mut mock = mock(SurfaceScenario::default());
    start(&mut mock, ScanDirection::Down);
    wait(&mut mock);
    let (_, forward, _) = mock.scan_frame_data_grab(Z, true).unwrap();
    let (_, backward, _) = mock.scan_frame_data_grab(Z, false).unwrap();
    assert!(forward[0].iter().all(|v| v.is_finite()));
    assert!(backward[0].iter().all(|v| v.is_nan()));
}

#[test]
fn a_paused_scan_goes_on_where_it_was() {
    let mut mock = mock(SurfaceScenario::default());
    start(&mut mock, ScanDirection::Down);
    wait(&mut mock);
    wait(&mut mock);
    mock.scan_action(ScanAction::Pause, ScanDirection::Down)
        .unwrap();
    assert!(wait(&mut mock).timed_out);
    mock.scan_action(ScanAction::Resume, ScanDirection::Down)
        .unwrap();
    wait(&mut mock);
    let frame = grab(&mut mock, Z);
    assert!(frame[1][0].is_finite());
    assert!(frame[2][0].is_nan());
}

#[test]
fn a_signal_that_is_not_recorded_has_no_frame() {
    let mut mock = mock(SurfaceScenario::default());
    assert!(mock.scan_frame_data_grab(SignalIndex(1), true).is_err());
}

#[test]
fn the_tip_changes_in_the_middle_of_a_scan() {
    let scenario = plain(TipCondition::Sharp).tip_change(0, 50, TipCondition::Oxygen);
    let mut mock = mock(scenario);
    let truth = mock.observations();
    start(&mut mock, ScanDirection::Down);
    scan_to_the_end(&mut mock);

    let frame = grab(&mut mock, Z);
    // Middle of the band, so rows and troughs but no bare Cu.
    let corrugation = |rows: &[Vec<f32>]| {
        span((150..250).map(|c| column(rows, c).iter().sum::<f64>() / rows.len() as f64))
    };
    assert!(corrugation(&frame[50..]) > 3.0 * corrugation(&frame[..50]));

    let truth = truth.lock();
    assert_eq!(truth.scanned_tips.len(), LINES);
    assert!(
        truth.scanned_tips[..50]
            .iter()
            .all(|t| *t == TipCondition::Sharp)
    );
    assert!(
        truth.scanned_tips[50..]
            .iter()
            .all(|t| *t == TipCondition::Oxygen)
    );
    assert_eq!(truth.tip, Some(TipCondition::Oxygen));
}

/// The look of the tip a run with this seed starts with.
fn look(tip: TipCondition, contrast: Contrast, seed: u64) -> TipLook {
    let scenario = SurfaceScenario::default().tip(tip).contrast(contrast);
    let mock = MockController::builder()
        .noise_seed(seed)
        .surface(Z, scenario)
        .build();
    let look = mock.observations().lock().tip_look;
    look.unwrap()
}

/// How often a guess by threshold is right, at the best threshold there is.
fn best_accuracy(cu: &[f64], o: &[f64]) -> f64 {
    let right = |t: f64| {
        let hits = cu.iter().filter(|v| **v < t).count() + o.iter().filter(|v| **v >= t).count();
        hits as f64 / (cu.len() + o.len()) as f64
    };
    cu.iter()
        .chain(o)
        .map(|t| right(*t).max(1.0 - right(*t)))
        .fold(0.0, f64::max)
}

#[test]
fn no_single_number_tells_cu_from_o_unless_asked_for() {
    type Measure = fn(&TipLook) -> f64;
    let measures: [(&str, Measure); 3] = [
        ("row height", |l| l.row_height),
        ("along over across", |l| l.along_over_across),
        ("frequency shift", |l| -l.freq_shift_hz),
    ];
    for (name, measure) in measures {
        let values = |tip, contrast| -> Vec<f64> {
            (1..400).map(|s| measure(&look(tip, contrast, s))).collect()
        };
        let overlapping = best_accuracy(
            &values(TipCondition::Sharp, Contrast::Overlapping),
            &values(TipCondition::Oxygen, Contrast::Overlapping),
        );
        assert!(overlapping < 0.95, "{name}: {overlapping}");
        let clear = best_accuracy(
            &values(TipCondition::Sharp, Contrast::Clear),
            &values(TipCondition::Oxygen, Contrast::Clear),
        );
        assert_eq!(clear, 1.0, "{name}");
    }
}

#[test]
fn a_seed_gives_the_same_scan_again() {
    let run = || {
        let mut mock = mock(SurfaceScenario::default());
        start(&mut mock, ScanDirection::Up);
        scan_to_the_end(&mut mock);
        grab(&mut mock, Z)
    };
    assert_eq!(run(), run());
}

#[test]
fn the_frequency_shift_is_recorded_around_the_tips_own() {
    let mut mock = mock(SurfaceScenario::default());
    let own = mock.observations().lock().tip_look.unwrap().freq_shift_hz;
    let frame = scan(&mut mock, FREQ_SHIFT);
    let mean = frame.iter().flatten().map(|v| f64::from(*v)).sum::<f64>() / (PIXELS * LINES) as f64;
    assert!((mean - own).abs() < 0.1 * own.abs(), "{mean} against {own}");
}
