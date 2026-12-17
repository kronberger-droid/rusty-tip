//! Recorded frames on the mock, instead of a drawn surface. The files are
//! made here: frames from the lab stay out of the repository.

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};

use common::{FREQ_SHIFT, Z, plain, record, scan, scan_to_the_end};
use rusty_tip::controllers::ControllerId;
use rusty_tip::machine_state::{TipCondition, TowardSurface};
use rusty_tip::mock_controller::{DipOdds, DipRules, MockController, Recording, SurfaceScenario};
use rusty_tip::spm_controller::SpmController;
use rusty_tip::sxm::{SxmFile, read_sxm};
use rusty_tip::{Position, ScanAction, ScanDirection, ScanFrame};

/// Pixels in a line and lines of the files made here.
const WIDTH: usize = 8;
const LINES: usize = 6;

/// What a file says besides its pixels.
struct Made {
    dir: &'static str,
    feedback: &'static str,
    /// Lines scanned before it was stopped.
    scanned: usize,
    /// Told apart by this, in Hz.
    shift: f32,
}

impl Default for Made {
    fn default() -> Self {
        Self {
            dir: "down",
            feedback: "ON",
            scanned: LINES,
            shift: -2.0,
        }
    }
}

/// An empty folder for one test.
fn scratch(test: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("mock_replay")
        .join(test);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Height at a pixel in the order scanned, trace direction left to right.
fn height(line: usize, column: usize) -> f32 {
    -2e-8 + 1e-11 * (10 * line + column) as f32
}

/// An `.sxm` as Nanonis writes it: big-endian, lines in the order scanned,
/// the retrace from right to left, NaN for what was not scanned.
fn write_sxm(path: &Path, made: &Made) {
    let header = format!(
        ":NANONIS_VERSION:\n2\n:SCANIT_TYPE:\n FLOAT MSBFIRST\n\
         :SCAN_PIXELS:\n {WIDTH} {LINES}\n:SCAN_RANGE:\n 8.0E-9 6.0E-9\n\
         :SCAN_OFFSET:\n 1.0E-9 -2.0E-9\n:SCAN_ANGLE:\n 9.0E+0\n\
         :SCAN_DIR:\n{}\n:BIAS:\n -2.0E-1\n\
         :Z-Controller>Controller status:\n{}\n:DATA_INFO:\n\
         \tChannel\tName\tUnit\tDirection\tCalibration\tOffset\n\
         \t14\tZ\tm\tboth\t1.0E-9\t0.0E+0\n\
         \t0\tCurrent\tA\tboth\t1.0E-9\t0.0E+0\n\
         \t18\tOC_M1_Freq._Shift\tHz\tboth\t7.6E+0\t0.0E+0\n\
         :SCANIT_END:\n\n\n\x1a\x04",
        made.dir, made.feedback
    );
    let mut file = std::fs::File::create(path).unwrap();
    file.write_all(header.as_bytes()).unwrap();
    for channel in 0..3 {
        for forward in [true, false] {
            for line in 0..LINES {
                for stored in 0..WIDTH {
                    let column = if forward { stored } else { WIDTH - 1 - stored };
                    let value = match channel {
                        _ if line >= made.scanned => f32::NAN,
                        0 => height(line, column) + if forward { 0.0 } else { 5e-12 },
                        1 => 1e-10,
                        _ => made.shift + if column % 2 == 0 { 0.5 } else { -0.5 },
                    };
                    file.write_all(&value.to_be_bytes()).unwrap();
                }
            }
        }
    }
}

fn file(dir: &Path, name: &str, made: Made) -> SxmFile {
    let path = dir.join(name);
    write_sxm(&path, &made);
    read_sxm(path).unwrap()
}

fn recording(dir: &Path, name: &str, made: Made) -> Recording {
    Recording::new(name, &file(dir, name, made)).unwrap()
}

/// A mock scanning what the files cover, pixel for pixel.
fn mock(scenario: SurfaceScenario) -> MockController {
    mock_counting(scenario, TowardSurface::Decreasing)
}

fn mock_counting(scenario: SurfaceScenario, toward: TowardSurface) -> MockController {
    let mut mock = MockController::builder()
        .freq_shift_index(FREQ_SHIFT)
        .surface(Z, scenario)
        .z_toward_surface(toward)
        .build();
    aim(&mut mock, 0.0, 8e-9, 6e-9);
    record(&mut mock, WIDTH, LINES);
    mock
}

fn aim(mock: &mut MockController, x: f64, width: f32, height: f32) {
    mock.scan_frame_set(ScanFrame::new(Position::new(x, 0.0), width, height, 0.0))
        .unwrap();
}

fn oxygen(recordings: Vec<Recording>) -> SurfaceScenario {
    plain()
        .tip(TipCondition::Oxygen)
        .recorded(TipCondition::Oxygen, recordings)
}

/// A mock with one O tip recording, `a.sxm`.
fn replaying(test: &str, toward: TowardSurface) -> MockController {
    let recordings = vec![recording(&scratch(test), "a.sxm", Made::default())];
    mock_counting(oxygen(recordings), toward)
}

/// Height above the first pixel, in units of the 10 pm steps of the files.
fn steps(frame: &[Vec<f32>]) -> Vec<Vec<i32>> {
    let first = frame[0][0];
    let step = |z: &f32| ((z - first) / 1e-11).round() as i32;
    frame.iter().map(|l| l.iter().map(step).collect()).collect()
}

fn expected(line: impl Fn(usize) -> usize, column: impl Fn(usize) -> usize) -> Vec<Vec<i32>> {
    let at = |l, c| (10 * line(l) + column(c)) as i32;
    let zero = at(0, 0);
    (0..LINES)
        .map(|l| (0..WIDTH).map(|c| at(l, c) - zero).collect())
        .collect()
}

#[test]
fn a_file_reads_as_the_image_it_shows() {
    let dir = scratch("a_file_reads_as_the_image_it_shows");
    let down = file(&dir, "down.sxm", Made::default());
    assert_eq!((down.frame.width_m, down.frame.height_m), (8e-9, 6e-9));
    assert_eq!(down.frame.center.x, 1e-9);
    assert_eq!(down.frame.angle_deg, 9.0);
    assert_eq!(down.feedback_on(), Some(true));
    let z = down.channel("Z").unwrap();
    assert_eq!(z.unit, "m");
    assert_eq!(z.forward[2][3], height(2, 3));
    // The retrace is turned to run the way the trace does.
    assert_eq!(z.backward.as_ref().unwrap()[2][3], height(2, 3) + 5e-12);

    // A scan going up begins at the bottom of the image.
    let up = Made {
        dir: "up",
        ..Made::default()
    };
    let up = file(&dir, "up.sxm", up);
    assert_eq!(up.channel("Z").unwrap().forward[LINES - 1][3], height(0, 3));
}

#[test]
fn a_broken_file_is_an_error() {
    let dir = scratch("a_broken_file_is_an_error");
    let path = dir.join("a.sxm");
    write_sxm(&path, &Made::default());
    let whole = std::fs::read(&path).unwrap();
    for broken in [&whole[..whole.len() - 1], &whole[..40], b"", b"not an sxm"] {
        std::fs::write(&path, broken).unwrap();
        let error = read_sxm(&path).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
}

#[test]
fn a_scan_shows_the_recording() {
    let mut mock = replaying("a_scan_shows_the_recording", TowardSurface::Decreasing);
    assert_eq!(steps(&scan(&mut mock, Z)), expected(|l| l, |c| c));
    let shift = mock.scan_frame_data_grab(FREQ_SHIFT, true).unwrap().1;
    assert!((shift[3][2] - -1.5).abs() < 1e-4 && (shift[3][3] - -2.5).abs() < 1e-4);
    let observed = mock.observations();
    assert_eq!(observed.lock().recording.as_deref(), Some("a.sxm"));
}

/// Live and in a scan the shift is that of the same tip.
#[test]
fn the_live_shift_is_the_mean_of_the_recording() {
    let mut mock = replaying(
        "the_live_shift_is_the_mean_of_the_recording",
        TowardSurface::Decreasing,
    );
    assert!((mock.read_signal(FREQ_SHIFT, true).unwrap() - -2.0).abs() < 1e-5);
}

#[test]
fn a_smaller_scan_zooms_in() {
    let mut mock = replaying("a_smaller_scan_zooms_in", TowardSurface::Decreasing);
    aim(&mut mock, 0.0, 4e-9, 6e-9);
    assert_eq!(steps(&scan(&mut mock, Z)), expected(|l| l, |c| 2 + c / 2));
}

#[test]
fn past_its_edge_a_recording_goes_on_mirrored() {
    let mut mock = replaying(
        "past_its_edge_a_recording_goes_on_mirrored",
        TowardSurface::Decreasing,
    );
    aim(&mut mock, 8e-9, 8e-9, 6e-9);
    assert_eq!(
        steps(&scan(&mut mock, Z))[0],
        [0, -1, -2, -3, -4, -5, -6, -7]
    );
}

/// The lines a scan was stopped before are left out, so no frame has holes.
#[test]
fn a_stopped_recording_is_used_as_far_as_it_goes() {
    let dir = scratch("a_stopped_recording_is_used_as_far_as_it_goes");
    let stopped = Made {
        scanned: 4,
        ..Made::default()
    };
    let mut mock = mock(oxygen(vec![recording(&dir, "a.sxm", stopped)]));
    let z = scan(&mut mock, Z);
    assert!(z.iter().flatten().all(|v| v.is_finite()));

    let path = dir.join("nothing.sxm");
    let nothing = Made {
        scanned: 0,
        ..Made::default()
    };
    write_sxm(&path, &nothing);
    assert!(Recording::new("nothing", &read_sxm(path).unwrap()).is_err());
}

#[test]
fn z_counts_the_way_the_mock_does() {
    let mut mock = replaying("z_counts_the_way_the_mock_does", TowardSurface::Increasing);
    assert_eq!(steps(&scan(&mut mock, Z))[0][..3], [0, -1, -2]);
}

/// From the line the tip changes in, the scan shows another recording.
#[test]
fn a_tip_change_goes_on_with_another_recording() {
    let dir = scratch("a_tip_change_goes_on_with_another_recording");
    let cu = Made {
        shift: -0.5,
        ..Made::default()
    };
    let scenario = oxygen(vec![recording(&dir, "o.sxm", Made::default())])
        .recorded(TipCondition::Sharp, vec![recording(&dir, "cu.sxm", cu)])
        .tip_change(0, 3, TipCondition::Sharp);
    let mut mock = mock(scenario);
    let shift = scan(&mut mock, FREQ_SHIFT);
    let means: Vec<f32> = shift
        .iter()
        .map(|l| l.iter().sum::<f32>() / WIDTH as f32)
        .collect();
    for (mean, expected) in means.iter().zip([-2.0, -2.0, -2.0, -0.5, -0.5, -0.5]) {
        assert!((mean - expected).abs() < 1e-4, "{means:?}");
    }
}

/// The same condition again is another tip, so it is another frame if there
/// is one.
#[test]
fn another_tip_of_a_kind_is_another_recording() {
    let dir = scratch("another_tip_of_a_kind_is_another_recording");
    let names = ["a.sxm", "b.sxm", "c.sxm"];
    let all = names.map(|name| recording(&dir, name, Made::default()));
    let mut scenario = oxygen(all.to_vec());
    for line in 1..LINES {
        scenario = scenario.tip_change(0, line, TipCondition::Oxygen);
    }
    let mut mock = mock(scenario);
    let observed = mock.observations();
    let mut last = observed.lock().recording.clone();
    mock.scan_action(ScanAction::Start, ScanDirection::Down)
        .unwrap();
    for line in 0..LINES {
        mock.scan_wait_end_of_line(common::WAIT).unwrap();
        mock.scan_wait_end_of_line(common::WAIT).unwrap();
        let now = observed.lock().recording.clone();
        assert_eq!(now != last, line > 0);
        last = now;
    }
}

/// Without a frame of a damaged tip the surface is drawn.
#[test]
fn a_tip_without_a_recording_is_drawn() {
    let dir = scratch("a_tip_without_a_recording_is_drawn");
    let recordings = vec![recording(&dir, "a.sxm", Made::default())];
    let mut mock = mock(oxygen(recordings).tip(TipCondition::Damaged));
    mock.scan_action(ScanAction::Start, ScanDirection::Down)
        .unwrap();
    scan_to_the_end(&mut mock);
    let observed = mock.observations();
    assert_eq!(observed.lock().recording, None);
    assert!(mock.read_signal(FREQ_SHIFT, true).unwrap() < -5.0);
}

/// Nothing says where the bands of a recorded frame are.
#[test]
fn every_dip_into_a_recording_counts_as_in_a_band() {
    let dir = scratch("every_dip_into_a_recording_counts_as_in_a_band");
    let scenario = oxygen(vec![recording(&dir, "o.sxm", Made::default())])
        .recorded(
            TipCondition::Sharp,
            vec![recording(&dir, "cu.sxm", Made::default())],
        )
        .tip(TipCondition::Sharp)
        .dips(DipRules {
            pickup: DipOdds::always(1.0),
            damage: DipOdds::always(0.0),
            ..DipRules::default()
        });
    let mut mock = mock(scenario);
    // 4.5 nm across is bare Cu on the drawn surface.
    mock.set_position(Position::new(4.5e-9, 0.0), true).unwrap();
    mock.set_controller_enabled(ControllerId::Z, false).unwrap();
    mock.set_z_position(-500e-12).unwrap();
    mock.set_z_position(0.0).unwrap();
    let observed = mock.observations();
    assert!(observed.lock().dips[0].in_band);
    assert_eq!(observed.lock().recording.as_deref(), Some("o.sxm"));
}

#[test]
fn a_folder_gives_its_scans_with_the_loop_closed() {
    let dir = scratch("a_folder_gives_its_scans_with_the_loop_closed");
    write_sxm(&dir.join("b.sxm"), &Made::default());
    write_sxm(&dir.join("a.sxm"), &Made::default());
    let closeup = Made {
        feedback: "OFF",
        ..Made::default()
    };
    write_sxm(&dir.join("c.sxm"), &closeup);
    let empty = Made {
        scanned: 0,
        ..Made::default()
    };
    write_sxm(&dir.join("d.sxm"), &empty);
    std::fs::write(dir.join("notes.txt"), "x").unwrap();
    let file = read_sxm(dir.join("c.sxm")).unwrap();
    assert!(Recording::new("c", &file).is_err());
    let names: Vec<_> = Recording::folder(&dir)
        .unwrap()
        .iter()
        .map(|r| r.name().to_owned())
        .collect();
    assert_eq!(names, ["a.sxm", "b.sxm"]);

    let empty = scratch("empty");
    assert!(Recording::folder(&empty).is_err());
}
