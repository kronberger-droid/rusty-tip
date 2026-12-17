use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nanonis_rs::{
    NanonisClient, NanonisValue, Position,
    motor::{MotorDirection, MotorDisplacement, MotorGroup, MovementMode, Position3D},
    oscilloscope::OsciData,
    scan::{ScanAction, ScanConfig, ScanDirection, ScanFrame, ScanProps, ScanPropsBuilder},
    tip_recovery::TipShaperConfig,
};

use std::collections::HashSet;

use crate::buffered_tcp_reader::{BufferedTCPReader, Window};
use crate::config::MotorZApproach;
use crate::controllers::{
    ControllerId, ControllerParams, ControllerReading, PllAmplitudeParams, PllPhaseParams,
    ZControllerParams,
};
use crate::signal_registry::{SignalIndex, SignalRegistry};
use crate::spm_controller::{
    AcquisitionMode, Capability, DataStreamStatus, DriftComp, Result, ScanBuffer, SpmController,
    StreamSnapshot, TriggerSetup, ZControllerStatus, ZHomeMode,
};
use crate::spm_error::SpmError;
use crate::types::TimestampedSignalFrame;
use crate::utils::{PollError, poll_until};
use nanonis_rs::piezo::{DriftCompConfig, PiezoToggle};
use nanonis_rs::scan::ScanLineEnd;

/// Vendor-specific knobs a [`NanonisController`] is built with.
///
/// Everything that belongs to a *run* (Z home, safe-tip) is supplied by the
/// routine through [`RunSetup`](crate::routine::RunSetup), and everything
/// that belongs to a *session* (settings and layout files, the data stream)
/// is done by whoever owns the connection, so this is down to what the
/// controller needs to know about itself.
pub struct NanonisSetupConfig {
    /// Which User Output index to toggle for the TCP channel list refresh
    /// workaround.  `None` skips the workaround entirely.  Default is
    /// `Some(3)`.  Pick an output that is not driving anything critical.
    pub tcp_refresh_output: Option<i32>,
    /// Which coarse motor to drive, and which way along Z is toward the
    /// sample.
    pub motor: CoarseMotor,
}

impl Default for NanonisSetupConfig {
    fn default() -> Self {
        Self {
            tcp_refresh_output: Some(3),
            motor: CoarseMotor::default(),
        }
    }
}

/// The coarse motor as this instrument has it wired: the group the Motor
/// module drives, and which of its two Z directions moves the tip toward
/// the sample. Every step count along Z in the library is signed against
/// that: positive approaches, negative retracts.
///
/// The default is group 1 with `Z+` as approach, which is what every
/// version so far assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoarseMotor {
    pub group: MotorGroup,
    pub z_approach: MotorZApproach,
}

impl Default for CoarseMotor {
    fn default() -> Self {
        Self {
            group: MotorGroup::Group1,
            z_approach: MotorZApproach::Plus,
        }
    }
}

impl CoarseMotor {
    /// The group by the number the Motor module shows, 1 to 6.
    pub fn group_from_number(n: u8) -> Option<MotorGroup> {
        (1..=6)
            .contains(&n)
            .then(|| MotorGroup::try_from(u32::from(n - 1)).expect("1 to 6 are the six groups"))
    }

    /// The group as the Motor module numbers it, 1 to 6.
    pub fn group_number(&self) -> u8 {
        self.group as u8 + 1
    }

    /// The Z directions that move the tip toward and away from the sample.
    fn z_directions(&self) -> (MotorDirection, MotorDirection) {
        match self.z_approach {
            MotorZApproach::Plus => (MotorDirection::ZPlus, MotorDirection::ZMinus),
            MotorZApproach::Minus => (MotorDirection::ZMinus, MotorDirection::ZPlus),
        }
    }
}

/// Endpoint and tuning for [`NanonisController::start_streaming`].
pub struct StreamSetup {
    /// Host serving the TCP logger data stream (usually the Nanonis host).
    pub host: String,
    /// TCP logger data port (typically 6590).
    pub data_port: u16,
    /// Stream rate to ask for, in Hz. The logger can only deliver its base
    /// rate divided by an integer, so the nearest such rate is what you get;
    /// `start_streaming` logs it and [`NanonisController::stream_rate_hz`]
    /// reports the measured value.
    pub sample_rate_hz: f64,
    /// Frames kept in the reader's circular buffer.
    pub buffer_size: usize,
}

impl StreamSetup {
    pub fn new(host: impl Into<String>, data_port: u16, sample_rate_hz: f64) -> Self {
        Self {
            host: host.into(),
            data_port,
            sample_rate_hz,
            buffer_size: 10_000,
        }
    }
}

/// The TCP logger's base rate as a fraction of the RT frequency, measured on
/// an RC5 (20 kHz RT, 2 kHz logger). Only a first guess: `start_streaming`
/// checks the delivered rate and corrects the divisor once if this is off.
const LOGGER_BASE_PER_RT: f64 = 0.1;

/// Base rate to assume when the RT frequency cannot be read.
const FALLBACK_LOGGER_BASE_HZ: f64 = 2000.0;

/// How long to wait for the logger's start frame after a start.
const COLUMNS_WAIT: Duration = Duration::from_millis(1500);

/// Whether a measured rate agrees with an expected one to within 10 %,
/// the slack `start_streaming` allows for packet-timing jitter.
fn within_tolerance(measured_hz: f64, expected_hz: f64) -> bool {
    (measured_hz - expected_hz).abs() <= 0.1 * expected_hz
}

/// The logger divisor that brings `base_hz` closest to `wanted_hz`.
fn divisor_for(base_hz: f64, wanted_hz: f64) -> i32 {
    let ratio = base_hz / wanted_hz;
    if ratio.is_finite() && ratio >= 1.0 {
        ratio.round() as i32
    } else {
        1
    }
}

pub struct NanonisController {
    client: NanonisClient,
    setup: NanonisSetupConfig,
    tcp_reader: Option<BufferedTCPReader>,
    /// The signals asked of the logger, in the order sent to `TCPLog.ChsSet`.
    /// Where each one sits in a frame comes from the logger's own start
    /// frame (see [`column_positions`]), not from this order.
    stream_signals: Vec<SignalIndex>,
    /// The rate the stream runs at, in Hz, set by `start_streaming`: the
    /// nominal base/divisor when the measurement confirmed it, otherwise
    /// the measured rate.
    stream_rate_hz: Option<f64>,
    /// Guards against stopping the stream twice (manual `disconnect` + Drop).
    disconnected: bool,
}

impl NanonisController {
    pub fn new(client: NanonisClient, setup: NanonisSetupConfig) -> Self {
        Self {
            client,
            setup,
            tcp_reader: None,
            stream_signals: Vec::new(),
            stream_rate_hz: None,
            disconnected: false,
        }
    }

    /// Access the underlying NanonisClient directly for operations
    /// not covered by the SpmController trait.
    pub fn client(&self) -> &NanonisClient {
        &self.client
    }

    pub fn client_mut(&mut self) -> &mut NanonisClient {
        &mut self.client
    }

    /// Collect `num_samples` data points from the TCP stream for a given
    /// data position, from the frames stamped at or after `cursor`.
    ///
    /// Returns them with the cursor just past the last frame taken, where a
    /// following call picks up without a gap. Timeout scales with sample
    /// count (minimum 5s, +1s per 100 samples).
    fn collect_tcp_samples(
        reader: &BufferedTCPReader,
        announced: &Option<Arc<[u32]>>,
        data_position: usize,
        num_samples: usize,
        cursor: Instant,
    ) -> Result<(Vec<f32>, Instant)> {
        let (mut columns, cursor) =
            Self::collect_tcp_columns(reader, announced, &[data_position], num_samples, cursor)?;
        Ok((columns.remove(0), cursor))
    }

    /// [`collect_tcp_samples`](Self::collect_tcp_samples) for several data
    /// positions at once: one column per position, filled from the same
    /// frames, so sample `i` of every column was taken at the same moment.
    /// A frame counts only if it carries every position. The positions hold
    /// for the column list `announced`; a stream restarted onto another list
    /// mid-read ends it with an error rather than read the wrong columns.
    fn collect_tcp_columns(
        reader: &BufferedTCPReader,
        announced: &Option<Arc<[u32]>>,
        data_positions: &[usize],
        num_samples: usize,
        mut cursor: Instant,
    ) -> Result<(Vec<Vec<f32>>, Instant)> {
        let timeout_secs = 5 + (num_samples as u64 / 100);
        let timeout = Duration::from_secs(timeout_secs);
        let start = std::time::Instant::now();
        let mut columns: Vec<Vec<f32>> =
            vec![Vec::with_capacity(num_samples); data_positions.len()];
        let collected = |columns: &[Vec<f32>]| columns.first().map_or(0, Vec::len);
        // Tracked so an empty result can say whether frames were missing
        // entirely or merely too narrow for the requested channel position.
        let mut frames_seen = 0usize;
        let mut frame_width: Option<usize> = None;

        while collected(&columns) < num_samples && start.elapsed() < timeout {
            // Check if the stream reader thread died before waiting the
            // full timeout — provides an immediate, descriptive error.
            if !reader.is_buffering()
                && let Some(err_msg) = reader.stream_error()
            {
                return Err(SpmError::Io {
                    source: std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        err_msg.clone(),
                    ),
                    context: format!("TCP data stream died during sample collection: {err_msg}"),
                });
            }

            let window = reader.get_data_since(cursor);
            if window.columns != *announced {
                return Err(SpmError::Protocol(
                    "the TCP logger restarted onto another channel list during the read".into(),
                ));
            }
            for frame in &window.frames {
                // Moved per frame, not per batch: a batch the read stops
                // inside is where the next call carries on.
                cursor = frame.timestamp + Duration::from_nanos(1);
                frames_seen += 1;
                frame_width = Some(frame.signal_frame.data.len());
                if push_frame(&frame.signal_frame.data, data_positions, &mut columns)
                    && collected(&columns) >= num_samples
                {
                    break;
                }
            }
            if collected(&columns) < num_samples {
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        if collected(&columns) == 0 {
            return Err(SpmError::Timeout(match frame_width {
                Some(width) => format!(
                    "TCP stream delivered {frames_seen} frames of {width} channels within \
                     timeout, none carrying data positions {data_positions:?}; the logger is \
                     streaming a different channel set than was configured"
                ),
                None => format!(
                    "No TCP stream data collected within timeout (reader buffering: {}, \
                     buffered frames: {}, stream error: {:?})",
                    reader.is_buffering(),
                    reader.buffered_frames(),
                    reader.stream_error()
                ),
            }));
        }

        if collected(&columns) < num_samples {
            log::warn!(
                "TCP sample collection: requested {} samples but only got {} within timeout",
                num_samples,
                collected(&columns)
            );
        }

        Ok((columns, cursor))
    }

    /// Configure and start the TCP logger data stream for every signal in
    /// `registry` that has a TCP channel mapping, then attach the buffered
    /// reader that `read_signal_samples` pulls from.
    ///
    /// The logger is asked for the signals by their signal index: that is
    /// what `TCPLog.ChsSet` takes, checked against Nanonis, not the
    /// registry's TCP channel numbers, which only say which signals to
    /// stream. Where each one lands in a frame is what the logger announces
    /// in its start frame; a signal it could not stream, one with no Signals
    /// Manager slot, is left out of that and is not read from the stream.
    ///
    /// Returns `Ok(false)` without touching the hardware when the registry
    /// has no TCP-mapped signals; signal-sample reads then fall back to
    /// polling `read_signal`.
    pub fn start_streaming(
        &mut self,
        registry: &SignalRegistry,
        setup: &StreamSetup,
    ) -> Result<bool> {
        // Refresh Nanonis' TCP channel list before anything is configured.
        // This has to happen while the logger is stopped: it works by
        // toggling a User Output, and Nanonis reacts to a channel-list change
        // on a live stream by stopping it, which strands the reader on a
        // socket that never delivers another frame.
        if let Some(output_index) = self.setup.tcp_refresh_output {
            self.refresh_tcp_channel_list(output_index)?;
        }

        let tcp_signals = registry.tcp_signals();
        if tcp_signals.is_empty() {
            log::warn!(
                "No signals with TCP channel mappings found - stable signal reads will fall back to polling"
            );
            return Ok(false);
        }

        let mut tcp_channels: Vec<i32> = tcp_signals.iter().map(|s| i32::from(s.index)).collect();
        tcp_channels.sort_unstable();
        tcp_channels.dedup();
        log::info!(
            "TCP stream: asking for {} signals: {}",
            tcp_channels.len(),
            tcp_channels
                .iter()
                .map(|&i| {
                    let name = registry.name_of(i as u32).unwrap_or("?");
                    format!("{name} ({i})")
                })
                .collect::<Vec<_>>()
                .join(", ")
        );

        // First guess at the divisor, from the RT frequency. The delivered
        // rate is checked below and the divisor corrected once if the guess
        // at the logger's base rate was wrong.
        let base_hz = match self.client.util_rt_freq_get() {
            Ok(rt) => f64::from(rt) * LOGGER_BASE_PER_RT,
            Err(e) => {
                log::warn!(
                    "Could not read the RT frequency ({e}); assuming a {FALLBACK_LOGGER_BASE_HZ:.0} Hz logger base"
                );
                FALLBACK_LOGGER_BASE_HZ
            }
        };
        let mut divisor = divisor_for(base_hz, setup.sample_rate_hz);

        self.data_stream_configure(&tcp_channels, divisor)?;

        // Attach the reader first. Nanonis' TCPLogger sits in Disconnected
        // until a client connects to the data port, and from there neither
        // start (which wants Idle) nor stop (which wants Running) is legal,
        // so bringing the logger up first cannot work.
        self.start_tcp_reader(&setup.host, setup.data_port, setup.buffer_size)?;

        // Reset a logger a previous session left Running, then start ours.
        // The stop is expected to fail when the logger is merely Idle.
        let _ = self.data_stream_stop();
        std::thread::sleep(Duration::from_millis(200));
        self.data_stream_start()?;

        // Anything buffered before the logger restarted belongs to the old
        // configuration, so drop it rather than decode it against the new
        // channel list.
        self.clear_tcp_buffer();

        // The logger runs at exactly base/divisor, so the nominal rate is the
        // one to record and to judge drift against; the measurement carries
        // packet-timing jitter and only decides whether the model held. If
        // the delivered rate is well off the nominal, the guess at the base
        // was wrong: the measurement then gives the true base, the divisor
        // is recomputed from it and the logger restarted once. A divisor
        // that is too high starves sample collection in a way that otherwise
        // only shows up much later as an opaque read timeout.
        let mut nominal = Some(base_hz / f64::from(divisor));
        let mut measured = self.measure_stream_rate(Duration::from_millis(500));
        if let (Some(hz), Some(nom)) = (measured, nominal)
            && !within_tolerance(hz, nom)
        {
            let true_base = hz * f64::from(divisor);
            let corrected = divisor_for(true_base, setup.sample_rate_hz);
            log::info!(
                "Stream delivers {hz:.0} Hz with divisor {divisor}, not the {nom:.0} Hz a \
                 {base_hz:.0} Hz logger base would give; taking the base as {true_base:.0} Hz"
            );
            // From here the base is known only from the measurement.
            nominal = None;
            if corrected != divisor {
                log::info!("Switching to divisor {corrected}");
                divisor = corrected;
                let _ = self.data_stream_stop();
                std::thread::sleep(Duration::from_millis(200));
                self.data_stream_configure(&tcp_channels, divisor)?;
                self.data_stream_start()?;
                self.clear_tcp_buffer();
                measured = self.measure_stream_rate(Duration::from_millis(500));
            }
        }
        let requested = setup.sample_rate_hz;
        self.stream_rate_hz = match (nominal, measured) {
            (Some(nom), Some(hz)) => {
                if within_tolerance(nom, requested) {
                    log::info!(
                        "TCP data stream started: {nom:.0} Hz (divisor {divisor}, measured \
                         {hz:.0} Hz, requested {requested:.0} Hz)"
                    );
                } else {
                    log::warn!(
                        "TCP data stream started: {nom:.0} Hz (divisor {divisor}, measured \
                         {hz:.0} Hz); the requested {requested:.0} Hz is not a divisor of the \
                         {base_hz:.0} Hz logger base, so this is the nearest"
                    );
                }
                Some(nom)
            }
            (None, Some(hz)) => {
                log::warn!(
                    "TCP data stream started: {hz:.0} Hz as measured (divisor {divisor}, \
                     requested {requested:.0} Hz)"
                );
                Some(hz)
            }
            (_, None) => {
                log::warn!(
                    "TCP data stream started with divisor {divisor} but delivered no frames in \
                     500 ms; sample collection will be slow or time out"
                );
                None
            }
        };
        self.confirm_columns(registry)?;
        Ok(true)
    }

    /// Make sure the stream's columns are known: wait for the logger's start
    /// frame, restarting the logger once when it was missed (it can be, on
    /// the first start after the data connection opens), then say which
    /// signals it did not stream.
    fn confirm_columns(&mut self, registry: &SignalRegistry) -> Result<()> {
        if !self.await_columns(COLUMNS_WAIT) {
            log::debug!("No start frame from the TCP logger; restarting it once for one");
            let _ = self.data_stream_stop();
            std::thread::sleep(Duration::from_millis(200));
            self.data_stream_start()?;
            self.await_columns(COLUMNS_WAIT);
        }
        let (announced, positions) = self.stream_layout();
        let missing: Vec<String> = self
            .stream_signals
            .iter()
            .filter(|s| !positions.contains_key(s))
            .map(|s| {
                registry
                    .name_of(s.0)
                    .map_or_else(|| format!("signal {}", s.0), str::to_string)
            })
            .collect();
        if announced.is_some() && missing.is_empty() {
            log::info!(
                "TCP stream columns as the logger announced them: {} signals",
                positions.len()
            );
        } else if announced.is_some() {
            log::warn!(
                "The TCP logger did not stream {}; it leaves out a signal with no Signals \
                 Manager slot. Those are not read from the stream.",
                missing.join(", ")
            );
        } else if positions.is_empty() {
            log::warn!(
                "The TCP logger never announced its columns and its frames are not as wide as \
                 the list asked for, so no column can be trusted: nothing is read from the \
                 stream"
            );
        } else {
            log::warn!(
                "The TCP logger never announced its columns; taking them in the order asked, \
                 since its frames are exactly as wide as that list"
            );
        }
        Ok(())
    }

    /// Whether the logger announced its columns within `wait`.
    fn await_columns(&self, wait: Duration) -> bool {
        let Some(reader) = &self.tcp_reader else {
            return false;
        };
        poll_until(
            || Ok::<_, ()>(reader.layout().0.is_some()),
            wait,
            Duration::from_millis(20),
        )
        .is_ok()
    }

    /// The announced columns and where each streamed signal sits in a
    /// frame now, read together.
    fn stream_layout(&self) -> (Option<Arc<[u32]>>, HashMap<SignalIndex, usize>) {
        let Some(reader) = &self.tcp_reader else {
            return (None, HashMap::new());
        };
        let (announced, width) = reader.layout();
        let positions = column_positions(announced.as_deref(), width, &self.stream_signals);
        (announced, positions)
    }

    /// Where each signal sits in the frames of `window`, under the columns
    /// they were sent with.
    fn window_positions(&self, window: &Window) -> HashMap<SignalIndex, usize> {
        column_positions(
            window.columns.as_deref(),
            window.frames.last().map(|f| f.signal_frame.data.len()),
            &self.stream_signals,
        )
    }

    /// Start the background TCP data stream for stable signal reading.
    ///
    /// Call `data_stream_configure` before this.
    /// Connects to the TCP logger data port and spawns the background
    /// buffering thread.
    fn start_tcp_reader(&mut self, host: &str, data_port: u16, buffer_size: usize) -> Result<()> {
        if self.tcp_reader.is_some() {
            log::warn!("TCP reader already running, stopping previous instance");
            self.stop_tcp_reader()?;
        }

        if self.stream_signals.is_empty() {
            return Err(SpmError::Protocol(
                "No channels configured. Call data_stream_configure before start_tcp_reader".into(),
            ));
        }
        let num_channels = self.stream_signals.len();

        let reader = BufferedTCPReader::new(host, data_port, buffer_size)
            .map_err(|e| SpmError::Protocol(format!("Failed to start TCP reader: {}", e)))?;

        self.tcp_reader = Some(reader);
        log::info!(
            "TCP reader started on {}:{} with {} channels",
            host,
            data_port,
            num_channels
        );
        Ok(())
    }

    /// Estimate the delivered frame rate by watching the reader's buffer.
    ///
    /// The rate is frames over the span between the first and the last
    /// frame received, not over the window itself: the logger takes a
    /// while to send its first frame after `data_stream_start`, and
    /// counting that gap as silence read nearly 10 % low at 500 Hz.
    ///
    /// Returns `None` when fewer than two frames arrive inside the window,
    /// which means the logger is not streaming or is oversampled into
    /// uselessness.
    fn measure_stream_rate(&self, window: Duration) -> Option<f64> {
        let reader = self.tcp_reader.as_ref()?;
        let start = Instant::now();
        reader.clear_buffer();
        std::thread::sleep(window);
        let frames = reader.get_data_since(start).frames;
        let (first, last) = (frames.first()?, frames.last()?);
        let span = last.timestamp.duration_since(first.timestamp).as_secs_f64();
        if frames.len() < 2 || span <= 0.0 {
            return None;
        }
        Some((frames.len() - 1) as f64 / span)
    }

    /// Stop the background TCP reader if running.
    pub fn stop_tcp_reader(&mut self) -> Result<()> {
        if let Some(mut reader) = self.tcp_reader.take() {
            reader
                .stop()
                .map_err(|e| SpmError::Protocol(format!("Failed to stop TCP reader: {}", e)))?;
        }
        Ok(())
    }

    /// Clear the TCP reader buffer (discard stale data before a fresh measurement).
    pub fn clear_tcp_buffer(&self) {
        if let Some(reader) = &self.tcp_reader {
            reader.clear_buffer();
        }
    }

    /// Nanonis workaround: toggle a User Output mode to force the TCP
    /// channel list to refresh.  Works around a known Nanonis bug where
    /// signal slot assignments are stale until any User Output is modified.
    ///
    /// `output_index` selects which User Output to toggle.  Pick one that
    /// is not driving anything critical (default: 3).
    fn refresh_tcp_channel_list(&mut self, output_index: i32) -> Result<()> {
        use nanonis_rs::user_out::OutputMode;

        let current_mode = self
            .client
            .user_out_mode_get(output_index)
            .map_err(|e| SpmError::Protocol(format!("user_out_mode_get failed: {}", e)))?;
        let toggle_to = match current_mode {
            OutputMode::UserOutput => OutputMode::Monitor,
            OutputMode::Monitor => OutputMode::CalcSignal,
            _ => OutputMode::Monitor,
        };
        self.client
            .user_out_mode_set(output_index, toggle_to)
            .map_err(|e| SpmError::Protocol(format!("user_out_mode_set failed: {}", e)))?;
        self.client
            .user_out_mode_set(output_index, current_mode)
            .map_err(|e| SpmError::Protocol(format!("user_out_mode_set failed: {}", e)))?;
        log::debug!(
            "TCP channel list refresh workaround applied (output {})",
            output_index
        );
        Ok(())
    }
}

/// The absolute form of a preset path, which is what the controller wants:
/// it resolves paths on its own machine, and a relative one would be taken
/// against whatever its working directory happens to be.
fn absolute_preset_path(path: &Path, what: &str) -> Result<PathBuf> {
    path.canonicalize()
        .map_err(|e| SpmError::Protocol(format!("{what} file not found: {} ({e})", path.display())))
}

/// Validate that an f64 value is finite and representable as f32.
///
/// Rejects NaN, infinity, and values that overflow f32.  Warns if the
/// value underflows to zero or becomes subnormal in f32, since this
/// almost always indicates a unit mismatch in SPM parameters.
fn validate_f32(value: f64, name: &str) -> Result<f32> {
    if !value.is_finite() {
        return Err(SpmError::Protocol(format!(
            "{} must be finite, got {}",
            name, value
        )));
    }
    let v = value as f32;
    if !v.is_finite() {
        return Err(SpmError::Protocol(format!(
            "{} value {} overflows f32",
            name, value
        )));
    }
    if value != 0.0 && (v == 0.0 || v.is_subnormal()) {
        log::warn!(
            "{} value {} underflows to f32 {} (possible unit mismatch?)",
            name,
            value,
            v
        );
    }
    Ok(v)
}

impl SpmController for NanonisController {
    fn capabilities(&self) -> HashSet<Capability> {
        HashSet::from([
            Capability::Signals,
            Capability::Bias,
            Capability::ZController,
            Capability::PiezoPosition,
            Capability::Motor,
            Capability::Scanning,
            Capability::Oscilloscope,
            Capability::TipShaper,
            Capability::Pll,
            Capability::DataStream,
            Capability::SafeTip,
            Capability::MultiPass,
            Capability::DriftCompensation,
            Capability::Presets,
            Capability::Controllers,
        ])
    }

    // -- Lifecycle --

    /// Refuse a run on a stream that has died. The reader stops for good
    /// when the TCP logger goes quiet, say after a channel-list change,
    /// and nothing else notices until a read fails; a run that makes no
    /// read would go through on a buffer hours old.
    fn prepare(&mut self) -> Result<()> {
        match &self.tcp_reader {
            Some(reader) if !reader.is_buffering() => Err(SpmError::Workflow(format!(
                "the data stream has stopped ({}); reconnect before starting a run",
                reader
                    .stream_error()
                    .unwrap_or_else(|| "no error recorded".into())
            ))),
            _ => Ok(()),
        }
    }

    fn disconnect(&mut self) {
        if self.disconnected {
            return;
        }
        self.disconnected = true;

        if self.tcp_reader.is_some() {
            if let Err(e) = self.data_stream_stop() {
                log::warn!("Data stream stop: {}", e);
            }
            if let Err(e) = self.stop_tcp_reader() {
                log::warn!("TCP reader stop: {}", e);
            }
        }
    }

    fn is_connected(&self) -> bool {
        !self.client.is_poisoned()
    }

    fn reconnect(&mut self) -> Result<()> {
        log::info!("Attempting to reconnect to Nanonis...");
        self.client.reconnect()?;
        log::info!("Reconnected successfully");
        Ok(())
    }

    // -- Presets --

    fn load_settings(&mut self, path: &Path) -> Result<()> {
        let abs = absolute_preset_path(path, "Settings")?;
        self.client
            .util_settings_load(&abs.to_string_lossy(), false)?;
        log::info!("Settings loaded: {}", abs.display());
        Ok(())
    }

    fn load_layout(&mut self, path: &Path) -> Result<()> {
        let abs = absolute_preset_path(path, "Layout")?;
        self.client
            .util_layout_load(&abs.to_string_lossy(), false)?;
        log::info!("Layout loaded: {}", abs.display());
        Ok(())
    }

    // -- Signals --

    fn read_signal(&mut self, index: SignalIndex, wait_for_newest: bool) -> Result<f64> {
        let index_u8 = u8::try_from(index.0).map_err(|_| {
            SpmError::Protocol(format!("Signal index {} exceeds u8 range (max 255)", index))
        })?;
        let val = self.client.signal_val_get(index_u8, wait_for_newest)?;
        Ok(val as f64)
    }

    fn read_signals(&mut self, indices: &[SignalIndex], wait_for_newest: bool) -> Result<Vec<f64>> {
        let indices_i32: Vec<i32> = indices
            .iter()
            .map(|&i| {
                i32::try_from(i.0).map_err(|_| {
                    SpmError::Protocol(format!("Signal index {} exceeds i32 range", i))
                })
            })
            .collect::<Result<Vec<i32>>>()?;
        let vals = self.client.signals_vals_get(indices_i32, wait_for_newest)?;
        Ok(vals.into_iter().map(|v| v as f64).collect())
    }

    fn signal_names(&mut self) -> Result<Vec<String>> {
        Ok(self.client.signal_names_get()?)
    }

    // -- Bias --

    fn get_bias(&mut self) -> Result<f64> {
        Ok(self.client.bias_get()? as f64)
    }

    fn set_bias(&mut self, voltage: f64) -> Result<()> {
        let v = validate_f32(voltage, "bias voltage")?;
        Ok(self.client.bias_set(v)?)
    }

    fn bias_pulse(
        &mut self,
        voltage: f64,
        width: Duration,
        z_hold: bool,
        absolute: bool,
    ) -> Result<()> {
        let z_controller_hold = if z_hold {
            nanonis_rs::z_ctrl::ZControllerHold::Hold
        } else {
            nanonis_rs::z_ctrl::ZControllerHold::NoChange
        };
        let pulse_mode = if absolute {
            nanonis_rs::bias::PulseMode::Absolute
        } else {
            nanonis_rs::bias::PulseMode::Relative
        };
        let v = validate_f32(voltage, "pulse voltage")?;
        Ok(self.client.bias_pulse(
            true, // always wait for pulse to complete
            width.as_secs_f32(),
            v,
            z_controller_hold,
            pulse_mode,
        )?)
    }

    // -- Z-Controller --

    fn withdraw(&mut self, wait: bool, timeout: Duration) -> Result<()> {
        Ok(self.client.z_ctrl_withdraw(wait, timeout)?)
    }

    fn auto_approach(&mut self, wait: bool, timeout: Duration) -> Result<()> {
        // Check if already running
        match self.client.auto_approach_on_off_get() {
            Ok(true) => {
                log::warn!("Auto-approach already running");
                return Ok(());
            }
            Ok(false) => {}
            Err(e) => {
                log::warn!(
                    "Could not check auto-approach status: {}, proceeding anyway",
                    e
                );
            }
        }

        // Protocol errors here usually mean "already open" — harmless.
        // Connection errors mean the link is down — propagate immediately
        // so the caller doesn't chase a cascading failure downstream.
        match self.client.auto_approach_open() {
            Ok(_) => log::debug!("Opened auto-approach module"),
            Err(e) => {
                let spm: SpmError = e.into();
                if spm.is_connection_error() {
                    return Err(spm);
                }
                log::debug!("auto_approach_open rejected (likely already open): {spm}");
            }
        }

        // Wait for module initialization
        std::thread::sleep(Duration::from_millis(500));

        // Start auto-approach
        self.client
            .auto_approach_on_off_set(true)
            .map_err(|e| SpmError::Protocol(format!("Failed to start auto-approach: {}", e)))?;

        if !wait {
            return Ok(());
        }

        // Poll until approach completes or timeout
        let poll_interval = Duration::from_millis(100);
        match poll_until(
            || {
                self.client
                    .auto_approach_on_off_get()
                    .map(|running| !running)
            },
            timeout,
            poll_interval,
        ) {
            Ok(()) => {
                log::debug!("Auto-approach completed successfully");
                Ok(())
            }
            Err(PollError::Timeout) => {
                log::warn!("Auto-approach timed out after {:?}", timeout);
                let _ = self.client.auto_approach_on_off_set(false);
                Err(SpmError::Timeout("Auto-approach timed out".to_string()))
            }
            Err(PollError::ConditionError(e)) => {
                log::error!("Auto-approach polling error: {}", e);
                Err(SpmError::from(e))
            }
        }
    }

    fn auto_approach_running(&mut self) -> Result<bool> {
        Ok(self.client.auto_approach_on_off_get()?)
    }

    fn auto_approach_stop(&mut self) -> Result<()> {
        Ok(self.client.auto_approach_on_off_set(false)?)
    }

    fn set_z_setpoint(&mut self, setpoint: f64) -> Result<()> {
        let s = validate_f32(setpoint, "Z setpoint")?;
        Ok(self.client.z_ctrl_setpoint_set(s)?)
    }

    fn set_z_home(&mut self, mode: ZHomeMode, position: f64) -> Result<()> {
        let p = validate_f32(position, "Z home position")?;
        Ok(self.client.z_ctrl_home_props_set(mode, p)?)
    }

    fn go_z_home(&mut self) -> Result<()> {
        Ok(self.client.z_ctrl_home()?)
    }

    fn z_position(&mut self) -> Result<f64> {
        Ok(f64::from(self.client.z_ctrl_z_pos_get()?))
    }

    fn set_z_position(&mut self, z_m: f64) -> Result<()> {
        let z = validate_f32(z_m, "Z position")?;
        let status = self.client.z_ctrl_status_get()?;
        if status != ZControllerStatus::Off {
            return Err(SpmError::Workflow(format!(
                "the tip can only be placed in Z with the Z-controller off; it is {}",
                z_status_word(status)
            )));
        }
        Ok(self.client.z_ctrl_z_pos_set(z)?)
    }

    fn z_controller_status(&mut self) -> Result<ZControllerStatus> {
        Ok(self.client.z_ctrl_status_get()?)
    }

    // -- Feedback controllers --

    /// The Z-controller and the first modulator's PLL loops. A second
    /// modulator is not probed for, since asking a PLL that is not there
    /// is an error on the wire.
    fn controllers(&mut self) -> Result<Vec<ControllerId>> {
        Ok(vec![
            ControllerId::Z,
            ControllerId::PllAmplitude { modulator: 1 },
            ControllerId::PllPhase { modulator: 1 },
        ])
    }

    fn read_controller(&mut self, id: ControllerId) -> Result<ControllerReading> {
        match id {
            ControllerId::Z => {
                let (available, active_index) = self.client.z_ctrl_ctrl_list_get()?;
                let active = usize::try_from(active_index)
                    .ok()
                    .and_then(|i| available.get(i))
                    .cloned()
                    .unwrap_or_default();
                let (p_gain, time_constant, _i_gain) = self.client.z_ctrl_gain_get()?;
                let (high, low) = self.client.z_ctrl_limits_get()?;
                let status = self.client.z_ctrl_status_get()?;
                Ok(ControllerReading {
                    id,
                    params: ControllerParams::Z(ZControllerParams {
                        active,
                        setpoint: f64::from(self.client.z_ctrl_setpoint_get()?),
                        p_gain_m: f64::from(p_gain),
                        time_constant_s: f64::from(time_constant),
                        tip_lift_m: f64::from(self.client.z_ctrl_tip_lift_get()?),
                        switch_off_delay_s: f64::from(self.client.z_ctrl_switch_off_delay_get()?),
                        withdraw_rate_m_s: {
                            let rate = f64::from(self.client.z_ctrl_withdraw_rate_get()?);
                            rate.is_finite().then_some(rate)
                        },
                        limits_enabled: self.client.z_ctrl_limits_enabled_get()?,
                        limits_m: (f64::from(low), f64::from(high)),
                    }),
                    enabled: self.client.z_ctrl_on_off_get()?,
                    status: z_status_word(status).into(),
                    available,
                })
            }
            ControllerId::PllAmplitude { modulator } => {
                let m = i32::from(modulator);
                let (p_gain, time_constant) = self.client.pll_amp_ctrl_gain_get(m)?;
                let enabled = self.client.pll_amp_ctrl_on_off_get(m)?;
                Ok(ControllerReading {
                    id,
                    params: ControllerParams::PllAmplitude(PllAmplitudeParams {
                        setpoint_m: f64::from(self.client.pll_amp_ctrl_setpnt_get(m)?),
                        p_gain_v_m: f64::from(p_gain),
                        time_constant_s: f64::from(time_constant),
                        bandwidth_hz: f64::from(self.client.pll_amp_ctrl_bandwidth_get(m)?),
                    }),
                    enabled,
                    status: on_off_word(enabled).into(),
                    available: Vec::new(),
                })
            }
            ControllerId::PllPhase { modulator } => {
                let m = i32::from(modulator);
                let gain = self.client.pll_phas_ctrl_gain_get(m)?;
                let enabled = self.client.pll_phas_ctrl_on_off_get(m)?;
                Ok(ControllerReading {
                    id,
                    params: ControllerParams::PllPhase(PllPhaseParams {
                        p_gain_hz_deg: f64::from(gain.p_gain_hz_per_deg),
                        time_constant_s: f64::from(gain.time_constant_s),
                        bandwidth_hz: f64::from(self.client.pll_phas_ctrl_bandwidth_get(m)?),
                    }),
                    enabled,
                    status: on_off_word(enabled).into(),
                    available: Vec::new(),
                })
            }
        }
    }

    fn write_controller(&mut self, id: ControllerId, params: &ControllerParams) -> Result<()> {
        match (id, params) {
            (ControllerId::Z, ControllerParams::Z(p)) => {
                if !p.active.is_empty() {
                    let (available, active_index) = self.client.z_ctrl_ctrl_list_get()?;
                    let wanted = available
                        .iter()
                        .position(|name| *name == p.active)
                        .ok_or_else(|| {
                            SpmError::Workflow(format!(
                                "no Z-controller called {:?}; the module has {}",
                                p.active,
                                available.join(", ")
                            ))
                        })?;
                    if i32::try_from(wanted).ok() != Some(active_index) {
                        self.client.z_ctrl_active_ctrl_set(wanted as i32)?;
                    }
                }
                self.client.z_ctrl_setpoint_set(p.setpoint as f32)?;
                // The module derives I from P and T; sending the same
                // quotient keeps the three consistent.
                let i_gain = if p.time_constant_s > 0.0 {
                    p.p_gain_m / p.time_constant_s
                } else {
                    0.0
                };
                self.client.z_ctrl_gain_set(
                    p.p_gain_m as f32,
                    p.time_constant_s as f32,
                    i_gain as f32,
                )?;
                self.client.z_ctrl_tip_lift_set(p.tip_lift_m as f32)?;
                self.client
                    .z_ctrl_switch_off_delay_set(p.switch_off_delay_s as f32)?;
                self.client.z_ctrl_withdraw_rate_set(
                    p.withdraw_rate_m_s.map_or(f32::INFINITY, |r| r as f32),
                )?;
                self.client.z_ctrl_limits_enabled_set(p.limits_enabled)?;
                if p.limits_enabled {
                    let (low, high) = p.limits_m;
                    self.client.z_ctrl_limits_set(high as f32, low as f32)?;
                }
                Ok(())
            }
            (ControllerId::PllAmplitude { modulator }, ControllerParams::PllAmplitude(p)) => {
                let m = i32::from(modulator);
                self.client
                    .pll_amp_ctrl_setpnt_set(m, p.setpoint_m as f32)?;
                self.client.pll_amp_ctrl_gain_set(
                    m,
                    p.p_gain_v_m as f32,
                    p.time_constant_s as f32,
                )?;
                self.client
                    .pll_amp_ctrl_bandwidth_set(m, p.bandwidth_hz as f32)?;
                Ok(())
            }
            (ControllerId::PllPhase { modulator }, ControllerParams::PllPhase(p)) => {
                let m = i32::from(modulator);
                self.client.pll_phas_ctrl_gain_set(
                    m,
                    p.p_gain_hz_deg as f32,
                    p.time_constant_s as f32,
                )?;
                self.client
                    .pll_phas_ctrl_bandwidth_set(m, p.bandwidth_hz as f32)?;
                Ok(())
            }
            (id, _) => Err(SpmError::Workflow(format!(
                "the parameters given for {id} are of another kind"
            ))),
        }
    }

    fn controller_enabled(&mut self, id: ControllerId) -> Result<bool> {
        Ok(match id {
            ControllerId::Z => self.client.z_ctrl_on_off_get()?,
            ControllerId::PllAmplitude { modulator } => {
                self.client.pll_amp_ctrl_on_off_get(i32::from(modulator))?
            }
            ControllerId::PllPhase { modulator } => {
                self.client.pll_phas_ctrl_on_off_get(i32::from(modulator))?
            }
        })
    }

    fn set_controller_enabled(&mut self, id: ControllerId, on: bool) -> Result<()> {
        match id {
            ControllerId::Z => Ok(self.client.z_ctrl_on_off_set(on)?),
            ControllerId::PllAmplitude { modulator } => Ok(self
                .client
                .pll_amp_ctrl_on_off_set(i32::from(modulator), on)?),
            ControllerId::PllPhase { modulator } => Ok(self
                .client
                .pll_phas_ctrl_on_off_set(i32::from(modulator), on)?),
        }
    }

    // -- Piezo Positioning (FolMe) --

    fn get_position(&mut self, wait_for_newest: bool) -> Result<Position> {
        Ok(self.client.folme_xy_pos_get(wait_for_newest)?)
    }

    fn set_position(&mut self, pos: Position, wait: bool) -> Result<()> {
        Ok(self.client.folme_xy_pos_set(pos, wait)?)
    }

    // -- Motor (Coarse Positioning) --

    fn move_motor(&mut self, direction: MotorDirection, steps: u16, wait: bool) -> Result<()> {
        Ok(self
            .client
            .motor_start_move(direction, steps, self.setup.motor.group, wait)?)
    }

    /// Z is signed against the instrument's wiring: positive steps go the
    /// motor's approach way, negative its retract way.
    fn move_motor_3d(&mut self, displacement: MotorDisplacement, wait: bool) -> Result<()> {
        let motor = self.setup.motor;
        let axes: [(i16, MotorDirection, MotorDirection); 3] = [
            (
                displacement.x,
                MotorDirection::XPlus,
                MotorDirection::XMinus,
            ),
            (
                displacement.y,
                MotorDirection::YPlus,
                MotorDirection::YMinus,
            ),
            {
                let (approach, retract) = motor.z_directions();
                (displacement.z, approach, retract)
            },
        ];
        for (steps, positive, negative) in axes {
            if steps != 0 {
                let dir = if steps > 0 { positive } else { negative };
                self.client
                    .motor_start_move(dir, steps.unsigned_abs(), motor.group, wait)?;
            }
        }
        Ok(())
    }

    fn move_motor_closed_loop(&mut self, target: Position3D, mode: MovementMode) -> Result<()> {
        Ok(self
            .client
            .motor_start_closed_loop(mode, target, true, self.setup.motor.group)?)
    }

    fn stop_motor(&mut self) -> Result<()> {
        Ok(self.client.motor_stop_move()?)
    }

    // -- Scanning --

    fn scan_action(&mut self, action: ScanAction, direction: ScanDirection) -> Result<()> {
        Ok(self.client.scan_action(action, direction)?)
    }

    fn scan_status(&mut self) -> Result<bool> {
        Ok(self.client.scan_status_get()?)
    }

    fn scan_props_get(&mut self) -> Result<ScanProps> {
        Ok(self.client.scan_props_get()?)
    }

    fn scan_props_set(&mut self, props: ScanPropsBuilder) -> Result<()> {
        Ok(self.client.scan_props_set(props)?)
    }

    fn scan_speed_get(&mut self) -> Result<ScanConfig> {
        Ok(self.client.scan_speed_get()?)
    }

    fn scan_speed_set(&mut self, config: ScanConfig) -> Result<()> {
        Ok(self.client.scan_config_set(as_set(config))?)
    }

    fn scan_frame_get(&mut self) -> Result<ScanFrame> {
        Ok(self.client.scan_frame_get()?)
    }

    fn scan_frame_set(&mut self, frame: ScanFrame) -> Result<()> {
        Ok(self.client.scan_frame_set(frame)?)
    }

    fn scan_buffer_get(&mut self) -> Result<ScanBuffer> {
        let (channels, pixels, lines) = self.client.scan_buffer_get()?;
        Ok(ScanBuffer {
            channels: channels
                .into_iter()
                .map(|index| {
                    u32::try_from(index).map(SignalIndex).map_err(|_| {
                        SpmError::Protocol(format!("Scan.BufferGet: channel index {index}"))
                    })
                })
                .collect::<Result<_>>()?,
            pixels,
            lines,
        })
    }

    fn scan_buffer_set(&mut self, buffer: &ScanBuffer) -> Result<()> {
        let channels = buffer.channels.iter().map(|s| s.0 as i32).collect();
        Ok(self
            .client
            .scan_buffer_set(channels, buffer.pixels, buffer.lines)?)
    }

    fn scan_wait_end_of_line(&mut self, timeout: Duration) -> Result<ScanLineEnd> {
        Ok(self.client.scan_wait_end_of_line(timeout)?)
    }

    fn scan_frame_data_grab(
        &mut self,
        signal: SignalIndex,
        forward: bool,
    ) -> Result<(String, Vec<Vec<f32>>, bool)> {
        Ok(self.client.scan_frame_data_grab(signal.0, forward)?)
    }

    // -- Drift compensation --

    fn drift_comp_get(&mut self) -> Result<DriftComp> {
        let s = self.client.piezo_drift_comp_get()?;
        Ok(DriftComp {
            enabled: s.enabled,
            vx: s.vx_m_s as f64,
            vy: s.vy_m_s as f64,
            vz: s.vz_m_s as f64,
            saturation_limit_percent: s.saturation_limit as f64,
            x_saturated: s.x_saturated,
            y_saturated: s.y_saturated,
            z_saturated: s.z_saturated,
        })
    }

    fn drift_comp_set(&mut self, comp: &DriftComp) -> Result<()> {
        Ok(self.client.piezo_drift_comp_set(&DriftCompConfig {
            enabled: match comp.enabled {
                true => PiezoToggle::On,
                false => PiezoToggle::Off,
            },
            vx_m_s: comp.vx as f32,
            vy_m_s: comp.vy as f32,
            vz_m_s: comp.vz as f32,
            saturation_limit: comp.saturation_limit_percent as f32,
        })?)
    }

    // -- Multi-pass --

    fn multi_pass_load(&mut self, host_path: &str) -> Result<()> {
        Ok(self.client.mpass_load(host_path)?)
    }

    fn multi_pass_save(&mut self, host_path: &str) -> Result<()> {
        Ok(self.client.mpass_save(host_path)?)
    }

    fn multi_pass_activate(&mut self, on: bool) -> Result<()> {
        Ok(self.client.mpass_activate(on)?)
    }

    // -- Oscilloscope --

    fn osci_read(
        &mut self,
        channel: i32,
        trigger: Option<&TriggerSetup>,
        mode: AcquisitionMode,
    ) -> Result<OsciData> {
        self.client.osci1t_ch_set(channel)?;

        if let Some(trig) = trigger {
            self.client.osci1t_trig_set(
                trig.mode.into(),
                trig.slope.into(),
                trig.level,
                trig.hysteresis,
            )?;
        }

        self.client.osci1t_run()?;

        let data_to_get: u16 = match mode {
            AcquisitionMode::Current => 0,
            AcquisitionMode::NextTrigger => 1,
            AcquisitionMode::WaitTwoTriggers => 2,
        };
        let (t0, dt, size, data) = self.client.osci1t_data_get(data_to_get)?;

        Ok(OsciData::new(t0, dt, size, data))
    }

    // -- Tip Shaper --

    fn tip_shaper(
        &mut self,
        config: &TipShaperConfig,
        wait: bool,
        timeout: Duration,
    ) -> Result<()> {
        self.client.tip_shaper_props_set(config.clone())?;
        Ok(self.client.tip_shaper_start(wait, timeout)?)
    }

    // -- PLL --

    fn pll_center_freq_shift(&mut self) -> Result<()> {
        // Modulator index 1 is the standard PLL modulator
        Ok(self.client.pll_freq_shift_auto_center(1)?)
    }

    /// Half of `PLL.FreqRangeGet`, which is the whole width: it reads
    /// 152.59 Hz on the demo, and shifts at the limit read ±76.29 Hz on the
    /// instrument.
    fn pll_limit_hz(&mut self) -> Result<f64> {
        Ok(f64::from(self.client.pll_freq_range_get(1)?) / 2.0)
    }

    // -- Safe Tip --

    fn safe_tip_configure(
        &mut self,
        auto_recovery: bool,
        auto_pause_scan: bool,
        threshold: f64,
    ) -> Result<()> {
        let t = validate_f32(threshold, "safe-tip threshold")?;
        Ok(self
            .client
            .safe_tip_props_set(auto_recovery, auto_pause_scan, t)?)
    }

    fn safe_tip_status(&mut self) -> Result<(bool, bool, f64)> {
        let (recovery, pause, threshold) = self.client.safe_tip_props_get()?;
        Ok((recovery, pause, threshold as f64))
    }

    fn safe_tip_set_enabled(&mut self, enabled: bool) -> Result<()> {
        Ok(self.client.safe_tip_on_off_set(enabled)?)
    }

    fn safe_tip_enabled(&mut self) -> Result<bool> {
        Ok(self.client.safe_tip_on_off_get()?)
    }

    // -- Data Stream (TCP Logger) --

    fn data_stream_configure(&mut self, channels: &[i32], oversampling: i32) -> Result<()> {
        if channels.is_empty() {
            return Err(SpmError::Protocol(
                "data_stream_configure: at least one channel is required".into(),
            ));
        }
        // A new list makes the announced one stale until the logger's next
        // start frame.
        if let Some(reader) = &self.tcp_reader {
            reader.forget_columns();
        }
        // Sent by hand: nanonis-rs 0.5's `tcplog_chs_set` takes the channels
        // for Signals Manager slots and refuses anything above 23, but the
        // logger takes signal indexes, 0 to 127.
        if let Some(&bad) = channels.iter().find(|&&c| !(0..=127).contains(&c)) {
            return Err(SpmError::Protocol(format!(
                "data_stream_configure: {bad} is not a signal index (0 to 127)"
            )));
        }
        self.client.quick_send(
            "TCPLog.ChsSet",
            vec![
                NanonisValue::I32(channels.len() as i32),
                NanonisValue::ArrayI32(channels.to_vec()),
            ],
            vec!["i", "*i"],
            vec![],
        )?;
        self.client.tcplog_oversampl_set(oversampling)?;
        self.stream_signals = channels.iter().map(|&c| SignalIndex(c as u32)).collect();
        Ok(())
    }

    fn data_stream_start(&mut self) -> Result<()> {
        Ok(self.client.tcplog_start()?)
    }

    fn data_stream_stop(&mut self) -> Result<()> {
        Ok(self.client.tcplog_stop()?)
    }

    fn data_stream_status(&mut self) -> Result<DataStreamStatus> {
        Ok(self.client.tcplog_status_get()?)
    }

    fn clear_data_buffer(&mut self) {
        self.clear_tcp_buffer();
    }

    fn stream_rate_hz(&mut self) -> Option<f64> {
        self.stream_rate_hz
    }

    fn streams_signal(&mut self, index: SignalIndex) -> bool {
        self.stream_layout().1.contains_key(&index)
    }

    // -- Signal Reading (TCP stream override) --

    fn stream_snapshot(&mut self) -> Option<StreamSnapshot> {
        let window = self.tcp_reader.as_ref()?.snapshot();
        stream_snapshot_from(
            &window.frames,
            &self.window_positions(&window),
            Instant::now(),
        )
    }

    fn stream_since(&mut self, since: Instant) -> Option<StreamSnapshot> {
        let window = self.tcp_reader.as_ref()?.get_data_since(since);
        stream_snapshot_from(
            &window.frames,
            &self.window_positions(&window),
            Instant::now(),
        )
    }

    fn read_signal_samples(&mut self, index: SignalIndex, num_samples: usize) -> Result<Vec<f64>> {
        Ok(self.read_signal_samples_after(index, num_samples, None)?.0)
    }

    fn read_signal_samples_after(
        &mut self,
        index: SignalIndex,
        num_samples: usize,
        after: Option<Instant>,
    ) -> Result<(Vec<f64>, Option<Instant>)> {
        if num_samples == 0 {
            return Err(SpmError::Protocol(
                "read_signal_samples: num_samples must be > 0".into(),
            ));
        }
        let (announced, positions) = self.stream_layout();
        let (Some(reader), Some(&data_position)) = (&self.tcp_reader, positions.get(&index)) else {
            // No stream, or one without this signal: it was not asked for, or
            // the logger left it out (no Signals Manager slot).
            log::debug!("Signal {index} is not on the TCP data stream, polling it");
            let samples = (0..num_samples)
                .map(|_| self.read_signal(index, true))
                .collect::<Result<_>>()?;
            return Ok((samples, None));
        };

        let start = after.unwrap_or_else(Instant::now);
        let (collected, cursor) =
            Self::collect_tcp_samples(reader, &announced, data_position, num_samples, start)?;
        Ok((
            collected.into_iter().map(|v| v as f64).collect(),
            Some(cursor),
        ))
    }

    fn read_signals_samples(
        &mut self,
        indices: &[SignalIndex],
        num_samples: usize,
    ) -> Result<Vec<Vec<f64>>> {
        if num_samples == 0 {
            return Err(SpmError::Protocol(
                "read_signals_samples: num_samples must be > 0".into(),
            ));
        }
        // All on the stream: one pass over its frames for every signal.
        // Otherwise each in turn, as `read_signal_samples` would.
        let (announced, stream) = self.stream_layout();
        let positions: Option<Vec<usize>> = indices
            .iter()
            .map(|index| stream.get(index).copied())
            .collect();
        let (Some(reader), Some(positions)) = (&self.tcp_reader, positions) else {
            return indices
                .iter()
                .map(|&index| self.read_signal_samples(index, num_samples))
                .collect();
        };
        let (columns, _) =
            Self::collect_tcp_columns(reader, &announced, &positions, num_samples, Instant::now())?;
        Ok(columns
            .into_iter()
            .map(|column| column.into_iter().map(f64::from).collect())
            .collect())
    }
}

/// Turn buffered frames into columns keyed by signal index, timed relative
/// to `now`. Signals are ordered by their position in the frame.
fn stream_snapshot_from(
    frames: &[TimestampedSignalFrame],
    positions: &HashMap<SignalIndex, usize>,
    now: Instant,
) -> Option<StreamSnapshot> {
    if frames.is_empty() || positions.is_empty() {
        return None;
    }
    let mut order: Vec<(usize, u32)> = positions.iter().map(|(i, &p)| (p, i.0)).collect();
    order.sort_unstable();
    let t_s = frames
        .iter()
        .map(|f| -(now.saturating_duration_since(f.timestamp).as_secs_f64()))
        .collect();
    let columns = order
        .iter()
        .map(|&(pos, _)| {
            frames
                .iter()
                .map(|f| f.signal_frame.data.get(pos).copied().unwrap_or(f32::NAN))
                .collect()
        })
        .collect();
    Some(StreamSnapshot {
        signals: order.into_iter().map(|(_, i)| i).collect(),
        t_s,
        columns,
    })
}

impl Drop for NanonisController {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// The status word of a reading, lowercase, as the module names it.
fn z_status_word(status: ZControllerStatus) -> &'static str {
    match status {
        ZControllerStatus::Off => "off",
        ZControllerStatus::On => "on",
        ZControllerStatus::Hold => "hold",
        ZControllerStatus::SwitchingOff => "switching off",
        ZControllerStatus::SafeTip => "safe tip",
        ZControllerStatus::Withdrawing => "withdrawing",
    }
}

fn on_off_word(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// Where each signal sits in a frame of the TCP logger's stream.
///
/// The logger's start frame says it: the signal index of each column, in
/// column order, with a signal it could not stream left out. Without one,
/// the columns are the order asked only when the frames are exactly as
/// wide as that list, so that nothing can have been left out; otherwise no
/// column is trusted and the map is empty.
fn column_positions(
    announced: Option<&[u32]>,
    frame_width: Option<usize>,
    asked: &[SignalIndex],
) -> HashMap<SignalIndex, usize> {
    match announced {
        Some(columns) => columns
            .iter()
            .enumerate()
            .map(|(position, &index)| (SignalIndex(index), position))
            .collect(),
        None if frame_width == Some(asked.len()) => asked
            .iter()
            .enumerate()
            .map(|(position, &index)| (index, position))
            .collect(),
        None => HashMap::new(),
    }
}

/// Add one frame's value at each of `positions` to its column, or nothing
/// when the frame is too narrow for any of them, so the columns stay the
/// same length and sample `i` of each is from the same frame. Whether the
/// frame was taken.
fn push_frame(data: &[f32], positions: &[usize], columns: &mut [Vec<f32>]) -> bool {
    if !positions.iter().all(|&p| p < data.len()) {
        return false;
    }
    for (column, &p) in columns.iter_mut().zip(positions) {
        column.push(data[p]);
    }
    true
}

/// A scan speed the way `Scan.SpeedSet` wants it. It numbers what to keep
/// constant one higher than `Scan.SpeedGet`, since its 0 means no change;
/// checked on the demo.
fn as_set(config: ScanConfig) -> ScanConfig {
    ScanConfig {
        keep_parameter_constant: config.keep_parameter_constant + 1,
        ..config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sent back as read, "time per line" (1) would set "linear speed".
    #[test]
    fn a_scan_speed_is_sent_in_the_numbering_of_the_set_command() {
        let read = |keep| ScanConfig {
            forward_linear_speed_m_s: 5e-9,
            backward_linear_speed_m_s: 5e-9,
            forward_time_per_line_s: 1.0,
            backward_time_per_line_s: 1.0,
            keep_parameter_constant: keep,
            speed_ratio: 1.0,
        };
        assert_eq!(as_set(read(0)).keep_parameter_constant, 1);
        assert_eq!(as_set(read(1)).keep_parameter_constant, 2);
    }

    /// Columns follow frame position, not signal index, and times count
    /// back from the snapshot so the newest sample sits at zero.
    #[test]
    fn a_stream_snapshot_orders_columns_by_frame_position() {
        let start = Instant::now();
        let frame = |ms: u64, data: Vec<f32>| TimestampedSignalFrame {
            signal_frame: crate::types::SignalFrame { counter: 0, data },
            timestamp: start + Duration::from_millis(ms),
            relative_time: Duration::from_millis(ms),
        };
        let frames = [frame(0, vec![1.0, 10.0]), frame(500, vec![2.0, 20.0])];
        // Current (index 0) streams second, Z (index 30) first.
        let positions = HashMap::from([(SignalIndex(0), 1), (SignalIndex(30), 0)]);

        let snap =
            stream_snapshot_from(&frames, &positions, start + Duration::from_millis(500)).unwrap();

        assert_eq!(snap.signals, vec![30, 0]);
        assert_eq!(snap.columns, vec![vec![1.0, 2.0], vec![10.0, 20.0]]);
        assert_eq!(snap.t_s, vec![-0.5, 0.0]);
    }

    /// The columns are where the logger said: in the order announced, a
    /// signal it left out absent; without an announcement, the order asked
    /// only when the frames are as wide as the list.
    #[test]
    fn columns_come_from_the_announcement_and_never_from_a_guess() {
        let asked = [
            SignalIndex(0),
            SignalIndex(14),
            SignalIndex(24),
            SignalIndex(30),
        ];
        // Input 15 (14) has no slot: announced without it, Z moves up one.
        let announced = column_positions(Some(&[0, 24, 30]), Some(3), &asked);
        assert_eq!(announced.get(&SignalIndex(30)), Some(&2));
        assert_eq!(announced.get(&SignalIndex(14)), None);

        let order = column_positions(Some(&[30, 0, 24]), Some(3), &asked);
        assert_eq!(
            order.get(&SignalIndex(30)),
            Some(&0),
            "the logger's order, not ours"
        );

        let full = column_positions(None, Some(4), &asked);
        assert_eq!(full.get(&SignalIndex(30)), Some(&3));

        assert!(
            column_positions(None, Some(3), &asked).is_empty(),
            "one was dropped, which one is unknown, so none is trusted"
        );
        assert!(column_positions(None, None, &asked).is_empty());
    }

    /// Several signals come from the same frames, in the order asked, and a
    /// frame too narrow for one of them is skipped for all, so the columns
    /// stay aligned in time.
    #[test]
    fn signals_sampled_together_come_from_the_same_frames() {
        let mut columns = vec![Vec::new(), Vec::new()];
        let positions = [2, 0];
        assert!(push_frame(&[1.0, 10.0, 100.0], &positions, &mut columns));
        assert!(!push_frame(&[2.0, 20.0], &positions, &mut columns));
        assert!(push_frame(&[3.0, 30.0, 300.0], &positions, &mut columns));
        assert_eq!(columns, vec![vec![100.0, 300.0], vec![1.0, 3.0]]);
    }

    #[test]
    fn an_empty_buffer_gives_no_snapshot() {
        let positions = HashMap::from([(SignalIndex(0), 0)]);
        assert!(stream_snapshot_from(&[], &positions, Instant::now()).is_none());
    }

    /// The logger only delivers base / n, so a request lands on the nearest
    /// such rate; a request above the base, or nonsense, gets the base.
    #[test]
    fn a_measurement_agrees_within_ten_percent() {
        assert!(within_tolerance(458.0, 500.0));
        assert!(within_tolerance(540.0, 500.0));
        assert!(!within_tolerance(449.0, 500.0));
        assert!(!within_tolerance(1000.0, 500.0));
    }

    #[test]
    fn the_divisor_picks_the_nearest_reachable_rate() {
        assert_eq!(divisor_for(2000.0, 1000.0), 2);
        assert_eq!(divisor_for(2000.0, 2000.0), 1);
        assert_eq!(divisor_for(2000.0, 1500.0), 1); // 1.33 rounds to 1
        assert_eq!(divisor_for(2000.0, 800.0), 3); // 2.5 rounds away from zero
        assert_eq!(divisor_for(2000.0, 5000.0), 1);
        assert_eq!(divisor_for(2000.0, 0.0), 1);
        assert_eq!(divisor_for(0.0, 1000.0), 1);
    }

    /// Every command the fake answers takes this long, so a polled signal
    /// arrives at under 200 Hz while the stream claims 1 kHz.
    const ROUND_TRIP: Duration = Duration::from_millis(5);

    /// A controller on a fake Nanonis whose stream carries signal 0 alone.
    /// `Signals.ValGet` answers with a ramp of `slope_hz_s` on a wall clock,
    /// every other command with an empty success.
    fn controller_streaming_signal_0(slope_hz_s: f32) -> NanonisController {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let commands = TcpListener::bind("127.0.0.1:0").unwrap();
        let command_port = commands.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut socket, _) = commands.accept().unwrap();
            let start = Instant::now();
            let mut header = [0u8; 40];
            while socket.read_exact(&mut header).is_ok() {
                let size = u32::from_be_bytes(header[32..36].try_into().unwrap());
                let mut body = vec![0u8; size as usize];
                socket.read_exact(&mut body).unwrap();
                std::thread::sleep(ROUND_TRIP);
                let mut reply = Vec::new();
                if header.starts_with(b"Signals.ValGet\0") {
                    let value = -2.0 + slope_hz_s * start.elapsed().as_secs_f32();
                    reply.extend(value.to_be_bytes());
                }
                reply.extend([0u8; 8]); // no error
                header[32..36].copy_from_slice(&(reply.len() as u32).to_be_bytes());
                header[36..40].fill(0);
                if socket.write_all(&[&header[..], &reply].concat()).is_err() {
                    break;
                }
            }
        });

        let data = TcpListener::bind("127.0.0.1:0").unwrap();
        let data_port = data.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut socket, _) = data.accept().unwrap();
            let frame = |counter: u64, state: u16, value: f32| {
                let mut out = Vec::new();
                out.extend(1u32.to_be_bytes());
                out.extend(10f32.to_be_bytes());
                out.extend(counter.to_be_bytes());
                out.extend(state.to_be_bytes());
                out.extend(value.to_be_bytes());
                out
            };
            // The start frame announces signal 0 as the only column.
            let mut sent = socket.write_all(&frame(0, 2, 0.0));
            let mut counter = 0;
            while sent.is_ok() {
                std::thread::sleep(Duration::from_millis(1));
                sent = socket.write_all(&frame(counter, 4, 1e-10));
                counter += 1;
            }
        });

        let client = NanonisClient::new("127.0.0.1", command_port).unwrap();
        let setup = NanonisSetupConfig::default();
        let mut controller = NanonisController::new(client, setup);
        controller.stream_signals = vec![SignalIndex(0)];
        controller.stream_rate_hz = Some(1000.0);
        controller.tcp_reader = Some(BufferedTCPReader::new("127.0.0.1", data_port, 1000).unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !controller.streams_signal(SignalIndex(0)) {
            assert!(Instant::now() < deadline, "the stream never announced");
            std::thread::sleep(Duration::from_millis(5));
        }
        controller
    }

    /// A running stream does not take away the signals it leaves out: they
    /// are polled, alone or asked for together with a streamed one.
    #[test]
    fn a_signal_off_the_running_stream_is_polled() {
        let mut controller = controller_streaming_signal_0(0.0);
        let (streamed, polled) = (SignalIndex(0), SignalIndex(30));

        let samples = controller.read_signal_samples(polled, 5).unwrap();
        assert_eq!(samples, vec![-2.0; 5]);

        let columns = controller
            .read_signals_samples(&[streamed, polled], 5)
            .unwrap();
        assert_eq!(columns[0], vec![f64::from(1e-10_f32); 5]);
        assert_eq!(columns[1], vec![-2.0; 5]);
    }

    /// A polled batch is judged at the rate it was polled at. This ramp is
    /// inside the drift gate, but at the stream's 1 kHz the same slope per
    /// sample reads at least five times steeper and is refused.
    #[test]
    fn a_polled_stable_read_takes_its_drift_from_the_polling_rate() {
        use crate::action::signals::{ReadStableSignal, StableRead};
        use crate::action::{Action, ActionContext, ActionOutput};
        use crate::event::EventBus;
        use crate::shutdown::ShutdownFlag;

        let mut controller = controller_streaming_signal_0(0.2);
        let mut ctx = ActionContext {
            controller: &mut controller,
            events: &EventBus::new(),
            shutdown: &ShutdownFlag::new(),
            depth: 0,
        };
        let output = ReadStableSignal {
            index: SignalIndex(30),
            num_samples: 40,
            max_retries: 0,
            ..Default::default()
        }
        .execute(&mut ctx)
        .unwrap();
        let ActionOutput::Data(json) = output else {
            panic!("a stable read returns data")
        };
        let read: StableRead = serde_json::from_value(json).unwrap();
        assert!(read.stable, "{read:?}");
        assert!((read.drift_hz_s - 0.2).abs() < 0.1, "{read:?}");
    }
}
