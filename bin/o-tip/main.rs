//! Makes tips with the `o_tip` job: tip prep and pickup in turn until a tip
//! is finished, for as many tips as the config asks for.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use env_logger::Env;
use log::{error, info, warn};

use rusty_tip::event::ConsoleLogger;
use rusty_tip::mock_controller::models::RealisticParams;
use rusty_tip::o_tip::{OTipConfig, OTipJob, TipEvent};
use rusty_tip::pickup::PickupEnd;
use rusty_tip::routine::Outcome;
use rusty_tip::session::{Backend, MockBackend, NanonisBackend, Session};
use rusty_tip::shutdown::ShutdownFlag;

/// Sharpen a tip and dip it into the CuOx rows until its fingerprint passes
#[derive(Parser, Debug)]
#[command(name = "o-tip")]
struct Args {
    /// A tip-prep config with the tables `[pickup]` and `[o_tip]`
    #[arg(short, long, value_name = "FILE")]
    config: PathBuf,

    /// Run on the in-memory mock instead of the controller: a simulated
    /// surface and tip, under the config's own limits
    #[arg(long)]
    mock: bool,

    /// With --mock: a tip that is sharp after a few pulses, where the
    /// mock's own takes hundreds as on a real conditioning run
    #[arg(long, requires = "mock")]
    sharp_soon: bool,

    /// Log level instead of the config's (trace, debug, info, warn, error)
    #[arg(short, long, value_name = "LEVEL")]
    log_level: Option<String>,
}

/// 0 when every tip asked for is finished, 2 for a run that ended before
/// that, 1 for an error, as `tip-prep` has it. A finished tip passed, or was
/// left unverified.
fn main() -> ExitCode {
    match run(&Args::parse()) {
        Ok((outcome, made)) => {
            let ended = |end| made.iter().filter(|tip| tip.end == end).count();
            let passed = ended(Some(PickupEnd::Passed));
            let unverified = ended(Some(PickupEnd::Unverified));
            info!(
                "{passed} passed, {unverified} unverified, {} ran out of rounds",
                ended(None)
            );
            if unverified > 0 {
                warn!("Unverified: {}", PickupEnd::Unverified.reason());
            }
            if outcome == Outcome::Completed {
                return ExitCode::SUCCESS;
            }
            let (name, detail) = outcome.log_name();
            error!("Ended early: {name} {}", detail.unwrap_or_default());
            ExitCode::from(2)
        }
        Err(e) => {
            // The log level may not be set up yet.
            eprintln!("o-tip: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> Result<(Outcome, Vec<TipEvent>), Box<dyn std::error::Error>> {
    let config = OTipConfig::load(&args.config)?;
    let level = args
        .log_level
        .as_deref()
        .unwrap_or(&config.app.console.verbosity);
    env_logger::Builder::from_env(Env::default())
        .filter_level(level.parse()?)
        .format_timestamp_millis()
        .init();

    let logging = &config.app.experiment_logging;
    let log_dir = logging.enabled.then(|| PathBuf::from(&logging.output_path));
    let mut session = Session::new(log_dir);
    let backend = if args.mock {
        Backend::Mock(MockBackend {
            safety: config.app.safety.clone(),
            line_time: Duration::ZERO,
            tip: if args.sharp_soon {
                RealisticParams::eager()
            } else {
                RealisticParams::default()
            },
        })
    } else {
        Backend::Nanonis(NanonisBackend::from_config(&config.app))
    };
    session.connect(&backend)?;

    let shutdown = ShutdownFlag::on_ctrl_c();

    if !args.mock {
        println!("\nPress Enter to start (or Ctrl+C twice to cancel)...");
        io::stdin().read_line(&mut String::new())?;
    }

    let mut job = OTipJob::new(config);
    let outcome = session.run(&mut job, &shutdown, vec![Box::new(ConsoleLogger)]);
    session.disconnect();
    Ok((outcome?, job.made().to_vec()))
}
