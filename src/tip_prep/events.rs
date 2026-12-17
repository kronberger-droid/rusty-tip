//! The events tip prep writes to its experiment log, and their declaration.
//!
//! Each struct is one event kind. The JSON written is the struct serialized;
//! the schema in the run header is generated from the same struct, so the
//! two cannot disagree. Add a field here and the schema snapshot test fails
//! until the snapshot is updated, which is the review point for a format
//! change.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::controllers::{ControllerAppliedEvent, ControllerReading};
use crate::experiment_log::{LogEvent, ToolSchema};

/// One pulse cycle: what was fired, what was measured afterwards.
///
/// The GUI's status panel and pulse history are drawn from this.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct CycleEvent {
    /// 1-based cycle number.
    pub cycle: usize,
    /// Seconds since the budget clock started.
    pub elapsed_secs: f64,
    /// Frequency shift measured after the reposition, in Hz. Not a reading
    /// when the tip landed in contact, see [`ContactEvent`].
    pub freq_shift: f64,
    /// The pulse as fired, sign included, in volts.
    pub pulse_voltage: f64,
    /// Whether `freq_shift` fell inside the sharp window.
    pub is_sharp: bool,
}

impl LogEvent for CycleEvent {
    const KIND: &'static str = "tip_prep/cycle";
}

/// A change of phase: pulsing, or a step of the sharpness confirmation and
/// stability check.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub enum PhaseEvent {
    /// The pulse cycles are running: at the start, and again after a
    /// confirmation or stability check that did not end the run.
    Pulsing,
    /// Three reposition-and-read confirmations are starting.
    Confirming,
    /// Confirmed sharp; the bias sweeps are starting.
    StabilityCheck {
        /// The confirmed frequency shift the final read is compared to, Hz.
        baseline_freq_shift: f64,
    },
    /// The final read stayed within the allowed change: the tip is done.
    Stable { final_freq_shift: f64 },
    /// The final read moved past the allowed change.
    Unstable {
        final_freq_shift: f64,
        /// `|final - baseline|`, Hz.
        change: f64,
        /// The configured allowed change, Hz.
        threshold: f64,
    },
}

impl LogEvent for PhaseEvent {
    const KIND: &'static str = "tip_prep/phase";
}

/// The maximum-voltage pulse fired after a failed stability check, with the
/// tip still engaged from the final read.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct MaxPulseEvent {
    /// The pulse as fired, sign included, in volts.
    pub pulse_voltage: f64,
}

impl LogEvent for MaxPulseEvent {
    const KIND: &'static str = "tip_prep/max_pulse";
}

/// The frequency shift sat at the PLL's limit or was frozen, or the contact
/// check of the machine found contact, so the tip is taken to be in contact.
/// One per site.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct ContactEvent {
    /// Mean of the batch, in Hz.
    pub freq_shift: f64,
    /// Largest shift the PLL can follow, in Hz, unless the controller
    /// could not say.
    pub limit_hz: Option<f64>,
    /// Whether most of the batch was one exact value.
    pub frozen: bool,
    /// Sites in contact in a row, this one included. At the configured
    /// number the tip backs off and pulses.
    pub in_a_row: usize,
}

impl LogEvent for ContactEvent {
    const KIND: &'static str = "tip_prep/contact";
}

/// The run switched to a config handed to it while running, between two
/// pulse cycles.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct ConfigReloadedEvent {
    /// The last cycle run on the config before, 0 before the first.
    pub after_cycle: usize,
    /// The config as applied, the run's own setup kept.
    pub config: serde_json::Value,
    /// Paths of the fields the sent config changed but the run kept, as
    /// they describe its setup. They apply from the next run.
    pub kept: Vec<String>,
}

impl LogEvent for ConfigReloadedEvent {
    const KIND: &'static str = "tip_prep/config_reloaded";
}

/// Everything a tip-prep log can contain beyond the built-in events,
/// including what the routine harness emits on its behalf.
pub fn log_schema() -> ToolSchema {
    ToolSchema::new("tip_prep")
        .with::<CycleEvent>()
        .with::<PhaseEvent>()
        .with::<MaxPulseEvent>()
        .with::<ContactEvent>()
        .with::<ConfigReloadedEvent>()
        .with::<ControllerAppliedEvent>()
        .with::<ControllerReading>()
        .including(crate::routine::log_schema())
}
