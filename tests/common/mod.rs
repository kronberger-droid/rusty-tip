//! Scanning the mock's surface, for the tests of the mock.

// Every test file compiles its own copy, and not all use all of it.
#![allow(dead_code)]

use std::time::Duration;

use rusty_tip::mock_controller::{
    Contrast, CuOxSurface, DipOdds, DipRules, MockController, SurfaceScenario,
};
use rusty_tip::spm_controller::{ScanBuffer, SpmController};
use rusty_tip::{ScanAction, ScanDirection, SignalIndex};

pub const CURRENT: SignalIndex = SignalIndex(0);
pub const FREQ_SHIFT: SignalIndex = SignalIndex(2);
pub const Z: SignalIndex = SignalIndex(3);
pub const WAIT: Duration = Duration::from_millis(1);

/// No noise and no tilt, and tips that are plainly what they are.
pub fn plain() -> SurfaceScenario {
    SurfaceScenario {
        surface: CuOxSurface {
            tilt: (0.0, 0.0),
            noise_m: 0.0,
            ..CuOxSurface::default()
        },
        ..SurfaceScenario::default()
    }
    .contrast(Contrast::Clear)
}

/// A dip changes nothing unless a test says so.
pub fn inert() -> DipRules {
    DipRules {
        pickup: DipOdds::always(0.0),
        damage: DipOdds::always(0.0),
        new_apex: 0.0,
        lose_oxygen: 0.0,
        stays_railed: 0.0,
        ..DipRules::default()
    }
}

/// Have scans record all three signals.
pub fn record(mock: &mut MockController, pixels: usize, lines: usize) {
    mock.scan_buffer_set(&ScanBuffer {
        channels: vec![CURRENT, FREQ_SHIFT, Z],
        pixels: pixels as i32,
        lines: lines as i32,
    })
    .unwrap();
}

pub fn scan_to_the_end(mock: &mut MockController) {
    while mock.scan_status().unwrap() {
        assert!(!mock.scan_wait_end_of_line(WAIT).unwrap().timed_out);
    }
}

/// A whole scan of this signal.
pub fn scan(mock: &mut MockController, signal: SignalIndex) -> Vec<Vec<f32>> {
    mock.scan_action(ScanAction::Start, ScanDirection::Down)
        .unwrap();
    scan_to_the_end(mock);
    mock.scan_frame_data_grab(signal, true).unwrap().1
}
