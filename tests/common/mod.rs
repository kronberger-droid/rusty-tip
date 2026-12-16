//! Scanning the mock's surface, for the tests of the mock.

// Every test file compiles its own copy, and not all use all of it.
#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use rusty_tip::analyzer::rows::{Band, RowFinder};
use rusty_tip::config::SafetyConfig;
use rusty_tip::event::{EventAccumulator, EventBus};
use rusty_tip::guarded::GuardedController;
use rusty_tip::limits::Limits;
use rusty_tip::mock_controller::{
    Contrast, CuOxSurface, DipOdds, DipRules, MockController, SurfaceScenario,
};
use rusty_tip::spm_controller::{ScanBuffer, SpmController};
use rusty_tip::spm_error::SpmError;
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

/// The same bands whatever the image, so a test does not hang on how good the
/// finder is.
pub struct Fixed(pub Vec<Band>);

impl RowFinder for Fixed {
    fn find(&self, _: &[Vec<f32>], _: f64) -> Result<Vec<Band>, SpmError> {
        Ok(self.0.clone())
    }
}

/// The band of the mock's surface that runs through the middle.
pub fn middle(pixels: u16) -> Box<Fixed> {
    let pixels = f64::from(pixels);
    Box::new(Fixed(vec![Band {
        from: (pixels / 2.0, 0.0),
        to: (pixels / 2.0, pixels),
        width: pixels / 4.0,
    }]))
}

/// Behind the guard, with the config's contact check and this dip limit.
pub fn guarded(
    mock: MockController,
    safety: &SafetyConfig,
    max_dip_m: Option<f64>,
) -> GuardedController {
    let mut controller = GuardedController::new(Box::new(mock));
    controller
        .configure(safety, Some(FREQ_SHIFT), Some(CURRENT))
        .unwrap();
    let limits = Limits {
        max_dip_m,
        ..Limits::default()
    };
    controller.set_limits(limits, safety.z_toward_surface);
    controller
}

/// A bus, and everything that went over it.
pub fn recorded() -> (Arc<EventAccumulator>, EventBus) {
    let log = Arc::new(EventAccumulator::new(usize::MAX));
    let mut events = EventBus::new();
    events.add_observer(Box::new(log.clone()));
    (log, events)
}
