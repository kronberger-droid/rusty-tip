use config::{Config, ConfigError, Environment, File};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::controller_types::{PulseMethod, StabilityConfig};
use crate::limits::Limits;
use crate::machine_state::TowardSurface;

/// One more signal to stream, beyond the standard set. The TCP logger is
/// asked for signals by `nanonis_index` and announces which column each
/// lands in, so `tcp_channel` no longer says where a signal goes. It still
/// takes the signal the standard set has on that number off the stream,
/// which is how older files replaced one; pick a number nothing else uses to
/// add a signal without losing another.
#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, JsonSchema)]
pub struct TcpChannelMapping {
    pub nanonis_index: u8,
    pub tcp_channel: u8,
}

/// Everything a tip-prep run is configured with. Units are SI throughout;
/// the field docs say which.
#[derive(Debug, Deserialize, Serialize, Clone, Default, JsonSchema)]
pub struct AppConfig {
    pub nanonis: NanonisConfig,
    pub data_acquisition: DataAcquisitionConfig,
    pub experiment_logging: ExperimentLoggingConfig,
    pub console: ConsoleConfig,
    #[serde(default)]
    pub safety: SafetyConfig,
    #[serde(default)]
    pub controllers: ControllersConfig,
    pub tip_prep: TipPrepConfig,
    pub pulse_method: PulseMethod,
    #[serde(default)]
    pub tcp_channel_mapping: Option<Vec<TcpChannelMapping>>,
}

/// What keeps the tip safe on this machine, whichever routine runs: how
/// contact is noticed, and the limits. See [`crate::rules`].
#[derive(Debug, Default, Deserialize, Serialize, Clone, PartialEq, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SafetyConfig {
    /// The signal that tells whether the tip touches the surface. It is read
    /// before every pulse, and a pulse in contact is refused.
    pub contact_check: ContactSignal,
    /// Current that counts as contact, for `contact_check = "current"`. It
    /// has to lie under what the preamp can report.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-unit" = "A", "x-display-unit" = "nA"))]
    pub contact_current_a: Option<f64>,
    /// Which way the Z signal goes as the tip nears the surface.
    pub z_toward_surface: TowardSurface,
    /// The limits file (see [`crate::limits::Limits`]), relative to the
    /// working directory unless absolute. Unset, only the built-in rules
    /// hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limits_file: Option<String>,
}

/// How a machine notices contact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContactSignal {
    /// The frequency shift at the PLL's limit, or frozen. For an AFM.
    #[default]
    FreqShift,
    /// The current at `contact_current_a` or more. For an STM.
    Current,
    /// Nothing looks for contact, and pulses are fired regardless.
    None,
}

impl SafetyConfig {
    /// What is wrong with it, without reading the limits file.
    pub fn validate(&self) -> Result<(), String> {
        match (self.contact_check, self.contact_current_a) {
            (ContactSignal::Current, None) => {
                Err("safety.contact_check = \"current\" needs a contact_current_a".into())
            }
            (_, Some(a)) if !a.is_finite() || a <= 0.0 => Err(format!(
                "safety.contact_current_a has to be positive, not {a}"
            )),
            _ => Ok(()),
        }
    }

    /// The limits in its file, or the default ones without a file.
    pub fn limits(&self) -> Result<Limits, String> {
        self.limits_file.as_ref().map_or_else(
            || Ok(Limits::default()),
            |path| Limits::load(Path::new(path)),
        )
    }
}

/// Where controller presets are kept: one TOML file of `[[presets]]`,
/// each a named set of one controller's parameters (see
/// [`crate::controllers::Preset`]). The workbench edits the path on its
/// Connection page next to the log directory, and its Controllers page
/// lists, saves and applies the presets in it.
#[derive(Debug, Deserialize, Serialize, Clone, JsonSchema)]
pub struct ControllersConfig {
    /// The preset file, relative to the working directory unless absolute.
    #[serde(default = "default_presets_file")]
    pub presets_file: String,
    /// The operating points file (see
    /// [`crate::operating_point::OperatingPoint`]): every loop, the bias
    /// and the scan under one name. Apart from the presets, so saving one
    /// never rewrites the other.
    #[serde(default = "default_operating_points_file")]
    pub operating_points_file: String,
}

/// Where presets are kept unless configured otherwise: beside the working
/// directory, like the experiment logs.
pub const DEFAULT_PRESETS_FILE: &str = "./controllers.toml";

fn default_presets_file() -> String {
    DEFAULT_PRESETS_FILE.to_string()
}

fn default_operating_points_file() -> String {
    crate::operating_point::DEFAULT_OPERATING_POINTS_FILE.to_string()
}

impl Default for ControllersConfig {
    fn default() -> Self {
        Self {
            presets_file: default_presets_file(),
            operating_points_file: default_operating_points_file(),
        }
    }
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        // Validate stability config
        self.tip_prep
            .stability
            .validate()
            .map_err(ConfigError::Message)?;

        // Validate pulse method
        self.pulse_method
            .validate()
            .map_err(|e| ConfigError::Message(format!("Invalid pulse_method: {}", e)))?;

        // `cycle % status_interval` is evaluated every cycle.
        if self.tip_prep.timing.status_interval == 0 {
            return Err(ConfigError::Message(
                "tip_prep.timing.status_interval must be at least 1".into(),
            ));
        }

        if self.tip_prep.signal_stability.max_unstable_sites == 0 {
            return Err(ConfigError::Message(
                "tip_prep.signal_stability.max_unstable_sites must be at least 1".into(),
            ));
        }

        let guard = &self.tip_prep.contact_guard;
        if guard.max_contacts == 0 {
            return Err(ConfigError::Message(
                "tip_prep.contact_guard.max_contacts must be at least 1".into(),
            ));
        }
        // Counted away from the surface, so a negative one drives the tip in.
        if guard.back_off_nm <= 0.0 || !guard.back_off_nm.is_finite() {
            return Err(ConfigError::Message(format!(
                "tip_prep.contact_guard.back_off_nm must be positive, not {}",
                guard.back_off_nm
            )));
        }

        let tolerance = self.tip_prep.timing.landing_tolerance;
        if tolerance <= 0.0 || !tolerance.is_finite() {
            return Err(ConfigError::Message(format!(
                "tip_prep.timing.landing_tolerance must be a positive fraction, not {tolerance}"
            )));
        }

        self.safety.validate().map_err(ConfigError::Message)?;

        if !(1..=6).contains(&self.nanonis.motor_group) {
            return Err(ConfigError::Message(format!(
                "nanonis.motor_group must be 1 to 6, not {}",
                self.nanonis.motor_group
            )));
        }

        Ok(())
    }
}

/// Where the controller is. The workbench connects through its own
/// Connection page and ignores this section.
#[derive(Debug, Deserialize, Serialize, Clone, JsonSchema)]
pub struct NanonisConfig {
    pub host_ip: String,
    /// Command ports; the first one is used.
    pub control_ports: Vec<u16>,
    /// Nanonis layout file, loaded on connect.
    pub layout_file: Option<String>,
    /// Nanonis settings file, loaded on connect.
    pub settings_file: Option<String>,
    /// Coarse motor group to drive, 1 to 6 as the Motor module numbers them.
    #[serde(default = "default_motor_group")]
    pub motor_group: u8,
    /// Which of the coarse motor's Z directions moves the tip toward the
    /// sample. Retracts go the other way.
    #[serde(default)]
    pub motor_z_approach: MotorZApproach,
}

fn default_motor_group() -> u8 {
    1
}

/// The coarse motor's Z direction that approaches the sample, as the Motor
/// module labels its buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MotorZApproach {
    /// `Z+` approaches, `Z-` retracts.
    #[default]
    Plus,
    /// `Z-` approaches, `Z+` retracts.
    Minus,
}

impl MotorZApproach {
    /// The button label of the approach direction.
    pub fn label(self) -> &'static str {
        match self {
            Self::Plus => "Z+",
            Self::Minus => "Z-",
        }
    }
}

fn default_stable_signal_samples() -> usize {
    100
}

/// How the signal stream is acquired. The thresholds a reading is *judged*
/// against live in [`SignalStabilityConfig`], not here.
#[derive(Debug, Deserialize, Serialize, Clone, JsonSchema)]
pub struct DataAcquisitionConfig {
    /// TCP logger data port.
    pub data_port: u16,
    /// Stream rate to ask the TCP logger for, in Hz. The logger delivers its
    /// base rate divided by an integer, so the nearest such rate is what
    /// arrives; the controller measures it at startup, logs it, and the
    /// routine judges drift at the measured rate. A stable read lasts
    /// `signal_stability.data_collection_duration_ms` at whatever rate
    /// arrives, so at 1000 Hz the default half second is 500 samples.
    #[schemars(extend("x-unit" = "Hz"))]
    pub sample_rate: u32,
    /// Number of TCP stream samples per batch of the landing gate, which
    /// waits for the current to settle on the setpoint after an approach. A
    /// stable read of the frequency shift is set in time instead.
    #[serde(default = "default_stable_signal_samples")]
    pub stable_signal_samples: usize,
}

/// The JSONL run log. The workbench writes logs where its Connection page
/// says and ignores this section.
#[derive(Debug, Deserialize, Serialize, Clone, JsonSchema)]
pub struct ExperimentLoggingConfig {
    pub enabled: bool,
    pub output_path: String,
}

#[derive(Debug, Deserialize, Serialize, Clone, JsonSchema)]
pub struct ConsoleConfig {
    /// trace, debug, info, warn or error.
    pub verbosity: String,
}

fn default_initial_bias_v() -> f64 {
    -500e-3
}
fn default_initial_z_setpoint_a() -> f64 {
    100e-12
}
fn default_safe_tip_threshold() -> f64 {
    1e-9
}
fn default_pulse_width_ms() -> u64 {
    50
}
fn default_post_approach_settle_ms() -> u64 {
    0
}
fn default_post_reposition_settle_ms() -> u64 {
    0
}
/// Half the setpoint either way. Loose on purpose: "near" is what the
/// landing needs, and a loop that reads 1.5 times its setpoint through a
/// stale calibration should still land.
fn default_landing_tolerance() -> f64 {
    0.5
}
/// A creeping stage takes seconds to stop; a loop that has not settled in
/// half a minute is not going to, and the run carries on as it would have
/// after a fixed wait.
fn default_landing_timeout_ms() -> u64 {
    30_000
}
fn default_buffer_clear_wait_ms() -> u64 {
    500
}
fn default_post_pulse_settle_ms() -> u64 {
    1000
}
/// One step is enough to leave the debris of the last pulse behind, and
/// every step adds creep for the approach to land on.
fn default_reposition_steps() -> [i16; 2] {
    [1, 1]
}
fn default_status_interval() -> usize {
    10
}
/// 0.2.3 gave the approaches that start from a full withdraw ten minutes.
fn default_approach_timeout_ms() -> u64 {
    600_000
}
/// A reposition retracts three coarse steps, so its approach is short.
fn default_reposition_approach_timeout_ms() -> u64 {
    crate::action::z_controller::DEFAULT_APPROACH_TIMEOUT_MS
}
/// 0.2.3 backed the coarse motor off ten steps after the final withdraw; the
/// default here is a shorter two.
fn default_exit_retract_steps() -> u16 {
    2
}

/// Settle times and step counts, in milliseconds and coarse steps.
#[derive(Debug, Deserialize, Serialize, Clone, JsonSchema)]
pub struct TimingConfig {
    /// Length of one bias pulse.
    #[serde(default = "default_pulse_width_ms")]
    #[schemars(extend("x-unit" = "ms"))]
    pub pulse_width_ms: u64,
    /// Extra wait after an approach has landed. The landing gate already
    /// waits for the Z loop to hold its setpoint, so this is none by
    /// default; raise it only if the frequency shift needs longer.
    #[serde(default = "default_post_approach_settle_ms")]
    #[schemars(extend("x-unit" = "ms"))]
    pub post_approach_settle_ms: u64,
    /// Extra wait at the end of a reposition, after its landing gate;
    /// none by default, as for `post_approach_settle_ms`.
    #[serde(default = "default_post_reposition_settle_ms")]
    #[schemars(extend("x-unit" = "ms"))]
    pub post_reposition_settle_ms: u64,
    /// How near the setpoint the Z loop's input has to read, as a fraction
    /// of the setpoint, before a landing counts. The same fraction bounds
    /// the batch's standard deviation and its drift per second. A stage
    /// still creeping after a coarse step, or a loop still ringing from
    /// the landing, fails it until they stop; that wait replaced the fixed
    /// settle between the coarse steps and the approach.
    #[serde(default = "default_landing_tolerance")]
    pub landing_tolerance: f64,
    /// Stop waiting on a landing after this and take it as done, with a
    /// warning in the log; the run never fails on a slow settle.
    #[serde(default = "default_landing_timeout_ms")]
    #[schemars(extend("x-unit" = "ms"))]
    pub landing_timeout_ms: u64,
    /// Wait after clearing the stream buffer before the first read.
    #[serde(default = "default_buffer_clear_wait_ms")]
    #[schemars(extend("x-unit" = "ms"))]
    pub buffer_clear_wait_ms: u64,
    /// Settle after a pulse, before the reposition.
    #[serde(default = "default_post_pulse_settle_ms")]
    #[schemars(extend("x-unit" = "ms"))]
    pub post_pulse_settle_ms: u64,
    /// Coarse motor steps in x and y for each reposition.
    #[serde(default = "default_reposition_steps")]
    #[schemars(extend("x-unit" = "steps"))]
    pub reposition_steps: [i16; 2],
    /// Log a status line every this many cycles.
    #[serde(default = "default_status_interval")]
    pub status_interval: usize,
    /// Budget for an approach that starts from a full withdraw: the first
    /// approach of the run and the re-approach around each stability sweep.
    /// An approach that overruns it is stopped and the run ends in an error,
    /// with the tip withdrawn.
    #[serde(default = "default_approach_timeout_ms")]
    #[schemars(extend("x-unit" = "ms"))]
    pub approach_timeout_ms: u64,
    /// Budget for the approach inside a reposition, which starts only three
    /// coarse steps off the surface.
    #[serde(default = "default_reposition_approach_timeout_ms")]
    #[schemars(extend("x-unit" = "ms"))]
    pub reposition_approach_timeout_ms: u64,
    /// Coarse Z steps to back off after the final withdraw, however the run
    /// ends. A withdraw alone parks the tip at the top of the piezo range,
    /// still within reach of the surface; this puts real distance behind it.
    /// Zero disables the retract.
    #[serde(default = "default_exit_retract_steps")]
    #[schemars(extend("x-unit" = "steps"))]
    pub exit_retract_steps: u16,
}

impl Default for TimingConfig {
    fn default() -> Self {
        Self {
            pulse_width_ms: default_pulse_width_ms(),
            post_approach_settle_ms: default_post_approach_settle_ms(),
            post_reposition_settle_ms: default_post_reposition_settle_ms(),
            landing_tolerance: default_landing_tolerance(),
            landing_timeout_ms: default_landing_timeout_ms(),
            buffer_clear_wait_ms: default_buffer_clear_wait_ms(),
            post_pulse_settle_ms: default_post_pulse_settle_ms(),
            reposition_steps: default_reposition_steps(),
            status_interval: default_status_interval(),
            approach_timeout_ms: default_approach_timeout_ms(),
            reposition_approach_timeout_ms: default_reposition_approach_timeout_ms(),
            exit_retract_steps: default_exit_retract_steps(),
        }
    }
}

fn default_max_std_dev_hz() -> f64 {
    1.5
}

fn default_max_slope_hz_per_s() -> f64 {
    0.5
}

fn default_data_collection_duration_ms() -> u64 {
    500
}

fn default_read_timeout_secs() -> u64 {
    15
}

fn default_read_retry_count() -> u32 {
    3
}

/// Signal-read stability thresholds: how clean a frequency-shift reading must
/// be to be trusted as a measurement. Loosen these for noisier tips, tighten
/// for cleaner ones. Tunable at runtime via the config file.
#[derive(Debug, Deserialize, Serialize, Clone, JsonSchema)]
pub struct SignalStabilityConfig {
    /// Maximum standard deviation (Hz) of the reading to count as stable.
    #[serde(default = "default_max_std_dev_hz")]
    #[schemars(extend("x-unit" = "Hz"))]
    pub max_std_dev_hz: f64,
    /// Maximum drift rate (Hz/s) of the reading to count as stable.
    #[serde(default = "default_max_slope_hz_per_s")]
    #[schemars(extend("x-unit" = "Hz/s"))]
    pub max_slope_hz_per_s: f64,
    /// Length (ms) of one stable read's batch. The samples follow from the
    /// stream rate, so the gates mean the same at any rate: the drift gate's
    /// 0.5 Hz/s was chosen for half a second, and on a shorter batch the
    /// fitted slope scatters enough that it rejects a steady signal's noise.
    #[serde(default = "default_data_collection_duration_ms")]
    #[schemars(extend("x-unit" = "ms"))]
    pub data_collection_duration_ms: u64,
    /// Timeout (s) for acquiring a stable read.
    ///
    /// Unused by the v2 read path, which bounds a read by `read_retry_count`
    /// and its exponential backoff instead. Kept so configs written for v1
    /// still parse.
    #[serde(default = "default_read_timeout_secs")]
    #[schemars(extend("x-unit" = "s"))]
    pub read_timeout_secs: u64,
    /// Number of retries when a stable read isn't found.
    #[serde(default = "default_read_retry_count")]
    pub read_retry_count: u32,
    /// Sites tip prep reads at before it stops trusting the next one, when
    /// every read fails its gates. The hardest pulse then fires once to
    /// shake the tip, and the run ends only if the next sites are noisy too.
    /// Sites in contact are counted by the contact guard instead.
    #[serde(default = "default_max_unstable_sites")]
    pub max_unstable_sites: usize,
}

fn default_max_unstable_sites() -> usize {
    3
}

impl Default for SignalStabilityConfig {
    fn default() -> Self {
        Self {
            max_std_dev_hz: default_max_std_dev_hz(),
            max_slope_hz_per_s: default_max_slope_hz_per_s(),
            data_collection_duration_ms: default_data_collection_duration_ms(),
            read_timeout_secs: default_read_timeout_secs(),
            read_retry_count: default_read_retry_count(),
            max_unstable_sites: default_max_unstable_sites(),
        }
    }
}

/// What tip prep does about contact: a frequency shift at the PLL's limit,
/// or a frozen one. No pulse is fired while the tip is in contact.
#[derive(Debug, Deserialize, Serialize, Clone, JsonSchema)]
#[serde(default)]
pub struct ContactGuardConfig {
    /// Move on from contact, and back off before pulsing. Off, only a frozen
    /// reading is noticed, and it ends the run.
    pub enabled: bool,
    /// Sites in a row in contact before the tip backs off and pulses.
    pub max_contacts: usize,
    /// How far (nm) the tip backs off the surface for that pulse.
    #[schemars(extend("x-unit" = "nm"))]
    pub back_off_nm: f64,
    /// Time (ms) the PLL gets to lock again when the shift is no better off
    /// the surface.
    #[schemars(extend("x-unit" = "ms"))]
    pub relock_wait_ms: u64,
}

impl Default for ContactGuardConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_contacts: 3,
            back_off_nm: 10.0,
            relock_wait_ms: 3000,
        }
    }
}

#[derive(Debug, Deserialize, Serialize, Clone, JsonSchema)]
pub struct TipPrepConfig {
    /// Frequency shift window that counts as a sharp tip, lower then upper.
    #[schemars(extend("x-unit" = "Hz"))]
    pub sharp_tip_bounds: [f64; 2],
    /// Pulse cycles to spend before giving up. Unset means unlimited.
    pub max_cycles: Option<usize>,
    /// Wall-clock budget for the run. Unset means unlimited.
    #[schemars(extend("x-unit" = "s"))]
    pub max_duration_secs: Option<u64>,
    #[serde(default)]
    pub stability: StabilityConfig,
    /// Bias set before the first approach.
    #[serde(default = "default_initial_bias_v")]
    #[schemars(extend("x-unit" = "V", "x-display-unit" = "mV"))]
    pub initial_bias_v: f64,
    /// Z-controller setpoint, a current.
    #[serde(default = "default_initial_z_setpoint_a")]
    #[schemars(extend("x-unit" = "A", "x-display-unit" = "pA"))]
    pub initial_z_setpoint_a: f64,
    /// Safe-tip current threshold for the run.
    #[serde(default = "default_safe_tip_threshold")]
    #[schemars(extend("x-unit" = "A", "x-display-unit" = "pA"))]
    pub safe_tip_threshold: f64,
    /// A Z-controller preset from `[controllers].presets_file` to write
    /// before the first approach: its gains, with `initial_z_setpoint_a`
    /// as the setpoint. Unset writes nothing and runs on whatever the
    /// loop holds. A name the file does not have fails the run before
    /// the tip moves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(extend("x-hidden" = true))]
    pub z_controller_preset: Option<String>,
    #[serde(default)]
    pub timing: TimingConfig,
    /// Signal-read stability thresholds (frequency-shift noise/drift gates)
    #[serde(default)]
    pub signal_stability: SignalStabilityConfig,
    /// What to do when the tip is in contact
    #[serde(default)]
    pub contact_guard: ContactGuardConfig,
}

impl Default for NanonisConfig {
    fn default() -> Self {
        Self {
            host_ip: "127.0.0.1".to_string(),
            control_ports: vec![6501, 6502, 6503, 6504],
            layout_file: None,
            settings_file: None,
            motor_group: default_motor_group(),
            motor_z_approach: MotorZApproach::default(),
        }
    }
}

impl Default for DataAcquisitionConfig {
    fn default() -> Self {
        Self {
            data_port: 6590,
            sample_rate: 1000,
            stable_signal_samples: default_stable_signal_samples(),
        }
    }
}

impl Default for ExperimentLoggingConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            output_path: "./experiments".to_string(),
        }
    }
}

impl Default for ConsoleConfig {
    fn default() -> Self {
        Self {
            verbosity: "info".to_string(),
        }
    }
}

impl Default for TipPrepConfig {
    fn default() -> Self {
        Self {
            sharp_tip_bounds: [-2.0, 0.0],
            max_cycles: Some(10000),
            max_duration_secs: Some(12000),
            stability: StabilityConfig::default(),
            initial_bias_v: default_initial_bias_v(),
            initial_z_setpoint_a: default_initial_z_setpoint_a(),
            safe_tip_threshold: default_safe_tip_threshold(),
            z_controller_preset: None,
            timing: TimingConfig::default(),
            signal_stability: SignalStabilityConfig::default(),
            contact_guard: ContactGuardConfig::default(),
        }
    }
}

/// Load configuration from a required config file path.
///
/// Returns an error if the file does not exist or is invalid.
pub fn load_config(config_path: &Path) -> Result<AppConfig, ConfigError> {
    let app_config: AppConfig = read_config(config_path)?;
    app_config.validate()?;
    Ok(app_config)
}

/// A config file with the `RUSTY_TIP__` environment over it, as `T`.
pub(crate) fn read_config<T: DeserializeOwned>(config_path: &Path) -> Result<T, ConfigError> {
    let mut builder = Config::builder();

    if config_path.exists() {
        builder = builder.add_source(File::from(config_path));
    } else {
        return Err(ConfigError::Message(format!(
            "Config file not found: {}",
            config_path.display()
        )));
    }

    builder = builder.add_source(
        Environment::with_prefix("RUSTY_TIP")
            .separator("__")
            .try_parsing(true),
    );

    builder.build()?.try_deserialize()
}

/// Load configuration with optional path and fallback behavior.
///
/// - If a path is provided and the file exists, loads from that file.
/// - If a path is provided but the file doesn't exist, returns an error.
/// - If no path is provided, tries common locations, then falls back to defaults.
pub fn load_config_with_fallback(config_path: Option<&Path>) -> Result<AppConfig, ConfigError> {
    let mut builder = Config::builder();
    let mut config_file_found = false;

    if let Some(path) = config_path {
        if path.exists() {
            builder = builder.add_source(File::from(path));
            config_file_found = true;
        } else {
            return Err(ConfigError::Message(format!(
                "Config file not found: {}",
                path.display()
            )));
        }
    } else {
        let possible_paths = [
            "config.toml",
            "base_config.toml",
            "examples/base_config.toml",
        ];

        for path in &possible_paths {
            if Path::new(path).exists() {
                builder = builder.add_source(File::with_name(path));
                config_file_found = true;
                break;
            }
        }
    }

    if !config_file_found {
        builder = builder.add_source(Config::try_from(&AppConfig::default())?);
    }

    builder = builder.add_source(
        Environment::with_prefix("RUSTY_TIP")
            .separator("__")
            .try_parsing(true),
    );

    let config = builder.build()?;
    let app_config = config.try_deserialize::<AppConfig>()?;
    app_config.validate()?;
    Ok(app_config)
}

/// Load configuration with error handling for CLI use.
///
/// If a config path is provided and loading fails, this function will panic.
/// If no config path is provided, falls back to defaults.
pub fn load_config_or_default(config_path: Option<&Path>) -> AppConfig {
    match load_config_with_fallback(config_path) {
        Ok(config) => {
            log::info!("Configuration loaded successfully");
            config
        }
        Err(e) => {
            if config_path.is_some() {
                panic!(
                    "Failed to load configuration: {}\n\
                    Please fix the configuration file or remove the --config argument to use defaults.",
                    e
                );
            } else {
                log::warn!("No configuration file found, using defaults");
                AppConfig::default()
            }
        }
    }
}
