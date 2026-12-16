//! Scan lines as a classifier gets them, read off a running scan.

use std::time::Duration;

use rusty_tip::line_classifier::ScanLine;
use rusty_tip::line_reader::LineReader;
use rusty_tip::mock_controller::{MockController, SurfaceScenario};
use rusty_tip::spm_controller::{ScanBuffer, SpmController};
use rusty_tip::{
    Position, ScanAction, ScanDirection, ScanFrame, ScanLineEnd, ScanLineMovement, Signal,
    SignalIndex,
};

const WAIT: Duration = Duration::from_millis(1);
const LINES: usize = 6;

fn freq_shift() -> Signal {
    Signal::index_only("freq shift", 2)
}

fn z() -> Signal {
    Signal::index_only("Z (m)", 3)
}

fn mock() -> MockController {
    let mut mock = MockController::builder()
        .freq_shift_index(SignalIndex(2))
        .surface(SignalIndex(3), SurfaceScenario::default())
        .build();
    mock.set_bias(-0.2).unwrap();
    mock.scan_frame_set(ScanFrame::new(Position::new(0.0, 0.0), 8e-9, 3e-9, 0.0))
        .unwrap();
    mock.scan_buffer_set(&ScanBuffer {
        channels: vec![SignalIndex(0), SignalIndex(2), SignalIndex(3)],
        pixels: 16,
        lines: LINES as i32,
    })
    .unwrap();
    mock
}

fn read_all(reader: &mut LineReader, mock: &mut MockController) -> Vec<ScanLine> {
    let mut lines = Vec::new();
    while let Some(new) = reader.next_lines(mock, WAIT).unwrap() {
        lines.extend(new);
    }
    lines
}

#[test]
fn the_context_says_how_the_lines_are_taken() {
    let mut mock = mock();
    let reader = LineReader::new(&mut mock, &[z(), freq_shift()]).unwrap();
    let context = reader.context();
    assert_eq!(context.channels, ["Z (m)", "freq shift"]);
    assert!((context.pixel_m - 0.5e-9).abs() < 1e-15);
    assert!((context.line_spacing_m - 0.5e-9).abs() < 1e-15);
    assert_eq!(context.lines, LINES);
    assert_eq!(context.bias_v, -0.2);
}

#[test]
fn a_channel_the_scan_does_not_record_is_named() {
    let mut mock = mock();
    let bias = Signal::index_only("Bias (V)", 1);
    let error = LineReader::new(&mut mock, &[z(), bias]).err().unwrap();
    assert!(error.to_string().contains("Bias (V)"), "{error}");
}

#[test]
fn every_line_comes_once_in_the_order_scanned() {
    for (direction, first_row) in [(ScanDirection::Down, 0), (ScanDirection::Up, LINES - 1)] {
        let mut mock = mock();
        let mut reader = LineReader::new(&mut mock, &[z(), freq_shift()]).unwrap();
        mock.scan_action(ScanAction::Start, direction).unwrap();
        let lines = read_all(&mut reader, &mut mock);

        let order: Vec<(usize, bool)> = lines.iter().map(|l| (l.index, l.forward)).collect();
        let expected: Vec<(usize, bool)> =
            (0..LINES).flat_map(|i| [(i, true), (i, false)]).collect();
        assert_eq!(order, expected);

        for line in &lines {
            let row = line.index.abs_diff(first_row);
            for (pixels, signal) in line.channels.iter().zip([z(), freq_shift()]) {
                let frame = mock
                    .scan_frame_data_grab(signal.signal_index(), line.forward)
                    .unwrap()
                    .1;
                assert_eq!(pixels, &frame[row]);
            }
        }
    }
}

/// Line ends pass while a classifier is thinking; the lines must not.
#[test]
fn lines_missed_while_busy_come_with_the_next() {
    let mut mock = mock();
    let mut reader = LineReader::new(&mut mock, &[z()]).unwrap();
    mock.scan_action(ScanAction::Start, ScanDirection::Up)
        .unwrap();
    for _ in 0..5 {
        mock.scan_wait_end_of_line(WAIT).unwrap();
    }
    let lines = reader.next_lines(&mut mock, WAIT).unwrap().unwrap();
    let order: Vec<(usize, bool)> = lines.iter().map(|l| (l.index, l.forward)).collect();
    assert_eq!(
        order,
        [
            (0, true),
            (0, false),
            (1, true),
            (1, false),
            (2, true),
            (2, false)
        ]
    );
}

#[test]
fn a_stopped_scan_has_no_more_lines() {
    let mut mock = mock();
    let mut reader = LineReader::new(&mut mock, &[z()]).unwrap();
    mock.scan_action(ScanAction::Start, ScanDirection::Down)
        .unwrap();
    assert_eq!(
        reader.next_lines(&mut mock, WAIT).unwrap().unwrap().len(),
        1
    );
    mock.scan_action(ScanAction::Stop, ScanDirection::Down)
        .unwrap();
    assert!(reader.next_lines(&mut mock, WAIT).unwrap().is_none());
}

/// A controller that leaves the last frame in place while the next one
/// starts would have its old lines taken for new ones.
#[test]
fn a_frame_left_from_an_earlier_scan_is_refused() {
    let mut mock = mock();
    mock.scan_action(ScanAction::Start, ScanDirection::Down)
        .unwrap();
    while mock.scan_status().unwrap() {
        mock.scan_wait_end_of_line(WAIT).unwrap();
    }
    {
        let observed = mock.observations();
        let mut observed = observed.lock();
        observed.scan_running = true;
        observed.scan_line_ends = [ScanLineEnd {
            timed_out: false,
            line: 0,
            movement: ScanLineMovement::Forward,
            pass: 1,
        }]
        .into();
    }
    let mut reader = LineReader::new(&mut mock, &[z()]).unwrap();
    let error = reader.next_lines(&mut mock, WAIT).unwrap_err();
    assert!(error.to_string().contains("earlier scan"), "{error}");
}

/// On an instrument a wait with no scan running lasts its whole timeout.
#[test]
fn the_end_of_a_scan_is_not_waited_for() {
    let mut mock = mock();
    let mut reader = LineReader::new(&mut mock, &[z()]).unwrap();
    mock.scan_action(ScanAction::Start, ScanDirection::Down)
        .unwrap();
    read_all(&mut reader, &mut mock);
    let observed = mock.observations();
    assert_eq!(observed.lock().count("scan_wait_end_of_line"), 2 * LINES);
}

#[test]
fn a_wait_that_times_out_transfers_no_frame() {
    let mut mock = mock();
    let mut reader = LineReader::new(&mut mock, &[z()]).unwrap();
    mock.scan_action(ScanAction::Start, ScanDirection::Down)
        .unwrap();
    let observed = mock.observations();
    observed.lock().scan_line_ends = [ScanLineEnd {
        timed_out: true,
        line: -1,
        movement: ScanLineMovement::Forward,
        pass: -1,
    }]
    .into();
    assert_eq!(reader.next_lines(&mut mock, WAIT).unwrap(), Some(vec![]));
    assert_eq!(observed.lock().count("scan_frame_data_grab"), 0);
    assert_eq!(
        reader.next_lines(&mut mock, WAIT).unwrap().unwrap().len(),
        1
    );
}
