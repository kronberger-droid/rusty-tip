use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::action::{Action, ActionContext, ActionOutput};
use crate::event::Event;
use crate::signal_registry::SignalIndex;
use crate::spm_controller::{Capability, SpmController};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadSignal {
    pub index: SignalIndex,
    #[serde(default = "super::default_true")]
    pub wait_for_newest: bool,
}

impl Default for ReadSignal {
    fn default() -> Self {
        Self {
            index: SignalIndex(0),
            wait_for_newest: true,
        }
    }
}

impl Action for ReadSignal {
    fn name(&self) -> &str {
        "read_signal"
    }
    fn description(&self) -> &str {
        "Read a single signal value by index"
    }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::Signals]
    }
    fn execute(&self, ctx: &mut ActionContext) -> super::Result<ActionOutput> {
        let val = ctx
            .controller
            .read_signal(self.index, self.wait_for_newest)?;
        Ok(ActionOutput::Value(val))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadSignals {
    pub indices: Vec<SignalIndex>,
    #[serde(default = "super::default_true")]
    pub wait_for_newest: bool,
}

impl Default for ReadSignals {
    fn default() -> Self {
        Self {
            indices: vec![],
            wait_for_newest: true,
        }
    }
}

impl Action for ReadSignals {
    fn name(&self) -> &str {
        "read_signals"
    }
    fn description(&self) -> &str {
        "Read multiple signal values by index"
    }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::Signals]
    }

    fn execute(&self, ctx: &mut ActionContext) -> super::Result<ActionOutput> {
        let vals = ctx
            .controller
            .read_signals(&self.indices, self.wait_for_newest)?;
        if vals.len() != self.indices.len() {
            return Err(crate::spm_error::SpmError::Protocol(format!(
                "read_signals: requested {} indices but got {} values",
                self.indices.len(),
                vals.len(),
            )));
        }
        let labeled: Vec<(String, f64)> = self
            .indices
            .iter()
            .zip(vals)
            .map(|(idx, val)| (format!("signal_{}", idx), val))
            .collect();
        Ok(ActionOutput::Values(labeled))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReadSignalNames;

impl Action for ReadSignalNames {
    fn name(&self) -> &str {
        "read_signal_names"
    }
    fn description(&self) -> &str {
        "Read all available signal names from the controller"
    }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::Signals]
    }

    fn execute(&self, ctx: &mut ActionContext) -> super::Result<ActionOutput> {
        let names = ctx.controller.signal_names()?;
        let json = serde_json::to_value(names).map_err(|e| {
            crate::spm_error::SpmError::Protocol(format!("Failed to serialize signal names: {}", e))
        })?;
        Ok(ActionOutput::Data(json))
    }
}

/// What a [`ReadStableSignal`] read: the mean of a batch, the statistics it
/// was judged by, and whether it passed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StableRead {
    pub value: f64,
    pub std_dev: f64,
    /// Drift across the batch, Hz/s.
    pub drift_hz_s: f64,
    pub samples: usize,
    /// Batches taken, the one reported included.
    pub attempts: usize,
    /// Whether the batch was mostly one exact value: a PLL at its rail or
    /// out of lock, not a reading. "Mostly" is half the samples or more; real
    /// batches top out at 12 %.
    pub frozen: bool,
    /// Whether the batch passed the noise and drift gates. A read that
    /// failed them on every attempt reports its last batch with this false:
    /// its value is not a measurement, and the caller has to decide what to
    /// do instead of using it.
    pub stable: bool,
}

/// Read a stable signal by collecting samples and checking statistical stability.
///
/// Collects `num_samples` from the data stream, then checks that both the
/// standard deviation (Hz) and the drift rate (Hz/s) are within bounds.
/// Retries with exponential backoff (100ms, 200ms, 400ms, ...) if the
/// signal is not stable. Returns a [`StableRead`]: the stable batch, or the
/// last one, marked unstable, when no attempt passed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadStableSignal {
    pub index: SignalIndex,
    #[serde(default = "default_num_samples")]
    pub num_samples: usize,
    /// Noise gate: maximum standard deviation of the batch, in Hz.
    #[serde(default = "default_max_std_dev")]
    pub max_std_dev: f64,
    /// Drift gate: maximum regression slope, in Hz/s.
    #[serde(default = "default_max_slope")]
    pub max_slope: f64,
    #[serde(default = "default_max_retries")]
    pub max_retries: usize,
    /// Rate the samples arrive at, used to turn the per-sample regression
    /// slope into Hz/s. Without it the effective drift tolerance would scale
    /// with `num_samples`, so a tip could pass or fail on batch size alone.
    /// Only the fallback: the rate the controller measured on its stream
    /// wins whenever it has one, and a signal off the stream is judged at the
    /// rate it was polled at, with this as the upper bound.
    #[serde(default = "default_sample_rate_hz")]
    pub sample_rate_hz: f64,
    /// Length of a batch in time, ms, overriding `num_samples`: the samples
    /// follow from the stream rate. A batch fixed in samples lasts 0.1 s at
    /// 1 kHz and 5 s at 20 Hz, and the slope fitted to it scatters with its
    /// length to the power 1.5, so the same drift gate rejects noise on a
    /// short batch and passes real drift on a long one.
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

/// The fewest samples a batch set in time is cut to, so a slow stream still
/// gives the gates something to judge.
const MIN_BATCH_SAMPLES: usize = 10;

/// The most samples a batch set in time asks for when the signal is not on
/// the stream and every sample is a polled round trip: the fixed batch the
/// read used before it was set in time.
pub(crate) const MAX_POLLED_SAMPLES: usize = 100;

fn default_num_samples() -> usize {
    100
}

fn default_max_std_dev() -> f64 {
    1.5
}

fn default_max_slope() -> f64 {
    0.5
}

fn default_max_retries() -> usize {
    3
}

fn default_sample_rate_hz() -> f64 {
    2000.0
}

impl Default for ReadStableSignal {
    fn default() -> Self {
        Self {
            index: SignalIndex(0),
            num_samples: default_num_samples(),
            max_std_dev: default_max_std_dev(),
            max_slope: default_max_slope(),
            max_retries: default_max_retries(),
            sample_rate_hz: default_sample_rate_hz(),
            duration_ms: None,
        }
    }
}

impl Action for ReadStableSignal {
    fn name(&self) -> &str {
        "read_stable_signal"
    }
    fn description(&self) -> &str {
        "Read a stable signal value with std_dev + slope checking and retries"
    }
    fn requires(&self) -> Vec<Capability> {
        vec![Capability::Signals]
    }

    fn execute(&self, ctx: &mut ActionContext) -> super::Result<ActionOutput> {
        let sample_rate_hz = ctx
            .controller
            .stream_rate_hz()
            .filter(|&hz| hz > 0.0)
            .unwrap_or(self.sample_rate_hz);
        // A signal off the stream is polled, one round trip a sample, and a
        // batch set in time at the configured rate would take seconds.
        let streamed = ctx.controller.streams_signal(self.index);
        let num_samples = match self.duration_ms {
            Some(ms) => {
                let n =
                    ((ms as f64 / 1000.0 * sample_rate_hz).round() as usize).max(MIN_BATCH_SAMPLES);
                if streamed {
                    n
                } else {
                    n.min(MAX_POLLED_SAMPLES)
                }
            }
            None => self.num_samples,
        };
        for attempt in 0..=self.max_retries {
            let (samples, sample_rate_hz) =
                read_batch(ctx.controller, self.index, num_samples, self.sample_rate_hz)?;

            // Treat severely incomplete data as instability — thresholds were
            // tuned for the configured sample count, so computing on too few
            // samples would produce unreliable statistics.
            if samples.len() < num_samples / 2 {
                log::warn!(
                    "ReadStableSignal: only got {}/{} samples, treating as unstable (attempt {})",
                    samples.len(),
                    num_samples,
                    attempt
                );
                if attempt < self.max_retries {
                    let backoff_ms = 100u64 * (1 << attempt);
                    ctx.settle(backoff_ms)?;
                    continue;
                }
                // Fall through to compute on partial data as last resort
            }

            let (mean, std_dev, slope_per_sample) = compute_stability_metrics(&samples);
            // Compare drift in Hz/s, not Hz/sample, so the gate does not move
            // when `num_samples` or the stream's oversampling changes.
            let drift = slope_per_sample * sample_rate_hz;

            let noise_ok = std_dev <= self.max_std_dev;
            let drift_ok = drift.abs() <= self.max_slope;
            let frozen = is_frozen(&samples);

            if noise_ok && drift_ok && !frozen {
                log::debug!(
                    "ReadStableSignal: index={}, samples={}, mean={:.6}, std_dev={:.4} Hz, drift={:.4} Hz/s (stable, attempt {})",
                    self.index,
                    samples.len(),
                    mean,
                    std_dev,
                    drift,
                    attempt
                );
                emit_measurement(
                    ctx,
                    Measurement::StableRead,
                    self.index,
                    samples.len(),
                    mean,
                    std_dev,
                    drift,
                    slope_per_sample,
                    true,
                );
                return ActionOutput::data(
                    self.name(),
                    &StableRead {
                        value: mean,
                        std_dev,
                        drift_hz_s: drift,
                        samples: samples.len(),
                        attempts: attempt + 1,
                        frozen: false,
                        stable: true,
                    },
                );
            }

            if attempt < self.max_retries {
                let backoff_ms = 100u64 * (1 << attempt);
                log::debug!(
                    "ReadStableSignal: not stable (std_dev={:.4}/{:.4} Hz, drift={:.4}/{:.4} Hz/s, frozen={}, n={}), retry {} in {}ms",
                    std_dev,
                    self.max_std_dev,
                    drift.abs(),
                    self.max_slope,
                    frozen,
                    samples.len(),
                    attempt + 1,
                    backoff_ms
                );
                ctx.settle(backoff_ms)?;
            } else {
                log::warn!(
                    "ReadStableSignal: signal not stable after {} retries (std_dev={:.4}/{:.4} Hz, drift={:.4}/{:.4} Hz/s, frozen={}, n={}), last mean={:.6}",
                    self.max_retries,
                    std_dev,
                    self.max_std_dev,
                    drift.abs(),
                    self.max_slope,
                    frozen,
                    samples.len(),
                    mean
                );
                emit_measurement(
                    ctx,
                    Measurement::StableRead,
                    self.index,
                    samples.len(),
                    mean,
                    std_dev,
                    drift,
                    slope_per_sample,
                    false,
                );
                return ActionOutput::data(
                    self.name(),
                    &StableRead {
                        value: mean,
                        std_dev,
                        drift_hz_s: drift,
                        samples: samples.len(),
                        attempts: attempt + 1,
                        frozen,
                        stable: false,
                    },
                );
            }
        }

        unreachable!()
    }
}

/// What a batch of stream samples was read for: the label of the
/// `data_collected` event it goes out as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Measurement {
    /// A reading, from `read_stable_signal`.
    StableRead,
    /// One of a landing gate's batches, waiting for the loop to settle.
    Landing,
}

impl Measurement {
    pub const fn label(self) -> &'static str {
        match self {
            Measurement::StableRead => "stable_read",
            Measurement::Landing => "landing",
        }
    }
}

/// Publish the outcome of a [`ReadStableSignal`] as one measurement: the value
/// plus the batch statistics it was derived from.
///
/// One event per read, deliberately — a stable read *is* a single measurement of
/// the signal, and the raw sample batch is an implementation detail of how it was
/// averaged. Carrying `std_dev` and `n` keeps the uncertainty available (for an
/// error bar, say) without putting every sample in the log.
///
/// `ActionCompleted` also carries the mean, but only as a bare value; this event
/// is self-describing and stable to parse.
///
/// `kind` sets the label, so a reader counting measurements does not count
/// a landing gate's waits.
#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_measurement(
    ctx: &ActionContext,
    kind: Measurement,
    index: SignalIndex,
    n: usize,
    mean: f64,
    std_dev: f64,
    drift: f64,
    slope_per_sample: f64,
    stable: bool,
) {
    ctx.events.emit(Event::data_collected(
        kind.label(),
        serde_json::json!({
            "index": index,
            "value": mean,
            "std_dev": std_dev,
            "slope": drift,
            "slope_per_sample": slope_per_sample,
            "n": n,
            "stable": stable,
        }),
    ));
}

/// Share of a batch one exact value may take before the batch is a pinned
/// signal rather than a reading. In real frequency-shift batches the most
/// common value is at most 12 % of 100 samples, usually 1 %; a railed PLL
/// streams one value throughout.
const FROZEN_SHARE: f64 = 0.5;

/// Whether a batch is mostly one exact value.
///
/// A PLL at the end of its range or out of lock streams its rail, the same
/// number sample after sample. That batch has no scatter and no slope, so
/// the noise and drift gates both take it for a perfectly steady reading.
/// Real signals always scatter, so a batch that does not is refused,
/// wherever the rail happens to sit.
pub(crate) fn is_frozen(data: &[f64]) -> bool {
    if data.len() < 2 {
        return false;
    }
    let mut bits: Vec<u64> = data.iter().map(|v| v.to_bits()).collect();
    bits.sort_unstable();
    let longest = bits
        .chunk_by(|a, b| a == b)
        .map(<[u64]>::len)
        .max()
        .unwrap_or(0);
    longest as f64 >= FROZEN_SHARE * data.len() as f64
}

/// Read a batch of samples with the rate they arrived at, which turns a slope
/// per sample into one per second.
///
/// A streamed signal arrives at the stream's rate. One off the stream is
/// polled, at whatever a round trip allows, so its rate is timed here: the
/// stream's would overstate the drift by the ratio of the two.
/// `configured_hz` stands in for a stream that has not measured its rate, and
/// caps the timed one, since a mock answers a poll in no time at all.
pub(crate) fn read_batch(
    controller: &mut dyn SpmController,
    index: SignalIndex,
    num_samples: usize,
    configured_hz: f64,
) -> super::Result<(Vec<f64>, f64)> {
    let streamed = controller.streams_signal(index);
    let start = Instant::now();
    let samples = controller.read_signal_samples(index, num_samples)?;
    let rate_hz = if streamed {
        controller
            .stream_rate_hz()
            .filter(|&hz| hz > 0.0)
            .unwrap_or(configured_hz)
    } else {
        (samples.len() as f64 / start.elapsed().as_secs_f64()).min(configured_hz)
    };
    Ok((samples, rate_hz))
}

/// Compute mean, standard deviation, and linear regression slope from sample data.
///
/// The slope is per sample, since this works on a bare slice with no notion of
/// how fast the samples arrived. Callers holding a sample rate should scale it
/// to Hz/s before comparing against a threshold.
pub(crate) fn compute_stability_metrics(data: &[f64]) -> (f64, f64, f64) {
    if data.is_empty() {
        return (f64::NAN, 0.0, 0.0);
    }

    let n = data.len() as f64;
    let mean = data.iter().sum::<f64>() / n;

    if data.len() < 2 {
        return (mean, 0.0, 0.0);
    }

    // Standard deviation (sample, N-1)
    let variance = data
        .iter()
        .map(|&v| {
            let d = v - mean;
            d * d
        })
        .sum::<f64>()
        / (n - 1.0);
    let std_dev = variance.sqrt();

    // Linear regression slope
    let x_mean = (n - 1.0) / 2.0;
    let mut numerator = 0.0;
    let mut denominator = 0.0;
    for (i, &v) in data.iter().enumerate() {
        let x_diff = i as f64 - x_mean;
        let y_diff = v - mean;
        numerator += x_diff * y_diff;
        denominator += x_diff * x_diff;
    }
    let slope = if denominator > 0.0 {
        numerator / denominator
    } else {
        0.0
    };

    (mean, std_dev, slope)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The slope is per sample, and a caller's sample rate is what turns it
    /// into the Hz/s that thresholds are expressed in. Pinned because getting
    /// this backwards makes the drift gate scale with the batch size: the same
    /// tip then passes or fails on `num_samples` alone.
    #[test]
    fn slope_is_per_sample_and_scales_to_hz_per_second() {
        // 0.01 Hz per sample, dead straight.
        let ramp: Vec<f64> = (0..100).map(|i| i as f64 * 0.01).collect();

        let (_, std_dev, slope_per_sample) = compute_stability_metrics(&ramp);
        assert!((slope_per_sample - 0.01).abs() < 1e-9);

        // At 2 kHz that ramp is 20 Hz/s, far past a 0.5 Hz/s gate...
        assert!((slope_per_sample * 2000.0 - 20.0).abs() < 1e-6);
        // ...though the batch is not *noisy*, which is the other, separate gate.
        assert!(std_dev > 0.0);
    }

    #[test]
    fn a_flat_batch_has_no_drift_at_any_sample_rate() {
        let flat = vec![-1.5_f64; 64];
        let (mean, std_dev, slope_per_sample) = compute_stability_metrics(&flat);

        assert!((mean - -1.5).abs() < 1e-12);
        assert_eq!(std_dev, 0.0);
        assert_eq!(slope_per_sample, 0.0);
    }
}
