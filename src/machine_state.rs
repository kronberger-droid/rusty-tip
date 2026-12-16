//! What the machine is doing, and what may be asked of it next.
//!
//! Three pieces that meet here, so that whoever enforces them and whoever
//! writes rules or routines can work apart:
//!
//! - [`MachineState`], a snapshot: part of it read back from the controller,
//!   part of it remembered, since no controller can report it.
//! - [`Command`], an operation that could cost the tip, described before it
//!   is sent, and [`Rule`], which looks at both and may refuse.
//! - [`Requirement`], what a routine needs to hold before it starts.
//!
//! Every fact is an `Option`, and `None` means *unknown*, never *fine*: a
//! rule or requirement that needs an unknown fact refuses.
//!
//! [`GuardedController`](crate::guarded::GuardedController) keeps the state
//! and asks the rules before it sends a command; [`rules`](crate::rules) has
//! the ones the library comes with.

use std::fmt;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::controllers::{ControllerId, ControllerParams, ZLoopInput};
use crate::signal_registry::SignalIndex;
use crate::spm_controller::{SpmController, ZControllerStatus};
use crate::spm_error::SpmError;

/// Share of the PLL's limit from which a frequency shift counts as railed.
const RAIL_SHARE: f64 = 0.98;

/// The PLL's two loops, in the order they are switched on.
pub(crate) const PLL_LOOPS: [ControllerId; 2] = [
    ControllerId::PllAmplitude { modulator: 1 },
    ControllerId::PllPhase { modulator: 1 },
];

/// Which way the Z signal counts. It can differ between instruments, and a
/// depth taken with the wrong one turns a limit into a crash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TowardSurface {
    /// Z grows as the tip nears the surface.
    Increasing,
    /// Z falls as the tip nears the surface.
    #[default]
    Decreasing,
}

impl TowardSurface {
    /// How much nearer to the surface a change of Z by `rise_m` brings the
    /// tip; negative when it takes it away.
    pub fn nearer_by(self, rise_m: f64) -> f64 {
        match self {
            Self::Increasing => rise_m,
            Self::Decreasing => -rise_m,
        }
    }
}

/// The Z feedback loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Feedback {
    On,
    Off,
}

/// Where the tip is, coarsely.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engagement {
    /// On the way to the surface, landed or not.
    Approaching,
    Engaged,
    /// Backed off by a relative Z home, still within reach of the loop.
    Homed,
    Withdrawn,
}

/// What is known about the tip touching the surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Contact {
    Clear,
    Suspected,
    /// Nobody looked since the tip last moved, or the check could not tell.
    #[default]
    Unknown,
    /// This machine has no check, by the operator's choice.
    NotChecked,
}

/// What is known about the apex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TipCondition {
    /// Conditioned metal, ready for a pickup.
    Sharp,
    /// Carries an O atom.
    Oxygen,
    /// Needs conditioning.
    Damaged,
}

/// An error naming the first of the PLL's loops that is off: without both,
/// the frequency shift is a number without a meaning.
pub(crate) fn require_pll_loops(controller: &mut dyn SpmController) -> Result<(), SpmError> {
    for id in PLL_LOOPS {
        if !controller.controller_enabled(id)? {
            return Err(SpmError::Workflow(format!(
                "no frequency shift to go by: the {id} loop is switched off"
            )));
        }
    }
    Ok(())
}

/// The phase-locked loop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PllState {
    pub freq_shift_hz: Option<f64>,
    /// Largest shift the PLL can follow, to either side.
    pub limit_hz: Option<f64>,
    /// Whether the amplitude and the phase loop are both on.
    pub loops_on: bool,
}

/// Whether a shift sits at the end of a PLL's range.
pub(crate) fn railed(freq_shift_hz: f64, limit_hz: f64) -> bool {
    freq_shift_hz.is_nan() || freq_shift_hz.abs() >= RAIL_SHARE * limit_hz
}

impl PllState {
    /// The shift sits at the end of the range: the PLL has lost the
    /// resonance, most likely since the tip touches the surface. `None`
    /// without a shift or a limit to compare it to.
    pub fn railed(&self) -> Option<bool> {
        Some(railed(self.freq_shift_hz?, self.limit_hz?))
    }

    pub fn ok(&self) -> bool {
        self.loops_on && self.railed() == Some(false)
    }
}

/// A snapshot of the machine. See the [module docs](self).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MachineState {
    // Read back by `refresh`.
    pub feedback: Option<Feedback>,
    /// What the Z loop regulates on, or would if it were on. What is safe
    /// depends on it: a bias that a current loop answers by retracting may
    /// not move a frequency-shift loop at all.
    pub loop_input: Option<ZLoopInput>,
    /// In the unit of the loop's input.
    pub z_setpoint: Option<f64>,
    pub bias_v: Option<f64>,
    pub scan_running: Option<bool>,
    pub pll: Option<PllState>,
    pub z_m: Option<f64>,

    // Remembered, since the controller cannot say. Kept by `refresh`.
    /// Z when the loop last held the tip at the surface, the height a dip
    /// counts from. Gone after a withdraw, an approach or a coarse step.
    pub last_feedback_z_m: Option<f64>,
    pub engagement: Option<Engagement>,
    pub contact: Contact,
    /// Whether Z home was last set to back off from wherever the tip is.
    pub home_backs_off: Option<bool>,
    pub tip: Option<TipCondition>,
}

impl MachineState {
    /// Read back what the controller can report, and keep the rest.
    ///
    /// A value the controller does not support or fails to give becomes
    /// `None`. Only a broken connection is an error, and then every value
    /// read back is unknown.
    pub fn refresh(
        &mut self,
        controller: &mut dyn SpmController,
        freq_shift: Option<SignalIndex>,
    ) -> Result<(), SpmError> {
        self.read_back(controller, Facts::ALL)?;
        let rest = (|| {
            let scan_running = known(controller.scan_status())?;
            let pll = known(read_pll(controller, freq_shift))?;
            Ok((scan_running, pll))
        })();
        match rest {
            Ok((scan_running, pll)) => {
                (self.scan_running, self.pll) = (scan_running, pll);
                Ok(())
            }
            Err(e) => {
                self.clear_readings();
                Err(e)
            }
        }
    }

    fn clear_readings(&mut self) {
        (self.feedback, self.bias_v, self.scan_running) = (None, None, None);
        (self.pll, self.z_m) = (None, None);
        (self.loop_input, self.z_setpoint) = (None, None);
    }

    /// Read back whether the loop is on, Z, and what `facts` asks for; contact
    /// takes a check and is not read here. Every other value read back
    /// becomes unknown, so nothing old is taken for current.
    pub(crate) fn read_back(
        &mut self,
        controller: &mut dyn SpmController,
        facts: Facts,
    ) -> Result<(), SpmError> {
        self.clear_readings();
        let status = known(controller.z_controller_status())?;
        if let Some(status) = status {
            self.saw_z_status(status);
        }
        let z_m = known(controller.z_position())?;
        let z_loop = if facts.loop_input {
            known(controller.read_controller(ControllerId::Z))?
        } else {
            None
        };
        let bias_v = if facts.bias {
            known(controller.get_bias())?
        } else {
            None
        };

        self.feedback = status.and_then(feedback_of);
        (self.z_m, self.bias_v) = (z_m, bias_v);
        if let Some(ControllerParams::Z(params)) = z_loop.map(|reading| reading.params) {
            self.loop_input = Some(params.input());
            self.z_setpoint = Some(params.setpoint);
        }
        let landed = self.engagement != Some(Engagement::Approaching);
        if landed && self.feedback == Some(Feedback::On) && z_m.is_some() {
            self.last_feedback_z_m = z_m;
        }
        Ok(())
    }

    /// The tip moved, or was told to. A clear reading was of where it stood;
    /// a suspicion stays until a reading clears it.
    pub(crate) fn moved(&mut self, engagement: Option<Engagement>) {
        self.engagement = engagement;
        self.contact_is_stale();
    }

    /// [`moved`](Self::moved), to where the height the loop last held says
    /// nothing about the surface any more.
    pub(crate) fn moved_away(&mut self, engagement: Option<Engagement>) {
        self.last_feedback_z_m = None;
        self.moved(engagement);
    }

    /// Touching the surface leaves an apex nobody can vouch for.
    pub(crate) fn saw_contact(&mut self, contact: Contact) {
        self.contact = contact;
        if contact == Contact::Suspected {
            self.tip = None;
        }
    }

    pub(crate) fn contact_is_stale(&mut self) {
        if self.contact == Contact::Clear {
            self.contact = Contact::Unknown;
        }
    }

    /// A tripped safe-tip has pulled the tip back by itself.
    pub(crate) fn saw_z_status(&mut self, status: ZControllerStatus) {
        if status == ZControllerStatus::SafeTip {
            self.moved_away(Some(Engagement::Withdrawn));
        }
    }

    /// How much nearer to the surface `z_m` is than the last height under
    /// feedback, in metres; negative when it is further away.
    pub fn depth_of(&self, z_m: f64, toward: TowardSurface) -> Option<f64> {
        Some(toward.nearer_by(z_m - self.last_feedback_z_m?))
    }

    /// Those of `requirements` that do not hold, or are not known to.
    pub fn unmet(&self, requirements: &[Requirement]) -> Vec<Requirement> {
        requirements
            .iter()
            .copied()
            .filter(|r| !r.holds(self))
            .collect()
    }
}

/// A failed read as an unknown value, unless the connection is gone.
fn known<T>(read: Result<T, SpmError>) -> Result<Option<T>, SpmError> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.is_connection_error() => Err(e),
        Err(e) => {
            log::debug!("Machine state: left unknown, {e}");
            Ok(None)
        }
    }
}

/// `None` while the loop is held or changing over.
fn feedback_of(status: ZControllerStatus) -> Option<Feedback> {
    match status {
        ZControllerStatus::On => Some(Feedback::On),
        // A tripped safe-tip has switched the loop off.
        ZControllerStatus::Off | ZControllerStatus::SafeTip => Some(Feedback::Off),
        ZControllerStatus::Hold
        | ZControllerStatus::SwitchingOff
        | ZControllerStatus::Withdrawing => None,
    }
}

fn read_pll(
    controller: &mut dyn SpmController,
    freq_shift: Option<SignalIndex>,
) -> Result<PllState, SpmError> {
    let mut loops_on = true;
    for id in PLL_LOOPS {
        loops_on &= controller.controller_enabled(id)?;
    }
    let mut pll = PllState {
        freq_shift_hz: None,
        limit_hz: None,
        loops_on,
    };
    if let Some(signal) = freq_shift {
        pll.freq_shift_hz = known(controller.read_signal(signal, true))?;
        pll.limit_hz = known(controller.pll_limit_hz())?;
    }
    Ok(pll)
}

/// Something a routine needs before it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Requirement {
    FeedbackOn,
    Engaged,
    Withdrawn,
    NoContact,
    /// Both of the PLL's loops on, wherever the frequency shift sits.
    PllOn,
    /// [`PllOn`](Self::PllOn), and the shift off the limit.
    PllOk,
    ScanIdle,
    TipSharp,
}

impl Requirement {
    /// Whether `state` is known to meet this.
    pub fn holds(self, state: &MachineState) -> bool {
        match self {
            Self::FeedbackOn => state.feedback == Some(Feedback::On),
            Self::Engaged => state.engagement == Some(Engagement::Engaged),
            Self::Withdrawn => state.engagement == Some(Engagement::Withdrawn),
            // Without a check the operator answers for this.
            Self::NoContact => matches!(state.contact, Contact::Clear | Contact::NotChecked),
            Self::PllOn => state.pll.is_some_and(|pll| pll.loops_on),
            Self::PllOk => state.pll.is_some_and(|pll| pll.ok()),
            Self::ScanIdle => state.scan_running == Some(false),
            Self::TipSharp => state.tip == Some(TipCondition::Sharp),
        }
    }
}

impl fmt::Display for Requirement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FeedbackOn => "the Z loop on",
            Self::Engaged => "the tip engaged",
            Self::Withdrawn => "the tip withdrawn",
            Self::NoContact => "a tip that is not in contact",
            Self::PllOn => "both loops of the PLL on",
            Self::PllOk => "the PLL on, with its frequency shift off the limit",
            Self::ScanIdle => "no scan running",
            Self::TipSharp => "a tip known to be sharp",
        })
    }
}

/// A routine that did not start, and what it was missing. Nothing on the
/// instrument was touched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotReady {
    pub routine: String,
    /// What did not hold, or was not known to.
    pub missing: Vec<Requirement>,
}

impl fmt::Display for NotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let missing: Vec<String> = self.missing.iter().map(ToString::to_string).collect();
        write!(
            f,
            "{} did not start, it needs {}",
            self.routine,
            missing.join("; ")
        )
    }
}

impl std::error::Error for NotReady {}

/// An operation that could cost the tip, described before it is sent.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "command")]
pub enum Command {
    /// Always allowed: it is the way out.
    Withdraw,
    SetBias {
        volts: f64,
    },
    /// `volts` is what the tip ends up at, not a step from the bias.
    Pulse {
        volts: f64,
    },
    /// In the unit of the loop's input.
    SetZSetpoint {
        setpoint: f64,
    },
    FeedbackOff,
    /// The loop takes the tip to wherever its setpoint is met.
    FeedbackOn,
    /// Make the Z loop regulate on another signal.
    SwitchLoopInput,
    /// Anything may be in a settings file.
    LoadSettings,
    /// Go to Z home, with the loop off.
    GoHome,
    /// Place the tip at a Z with the loop off.
    MoveZ {
        z_m: f64,
    },
    /// Push the apex toward the surface, `depth_m` past the height the loop
    /// held: positive is nearer, whichever way Z counts.
    Dip {
        depth_m: f64,
        /// The voltage furthest from zero at any point of the dip. The tip
        /// shaper applies up to two.
        peak_bias_v: f64,
    },
    /// Bring the tip to the surface until the loop holds it.
    Approach,
    /// Coarse steps; `z` positive approaches.
    CoarseMove {
        x: i32,
        y: i32,
        z: i32,
    },
    /// Coarse steps to a position, however many it takes.
    CoarseMoveTo,
}

/// What a [`Rule`] needs looked up for a command, each at a cost: these take
/// several round trips. The rest of the [`MachineState`] a rule may go by is
/// remembered or always read, except the PLL and the scan, which are not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Facts {
    pub bias: bool,
    /// What the Z loop regulates on, and its setpoint.
    pub loop_input: bool,
    pub contact: bool,
}

impl Facts {
    pub const NONE: Self = Self {
        bias: false,
        loop_input: false,
        contact: false,
    };
    pub const ALL: Self = Self {
        bias: true,
        loop_input: true,
        contact: true,
    };

    fn and(self, other: Self) -> Self {
        Self {
            bias: self.bias || other.bias,
            loop_input: self.loop_input || other.loop_input,
            contact: self.contact || other.contact,
        }
    }
}

/// One thing that must never be done to the tip.
pub trait Rule: Send + Sync {
    /// Short identifier, for the log.
    fn name(&self) -> &str;

    /// What [`check`](Self::check) goes by for `command`. What is not asked
    /// for may be unknown or out of date.
    fn needs(&self, _command: &Command) -> Facts {
        Facts::ALL
    }

    /// `Err` with the reason to refuse `command` in `state`. A rule has
    /// nothing to say about a command it does not concern, and refuses one
    /// it does when a fact it needs is unknown.
    fn check(&self, command: &Command, state: &MachineState) -> Result<(), String>;
}

/// A command a [`Rule`] refused.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Refusal {
    pub rule: String,
    pub reason: String,
    pub command: Command,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} refused by {}: {}",
            self.command, self.rule, self.reason
        )
    }
}

impl std::error::Error for Refusal {}

/// Rules that all have to agree.
#[derive(Default)]
pub struct RuleSet {
    rules: Vec<Box<dyn Rule>>,
}

impl RuleSet {
    pub fn new(rules: Vec<Box<dyn Rule>>) -> Self {
        Self { rules }
    }

    /// What the rules together need looked up for `command`.
    pub fn needs(&self, command: &Command) -> Facts {
        self.rules
            .iter()
            .fold(Facts::NONE, |facts, rule| facts.and(rule.needs(command)))
    }

    /// Ask every rule in order; the first refusal stands. A withdraw is
    /// never put to them.
    pub fn check(&self, command: &Command, state: &MachineState) -> Result<(), Refusal> {
        if *command == Command::Withdraw {
            return Ok(());
        }
        for rule in &self.rules {
            rule.check(command, state).map_err(|reason| Refusal {
                rule: rule.name().into(),
                reason,
                command: *command,
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::controllers::ZQuantity;
    use crate::mock_controller::{FaultKind, MockController};

    const FREQ_SHIFT: SignalIndex = SignalIndex(2);

    fn mock() -> crate::mock_controller::MockControllerBuilder {
        MockController::builder()
            .freq_shift_index(FREQ_SHIFT)
            .freq_shift(crate::mock_controller::models::always(-1.0))
    }

    #[test]
    fn nothing_known_meets_no_requirement() {
        let all = [
            Requirement::FeedbackOn,
            Requirement::Engaged,
            Requirement::Withdrawn,
            Requirement::NoContact,
            Requirement::PllOn,
            Requirement::PllOk,
            Requirement::ScanIdle,
            Requirement::TipSharp,
        ];
        assert_eq!(MachineState::default().unmet(&all), all);
    }

    #[test]
    fn a_refresh_names_the_loop_input_and_keeps_what_was_remembered() {
        let mut controller = mock().build();
        let mut state = MachineState {
            tip: Some(TipCondition::Sharp),
            contact: Contact::Clear,
            ..Default::default()
        };
        state.refresh(&mut controller, Some(FREQ_SHIFT)).unwrap();

        assert_eq!(state.feedback, Some(Feedback::On));
        let input = state.loop_input.expect("the mock has a Z loop");
        assert_eq!(input.quantity, ZQuantity::Current);
        assert_eq!(state.last_feedback_z_m, state.z_m);
        assert!(
            state
                .unmet(&[
                    Requirement::PllOk,
                    Requirement::ScanIdle,
                    Requirement::NoContact,
                    Requirement::TipSharp
                ])
                .is_empty(),
            "{state:?}"
        );
    }

    /// The feedback height is what a dip counts from, so moving with the
    /// loop off must not drag it along.
    #[test]
    fn the_feedback_height_stays_while_the_loop_is_off() {
        let mut controller = mock().build();
        let mut state = MachineState::default();
        state.refresh(&mut controller, Some(FREQ_SHIFT)).unwrap();
        let held = state.last_feedback_z_m.unwrap();

        controller
            .set_controller_enabled(ControllerId::Z, false)
            .unwrap();
        controller.set_z_position(held + 4e-10).unwrap();
        state.refresh(&mut controller, Some(FREQ_SHIFT)).unwrap();

        assert_eq!(state.feedback, Some(Feedback::Off));
        assert_eq!(state.last_feedback_z_m, Some(held));
        let z = state.z_m.unwrap();
        let nearer = state.depth_of(z, TowardSurface::Increasing).unwrap();
        let further = state.depth_of(z, TowardSurface::Decreasing).unwrap();
        assert!((nearer - 4e-10).abs() < 1e-15);
        assert_eq!(nearer, -further);
    }

    #[test]
    fn a_failed_read_is_unknown_and_a_lost_connection_is_an_error() {
        let mut controller = mock()
            .fail_on_call("get_bias", 2, FaultKind::Protocol)
            .fail_on_call("get_bias", 3, FaultKind::Io)
            .build();
        let mut state = MachineState::default();
        state.refresh(&mut controller, Some(FREQ_SHIFT)).unwrap();
        assert!(state.bias_v.is_some());

        state.refresh(&mut controller, Some(FREQ_SHIFT)).unwrap();
        assert_eq!(state.bias_v, None);
        assert!(state.pll.is_some(), "the other reads still count");

        state
            .refresh(&mut controller, Some(FREQ_SHIFT))
            .unwrap_err();
        assert_eq!(state.pll, None, "nothing stale is left behind");
    }

    #[test]
    fn a_shift_at_the_limit_is_railed_even_when_it_jitters() {
        let pll = |freq_shift_hz| PllState {
            freq_shift_hz: Some(freq_shift_hz),
            limit_hz: Some(76.29),
            loops_on: true,
        };
        assert_eq!(pll(-76.29).railed(), Some(true));
        assert_eq!(pll(75.9).railed(), Some(true));
        assert_eq!(pll(f64::NAN).railed(), Some(true));
        assert!(pll(-1.2).ok());
    }

    #[test]
    fn a_refusal_names_the_rule_and_a_withdraw_is_never_refused() {
        struct Never;
        impl Rule for Never {
            fn name(&self) -> &str {
                "never"
            }
            fn check(&self, _: &Command, _: &MachineState) -> Result<(), String> {
                Err("not today".into())
            }
        }
        let rules = RuleSet::new(vec![Box::new(Never)]);
        let state = MachineState::default();

        let pulse = Command::Pulse { volts: 4.0 };
        let refusal = rules.check(&pulse, &state).unwrap_err();
        assert_eq!((refusal.rule.as_str(), refusal.command), ("never", pulse));
        assert!(matches!(SpmError::from(refusal), SpmError::Refused(_)));

        rules.check(&Command::Withdraw, &state).unwrap();
    }
}
