//! Makes one tip with the `o_tip` job: tip prep and pickup in turn until a
//! tip passes.

use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use env_logger::Env;
use log::{error, info, warn};

use rusty_tip::event::ConsoleLogger;
use rusty_tip::o_tip::{OTipConfig, OTipJob};
use rusty_tip::pickup::PickupEnd;
use rusty_tip::routine::Outcome;
use rusty_tip::session::{Backend, NanonisBackend, Session};
use rusty_tip::shutdown::ShutdownFlag;

/// Sharpen a tip and dip it into the CuOx rows until one passes
#[derive(Parser, Debug)]
#[command(name = "o-tip")]
struct Args {
    /// A tip-prep config with the tables `[pickup]` and `[o_tip]`
    #[arg(short, long, value_name = "FILE")]
    config: PathBuf,

    /// Log level instead of the config's (trace, debug, info, warn, error)
    #[arg(short, long, value_name = "LEVEL")]
    log_level: Option<String>,
}

/// 0 for a finished tip, 2 for a run that ended without one, 1 for an error,
/// as `tip-prep` has it. A finished tip passed, or was left unverified.
fn main() -> ExitCode {
    match run(&Args::parse()) {
        Ok((Outcome::Completed, Some(PickupEnd::Unverified))) => {
            let why = PickupEnd::Unverified.reason();
            warn!("A tip is finished, but unverified: {why}");
            ExitCode::SUCCESS
        }
        Ok((Outcome::Completed, _)) => {
            info!("A tip passed");
            ExitCode::SUCCESS
        }
        Ok((outcome, _)) => {
            let (name, detail) = outcome.log_name();
            error!("No tip: {name} {}", detail.unwrap_or_default());
            ExitCode::from(2)
        }
        Err(e) => {
            // The log level may not be set up yet.
            eprintln!("o-tip: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &Args) -> Result<(Outcome, Option<PickupEnd>), Box<dyn std::error::Error>> {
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
    session.connect(&Backend::Nanonis(NanonisBackend::from_config(&config.app)))?;

    let shutdown = ShutdownFlag::on_ctrl_c();

    println!("\nPress Enter to start (or Ctrl+C twice to cancel)...");
    io::stdin().read_line(&mut String::new())?;

    let mut job = OTipJob::new(config);
    let outcome = session.run(&mut job, &shutdown, vec![Box::new(ConsoleLogger)]);
    session.disconnect();
    Ok((outcome?, job.end()))
}
