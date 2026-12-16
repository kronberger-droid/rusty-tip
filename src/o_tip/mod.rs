//! A tip that carries an O atom, unattended: [tip prep](crate::tip_prep)
//! until the tip is sharp, then the [pickup](crate::pickup), and back to tip
//! prep for as long as the pickup says the tip needs it.
//!
//! [`OTipJob`] makes one tip and ends. A tip that passes is one the dip
//! changed and that still scans well; whether it carries an O atom is not
//! told, see [`crate::pickup`].

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use config::ConfigError;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::analyzer::cuox_rows::CuoxRowDetector;
use crate::analyzer::rows::RowFinder;
use crate::config::AppConfig;
use crate::event::{Event, EventEmitter};
use crate::experiment_log::{LogEvent, ToolSchema};
use crate::pickup::{Pickup, PickupConfig, PickupEnd, PickupSignals};
use crate::routine::{Outcome, run_part};
use crate::session::{Job, JobCx};
use crate::spm_error::SpmError;
use crate::tip_prep::TipPrep;

/// One file for the whole job: a tip-prep config with two more tables.
/// `tip-prep` reads the same file and ignores them.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct OTipConfig {
    #[serde(flatten)]
    pub app: AppConfig,
    #[serde(default)]
    pub pickup: PickupConfig,
    #[serde(default)]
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

/// One round is over: tip prep made the tip sharp, and this came of the
/// pickup.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, PartialEq)]
pub struct RoundEvent {
    /// Counted from 1.
    pub round: usize,
    pub pickup: PickupEnd,
}

impl LogEvent for RoundEvent {
    const KIND: &'static str = "o_tip/round";
}

/// Everything the job's log can contain beyond the built-in events.
pub fn log_schema() -> ToolSchema {
    ToolSchema::new("o_tip")
        .with::<RoundEvent>()
        .including(crate::tip_prep::log_schema())
        .including(crate::pickup::log_schema())
}

/// Makes one tip, see the [module docs](self).
pub struct OTipJob {
    config: OTipConfig,
    finder: Arc<dyn RowFinder>,
}

impl OTipJob {
    pub fn new(config: OTipConfig) -> Self {
        Self {
            config,
            finder: Arc::new(CuoxRowDetector::default()),
        }
    }

    /// Find the bands with this one.
    pub fn with_finder(mut self, finder: Arc<dyn RowFinder>) -> Self {
        self.finder = finder;
        self
    }

    /// Tip prep and pickup in turn, until a tip passes or it makes no sense
    /// to go on. Leaves the tip withdrawn.
    fn make_tip(&self, cx: JobCx<'_>) -> Result<Outcome, SpmError> {
        let app = &self.config.app;
        let signals = PickupSignals::resolve(cx.registry)?;
        let mut pickup = Pickup::new(
            app,
            self.config.pickup.clone(),
            signals,
            Box::new(Arc::clone(&self.finder)),
        )?;
        // Tip prep can take hours, and no dip would be allowed after it.
        pickup.check_limits(cx.controller.limits())?;

        for round in 1..=self.config.o_tip.max_rounds {
            log::info!("Round {round}: tip prep");
            let mut prep = TipPrep::new(app, signals.freq_shift, signals.current);
            match run_part(cx.controller, cx.events, cx.shutdown, &mut prep)? {
                Outcome::Completed => {}
                gave_up => return Ok(gave_up),
            }

            log::info!("Round {round}: pickup");
            let outcome = run_part(cx.controller, cx.events, cx.shutdown, &mut pickup)?;
            // Without an end it was stopped, or out of time.
            let Some(end) = pickup.end() else {
                return Ok(outcome);
            };
            cx.events
                .emit(Event::typed(&RoundEvent { round, pickup: end }));
            if !end.needs_tip_prep() {
                return Ok(outcome);
            }
        }
        Ok(Outcome::NotReached("no tip passed in the rounds it had"))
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

    fn run(&mut self, cx: JobCx<'_>) -> Result<Outcome, SpmError> {
        self.config.validate().map_err(SpmError::Workflow)?;
        let shutdown = match self.config.o_tip.max_duration_secs {
            Some(secs) => cx.shutdown.with_deadline(Duration::from_secs(secs)),
            None => cx.shutdown.clone(),
        };
        self.make_tip(JobCx {
            shutdown: &shutdown,
            ..cx
        })
    }
}
