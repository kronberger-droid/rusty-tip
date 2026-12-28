//! The `o-tip` job on the session's own mock, as the workbench and
//! `o-tip --mock` run it: the shipped config and its limits, the finder the
//! job comes with, the mock's own surface and tip, but for a tip that is sharp
//! after a few pulses. The other tests of the job give it a band and a tip
//! that does as it is told.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use rusty_tip::event::EventAccumulator;
use rusty_tip::fingerprint;
use rusty_tip::mock_controller::models::RealisticParams;
use rusty_tip::o_tip::{OTipConfig, OTipJob, TipEvent};
use rusty_tip::pickup::{self, DipEvent};
use rusty_tip::routine::Outcome;
use rusty_tip::session::{Backend, MockBackend, Session};
use rusty_tip::shutdown::ShutdownFlag;

/// `configs/o_tip.toml`, with its waits taken out and nothing else.
fn shipped() -> OTipConfig {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut config = OTipConfig::load(&root.join("configs/o_tip.toml")).unwrap();
    let limits = root.join("configs/limits/o_tip.toml");
    config.app.safety.limits_file = Some(limits.display().to_string());

    let timing = &mut config.app.tip_prep.timing;
    timing.post_approach_settle_ms = 0;
    timing.post_reposition_settle_ms = 0;
    timing.post_pulse_settle_ms = 0;
    timing.buffer_clear_wait_ms = 0;
    timing.pulse_width_ms = 0;
    config.app.tip_prep.stability.step_period_ms = 1;
    config.pickup.settle_ms = 0;
    config.pickup.ramp_ms = 0;
    if let Some(fingerprint) = &mut config.pickup.fingerprint {
        fingerprint.settle_ms = 0;
    }
    // The run takes about half a minute. One that never ends shows as
    // timed out, not as a test that hangs.
    config.o_tip.max_duration_secs = Some(180);
    config
}

struct Run {
    outcome: Outcome,
    made: Vec<TipEvent>,
    log: Arc<EventAccumulator>,
}

fn run(config: OTipConfig) -> Run {
    let mut session = Session::new(None);
    let backend = MockBackend {
        safety: config.app.safety.clone(),
        line_time: Duration::ZERO,
        tip: RealisticParams::eager(),
    };
    session.connect(&Backend::Mock(backend)).unwrap();
    let log = Arc::new(EventAccumulator::new(usize::MAX));
    let mut job = OTipJob::new(config);
    let outcome = session
        .run(&mut job, &ShutdownFlag::new(), vec![Box::new(log.clone())])
        .unwrap();
    Run {
        outcome,
        made: job.made().to_vec(),
        log,
    }
}

#[test]
fn the_shipped_config_makes_a_tip_on_the_sessions_mock() {
    let run = run(shipped());
    let dips = run.log.custom::<DipEvent>();
    let ends: Vec<_> = (run.log.custom::<pickup::EndEvent>().iter())
        .map(|ended| ended.end)
        .collect();
    let prints: Vec<_> = (run.log.custom::<fingerprint::EndEvent>().iter())
        .map(|ended| (ended.end, (ended.depth_m * 1e12).round()))
        .collect();
    let seen = format!(
        "{:?}, {} dips, pickups {ends:?}, fingerprints {prints:?}, made {:?}",
        run.outcome,
        dips.len(),
        run.made
    );
    assert!(!dips.is_empty(), "{seen}");
    assert_eq!(run.outcome, Outcome::Completed, "{seen}");
    assert_eq!(run.made.len(), 1, "{seen}");
    // The mock is seeded, so this is the run every time: the oxygen repels
    // the tip of the first pickup.
    assert_eq!(ends, [pickup::PickupEnd::Passed], "{seen}");
    assert_eq!(prints.len(), 1, "{seen}");
    assert_eq!(
        prints[0].0,
        fingerprint::FingerprintEnd::Repulsion,
        "{seen}"
    );
}
