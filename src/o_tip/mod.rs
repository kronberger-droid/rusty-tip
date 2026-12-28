//! A tip that carries an O atom, unattended: [tip prep](crate::tip_prep)
//! until the tip is sharp, then the [pickup](crate::pickup), and back to tip
//! prep for as long as the pickup says the tip needs it.
//!
//! [`OTipJob`] makes one tip and ends. A tip that passes is one the dip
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
use crate::experiment_log::ToolSchema;
use crate::pickup::{Pickup, PickupConfig, PickupEnd, PickupSignals};
use crate::routine::{Outcome, run_routine};
use crate::session::{Job, JobCx};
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

/// When to give up.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RoundsConfig {
    /// Rounds of tip prep and pickup for one tip.
    pub max_rounds: usize,
    /// Time limit for the whole job, over those of tip prep and the pickup.
    /// Unset, there is none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_duration_secs: Option<u64>,
}

impl Default for RoundsConfig {
    fn default() -> Self {
        Self {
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
        if self.o_tip.max_rounds == 0 {
            return Err("o_tip.max_rounds has to be 1 or more".into());
        }
        Ok(())
    }
}

/// Everything the job's log can contain beyond the built-in events.
pub fn log_schema() -> ToolSchema {
    ToolSchema::new("o_tip")
        .including(crate::tip_prep::log_schema())
        .including(crate::pickup::log_schema())
}

/// Makes one tip, see the [module docs](self).
pub struct OTipJob {
    config: OTipConfig,
    finder: Box<dyn RowFinder>,
    end: Option<PickupEnd>,
}

impl OTipJob {
    pub fn new(config: OTipConfig) -> Self {
        Self {
            config,
            finder: Box::new(CuoxMaskFinder::default()),
            end: None,
        }
    }

    /// How the pickup of the latest round ended, if it got that far. A job
    /// that completed has a tip that passed, or one left unverified.
    pub fn end(&self) -> Option<PickupEnd> {
        self.end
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

    /// Tip prep and pickup in turn, until a tip passes or it makes no sense
    /// to go on. Leaves the tip withdrawn.
    fn run(&mut self, cx: JobCx<'_>) -> Result<Outcome, SpmError> {
        self.config.validate().map_err(SpmError::Workflow)?;
        self.end = None;
        let OTipConfig { app, pickup, o_tip } = &self.config;
        let shutdown = match o_tip.max_duration_secs {
            Some(secs) => cx.shutdown.with_deadline(Duration::from_secs(secs)),
            None => cx.shutdown.clone(),
        };
        let signals = PickupSignals::resolve(cx.registry)?;
        let mut pickup = Pickup::new(app, pickup.clone(), signals, &*self.finder)?;
        // Tip prep can take hours, and the pickup would be refused after it.
        pickup.check_limits(cx.controller)?;

        // Tip prep may still take such a tip for sharp, and would send it
        // back as it is.
        let mut pulse_first = false;
        // A metal tip its fingerprint found clean dips again as it is.
        let mut sharp_already = false;
        for round in 1..=o_tip.max_rounds {
            if !sharp_already {
                log::info!("Round {round}: tip prep");
                let mut prep =
                    TipPrep::new(app, signals.freq_shift, signals.current).pulse_first(pulse_first);
                match run_routine(cx.controller, cx.events, &shutdown, &mut prep)? {
                    Outcome::Completed => {}
                    gave_up => return Ok(gave_up),
                }
            }

            log::info!("Round {round}: pickup");
            // Not into the marks of its own dips.
            pickup.start_in_a_new_area(sharp_already);
            let outcome = run_routine(cx.controller, cx.events, &shutdown, &mut pickup)?;
            self.end = pickup.end();
            // Without an end it was stopped, or out of time.
            match self.end {
                Some(end) if end.needs_tip_prep() => {
                    pulse_first = end.needs_pulse();
                    sharp_already = false;
                }
                Some(end) if end.dips_again() => sharp_already = true,
                _ => return Ok(outcome),
            }
        }
        Ok(Outcome::NotReached("no tip passed in the rounds it had"))
    }
}
