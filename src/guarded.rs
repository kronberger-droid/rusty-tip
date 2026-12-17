//! The controller every routine runs on: any [`SpmController`], followed
//! closely enough to say what state the tip is in, and kept from what could
//! cost it.
//!
//! A controller cannot report whether the tip is engaged or what a pulse did
//! to it. [`GuardedController`] sees every command, so it keeps the part of
//! [`MachineState`] that has to be remembered, and it looks for contact with
//! whatever [`ContactCheck`] the machine has.
//!
//! Before a command that could cost the tip it reads the machine's state
//! again and asks the [rules](crate::rules). In a routine a rule's no is an
//! error, and the command is not sent. The operator's own commands are sent
//! all the same, with a warning in the log.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use nanonis_rs::{
    Position,
    motor::{MotorDirection, MotorDisplacement, MovementMode, Position3D},
    oscilloscope::OsciData,
    scan::{
        ScanAction, ScanConfig, ScanDirection, ScanFrame, ScanLineEnd, ScanProps, ScanPropsBuilder,
    },
    tip_recovery::TipShaperConfig,
};

use crate::action::signals::{compute_stability_metrics, is_frozen};
use crate::config::{ContactSignal, SafetyConfig};
use crate::controllers::{ControllerId, ControllerParams, ControllerReading};
use crate::limits::Limits;
use crate::machine_state::{
    Command, Contact, Engagement, Facts, Feedback, MachineState, Requirement, RuleSet,
    TipCondition, TowardSurface, railed, require_pll_loops,
};
use crate::rules;
use crate::signal_registry::SignalIndex;
use crate::spm_controller::{
    AcquisitionMode, Capability, DataStreamStatus, DriftComp, Result, ScanBuffer, SpmController,
    StreamSnapshot, TriggerSetup, ZControllerStatus, ZHomeMode,
};
use crate::spm_error::SpmError;

/// The samples a contact check looks at, enough to tell a frozen signal.
/// Fewer off the stream, where each is a round trip.
fn read(controller: &mut dyn SpmController, signal: SignalIndex) -> Result<Vec<f64>> {
    let count = if controller.streams_signal(signal) {
        50
    } else {
        10
    };
    controller.read_signal_samples(signal, count)
}

/// How a machine notices that the tip touches the surface. An AFM sees it on
/// the frequency shift, an STM on the current.
pub trait ContactCheck: Send {
    /// Short identifier, for the log.
    fn name(&self) -> &str;

    /// Whether the tip is in contact, without moving it. An error if that
    /// cannot be told: "no contact" is only for a reading that says so.
    fn in_contact(&self, controller: &mut dyn SpmController) -> Result<bool>;
}

/// Whether a frequency shift says contact: it sits at the PLL's limit, or it
/// is one exact value over and over. Without a limit only the second tells.
fn shift_in_contact(mean_hz: f64, frozen: bool, limit_hz: Option<f64>) -> bool {
    frozen || limit_hz.is_some_and(|limit| railed(mean_hz, limit))
}

/// Judges contact by the frequency shifts a routine reads for itself.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ShiftJudge {
    /// `None` if the PLL does not say.
    pub limit_hz: Option<f64>,
}

impl ShiftJudge {
    /// Read the PLL's limit, and say what contact will be judged by.
    pub fn read(controller: &mut dyn SpmController) -> Result<Self> {
        let limit_hz = match controller.pll_limit_hz() {
            Ok(hz) if hz.is_finite() && hz > 0.0 => {
                log::info!("PLL limit: ±{hz:.2} Hz; a shift within 2 % of it counts as contact");
                Some(hz)
            }
            Ok(hz) => {
                log::warn!("PLL limit reads {hz} Hz; only a frozen shift counts as contact");
                None
            }
            Err(e) if e.is_connection_error() => return Err(e),
            Err(e) => {
                log::warn!("PLL limit unknown ({e}); only a frozen shift counts as contact");
                None
            }
        };
        Ok(Self { limit_hz })
    }

    /// Whether a frequency shift says the PLL has lost the resonance, with
    /// the tip on the surface most likely by touching it. The controller is
    /// told, since a machine may have no check of its own.
    pub fn in_contact(self, controller: &mut GuardedController, hz: f64, frozen: bool) -> bool {
        let found = shift_in_contact(hz, frozen, self.limit_hz);
        controller.report_contact(found);
        found
    }
}

/// Contact by a frequency shift at the PLL's limit, or a frozen one.
#[derive(Debug, Clone, Copy)]
pub struct FreqShiftContact {
    signal: SignalIndex,
}

impl FreqShiftContact {
    pub fn new(signal: SignalIndex) -> Self {
        Self { signal }
    }
}

impl ContactCheck for FreqShiftContact {
    fn name(&self) -> &str {
        "freq_shift"
    }

    fn in_contact(&self, controller: &mut dyn SpmController) -> Result<bool> {
        require_pll_loops(controller)?;
        let limit_hz = controller.pll_limit_hz()?;
        if !limit_hz.is_finite() || limit_hz <= 0.0 {
            return Err(SpmError::Workflow(format!(
                "the PLL limit reads {limit_hz} Hz"
            )));
        }
        let samples = read(controller, self.signal)?;
        let (mean, ..) = compute_stability_metrics(&samples);
        Ok(shift_in_contact(mean, is_frozen(&samples), Some(limit_hz)))
    }
}

/// Contact by a tunnelling current of `limit_a` or more, either way.
#[derive(Debug, Clone, Copy)]
pub struct CurrentContact {
    signal: SignalIndex,
    limit_a: f64,
}

impl CurrentContact {
    /// `limit_a` in amperes. It has to lie under what the preamp can report,
    /// or it is never reached.
    pub fn new(signal: SignalIndex, limit_a: f64) -> Result<Self> {
        if !limit_a.is_finite() || limit_a <= 0.0 {
            return Err(SpmError::Workflow(format!(
                "the contact current has to be positive, not {limit_a} A"
            )));
        }
        Ok(Self { signal, limit_a })
    }
}

impl ContactCheck for CurrentContact {
    fn name(&self) -> &str {
        "current"
    }

    fn in_contact(&self, controller: &mut dyn SpmController) -> Result<bool> {
        let (current, ..) = compute_stability_metrics(&read(controller, self.signal)?);
        if current.is_nan() {
            return Err(SpmError::Workflow("the current reads as no number".into()));
        }
        Ok(current.abs() >= self.limit_a)
    }
}

/// A check whose signal this machine does not have.
struct NoSignal(&'static str);

impl ContactCheck for NoSignal {
    fn name(&self) -> &str {
        self.0
    }

    fn in_contact(&self, _: &mut dyn SpmController) -> Result<bool> {
        Err(SpmError::Workflow(
            "this machine has no such signal; see `contact_check` under [safety]".into(),
        ))
    }
}

/// A controller that remembers what was done with it. See the
/// [module docs](self).
pub struct GuardedController {
    inner: Box<dyn SpmController>,
    state: MachineState,
    contact_check: Option<Box<dyn ContactCheck>>,
    limits: Limits,
    toward: TowardSurface,
    rules: RuleSet,
    /// A rule's no is an error, and not only a warning.
    enforced: bool,
}

impl GuardedController {
    /// Nothing is known about the tip, nothing checks for contact, and the
    /// rules go by the default [`Limits`].
    pub fn new(inner: Box<dyn SpmController>) -> Self {
        let (limits, toward) = (Limits::default(), TowardSurface::default());
        Self {
            inner,
            state: MachineState {
                contact: Contact::NotChecked,
                ..MachineState::default()
            },
            contact_check: None,
            rules: rules::standard(&limits, toward),
            limits,
            toward,
            enforced: false,
        }
    }

    /// Set the machine up as its config says, with the signals its registry
    /// names. An error if the limits file cannot be read.
    pub fn configure(
        &mut self,
        safety: &SafetyConfig,
        freq_shift: Option<SignalIndex>,
        current: Option<SignalIndex>,
    ) -> Result<()> {
        safety.validate().map_err(SpmError::Workflow)?;
        let limits = safety.limits().map_err(SpmError::Workflow)?;
        let check: Option<Box<dyn ContactCheck>> = match safety.contact_check {
            ContactSignal::FreqShift => Some(match freq_shift {
                Some(signal) => Box::new(FreqShiftContact::new(signal)),
                None => Box::new(NoSignal("freq_shift")),
            }),
            ContactSignal::Current => Some(match current {
                Some(signal) => Box::new(CurrentContact::new(
                    signal,
                    safety.contact_current_a.unwrap_or(f64::NAN),
                )?),
                None => Box::new(NoSignal("current")),
            }),
            ContactSignal::None => None,
        };
        self.set_limits(limits, safety.z_toward_surface);
        self.set_contact_check(check);
        Ok(())
    }

    /// How to look for contact; `None` for a machine that does not.
    pub fn set_contact_check(&mut self, check: Option<Box<dyn ContactCheck>>) {
        self.contact_check = check;
        self.state.contact = self.no_contact_reading();
    }

    /// What the rules hold commands to, and which way Z counts.
    pub fn set_limits(&mut self, limits: Limits, toward: TowardSurface) {
        if toward != self.toward {
            // Set for the other way, it goes into the surface.
            self.state.home_backs_off = None;
        }
        self.rules = rules::standard(&limits, toward);
        (self.limits, self.toward) = (limits, toward);
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Which way Z goes toward the surface.
    pub fn toward(&self) -> TowardSurface {
        self.toward
    }

    /// Whether a rule's no is an error. Off until a routine starts. Returns
    /// what it was, to be put back.
    pub fn enforce(&mut self, on: bool) -> bool {
        if on && self.contact_check.is_none() {
            log::warn!("Nothing checks for contact on this machine; pulses are fired regardless");
        }
        std::mem::replace(&mut self.enforced, on)
    }

    /// The state as last read back and remembered.
    pub fn state(&self) -> &MachineState {
        &self.state
    }

    /// Read back what the controller can report. See
    /// [`MachineState::refresh`].
    pub fn refresh(&mut self) -> Result<()> {
        self.state.refresh(&mut *self.inner)
    }

    /// Those of `requirements` that do not hold on the machine as it is now,
    /// or are not known to.
    pub fn unmet(&mut self, requirements: &[Requirement]) -> Result<Vec<Requirement>> {
        if requirements.is_empty() {
            return Ok(Vec::new());
        }
        let needs = requirements
            .iter()
            .fold(Facts::NONE, |all, r| all.and(r.needs()));
        self.look_up(needs)?;
        Ok(self.state.unmet(requirements))
    }

    /// Bring `facts` up to date, the contact included.
    fn look_up(&mut self, facts: Facts) -> Result<()> {
        self.state.read_back(&mut *self.inner, facts)?;
        if facts.contact && self.check_contact()? == Contact::Unknown {
            // One bad reading is no reason to end a run.
            self.check_contact()?;
        }
        Ok(())
    }

    /// Say what is known about the apex. It holds until something is done
    /// to the tip, or it touches the surface.
    pub fn set_tip(&mut self, tip: TipCondition) {
        self.state.tip = Some(tip);
    }

    /// Start over, for whenever somebody else may have had the controller.
    pub fn forget(&mut self) {
        self.state = MachineState {
            contact: self.no_contact_reading(),
            ..MachineState::default()
        };
    }

    /// Say what a reading of one's own tells about contact.
    pub fn report_contact(&mut self, in_contact: bool) {
        self.state.saw_contact(if in_contact {
            Contact::Suspected
        } else {
            Contact::Clear
        });
    }

    fn no_contact_reading(&self) -> Contact {
        match self.contact_check {
            Some(_) => Contact::Unknown,
            None => Contact::NotChecked,
        }
    }

    /// Look for contact and remember the answer. Only a broken connection is
    /// an error. Without a check a suspicion someone reported stands.
    pub fn check_contact(&mut self) -> Result<Contact> {
        let Some(check) = &self.contact_check else {
            if self.state.contact != Contact::Suspected {
                self.state.contact = Contact::NotChecked;
            }
            return Ok(self.state.contact);
        };
        let found = check.in_contact(&mut *self.inner);
        self.state.saw_contact(match &found {
            Ok(true) => Contact::Suspected,
            Ok(false) => Contact::Clear,
            Err(_) => Contact::Unknown,
        });
        match found {
            Err(e) if e.is_connection_error() => return Err(e),
            Err(e) => log::warn!("Contact check '{}' cannot tell: {e}", check.name()),
            Ok(_) => {}
        }
        Ok(self.state.contact)
    }

    /// Whether the rules let `command` through, going by the machine as it is
    /// now. Asked before every command that could cost the tip; a routine can
    /// ask ahead.
    pub fn ask(&mut self, command: Command) -> Result<()> {
        self.look_up(self.rules.needs(&command))?;
        match self.rules.check(&command, &self.state) {
            Ok(()) => Ok(()),
            Err(refusal) if self.enforced => {
                log::error!("{refusal}");
                Err(refusal.into())
            }
            Err(refusal) => {
                log::warn!("A routine would not be allowed this: {refusal}");
                Ok(())
            }
        }
    }

    /// Whether `command` stays inside the [`Limits`], without a look at the
    /// machine. A dip is taken to start from where the loop holds the tip.
    pub fn within_limits(&self, command: Command) -> Result<()> {
        let limits = RuleSet::new(vec![
            Box::new(self.limits.clone()),
            Box::new(rules::DipLimit {
                max_m: self.limits.max_dip_m,
                toward: self.toward(),
            }),
        ]);
        let mut state = self.state.clone();
        state.feedback = Some(Feedback::On);
        Ok(limits.check(&command, &state)?)
    }

    /// A coarse step, done or failed halfway. Withdrawn is the one place it
    /// can start from and still be known.
    fn stepped(&mut self) {
        let still = self
            .state
            .engagement
            .filter(|e| *e == Engagement::Withdrawn);
        self.state.moved_away(still);
    }

    /// Something was done to the apex.
    fn tip_changed(&mut self) {
        self.state.tip = None;
        self.state.contact_is_stale();
    }
}

/// What the tip shaper does to the tip: it moves Z twice, the second time
/// from where the first left it, and holds up to two voltages meanwhile.
fn dip_of(config: &TipShaperConfig, toward: TowardSurface) -> Command {
    let first = f64::from(config.tip_lift_m);
    let second = first + f64::from(config.lift_height_m);
    let depth_m = toward.nearer_by(first).max(toward.nearer_by(second));
    let during = if config.change_bias {
        config.bias_v
    } else {
        0.0
    };
    let peak_bias_v = [during, config.bias_lift_v]
        .map(f64::from)
        .into_iter()
        .max_by(|a, b| a.abs().total_cmp(&b.abs()))
        .unwrap_or_default();
    Command::Dip {
        depth_m,
        peak_bias_v,
    }
}

/// What came of a command just sent, with `None` for one that was refused
/// since the tip seems to be in contact. Contact is something a routine can
/// get out of. Any other refusal stays an error, also the one for a check
/// that cannot tell.
pub fn unless_in_contact<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Err(SpmError::Refused(refusal)) if refusal.in_contact => {
            log::warn!("{refusal}; going on as in contact");
            Ok(None)
        }
        other => other.map(Some),
    }
}

// Most methods of the trait have a default, and one left out here would
// compile and quietly cut the controller behind it off.
#[deny(clippy::missing_trait_methods)]
impl SpmController for GuardedController {
    // -- Followed --

    fn reconnect(&mut self) -> Result<()> {
        self.inner.reconnect()?;
        self.forget();
        Ok(())
    }

    fn load_settings(&mut self, path: &Path) -> Result<()> {
        self.ask(Command::LoadSettings)?;
        self.forget();
        self.inner.load_settings(path)
    }

    fn bias_pulse(
        &mut self,
        voltage: f64,
        width: Duration,
        z_hold: bool,
        absolute: bool,
    ) -> Result<()> {
        let volts = if absolute {
            voltage
        } else {
            // Unknown is for the limits to refuse.
            self.inner.get_bias().unwrap_or(f64::NAN) + voltage
        };
        self.ask(Command::Pulse { volts })?;
        self.tip_changed();
        self.inner.bias_pulse(voltage, width, z_hold, absolute)
    }

    fn tip_shaper(
        &mut self,
        config: &TipShaperConfig,
        wait: bool,
        timeout: Duration,
    ) -> Result<()> {
        self.ask(dip_of(config, self.toward))?;
        self.tip_changed();
        self.inner.tip_shaper(config, wait, timeout)
    }

    fn withdraw(&mut self, wait: bool, timeout: Duration) -> Result<()> {
        let result = self.inner.withdraw(wait, timeout);
        self.state
            .moved_away((result.is_ok() && wait).then_some(Engagement::Withdrawn));
        result
    }

    fn auto_approach(&mut self, wait: bool, timeout: Duration) -> Result<()> {
        self.ask(Command::Approach)?;
        let result = self.inner.auto_approach(wait, timeout);
        // It may have taken coarse steps, so the old height goes.
        self.state.moved_away(match (&result, wait) {
            (Ok(()), true) => Some(Engagement::Engaged),
            (Ok(()), false) => Some(Engagement::Approaching),
            (Err(_), _) => None,
        });
        result
    }

    fn auto_approach_running(&mut self) -> Result<bool> {
        let running = self.inner.auto_approach_running()?;
        if !running && self.state.engagement == Some(Engagement::Approaching) {
            self.state.moved(Some(Engagement::Engaged));
        }
        Ok(running)
    }

    fn auto_approach_stop(&mut self) -> Result<()> {
        if self.state.engagement == Some(Engagement::Approaching) {
            self.state.moved(None);
        }
        self.inner.auto_approach_stop()
    }

    fn set_z_home(&mut self, mode: ZHomeMode, position: f64) -> Result<()> {
        let result = self.inner.set_z_home(mode, position);
        self.state.home_backs_off = Some(
            result.is_ok()
                && matches!(mode, ZHomeMode::Relative)
                && self.toward.nearer_by(position) < 0.0,
        );
        result
    }

    fn go_z_home(&mut self) -> Result<()> {
        self.ask(Command::GoHome)?;
        let result = self.inner.go_z_home();
        let to = match self.state.engagement {
            Some(Engagement::Engaged | Engagement::Homed) => Some(Engagement::Homed),
            Some(Engagement::Withdrawn) => Some(Engagement::Withdrawn),
            Some(Engagement::Approaching) | None => None,
        };
        self.state
            .moved(to.filter(|_| result.is_ok() && self.state.home_backs_off == Some(true)));
        result
    }

    fn set_z_position(&mut self, z_m: f64) -> Result<()> {
        self.ask(Command::MoveZ { z_m })?;
        let result = self.inner.set_z_position(z_m);
        let still = self.state.engagement.filter(|e| *e == Engagement::Engaged);
        self.state.moved(still);
        result
    }

    fn z_controller_status(&mut self) -> Result<ZControllerStatus> {
        let status = self.inner.z_controller_status()?;
        self.state.saw_z_status(status);
        Ok(status)
    }

    fn set_controller_enabled(&mut self, id: ControllerId, on: bool) -> Result<()> {
        match (id, on) {
            (ControllerId::Z, true) => self.ask(Command::FeedbackOn)?,
            (ControllerId::Z, false) => self.ask(Command::FeedbackOff)?,
            _ => {}
        }
        let result = self.inner.set_controller_enabled(id, on);
        if id == ControllerId::Z && on {
            // The loop pulls the tip in, which from home is a short way and
            // from withdrawn may be further than the piezo reaches.
            let near = matches!(
                self.state.engagement,
                Some(Engagement::Engaged | Engagement::Homed)
            );
            self.state
                .moved((result.is_ok() && near).then_some(Engagement::Engaged));
        }
        result
    }

    fn set_position(&mut self, pos: Position, wait: bool) -> Result<()> {
        self.state.contact_is_stale();
        self.inner.set_position(pos, wait)
    }

    fn scan_action(&mut self, action: ScanAction, direction: ScanDirection) -> Result<()> {
        self.state.contact_is_stale();
        self.inner.scan_action(action, direction)
    }

    fn move_motor(&mut self, direction: MotorDirection, steps: u16, wait: bool) -> Result<()> {
        // Which Z direction approaches is the wiring's, unknown here, so
        // either counts as the way in.
        let steps_i = i32::from(steps);
        let (x, y, z) = match direction {
            MotorDirection::XPlus => (steps_i, 0, 0),
            MotorDirection::XMinus => (-steps_i, 0, 0),
            MotorDirection::YPlus => (0, steps_i, 0),
            MotorDirection::YMinus => (0, -steps_i, 0),
            MotorDirection::ZPlus | MotorDirection::ZMinus => (0, 0, steps_i),
        };
        self.ask(Command::CoarseMove { x, y, z })?;
        self.stepped();
        self.inner.move_motor(direction, steps, wait)
    }

    fn move_motor_3d(&mut self, displacement: MotorDisplacement, wait: bool) -> Result<()> {
        self.ask(Command::CoarseMove {
            x: displacement.x.into(),
            y: displacement.y.into(),
            z: displacement.z.into(),
        })?;
        self.stepped();
        self.inner.move_motor_3d(displacement, wait)
    }

    fn move_motor_closed_loop(&mut self, target: Position3D, mode: MovementMode) -> Result<()> {
        self.ask(Command::CoarseMoveTo)?;
        self.stepped();
        self.inner.move_motor_closed_loop(target, mode)
    }

    // -- Asked about --

    fn set_bias(&mut self, voltage: f64) -> Result<()> {
        self.ask(Command::SetBias { volts: voltage })?;
        self.inner.set_bias(voltage)
    }

    fn set_z_setpoint(&mut self, setpoint: f64) -> Result<()> {
        self.ask(Command::SetZSetpoint { setpoint })?;
        self.inner.set_z_setpoint(setpoint)
    }

    fn write_controller(&mut self, id: ControllerId, params: &ControllerParams) -> Result<()> {
        if let ControllerParams::Z(z) = params {
            self.ask(Command::SetZSetpoint {
                setpoint: z.setpoint,
            })?;
            // An empty name leaves the loop on what it has.
            if !z.active.is_empty() {
                let now = self.inner.read_controller(id).map(|reading| reading.params);
                if !matches!(now, Ok(ControllerParams::Z(now)) if now.input() == z.input()) {
                    self.ask(Command::SwitchLoopInput)?;
                }
            }
        }
        self.inner.write_controller(id, params)
    }

    // -- Passed on --

    fn capabilities(&self) -> HashSet<Capability> {
        self.inner.capabilities()
    }

    fn prepare(&mut self) -> Result<()> {
        self.inner.prepare()
    }

    fn teardown(&mut self) {
        self.inner.teardown();
    }

    fn disconnect(&mut self) {
        self.inner.disconnect();
    }

    fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    fn load_layout(&mut self, path: &Path) -> Result<()> {
        self.inner.load_layout(path)
    }

    fn read_signal(&mut self, index: SignalIndex, wait_for_newest: bool) -> Result<f64> {
        self.inner.read_signal(index, wait_for_newest)
    }

    fn read_signals(&mut self, indices: &[SignalIndex], wait_for_newest: bool) -> Result<Vec<f64>> {
        self.inner.read_signals(indices, wait_for_newest)
    }

    fn signal_names(&mut self) -> Result<Vec<String>> {
        self.inner.signal_names()
    }

    fn get_bias(&mut self) -> Result<f64> {
        self.inner.get_bias()
    }

    fn z_position(&mut self) -> Result<f64> {
        self.inner.z_position()
    }

    fn controllers(&mut self) -> Result<Vec<ControllerId>> {
        self.inner.controllers()
    }

    fn read_controller(&mut self, id: ControllerId) -> Result<ControllerReading> {
        self.inner.read_controller(id)
    }

    fn controller_enabled(&mut self, id: ControllerId) -> Result<bool> {
        self.inner.controller_enabled(id)
    }

    fn get_position(&mut self, wait_for_newest: bool) -> Result<Position> {
        self.inner.get_position(wait_for_newest)
    }

    fn stop_motor(&mut self) -> Result<()> {
        self.inner.stop_motor()
    }

    fn scan_status(&mut self) -> Result<bool> {
        self.inner.scan_status()
    }

    fn scan_props_get(&mut self) -> Result<ScanProps> {
        self.inner.scan_props_get()
    }

    fn scan_props_set(&mut self, props: ScanPropsBuilder) -> Result<()> {
        self.inner.scan_props_set(props)
    }

    fn scan_speed_get(&mut self) -> Result<ScanConfig> {
        self.inner.scan_speed_get()
    }

    fn scan_speed_set(&mut self, config: ScanConfig) -> Result<()> {
        self.inner.scan_speed_set(config)
    }

    fn scan_frame_get(&mut self) -> Result<ScanFrame> {
        self.inner.scan_frame_get()
    }

    fn scan_frame_set(&mut self, frame: ScanFrame) -> Result<()> {
        self.inner.scan_frame_set(frame)
    }

    fn scan_buffer_get(&mut self) -> Result<ScanBuffer> {
        self.inner.scan_buffer_get()
    }

    fn scan_buffer_set(&mut self, buffer: &ScanBuffer) -> Result<()> {
        self.inner.scan_buffer_set(buffer)
    }

    fn scan_buffer_ensure(&mut self, channels: &[SignalIndex]) -> Result<ScanBuffer> {
        self.inner.scan_buffer_ensure(channels)
    }

    fn scan_wait_end_of_line(&mut self, timeout: Duration) -> Result<ScanLineEnd> {
        self.inner.scan_wait_end_of_line(timeout)
    }

    fn scan_frame_data_grab(
        &mut self,
        signal: SignalIndex,
        forward: bool,
    ) -> Result<(String, Vec<Vec<f32>>, bool)> {
        self.inner.scan_frame_data_grab(signal, forward)
    }

    fn drift_comp_get(&mut self) -> Result<DriftComp> {
        self.inner.drift_comp_get()
    }

    fn drift_comp_set(&mut self, comp: &DriftComp) -> Result<()> {
        self.inner.drift_comp_set(comp)
    }

    fn multi_pass_load(&mut self, host_path: &str) -> Result<()> {
        self.inner.multi_pass_load(host_path)
    }

    fn multi_pass_save(&mut self, host_path: &str) -> Result<()> {
        self.inner.multi_pass_save(host_path)
    }

    fn multi_pass_activate(&mut self, on: bool) -> Result<()> {
        self.inner.multi_pass_activate(on)
    }

    fn osci_read(
        &mut self,
        channel: i32,
        trigger: Option<&TriggerSetup>,
        mode: AcquisitionMode,
    ) -> Result<OsciData> {
        self.inner.osci_read(channel, trigger, mode)
    }

    fn pll_center_freq_shift(&mut self) -> Result<()> {
        self.inner.pll_center_freq_shift()
    }

    fn pll_limit_hz(&mut self) -> Result<f64> {
        self.inner.pll_limit_hz()
    }

    fn safe_tip_configure(
        &mut self,
        auto_recovery: bool,
        auto_pause_scan: bool,
        threshold: f64,
    ) -> Result<()> {
        self.inner
            .safe_tip_configure(auto_recovery, auto_pause_scan, threshold)
    }

    fn safe_tip_status(&mut self) -> Result<(bool, bool, f64)> {
        self.inner.safe_tip_status()
    }

    fn safe_tip_set_enabled(&mut self, enabled: bool) -> Result<()> {
        self.inner.safe_tip_set_enabled(enabled)
    }

    fn safe_tip_enabled(&mut self) -> Result<bool> {
        self.inner.safe_tip_enabled()
    }

    fn data_stream_configure(&mut self, channels: &[i32], oversampling: i32) -> Result<()> {
        self.inner.data_stream_configure(channels, oversampling)
    }

    fn data_stream_start(&mut self) -> Result<()> {
        self.inner.data_stream_start()
    }

    fn data_stream_stop(&mut self) -> Result<()> {
        self.inner.data_stream_stop()
    }

    fn data_stream_status(&mut self) -> Result<DataStreamStatus> {
        self.inner.data_stream_status()
    }

    fn clear_data_buffer(&mut self) {
        self.inner.clear_data_buffer();
    }

    fn stream_snapshot(&mut self) -> Option<StreamSnapshot> {
        self.inner.stream_snapshot()
    }

    fn stream_since(&mut self, since: Instant) -> Option<StreamSnapshot> {
        self.inner.stream_since(since)
    }

    fn stream_rate_hz(&mut self) -> Option<f64> {
        self.inner.stream_rate_hz()
    }

    fn streams_signal(&mut self, index: SignalIndex) -> bool {
        self.inner.streams_signal(index)
    }

    fn read_signal_samples(&mut self, index: SignalIndex, num_samples: usize) -> Result<Vec<f64>> {
        self.inner.read_signal_samples(index, num_samples)
    }

    fn read_signal_samples_after(
        &mut self,
        index: SignalIndex,
        num_samples: usize,
        after: Option<Instant>,
    ) -> Result<(Vec<f64>, Option<Instant>)> {
        self.inner
            .read_signal_samples_after(index, num_samples, after)
    }

    fn read_signals_samples(
        &mut self,
        indices: &[SignalIndex],
        num_samples: usize,
    ) -> Result<Vec<Vec<f64>>> {
        self.inner.read_signals_samples(indices, num_samples)
    }

    fn read_stable_signal(&mut self, index: SignalIndex, num_samples: usize) -> Result<f64> {
        self.inner.read_stable_signal(index, num_samples)
    }
}
