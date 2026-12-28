//! Taking a fingerprint: a close-up of a band of CuOx rows, scanned with the
//! Z loop off while the tip comes nearer, until the oxygen repels it.
//!
//! The frame lies along the band with its lines across the rows, as the
//! [pickup](crate::pickup) places it. The loop is let go over the bare Cu in
//! the corner the scan starts in, and every line is judged by a
//! [`StopCheck`](crate::analyzer::fingerprint::StopCheck) as it is read.
//! After each period along the rows the tip steps nearer, but only while the
//! check sees the band: it never comes nearer blind.
//!
//! [`take`] does it with the tip where it is, for a routine that has just
//! scanned the band. [`Fingerprint`] is the routine around it, which lands
//! first, for trying it at a frame set by hand.
//!
//! However it ends, the tip goes back to the height the loop held, the scan
//! stops, the loop closes, and the scan settings are put back, in that order.

mod runner;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::analyzer::fingerprint::{SIGHT_PERIODS, StopConfig};
use crate::experiment_log::{LogEvent, ToolSchema};

pub(crate) use runner::check_limits;
pub use runner::{Fingerprint, Taken, take};

/// Periods along the rows a [`StopCheck`](crate::analyzer::fingerprint::StopCheck)
/// needs before it sees the band, and to believe that the oxygen repels.
const WARM_UP_PERIODS: usize = SIGHT_PERIODS;
const STOP_PERIODS: usize = 3;
/// Steps at the slow pace a frame has room for.
const SLOW_STEPS: usize = 4;

/// Units are SI. Depths count from the height the Z loop holds, positive
/// toward the surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct FingerprintConfig {
    /// Bias and current the Z loop holds before it is let go. Only the
    /// [`Fingerprint`] routine sets them; [`take`] goes by what is set.
    #[schemars(extend("x-unit" = "V"))]
    pub bias_v: f64,
    #[schemars(extend("x-unit" = "A"))]
    pub z_setpoint_a: f64,
    /// Bias while the loop is off, 0 V unless told otherwise. `None` keeps
    /// the one the loop had, which a config file cannot ask for. The tip comes several hundred pm nearer than the
    /// loop held it, where a bias made for tunnelling draws a current the
    /// preamplifier cannot take. Best would be the bias the least current
    /// flows at on this surface, which nothing finds yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-unit" = "V"))]
    pub scan_bias_v: Option<f64>,
    /// Distance between two pixels and between two lines.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub pixel_m: f64,
    /// Speed along the lines, in m/s both ways. Unset, the one the
    /// controller is set to.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-unit" = "m/s"))]
    pub scan_speed_m_s: Option<f64>,
    /// Wait over the bare Cu before the loop is let go.
    #[schemars(extend("x-unit" = "ms"))]
    pub settle_ms: u64,
    /// How much nearer the tip goes after every period along the rows.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub step_m: f64,
    /// Periods the tip rests at a height once the oxygen has begun to tell:
    /// the rows show and the oxygen lines are less like the copper lines
    /// than `metal_correlation`. On recorded fingerprints the oxygen turned
    /// over periods after the last step, so a step every period goes past
    /// it.
    pub rest_periods: usize,
    /// The nearest it goes. `max_dip_m` of the limits file has to allow it.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub max_approach_m: f64,
    /// Periods along the rows without a band in sight after which it gives
    /// up.
    pub blind_periods: usize,
    /// How alike the oxygen and the copper lines have to be still over the
    /// last period for a tip the oxygen never repelled to be a metal tip, as
    /// their correlation. Below it they were growing apart, as they do
    /// before the oxygen repels.
    pub metal_correlation: f64,
    /// Frequency shift on the bare Cu below which it gives up. Unset, there
    /// is no such limit.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-unit" = "Hz"))]
    pub min_bare_shift_hz: Option<f64>,
    /// When to stop.
    pub stop: StopConfig,
}

impl Default for FingerprintConfig {
    fn default() -> Self {
        Self {
            bias_v: -0.2,
            z_setpoint_a: 100e-12,
            scan_bias_v: Some(0.0),
            pixel_m: 0.02e-9,
            scan_speed_m_s: None,
            settle_ms: 500,
            step_m: 20e-12,
            rest_periods: 3,
            max_approach_m: 600e-12,
            blind_periods: 3,
            metal_correlation: 0.9,
            min_bare_shift_hz: None,
            stop: StopConfig::default(),
        }
    }
}

impl FingerprintConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (name, value) in [
            ("z_setpoint_a", Some(self.z_setpoint_a)),
            ("pixel_m", Some(self.pixel_m)),
            ("step_m", Some(self.step_m)),
            ("max_approach_m", Some(self.max_approach_m)),
            ("scan_speed_m_s", self.scan_speed_m_s),
        ] {
            if let Some(value) = value
                && (!value.is_finite() || value <= 0.0)
            {
                return Err(format!(
                    "fingerprint.{name} has to be positive, not {value}"
                ));
            }
        }
        if !(-1.0..=1.0).contains(&self.metal_correlation) {
            return Err("fingerprint.metal_correlation has to be from -1 to 1".into());
        }
        if self.blind_periods == 0 {
            return Err("fingerprint.blind_periods has to be 1 or more".into());
        }
        if self.rest_periods == 0 {
            return Err("fingerprint.rest_periods has to be 1 or more".into());
        }
        Ok(())
    }

    /// Steps from the height the loop held to the nearest the tip goes.
    pub fn steps(&self) -> usize {
        // What rounding leaves of an exact fit is no step.
        (self.max_approach_m / self.step_m - 1e-6).ceil().max(1.0) as usize
    }

    /// Length along the rows a frame needs for the tip to get all the way,
    /// a few of its steps at the slow pace, and a stop there still to be
    /// seen.
    pub fn frame_height_m(&self) -> f64 {
        let slow = SLOW_STEPS * (self.rest_periods - 1);
        (WARM_UP_PERIODS + self.steps() + slow + STOP_PERIODS) as f64 * self.stop.along_row_m
    }
}

/// How a fingerprint ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FingerprintEnd {
    /// The oxygen repelled the tip: this is the fingerprint.
    Repulsion,
    /// The tip changed on the way.
    TipChange,
    /// The tip went as near as it may, or the frame ended, without either.
    NoStop,
    /// No band showed for too long.
    NoBand,
    /// The oxygen did not repel the tip, but its lines and the copper's were
    /// growing apart when the scan ended: too early to call it a metal tip.
    Turning,
    /// The frequency shift on the bare Cu fell below its limit.
    ShiftLimit,
    /// The tip touched the surface.
    Contact,
}

impl FingerprintEnd {
    pub fn reason(self) -> &'static str {
        match self {
            Self::Repulsion => "the oxygen repelled the tip",
            Self::TipChange => "the tip changed during the fingerprint",
            Self::NoStop => "the oxygen never repelled the tip",
            Self::NoBand => "no band showed in the fingerprint",
            Self::Turning => "the oxygen had begun to tell, but did not repel the tip",
            Self::ShiftLimit => "the frequency shift on the bare Cu fell below its limit",
            Self::Contact => "the tip touched the surface during the fingerprint",
        }
    }
}

/// One line, both directions, as it was judged.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct LineEvent {
    /// In the order scanned, from 0: the scan runs up, so from the bottom
    /// of the frame.
    pub line: usize,
    /// How many lines the scan has.
    pub of: usize,
    /// How far past the height the loop held the tip was told to be.
    pub depth_m: f64,
    /// Mean frequency shift at both ends of the line, in Hz.
    pub bare_shift_hz: f64,
    /// Correlation of the profiles across the rows on the oxygen and on the
    /// copper lines. Missing while no band shows.
    pub correlation: Option<f64>,
    /// The line itself: the frequency shift in Hz, the mean of both
    /// directions, from the left of the frame.
    pub shift_hz: Vec<f32>,
}

impl LogEvent for LineEvent {
    const KIND: &'static str = "fingerprint/line";
}

/// How the fingerprint ended, and where.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct EndEvent {
    pub end: FingerprintEnd,
    /// The last line judged, missing if none was.
    pub line: Option<usize>,
    pub depth_m: f64,
}

impl LogEvent for EndEvent {
    const KIND: &'static str = "fingerprint/end";
}

/// Everything a fingerprint log can contain beyond the built-in events.
pub fn log_schema() -> ToolSchema {
    ToolSchema::new("fingerprint")
        .with::<LineEvent>()
        .with::<EndEvent>()
        .including(crate::routine::log_schema())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_frame_has_to_hold_the_warm_up_every_step_the_rests_and_the_stop() {
        let config = FingerprintConfig::default();
        assert_eq!(config.steps(), 30);
        // Four steps with two more periods of rest each.
        assert!((config.frame_height_m() - (4 + 30 + 8 + 3) as f64 * 0.361e-9).abs() < 1e-15);
        let hasty = FingerprintConfig {
            rest_periods: 1,
            ..FingerprintConfig::default()
        };
        assert!((hasty.frame_height_m() - 37.0 * 0.361e-9).abs() < 1e-15);
        let coarse = FingerprintConfig {
            step_m: 50e-12,
            ..FingerprintConfig::default()
        };
        assert_eq!(coarse.steps(), 12);
    }
}
