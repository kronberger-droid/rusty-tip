//! Picking up an O atom: dip a sharp tip into a band of CuOx rows until its
//! frequency shift changes, then see on a scan whether the tip survived.
//!
//! The routine is a state machine. What it decides is in [`machine`], one
//! function without a controller; what it does in each state is in
//! [`runner`].
//!
//! ```mermaid
//! stateDiagram-v2
//!     [*] --> Overview
//!     Overview --> Dip: a band
//!     Overview --> Overview: none, on to a new area
//!     Dip --> Dip: shift unchanged, deeper or at the next spot
//!     Dip --> Check: shift changed
//!     Check --> [*]: mean shift in range
//! ```
//!
//! Contact ends it from any state. It starts from a tip known to be sharp,
//! which [tip prep](crate::tip_prep) leaves behind, and judges one tip per
//! run. It does not tell an O tip from a Cu tip: their scans overlap too
//! much, so that is left to whoever labels them.

pub mod config;
pub mod events;
pub mod machine;
pub mod runner;
mod sites;

pub(crate) use sites::on_sample;

pub use config::PickupConfig;
pub use events::{CloseUpEvent, DipEvent, EndEvent, ScanEvent, StateEvent, log_schema};
pub use machine::{PickupEnd, Seen, State, Step};
pub use runner::{Pickup, PickupSignals};
