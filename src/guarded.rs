//! The controller every routine runs on: any [`SpmController`], followed
//! closely enough to say what state the tip is in.
//!
//! A controller cannot report whether the tip is engaged or what a pulse did
//! to it. [`GuardedController`] sees every command, so it keeps the part of
//! [`MachineState`] that has to be remembered, and it looks for contact with
//! whatever [`ContactCheck`] the machine has. It refuses nothing yet.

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

use crate::action::signals::is_frozen;
use crate::controllers::{ControllerId, ControllerParams, ControllerReading};
use crate::machine_state::{Engagement, MachineState, PLL_LOOPS, TipCondition, railed};
use crate::signal_registry::SignalIndex;
use crate::spm_controller::{
    AcquisitionMode, Capability, DataStreamStatus, DriftComp, Result, ScanBuffer, SpmController,
    StreamSnapshot, TriggerSetup, ZControllerStatus, ZHomeMode,
};
use crate::spm_error::SpmError;

/// Samples a contact check looks at, enough to tell a frozen signal.
const CHECK_SAMPLES: usize = 50;

/// How a machine notices that the tip touches the surface. An AFM sees it on
/// the frequency shift, an STM on the current.
pub trait ContactCheck: Send {
    /// Short identifier, for the log.
    fn name(&self) -> &str;

    /// Whether the tip is in contact, without moving it. An error if that
    /// cannot be told: "no contact" is only for a reading that says so.
    fn in_contact(&self, controller: &mut dyn SpmController) -> Result<bool>;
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
        for id in PLL_LOOPS {
            if !controller.read_controller(id)?.enabled {
                return Err(SpmError::Workflow(format!(
                    "no frequency shift to go by: the {id} loop is switched off"
                )));
            }
        }
        let limit_hz = controller.pll_limit_hz()?;
        if !limit_hz.is_finite() || limit_hz <= 0.0 {
            return Err(SpmError::Workflow(format!(
                "the PLL limit reads {limit_hz} Hz"
            )));
        }
        let samples = controller.read_signal_samples(self.signal, CHECK_SAMPLES)?;
        Ok(is_frozen(&samples) || railed(mean(&samples), limit_hz))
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
        let current = mean(&controller.read_signal_samples(self.signal, CHECK_SAMPLES)?);
        if current.is_nan() {
            return Err(SpmError::Workflow("the current reads as no number".into()));
        }
        Ok(current.abs() >= self.limit_a)
    }
}

fn mean(samples: &[f64]) -> f64 {
    samples.iter().sum::<f64>() / samples.len() as f64
}

/// What [`GuardedController::check_contact`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contact {
    Clear,
    Suspected,
    /// There is a check, and it could not tell.
    Unknown,
    /// This machine has no check.
    NotChecked,
}

/// A controller that remembers what was done with it. See the
/// [module docs](self).
pub struct GuardedController {
    inner: Box<dyn SpmController>,
    state: MachineState,
    contact_check: Option<Box<dyn ContactCheck>>,
    /// An approach was started and has not been seen to end.
    approaching: bool,
    /// Z home was last set to back off from wherever the tip is.
    home_backs_off: bool,
}

impl GuardedController {
    /// Nothing is known about the tip, and nothing checks for contact.
    pub fn new(inner: Box<dyn SpmController>) -> Self {
        Self {
            inner,
            state: MachineState::default(),
            contact_check: None,
            approaching: false,
            home_backs_off: false,
        }
    }

    /// How to look for contact; `None` for a machine that does not.
    pub fn set_contact_check(&mut self, check: Option<Box<dyn ContactCheck>>) {
        self.contact_check = check;
        self.state.contact_suspected = None;
    }

    /// The state as last read back and remembered.
    pub fn state(&self) -> &MachineState {
        &self.state
    }

    /// Read back what the controller can report. See
    /// [`MachineState::refresh`].
    pub fn refresh(&mut self, freq_shift: Option<SignalIndex>) -> Result<()> {
        self.state.refresh(&mut *self.inner, freq_shift)
    }

    /// Say what is known about the apex. It holds until something is done
    /// to the tip.
    pub fn set_tip(&mut self, tip: TipCondition) {
        self.state.tip = Some(tip);
    }

    /// Start over, for whenever somebody else may have had the controller.
    pub fn forget(&mut self) {
        self.state = MachineState::default();
        self.approaching = false;
        self.home_backs_off = false;
    }

    /// Look for contact and remember the answer. Only a broken connection is
    /// an error.
    pub fn check_contact(&mut self) -> Result<Contact> {
        let Some(check) = &self.contact_check else {
            return Ok(Contact::NotChecked);
        };
        let found = check.in_contact(&mut *self.inner);
        self.state.contact_suspected = found.as_ref().ok().copied();
        match found {
            Ok(true) => Ok(Contact::Suspected),
            Ok(false) => Ok(Contact::Clear),
            Err(e) if e.is_connection_error() => Err(e),
            Err(e) => {
                log::warn!("Contact check '{}' cannot tell: {e}", check.name());
                Ok(Contact::Unknown)
            }
        }
    }

    /// The tip moved, or was told to. A clear reading was of where it stood;
    /// a suspicion stays until a reading clears it.
    fn moved(&mut self, engagement: Option<Engagement>) {
        self.state.engagement = engagement;
        self.contact_is_stale();
    }

    fn contact_is_stale(&mut self) {
        if self.state.contact_suspected == Some(false) {
            self.state.contact_suspected = None;
        }
    }

    /// A coarse step, done or failed halfway. Withdrawn is the one place it
    /// can start from and still be known.
    fn stepped(&mut self) {
        self.state.last_feedback_z_m = None;
        let withdrawn = Some(Engagement::Withdrawn);
        self.moved(withdrawn.filter(|_| self.state.engagement == withdrawn));
    }

    /// Something was done to the apex.
    fn tip_changed(&mut self) {
        self.state.tip = None;
        self.contact_is_stale();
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
        self.tip_changed();
        self.inner.bias_pulse(voltage, width, z_hold, absolute)
    }

    fn tip_shaper(
        &mut self,
        config: &TipShaperConfig,
        wait: bool,
        timeout: Duration,
    ) -> Result<()> {
        self.tip_changed();
        self.inner.tip_shaper(config, wait, timeout)
    }

    fn withdraw(&mut self, wait: bool, timeout: Duration) -> Result<()> {
        self.approaching = false;
        self.state.last_feedback_z_m = None;
        let result = self.inner.withdraw(wait, timeout);
        self.moved((result.is_ok() && wait).then_some(Engagement::Withdrawn));
        result
    }

    fn auto_approach(&mut self, wait: bool, timeout: Duration) -> Result<()> {
        let result = self.inner.auto_approach(wait, timeout);
        self.approaching = result.is_ok() && !wait;
        self.moved((result.is_ok() && wait).then_some(Engagement::Engaged));
        result
    }

    fn auto_approach_running(&mut self) -> Result<bool> {
        let running = self.inner.auto_approach_running()?;
        if self.approaching && !running {
            self.approaching = false;
            self.moved(Some(Engagement::Engaged));
        }
        Ok(running)
    }

    fn auto_approach_stop(&mut self) -> Result<()> {
        if self.approaching {
            self.approaching = false;
            self.moved(None);
        }
        self.inner.auto_approach_stop()
    }

    fn set_z_home(&mut self, mode: ZHomeMode, position: f64) -> Result<()> {
        let result = self.inner.set_z_home(mode, position);
        self.home_backs_off =
            result.is_ok() && matches!(mode, ZHomeMode::Relative) && position > 0.0;
        result
    }

    fn go_z_home(&mut self) -> Result<()> {
        let result = self.inner.go_z_home();
        let to = match self.state.engagement {
            _ if result.is_err() || !self.home_backs_off => None,
            Some(Engagement::Engaged | Engagement::Homed) => Some(Engagement::Homed),
            from => from,
        };
        self.moved(to);
        result
    }

    fn set_z_position(&mut self, z_m: f64) -> Result<()> {
        let result = self.inner.set_z_position(z_m);
        let engaged = Some(Engagement::Engaged);
        self.moved(engaged.filter(|_| self.state.engagement == engaged));
        result
    }

    fn z_controller_status(&mut self) -> Result<ZControllerStatus> {
        let status = self.inner.z_controller_status()?;
        // A tripped safe-tip has pulled the tip back by itself.
        if matches!(status, ZControllerStatus::SafeTip) {
            self.approaching = false;
            self.state.last_feedback_z_m = None;
            self.moved(Some(Engagement::Withdrawn));
        }
        Ok(status)
    }

    fn set_controller_enabled(&mut self, id: ControllerId, on: bool) -> Result<()> {
        let result = self.inner.set_controller_enabled(id, on);
        if id == ControllerId::Z && on {
            // The loop pulls the tip in, which from home is a short way and
            // from withdrawn may be further than the piezo reaches.
            let near = matches!(
                self.state.engagement,
                Some(Engagement::Engaged | Engagement::Homed)
            );
            self.moved((result.is_ok() && near).then_some(Engagement::Engaged));
        }
        result
    }

    fn set_position(&mut self, pos: Position, wait: bool) -> Result<()> {
        self.contact_is_stale();
        self.inner.set_position(pos, wait)
    }

    fn scan_action(&mut self, action: ScanAction, direction: ScanDirection) -> Result<()> {
        self.contact_is_stale();
        self.inner.scan_action(action, direction)
    }

    fn move_motor(&mut self, direction: MotorDirection, steps: u16, wait: bool) -> Result<()> {
        self.stepped();
        self.inner.move_motor(direction, steps, wait)
    }

    fn move_motor_3d(&mut self, displacement: MotorDisplacement, wait: bool) -> Result<()> {
        self.stepped();
        self.inner.move_motor_3d(displacement, wait)
    }

    fn move_motor_closed_loop(&mut self, target: Position3D, mode: MovementMode) -> Result<()> {
        self.stepped();
        self.inner.move_motor_closed_loop(target, mode)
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

    fn set_bias(&mut self, voltage: f64) -> Result<()> {
        self.inner.set_bias(voltage)
    }

    fn set_z_setpoint(&mut self, setpoint: f64) -> Result<()> {
        self.inner.set_z_setpoint(setpoint)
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

    fn write_controller(&mut self, id: ControllerId, params: &ControllerParams) -> Result<()> {
        self.inner.write_controller(id, params)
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
