//! The events a pickup writes to its experiment log.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{PickupEnd, State};
use crate::experiment_log::{LogEvent, ToolSchema};
use crate::spm_controller::StreamSnapshot;

/// The routine entered a state. In order they are the path of the run.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct StateEvent {
    #[serde(flatten)]
    pub state: State,
}

impl LogEvent for StateEvent {
    const KIND: &'static str = "pickup/state";
}

/// One dip, and what the frequency shift said before and after it.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct DipEvent {
    /// Where, in metres.
    pub x_m: f64,
    pub y_m: f64,
    /// How far past the height the Z loop held, in metres.
    pub depth_m: f64,
    /// Frequency shift in Hz, at this spot with the loop closed, read twice.
    pub before_hz: [f64; 2],
    pub after_hz: [f64; 2],
    /// The gap between the two pairs in Hz, 0 if they overlap. The dip
    /// counts by this.
    pub change_hz: f64,
    /// Whether both readings after the dip passed the noise and drift gates.
    pub after_stable: bool,
    /// The stream during the dip, where there is one. A jump of the
    /// frequency shift in it may show the pickup itself; nothing is decided
    /// by it yet.
    pub trace: Option<StreamSnapshot>,
}

impl LogEvent for DipEvent {
    const KIND: &'static str = "pickup/dip";
}

/// A finished scan, an overview or a check.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct ScanEvent {
    /// Mean frequency shift of the trace, in Hz.
    pub mean_freq_shift_hz: f64,
}

impl LogEvent for ScanEvent {
    const KIND: &'static str = "pickup/scan";
}

/// The topography of a finished scan, for whoever watches the run.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct ImageEvent {
    /// Whether this is the scan after a dip, and not one to find bands on.
    pub check: bool,
    pub width_m: f64,
    pub height_m: f64,
    /// Heights of the trace in metres, line by line from the top of the
    /// image: Z, turned over where it rises toward the surface.
    pub z_m: Vec<Vec<f32>>,
}

impl LogEvent for ImageEvent {
    const KIND: &'static str = "pickup/image";
}

/// Where the close-up of the tip belongs, which is where its fingerprint is
/// taken if one is: on a band of the check scan, clear of the dips. Missing
/// when there is no room for it.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct CloseUpEvent {
    /// Center of the frame, in metres.
    pub x_m: f64,
    pub y_m: f64,
    /// Across the rows and along them, in metres.
    pub width_m: f64,
    pub height_m: f64,
    /// Clockwise.
    pub angle_deg: f64,
}

impl LogEvent for CloseUpEvent {
    const KIND: &'static str = "pickup/close_up";
}

/// How the pickup ended. Missing when a budget, a stop or an error did it.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug)]
pub struct EndEvent {
    pub end: PickupEnd,
    /// Whether tip prep has to run before the next try.
    pub needs_tip_prep: bool,
}

impl LogEvent for EndEvent {
    const KIND: &'static str = "pickup/end";
}

/// Everything a pickup log can contain beyond the built-in events.
pub fn log_schema() -> ToolSchema {
    ToolSchema::new("pickup")
        .with::<StateEvent>()
        .with::<DipEvent>()
        .with::<ScanEvent>()
        .with::<ImageEvent>()
        .with::<CloseUpEvent>()
        .with::<EndEvent>()
        .including(crate::fingerprint::log_schema())
}
