//! A tip that carries an O atom, unattended: [tip prep](crate::tip_prep)
//! until the tip is sharp, then the [pickup](crate::pickup), and back to tip
//! prep for as long as the pickup says the tip needs it.
//!
//! [`OTipJob`] makes one tip and ends, or `o_tip.tips` of them one after the
//! other: a finished tip has its fingerprint in the log, and the pulse of the
//! next tip prep takes it away. The last one stays. A tip that passes is one the dip
//! changed and that still scans well. Whether it carries an O atom is told
//! by its [fingerprint](crate::fingerprint), if the pickup is set to take
//! one: a tip the oxygen never repelled goes on to the next pickup as it is,
//! in a new area. A tip whose fingerprint could not be taken or stayed
//! undecided ends the job as finished too, unverified.

use std::path::Path;
use std::time::Duration;

use config::ConfigError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::analyzer::cuox_mask::CuoxMaskFinder;
use crate::analyzer::rows::RowFinder;
use crate::config::AppConfig;
use crate::event::{Event, EventBus, EventEmitter};
use crate::experiment_log::{LogEvent, ToolSchema};
use crate::fingerprint::FingerprintEnd;
use crate::guarded::GuardedController;
use crate::pickup::{Pickup, PickupConfig, PickupEnd, PickupSignals};
use crate::routine::{Outcome, run_routine};
use crate::session::{Job, JobCx};
use crate::shutdown::ShutdownFlag;
use crate::spm_error::SpmError;
use crate::tip_prep::TipPrep;

/// One file for the whole job: a tip-prep config with two more tables, which
/// have to be there, since a misspelt one would go unnoticed otherwise.
/// `tip-prep` reads the same file and ignores them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct OTipConfig {
    #[serde(flatten)]
    pub app: AppConfig,
    pub pickup: PickupConfig,
    pub o_tip: RoundsConfig,
}

/// How many tips, and when to give up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RoundsConfig {
    /// Tips to make, one after the other. Every one but the last is pulsed
    /// away for the next, once its fingerprint is in the log.
    pub tips: usize,
    /// Rounds of tip prep and pickup for each tip.
    pub max_rounds: usize,
    /// Time limit for the whole job, over those of tip prep and the pickup.
    /// Unset, there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-unit" = "s"))]
    pub max_duration_secs: Option<u64>,
}

impl Default for RoundsConfig {
    fn default() -> Self {
        Self {
            tips: 1,
            max_rounds: 10,
            max_duration_secs: None,
        }
    }
}

impl OTipConfig {
    /// Read and check a config file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let config: Self = crate::config::read_config(path)?;
        config.validate().map_err(ConfigError::Message)?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), String> {
        self.app.validate().map_err(|e| e.to_string())?;
        self.pickup.validate()?;
        if self.o_tip.max_rounds == 0 || self.o_tip.tips == 0 {
            return Err("o_tip.max_rounds and o_tip.tips have to be 1 or more".into());
        }
        Ok(())
    }
}

/// Everything the job's log can contain beyond the built-in events.
pub fn log_schema() -> ToolSchema {
    ToolSchema::new("o_tip")
        .with::<TipEvent>()
        .including(crate::tip_prep::log_schema())
        .including(crate::pickup::log_schema())
}

/// One tip of the job, when the job is done with it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct TipEvent {
    /// Which one, counted from 1.
    pub tip: usize,
    /// How its last pickup ended: `passed` or `unverified`. Missing for a
    /// tip that ran out of rounds.
    pub end: Option<PickupEnd>,
    /// Rounds of tip prep and pickup it took.
    pub rounds: usize,
    /// How its last fingerprint ended, if one was taken.
    pub fingerprint: Option<FingerprintEnd>,
    /// How far past the height the loop held the tip was then.
    pub depth_m: Option<f64>,
}

/// How the tips of a job came out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub passed: usize,
    pub unverified: usize,
    pub out_of_rounds: usize,
}

impl Tally {
    pub fn of(made: &[TipEvent]) -> Self {
        let ended = |end| made.iter().filter(|tip| tip.end == end).count();
        Self {
            passed: ended(Some(PickupEnd::Passed)),
            unverified: ended(Some(PickupEnd::Unverified)),
            out_of_rounds: ended(None),
        }
    }
}

impl LogEvent for TipEvent {
    const KIND: &'static str = "o_tip/tip";
}

/// Makes tips, see the [module docs](self).
pub struct OTipJob {
    config: OTipConfig,
    finder: Box<dyn RowFinder>,
    made: Vec<TipEvent>,
}

impl OTipJob {
    pub fn new(config: OTipConfig) -> Self {
        Self {
            config,
            finder: Box::new(CuoxMaskFinder::default()),
            made: Vec::new(),
        }
    }

    /// The tips of the latest run in order, also those that ran out of
    /// rounds.
    pub fn made(&self) -> &[TipEvent] {
        &self.made
    }

    /// Find the bands with this one.
    pub fn with_finder(mut self, finder: Box<dyn RowFinder>) -> Self {
        self.finder = finder;
        self
    }
}

impl Job for OTipJob {
    fn name(&self) -> &str {
        "o_tip"
    }

    fn log_schema(&self) -> ToolSchema {
        log_schema()
    }

    fn header_config(&self) -> serde_json::Value {
        serde_json::to_value(&self.config).unwrap_or(serde_json::Value::Null)
    }

    /// Tip after tip, each by tip prep and pickup in turn until it is
    /// finished or it makes no sense to go on. Leaves the tip withdrawn, and
    /// the last one as it is.
    fn run(&mut self, cx: JobCx<'_>) -> Result<Outcome, SpmError> {
        self.config.validate().map_err(SpmError::Workflow)?;
        self.made.clear();
        let OTipConfig { app, pickup, o_tip } = &self.config;
        let shutdown = match o_tip.max_duration_secs {
            Some(secs) => cx.shutdown.with_deadline(Duration::from_secs(secs)),
            None => cx.shutdown.clone(),
        };
        let signals = PickupSignals::resolve(cx.registry)?;
        let mut pickup = Pickup::new(app, pickup.clone(), signals, &*self.finder)?;
        // Tip prep can take hours, and the pickup would be refused after it.
        pickup.check_limits(cx.controller)?;

        // Tips that ran out of rounds, one after the other.
        let mut missed = 0;
        // Whether a pickup of this job has left its marks where the tip is.
        let mut dipped_here = false;
        for tip in 1..=o_tip.tips {
            let mut one = OneTip {
                app,
                signals,
                max_rounds: o_tip.max_rounds,
                // The tip before this one is finished, and tip prep may take
                // it for sharp: a pulse makes room for the next.
                pulse_first: tip > 1,
                dipped_here: &mut dipped_here,
            };
            let (made, rounds) = one.make(&mut pickup, cx.controller, cx.events, &shutdown)?;
            let end = match made {
                Made::Finished(end) => Some(end),
                Made::OutOfRounds => None,
                Made::Over(outcome) => return Ok(outcome),
            };
            let taken = end.and(pickup.fingerprint());
            let event = TipEvent {
                tip,
                end,
                rounds,
                fingerprint: taken.map(|taken| taken.end),
                depth_m: taken.map(|taken| taken.depth_m),
            };
            cx.events.emit(Event::typed(&event));
            log::info!("Tip {tip} of {}: {event:?}", o_tip.tips);
            if end == Some(PickupEnd::Unverified) {
                log::warn!("Tip {tip}: {}", PickupEnd::Unverified.reason());
            }
            self.made.push(event);

            missed = if end.is_some() { 0 } else { missed + 1 };
            if missed == MISSES_IN_A_ROW {
                break;
            }
        }
        // Completed is every tip asked for, not the last one alone.
        if self.made.iter().any(|tip| tip.end.is_none()) {
            return Ok(Outcome::NotReached("no tip passed in the rounds it had"));
        }
        Ok(Outcome::Completed)
    }
}

/// Tips in a row that may run out of rounds before the job gives up: more
/// rounds would not help then.
const MISSES_IN_A_ROW: usize = 2;

/// How the making of one tip went.
enum Made {
    /// A tip to keep, see [`PickupEnd::finished`].
    Finished(PickupEnd),
    /// No round ended with one.
    OutOfRounds,
    /// Nothing more to do in this job.
    Over(Outcome),
}

/// The rounds of one tip.
struct OneTip<'a> {
    app: &'a AppConfig,
    signals: PickupSignals,
    max_rounds: usize,
    pulse_first: bool,
    dipped_here: &'a mut bool,
}

impl OneTip<'_> {
    /// Tip prep and pickup in turn, and how many rounds it took.
    fn make(
        &mut self,
        pickup: &mut Pickup<'_>,
        controller: &mut GuardedController,
        events: &EventBus,
        shutdown: &ShutdownFlag,
    ) -> Result<(Made, usize), SpmError> {
        let signals = self.signals;
        // A metal tip its fingerprint found clean dips again as it is.
        let mut sharp_already = false;
        for round in 1..=self.max_rounds {
            if !sharp_already {
                log::info!("Round {round}: tip prep");
                // Tip prep may still take such a tip for sharp, and would
                // send it back as it is.
                let mut prep = TipPrep::new(self.app, signals.freq_shift, signals.current)
                    .pulse_first(self.pulse_first);
                match run_routine(controller, events, shutdown, &mut prep)? {
                    Outcome::Completed => {}
                    gave_up => return Ok((Made::Over(gave_up), round)),
                }
            }

            log::info!("Round {round}: pickup");
            // Not into the marks of the dips before: tip prep may have left
            // the tip where it was.
            pickup.start_in_a_new_area(*self.dipped_here);
            *self.dipped_here = true;
            let outcome = run_routine(controller, events, shutdown, pickup)?;
            match pickup.end() {
                Some(end) if end.finished() => return Ok((Made::Finished(end), round)),
                Some(end) if end.needs_tip_prep() => {
                    self.pulse_first = end.needs_pulse();
                    sharp_already = false;
                }
                Some(end) if end.dips_again() => sharp_already = true,
                // Without an end it was stopped, or out of time. Without
                // bands it is the sample that has to change.
                _ => return Ok((Made::Over(outcome), round)),
            }
        }
        Ok((Made::OutOfRounds, self.max_rounds))
    }
}
