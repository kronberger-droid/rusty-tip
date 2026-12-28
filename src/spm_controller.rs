use std::path::Path;
use std::time::{Duration, Instant};

pub use nanonis_rs::z_ctrl::{ZControllerStatus, ZHomeMode};

use nanonis_rs::{
    Position,
    motor::{MotorDirection, MotorDisplacement, MovementMode, Position3D},
    oscilloscope::{OsciData, TriggerConfig},
    scan::{
        ScanAction, ScanConfig, ScanDirection, ScanFrame, ScanLineEnd, ScanProps, ScanPropsBuilder,
    },
    tcplog::TCPLogStatus,
    tip_recovery::TipShaperConfig,
};

use std::collections::HashSet;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::controllers::{ControllerId, ControllerParams, ControllerReading};
use crate::signal_registry::SignalIndex;
use crate::spm_error::SpmError;

pub type DataStreamStatus = TCPLogStatus;
pub type Result<T> = std::result::Result<T, SpmError>;

/// Oscilloscope trigger configuration (level, slope, hysteresis)
pub type TriggerSetup = TriggerConfig;

/// Piezo drift compensation: constant velocities the real-time system adds to
/// each axis, plus whether any axis has run out of range.
///
/// The velocities are metres per second. `saturation_limit_percent` is a
/// **percentage of full piezo range**, not a fraction, so 10.0 means 10%.
///
/// Saturation latches. When an axis reaches the limit the controller stops
/// compensating that axis and leaves it stopped; nothing recovers it except
/// switching compensation off and on again. So a `*_saturated` flag does not
/// mean "about to stop", it means "already stopped, for an unknown length of
/// time".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DriftComp {
    pub enabled: bool,
    /// Compensation velocity along X, in m/s.
    pub vx: f64,
    /// Compensation velocity along Y, in m/s.
    pub vy: f64,
    /// Compensation velocity along Z, in m/s.
    pub vz: f64,
    /// Saturation limit, as a percentage of full piezo range.
    pub saturation_limit_percent: f64,
    pub x_saturated: bool,
    pub y_saturated: bool,
    pub z_saturated: bool,
}

/// Which signals a scan records, and at what resolution.
///
/// The channels are signals, in the 0..=127 numbering [`SignalIndex`]
/// carries everywhere else, which is also how Nanonis's `Scan.BufferGet`,
/// `Scan.BufferSet` and `Scan.FrameDataGrab` number them. `pixels` is coerced by the
/// controller to the nearest multiple of 16, since scan data reaches the host
/// in packets of 16.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanBuffer {
    pub channels: Vec<SignalIndex>,
    pub pixels: i32,
    pub lines: i32,
}

/// Hardware capability that a controller may or may not support.
///
/// Actions declare which capabilities they require via `Action::requires()`.
/// The execution layer can check `SpmController::capabilities()` before
/// running an action to give a clear error instead of a runtime failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// Signal reading (read_signal, read_signals, signal_names)
    Signals,
    /// Bias voltage control (get_bias, set_bias, bias_pulse)
    Bias,
    /// Z-controller operations (withdraw, auto_approach, set_z_setpoint)
    ZController,
    /// Piezo fine positioning (get_position, set_position)
    PiezoPosition,
    /// Coarse motor positioning (move_motor, move_motor_3d, etc.)
    Motor,
    /// Scan control (scan_action, scan_status)
    Scanning,
    /// Oscilloscope data acquisition (osci_read)
    Oscilloscope,
    /// Tip shaper / tip conditioning (tip_shaper)
    TipShaper,
    /// Phase-locked loop (pll_center_freq_shift)
    Pll,
    /// High-throughput data streaming (data_stream_*)
    DataStream,
    /// Tip-crash protection (safe_tip_configure, safe_tip_status)
    SafeTip,
    /// Multi-pass scanning (multi_pass_load, multi_pass_activate)
    MultiPass,
    /// Piezo drift compensation (drift_comp_get, drift_comp_set)
    DriftCompensation,
    /// Loading settings and layout files the controller keeps on its own
    /// machine (load_settings, load_layout)
    Presets,
    /// Reading and writing feedback-controller parameters (controllers,
    /// read_controller, write_controller, set_controller_enabled)
    Controllers,
}

/// What data the oscilloscope should return
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquisitionMode {
    /// Return current buffer contents immediately
    Current,
    /// Wait for the next trigger event, then return
    NextTrigger,
    /// Wait for two trigger events, then return
    WaitTwoTriggers,
}

/// The data stream's buffer as it stood at one moment, one column per signal.
///
/// Taken on the way out of a run so the log keeps the last seconds of signal
/// before the end, which is where a safe-tip trip or a crash shows.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, Default, PartialEq)]
pub struct StreamSnapshot {
    /// Signal index of each column, in column order. The run header maps
    /// indices to names.
    pub signals: Vec<u32>,
    /// Time of each sample in seconds relative to the snapshot, so all
    /// values are zero or negative and the last one is the newest sample.
    pub t_s: Vec<f64>,
    /// One column per entry of `signals`, each as long as `t_s`.
    #[serde(serialize_with = "shortest_f32_columns")]
    pub columns: Vec<Vec<f32>>,
}

/// Write each sample as the shortest decimal that reads back as the same
/// `f32`. Events reach the log through `serde_json::Value`, which holds
/// numbers as `f64`, and a plain widening there spells `1e-10` out as
/// `1.000000013351432e-10`, about 40 % more text across a dump.
fn shortest_f32_columns<S: serde::Serializer>(
    columns: &[Vec<f32>],
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    let widen = |v: f32| v.to_string().parse::<f64>().unwrap_or(f64::from(v));
    serializer.collect_seq(
        columns
            .iter()
            .map(|c| c.iter().map(|&v| widen(v)).collect::<Vec<f64>>()),
    )
}

pub trait SpmController: Send {
    /// Report which capabilities this controller supports.
    fn capabilities(&self) -> HashSet<Capability>;

    // -- Lifecycle --
    //
    // Two lifetimes meet here. A *session* is one connection: it starts
    // when the controller is built and ends with [`disconnect`]. A *run* is
    // one routine or job on that connection; a session hosts many of them,
    // and [`prepare`]/[`teardown`] bracket each one. Policy for a run (Z
    // home, safe-tip) is not in here: the routine harness applies it
    // through the ordinary subsystem methods, so it reads the same for every
    // controller and lands in the run log.
    //
    // [`disconnect`]: Self::disconnect
    // [`prepare`]: Self::prepare
    // [`teardown`]: Self::teardown

    /// Vendor-specific setup the harness runs before every routine. Default
    /// is a no-op. Called once per run, not once per connection.
    fn prepare(&mut self) -> Result<()> {
        Ok(())
    }

    /// Best-effort cleanup after every routine. Implementations log errors
    /// rather than propagating them, since cleanup must not short-circuit.
    /// Called once per run, so it must be safe to call repeatedly over one
    /// connection. Default is a no-op.
    fn teardown(&mut self) {}

    /// End the session: stop the data stream and whatever reads it. Default
    /// is a no-op. Must be idempotent, since it is also what a controller's
    /// `Drop` runs.
    fn disconnect(&mut self) {}

    /// Returns `true` if the connection is healthy and commands can be sent.
    ///
    /// A return value of `false` indicates the connection was poisoned by a
    /// previous I/O error and [`reconnect()`](Self::reconnect) must be called
    /// before further use.
    fn is_connected(&self) -> bool {
        true
    }

    /// Re-establish the connection to the hardware controller.
    ///
    /// Call this after an I/O error has poisoned the connection. The default
    /// implementation is a no-op (always succeeds), suitable for mock
    /// controllers in tests.
    fn reconnect(&mut self) -> Result<()> {
        Ok(())
    }

    // -- Presets --

    /// Load a settings file into the controller. Requires
    /// [`Capability::Presets`]; the default reports it unsupported.
    ///
    /// The path is resolved on *this* machine and handed to the controller
    /// as an absolute path, so it has to be somewhere the controller's PC
    /// can read too. A load persists for the rest of the session and cannot
    /// be undone from here, which is what makes it a first-class operation:
    /// some module settings can only be set over TCP this way.
    fn load_settings(&mut self, _path: &Path) -> Result<()> {
        Err(SpmError::Unsupported(
            "this controller cannot load settings files".into(),
        ))
    }

    /// Load a layout file into the controller. Same rules as
    /// [`load_settings`](Self::load_settings).
    fn load_layout(&mut self, _path: &Path) -> Result<()> {
        Err(SpmError::Unsupported(
            "this controller cannot load layout files".into(),
        ))
    }

    // -- Signals --
    fn read_signal(&mut self, index: SignalIndex, wait_for_newest: bool) -> Result<f64>;
    fn read_signals(&mut self, indices: &[SignalIndex], wait_for_newest: bool) -> Result<Vec<f64>>;
    fn signal_names(&mut self) -> Result<Vec<String>>;

    // -- Bias --
    fn get_bias(&mut self) -> Result<f64>;
    fn set_bias(&mut self, voltage: f64) -> Result<()>;
    fn bias_pulse(
        &mut self,
        voltage: f64,
        width: Duration,
        z_hold: bool,
        absolute: bool,
    ) -> Result<()>;

    // -- Z-Controller --
    fn withdraw(&mut self, wait: bool, timeout: Duration) -> Result<()>;
    /// Start the auto-approach. With `wait` this blocks until contact or
    /// `timeout`, and nothing can interrupt it; callers that need to stop
    /// on request start it with `wait = false` and poll
    /// [`auto_approach_running`](Self::auto_approach_running) themselves.
    fn auto_approach(&mut self, wait: bool, timeout: Duration) -> Result<()>;
    /// Whether an auto-approach is in progress.
    fn auto_approach_running(&mut self) -> Result<bool>;
    /// Switch a running auto-approach off. The tip stays where it is.
    fn auto_approach_stop(&mut self) -> Result<()>;
    fn set_z_setpoint(&mut self, setpoint: f64) -> Result<()>;
    /// Set where [`go_z_home`](Self::go_z_home) goes, as a Z, or with
    /// [`ZHomeMode::Relative`] as a change of it. Like
    /// [`z_position`](Self::z_position) it can count either way.
    fn set_z_home(&mut self, mode: ZHomeMode, position: f64) -> Result<()>;
    /// Move the tip to the configured z-home position.
    fn go_z_home(&mut self) -> Result<()>;
    /// The tip's Z, with the loop on or off. Whether it grows toward the
    /// surface or away from it depends on the instrument.
    fn z_position(&mut self) -> Result<f64> {
        Err(SpmError::Unsupported(
            "this controller cannot report the Z position".into(),
        ))
    }
    /// Move the tip to `z_m` at once. Only with the loop off: an
    /// implementation refuses while it is closed, since the loop would
    /// pull the tip back.
    fn set_z_position(&mut self, _z_m: f64) -> Result<()> {
        Err(SpmError::Unsupported(
            "this controller cannot place the tip in Z".into(),
        ))
    }
    /// Query the current z-controller status.
    fn z_controller_status(&mut self) -> Result<ZControllerStatus>;

    // -- Feedback controllers (see `crate::controllers`) --

    /// The controllers this connection can read and write. Requires
    /// [`Capability::Controllers`]; the default has none.
    fn controllers(&mut self) -> Result<Vec<ControllerId>> {
        Ok(Vec::new())
    }

    /// A controller's parameters, plus whether it is on, its status and,
    /// for the Z-controller, the list of defined controllers.
    fn read_controller(&mut self, _id: ControllerId) -> Result<ControllerReading> {
        Err(SpmError::Unsupported(
            "this controller cannot read controller parameters".into(),
        ))
    }

    /// Whether a loop is on. An implementation that can ask for just that
    /// should: the default reads every parameter along with it.
    fn controller_enabled(&mut self, id: ControllerId) -> Result<bool> {
        Ok(self.read_controller(id)?.enabled)
    }

    /// Write a controller's parameters. Never switches the loop on or off;
    /// that is [`set_controller_enabled`](Self::set_controller_enabled).
    /// Read back afterwards to see what the module accepted.
    fn write_controller(&mut self, _id: ControllerId, _params: &ControllerParams) -> Result<()> {
        Err(SpmError::Unsupported(
            "this controller cannot write controller parameters".into(),
        ))
    }

    /// Switch a loop on or off.
    fn set_controller_enabled(&mut self, _id: ControllerId, _on: bool) -> Result<()> {
        Err(SpmError::Unsupported(
            "this controller cannot switch controllers".into(),
        ))
    }

    // -- Piezo Positioning (FolMe) --
    fn get_position(&mut self, wait_for_newest: bool) -> Result<Position>;
    fn set_position(&mut self, pos: Position, wait: bool) -> Result<()>;

    // -- Motor (Coarse Positioning) --
    fn move_motor(&mut self, direction: MotorDirection, steps: u16, wait: bool) -> Result<()>;
    fn move_motor_3d(&mut self, displacement: MotorDisplacement, wait: bool) -> Result<()>;
    fn move_motor_closed_loop(&mut self, target: Position3D, mode: MovementMode) -> Result<()>;
    fn stop_motor(&mut self) -> Result<()>;

    // -- Scanning --
    fn scan_action(&mut self, action: ScanAction, direction: ScanDirection) -> Result<()>;
    fn scan_status(&mut self) -> Result<bool>;
    fn scan_props_get(&mut self) -> Result<ScanProps>;
    fn scan_props_set(&mut self, props: ScanPropsBuilder) -> Result<()>;
    fn scan_speed_get(&mut self) -> Result<ScanConfig>;
    /// Takes a config as `scan_speed_get` returns it: `keep_parameter_constant`
    /// is 0 for the linear speed and 1 for the time per line.
    fn scan_speed_set(&mut self, config: ScanConfig) -> Result<()>;

    /// Where the scan frame sits: its centre, width, height and rotation.
    fn scan_frame_get(&mut self) -> Result<ScanFrame> {
        Err(SpmError::Unsupported(
            "this controller cannot report the scan frame".into(),
        ))
    }

    /// Place the scan frame: its centre, width, height and rotation.
    fn scan_frame_set(&mut self, _frame: ScanFrame) -> Result<()> {
        Err(SpmError::Unsupported(
            "this controller cannot place the scan frame".into(),
        ))
    }

    /// Which signals the scan records, and the frame resolution.
    fn scan_buffer_get(&mut self) -> Result<ScanBuffer>;

    /// Set the recorded signals and the frame resolution.
    fn scan_buffer_set(&mut self, buffer: &ScanBuffer) -> Result<()>;

    /// Add `channels` to the scan buffer, keeping whatever is already there.
    ///
    /// A signal that is not in the buffer is not acquired, however it is
    /// configured elsewhere. Multi-pass in particular records and plays a
    /// signal through its own buffers, which says nothing about whether the
    /// resulting `[P1]`/`[P2]` frames are saved, so anything worth looking at
    /// afterwards has to be in here too.
    fn scan_buffer_ensure(&mut self, channels: &[SignalIndex]) -> Result<ScanBuffer> {
        let mut buffer = self.scan_buffer_get()?;
        let missing: Vec<SignalIndex> = channels
            .iter()
            .filter(|c| !buffer.channels.contains(c))
            .copied()
            .collect();
        if missing.is_empty() {
            return Ok(buffer);
        }
        buffer.channels.extend(missing);
        self.scan_buffer_set(&buffer)?;
        Ok(buffer)
    }

    /// Block until the scan finishes a line, or until `timeout` elapses.
    ///
    /// The returned [`ScanLineEnd`] reports the line number, what the head was
    /// doing, and the multi-pass pass number. Direction and pass are separate
    /// fields, which is worth noting: a `[PassN]` section in a `.mpas` file is
    /// one *direction* of a pass, so the two numbering schemes here are not
    /// the same thing.
    ///
    /// Check `timed_out` before trusting the rest. A timeout returns normally
    /// with stale line and pass numbers rather than an error.
    fn scan_wait_end_of_line(&mut self, timeout: Duration) -> Result<ScanLineEnd>;

    /// Grab pixel data from a completed (or in-progress) scan frame.
    ///
    /// Returns `(channel_name, data_2d, scan_direction_up)` where `data_2d`
    /// is a row-major `Vec<Vec<f32>>` (rows x cols).
    ///
    /// - `signal`: the recorded signal to read, one of the buffer's channels
    /// - `forward`: `true` for the forward scan direction, `false` for backward
    fn scan_frame_data_grab(
        &mut self,
        signal: SignalIndex,
        forward: bool,
    ) -> Result<(String, Vec<Vec<f32>>, bool)>;

    // -- Drift compensation --

    /// Current drift compensation velocities and saturation state.
    fn drift_comp_get(&mut self) -> Result<DriftComp>;

    /// Set the drift compensation velocities. The `*_saturated` fields are
    /// read-only status and are ignored here.
    fn drift_comp_set(&mut self, comp: &DriftComp) -> Result<()>;

    // -- Multi-pass --

    /// Load a `.mpas` multi-pass configuration on the controller.
    ///
    /// `host_path` is resolved by the *controller*, not by us: on a real
    /// instrument the Nanonis software runs on its own PC, and the file has to
    /// exist on that machine's filesystem or on a share it can reach. An empty
    /// path loads the configuration held in the session settings file, if there
    /// is one.
    fn multi_pass_load(&mut self, host_path: &str) -> Result<()>;

    /// Save the controller's active multi-pass configuration to `host_path`,
    /// again resolved on the controller's side. An empty path saves into the
    /// session settings file rather than a `.mpas`.
    fn multi_pass_save(&mut self, host_path: &str) -> Result<()>;

    /// Switch multi-pass scanning on or off.
    ///
    /// Activating stops a running scan, so call this before starting one. That
    /// is the Multi-Pass module manual's behaviour, not something the TCP
    /// protocol reference mentions; it has not been checked on hardware.
    /// Note that the scan mode (Normal vs Linefeed) is *not* part of what the
    /// configuration carries and cannot be set over TCP at all; Linefeed, the
    /// mode that keeps every pass on the same line, has to be ticked by hand
    /// in the Scan Control module.
    fn multi_pass_activate(&mut self, on: bool) -> Result<()>;

    // -- Oscilloscope --
    // Combines channel set + trigger config + run + data get
    fn osci_read(
        &mut self,
        channel: i32,
        trigger: Option<&TriggerSetup>,
        mode: AcquisitionMode,
    ) -> Result<OsciData>;

    // -- Tip Shaper --
    // Combines props_set + start
    fn tip_shaper(&mut self, config: &TipShaperConfig, wait: bool, timeout: Duration)
    -> Result<()>;

    // -- PLL --
    fn pll_center_freq_shift(&mut self) -> Result<()>;
    /// The largest frequency shift the PLL can follow to either side, in Hz.
    fn pll_limit_hz(&mut self) -> Result<f64> {
        Err(SpmError::Unsupported(
            "this controller cannot report the PLL's range".into(),
        ))
    }

    // -- Safe Tip --
    fn safe_tip_configure(
        &mut self,
        auto_recovery: bool,
        auto_pause_scan: bool,
        threshold: f64,
    ) -> Result<()>;
    fn safe_tip_status(&mut self) -> Result<(bool, bool, f64)>;
    /// Enable or disable the safe-tip crash protection.
    fn safe_tip_set_enabled(&mut self, enabled: bool) -> Result<()>;
    /// Check whether safe-tip crash protection is currently enabled.
    fn safe_tip_enabled(&mut self) -> Result<bool>;

    // -- TCP Logger --
    /// Choose the signals the data stream carries, by signal index (0 to
    /// 127; what `TCPLog.ChsSet` takes on Nanonis, not a Signals Manager
    /// slot), and its oversampling. Where each lands in a frame is the
    /// controller's to work out; Nanonis says so in its start frame.
    fn data_stream_configure(&mut self, channels: &[i32], oversampling: i32) -> Result<()>;
    fn data_stream_start(&mut self) -> Result<()>;
    fn data_stream_stop(&mut self) -> Result<()>;
    fn data_stream_status(&mut self) -> Result<DataStreamStatus>;

    /// Discard any buffered data samples so the next read_stable_signal
    /// returns only fresh post-operation data.  Default is a no-op for
    /// controllers without internal buffering.
    fn clear_data_buffer(&mut self) {}

    /// Everything the data stream currently holds, or `None` without a
    /// stream or with an empty buffer. Default is `None`.
    fn stream_snapshot(&mut self) -> Option<StreamSnapshot> {
        None
    }

    /// The stream's samples newer than `since`, as a snapshot whose times
    /// are relative to now, or `None` without a stream or new samples. A
    /// caller that keeps `since` at its last call gets the stream as a
    /// sequence of pieces, which is what a live chart needs. Default is
    /// `None`.
    fn stream_since(&mut self, _since: Instant) -> Option<StreamSnapshot> {
        None
    }

    /// The rate the data stream actually delivers samples at, in Hz, as
    /// measured when the stream was started. `None` when there is no stream
    /// or the measurement found nothing. Consumers that convert per-sample
    /// slopes into per-second rates should prefer this over any configured
    /// number, since the delivered rate depends on the controller's own base
    /// rate and oversampling, not on what a config file claims.
    fn stream_rate_hz(&mut self) -> Option<f64> {
        None
    }

    /// Whether `read_signal_samples` serves `index` from the data stream, at
    /// [`stream_rate_hz`](Self::stream_rate_hz), rather than by polling.
    /// Consumers that need an evenly spaced burst check this first, since
    /// polled samples have no time base of their own.
    fn streams_signal(&mut self, _index: SignalIndex) -> bool {
        false
    }

    // -- Signal Reading --

    /// Collect raw signal samples for analysis or averaging.
    ///
    /// Returns up to `num_samples` data points for the given signal.
    /// The default implementation polls `read_signal` in a loop, which works
    /// but is slow and subject to aliasing.  Implementations with access to a
    /// high-throughput data stream (e.g. Nanonis TCP logger) should override
    /// this to collect frames from the stream instead.
    ///
    /// `index` is the same signal index used by `read_signal`.
    fn read_signal_samples(&mut self, index: SignalIndex, num_samples: usize) -> Result<Vec<f64>> {
        if num_samples == 0 {
            return Err(SpmError::Protocol(
                "read_signal_samples: num_samples must be > 0".into(),
            ));
        }
        let mut samples = Vec::with_capacity(num_samples);
        for _ in 0..num_samples {
            samples.push(self.read_signal(index, true)?);
        }
        Ok(samples)
    }

    /// `read_signal_samples` for one long read taken in pieces: each call
    /// continues at the frame after the last one the previous call took, so
    /// no sample between two calls is lost and the pieces join into one
    /// evenly spaced series. Pass `None` to start with the next frame, then
    /// the cursor each call returns. The default has no stream to continue
    /// in and reads fresh each time.
    fn read_signal_samples_after(
        &mut self,
        index: SignalIndex,
        num_samples: usize,
        _after: Option<Instant>,
    ) -> Result<(Vec<f64>, Option<Instant>)> {
        Ok((self.read_signal_samples(index, num_samples)?, None))
    }

    /// [`read_signal_samples`](Self::read_signal_samples) for several
    /// signals: `num_samples` of each, one list per signal in the order
    /// asked. A controller that streams them all takes them from the same
    /// frames, so the readings are simultaneous and the read lasts as long
    /// as one; the default reads one signal after another.
    fn read_signals_samples(
        &mut self,
        indices: &[SignalIndex],
        num_samples: usize,
    ) -> Result<Vec<Vec<f64>>> {
        indices
            .iter()
            .map(|&index| self.read_signal_samples(index, num_samples))
            .collect()
    }

    /// Read a noise-reduced signal value by averaging multiple samples.
    ///
    /// Convenience wrapper around `read_signal_samples` that returns the mean.
    fn read_stable_signal(&mut self, index: SignalIndex, num_samples: usize) -> Result<f64> {
        let samples = self.read_signal_samples(index, num_samples)?;
        let mean = samples.iter().sum::<f64>() / samples.len() as f64;
        Ok(mean)
    }
}
