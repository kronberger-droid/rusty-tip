//! What a fingerprint does on the instrument.

use std::cell::Cell;
use std::time::Duration;

use nanonis_rs::scan::{ScanFrame, ScanPropsBuilder};

use super::{
    EndEvent, FingerprintConfig, FingerprintEnd, LineEvent, STOP_PERIODS, WARM_UP_PERIODS,
};
use crate::action::scan::ScanDirectionParam;
use crate::action::signals::is_frozen;
use crate::analyzer::fingerprint::{Stop, StopCheck};
use crate::config::AppConfig;
use crate::event::Event;
use crate::guarded::{self, GuardedController, ShiftJudge};
use crate::line_reader::{LineReader, ScanLine};
use crate::machine_state::{Command, Requirement, TipCondition};
use crate::pickup::{PickupSignals, on_sample};
use crate::routine::{LandingGate, Outcome, Routine, Rt, RunSetup, SafeTipSetup};
use crate::signal_registry::{Signal, SignalIndex};
use crate::spm_error::SpmError;

/// How long to wait for a line before looking for a stop request.
const LINE_WAIT: Duration = Duration::from_secs(1);

/// How a fingerprint ended, and where.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Taken {
    pub end: FingerprintEnd,
    /// The last line judged, in the order scanned.
    pub line: Option<usize>,
    /// How far past the height the loop held the tip was then.
    pub depth_m: f64,
    /// Whether the whole approach was made and the tip watched there for
    /// as long as a stop takes. Without that, no stop says nothing.
    pub reached: bool,
}

/// Whether the controller's limits allow what a fingerprint is set to do.
pub(crate) fn check_limits(
    config: &FingerprintConfig,
    controller: &GuardedController,
) -> Result<(), SpmError> {
    // The bias of the scan is asked for when it is set, with the loop off:
    // asked now, a loop on current would refuse one near zero.
    controller.within_limits(Command::Dip {
        depth_m: config.max_approach_m,
        peak_bias_v: config.scan_bias_v.unwrap_or(config.bias_v),
    })
}

/// Take a fingerprint in `frame`, with the tip landed and the loop on. See
/// the [module docs](super).
pub fn take(
    rt: &mut Rt,
    config: &FingerprintConfig,
    signals: PickupSignals,
    frame: ScanFrame,
) -> Result<Taken, SpmError> {
    config.validate().map_err(SpmError::Workflow)?;
    check_limits(config, rt.controller())?;
    let size = |m: f32| (f64::from(m) / config.pixel_m).round() as i32;
    let (pixels, lines) = (size(frame.width_m), size(frame.height_m));
    let needed = config.frame_height_m();
    if f64::from(frame.height_m) < needed - config.pixel_m {
        return Err(SpmError::Workflow(format!(
            "a fingerprint to {:.0} pm in steps of {:.0} pm needs a frame {:.1} nm long, \
             and this one has {:.1} nm",
            config.max_approach_m * 1e12,
            config.step_m * 1e12,
            needed * 1e9,
            f64::from(frame.height_m) * 1e9,
        )));
    }
    let (shift, z) = (named(signals.freq_shift)?, named(signals.z)?);
    let judge = ShiftJudge::read(rt.controller())?;

    // The operator's, put back afterwards.
    let before = Before {
        frame: rt.scan()?.frame()?,
        buffer: rt.scan()?.buffer()?,
        props: rt.scan()?.props_get()?.to_builder(),
        speed: rt.scan()?.speed_get()?,
        bias_v: rt.bias()?.get()?,
    };
    // The height the loop held, once it is let go.
    let held_m = Cell::new(None);

    let taken = rt.guarded(
        |rt| {
            rt.scan()?.set_frame(frame)?;
            let mut buffer = rt
                .scan()?
                .ensure_channels(&[signals.z, signals.freq_shift])?;
            if (buffer.pixels, buffer.lines) != (pixels, lines) {
                (buffer.pixels, buffer.lines) = (pixels, lines);
                rt.scan()?.set_buffer(&buffer)?;
            }
            rt.scan()?.props_set(
                ScanPropsBuilder::new()
                    .continuous_scan(false)
                    .bouncy_scan(false),
            )?;
            if let Some(m_s) = config.scan_speed_m_s {
                rt.scan()?.set_linear_speed(m_s)?;
            }

            // Bare Cu, in the corner a scan going up starts in.
            rt.tip()?.move_to(on_sample(&frame, 0.0, 1.0))?;
            rt.settle(config.settle_ms)?;
            let landed = guarded::read(rt.controller(), signals.freq_shift)?;
            let landed_hz = mean(landed.iter().copied());
            if judge.in_contact(rt.controller(), landed_hz, is_frozen(&landed)) {
                return Ok(Taken {
                    end: FingerprintEnd::Contact,
                    line: None,
                    depth_m: 0.0,
                    reached: false,
                });
            }
            // Read first: once the loop is let go, the way back has to be
            // known whatever fails.
            let held = rt.z()?.position()?;
            rt.z()?.feedback(false)?;
            held_m.set(Some(held));
            if let Some(volts) = config.scan_bias_v {
                rt.bias()?.set(volts)?;
            }
            scan(rt, config, judge, &[shift, z], held)
        },
        |rt| {
            // Away from the surface first, whatever else fails.
            let mut first = Ok(());
            let mut keep = |result: Result<(), SpmError>| {
                if let Err(e) = result {
                    log::error!("Putting things back after a fingerprint: {e}");
                    if first.is_ok() {
                        first = Err(e);
                    }
                }
            };
            if let Some(held) = held_m.get() {
                keep(rt.z().and_then(|mut z| z.move_to(held)));
            }
            keep(rt.scan().and_then(|mut scan| match scan.status()? {
                true => scan.stop(),
                false => Ok(()),
            }));
            if held_m.get().is_some() {
                // A loop on current needs its bias back before it closes.
                keep(rt.bias().and_then(|mut bias| bias.set(before.bias_v)));
                keep(rt.z().and_then(|mut z| z.feedback(true)));
            }
            keep(rt.scan().and_then(|mut scan| scan.props_set(before.props)));
            keep(rt.scan().and_then(|mut scan| scan.speed_set(before.speed)));
            keep(rt.scan().and_then(|mut scan| scan.set_frame(before.frame)));
            keep(
                rt.scan()
                    .and_then(|mut scan| scan.set_buffer(&before.buffer)),
            );
            first
        },
    )?;

    log::info!(
        "Fingerprint over at {:.0} pm: {}",
        taken.depth_m * 1e12,
        taken.end.reason()
    );
    rt.emit(Event::typed(&EndEvent {
        end: taken.end,
        line: taken.line,
        depth_m: taken.depth_m,
    }));
    match taken.end {
        FingerprintEnd::Repulsion => rt.controller().set_tip(TipCondition::Oxygen),
        FingerprintEnd::Contact => rt.controller().set_tip(TipCondition::Damaged),
        _ => {}
    }
    Ok(taken)
}

/// The scan settings and the bias as they were.
struct Before {
    frame: ScanFrame,
    buffer: crate::spm_controller::ScanBuffer,
    props: ScanPropsBuilder,
    speed: nanonis_rs::scan::ScanConfig,
    bias_v: f64,
}

fn named(index: SignalIndex) -> Result<Signal, SpmError> {
    let short = u8::try_from(index.0)
        .map_err(|_| SpmError::Workflow(format!("signal {index} cannot be scanned")))?;
    Ok(Signal::index_only(&format!("signal {index}"), short))
}

/// Scan with the loop off from `held_m`, a step nearer after every period
/// the band was in sight for, until something ends it.
fn scan(
    rt: &mut Rt,
    config: &FingerprintConfig,
    judge: ShiftJudge,
    channels: &[Signal; 2],
    held_m: f64,
) -> Result<Taken, SpmError> {
    let mut reader = LineReader::new(rt.controller(), channels)?;
    let (pixel_m, line_m, of) = {
        let context = reader.context();
        (context.pixel_m, context.line_spacing_m, context.lines)
    };
    let mut check = StopCheck::new(config.stop, pixel_m, line_m)?;
    let period = check.period();
    // How much Z rises for a step toward the surface.
    let nearer = rt.controller().toward().nearer_by(1.0);

    rt.scan()?.start(ScanDirectionParam::Up)?;
    rt.scan()?.wait_until_started()?;

    let mut taken = Taken {
        end: FingerprintEnd::NoStop,
        line: None,
        depth_m: 0.0,
        reached: false,
    };
    // Lines scanned, and how many of them before the last step was made.
    let (mut seen, mut at_limit) = (0, None);
    let mut stepped_at = 0;
    let mut blind = 0;
    // How alike the oxygen and the copper lines were, line by line.
    let mut alike: Vec<f64> = Vec::new();
    let mut trace: Option<ScanLine> = None;
    loop {
        rt.check_shutdown()?;
        let Some(lines) = reader.next_lines(rt.controller(), LINE_WAIT)? else {
            // Lines that were growing apart are no metal tip's.
            let last = alike.len().saturating_sub(period);
            if alike[last..].iter().any(|c| *c < config.metal_correlation) {
                taken.end = FingerprintEnd::Turning;
            }
            taken.reached = at_limit.is_some_and(|at: usize| seen - at >= STOP_PERIODS * period);
            return Ok(taken);
        };
        for line in lines {
            if line.forward {
                trace = Some(line);
                continue;
            }
            let Some(there) = trace.take().filter(|there| there.index == line.index) else {
                return Err(SpmError::Workflow(format!(
                    "line {} of the fingerprint came without its trace",
                    line.index
                )));
            };
            taken.line = Some(line.index);
            let both = there.channels[0].iter().zip(&line.channels[0]);
            let shift_hz: Vec<f64> = both.map(|(f, b)| f64::from(f + b) / 2.0).collect();
            let z_m = mean(line.channels[1].iter().copied().map(f64::from));

            // The pixel farthest from zero, in either direction.
            let extreme_hz = (there.channels[0].iter())
                .chain(&line.channels[0])
                .copied()
                .map(f64::from)
                .fold(
                    0.0,
                    |far: f64, hz| if hz.abs() > far.abs() { hz } else { far },
                );
            // A PLL out of lock need not sit at its limit. Either direction
            // tells, since it may have lost it on the way back.
            let frozen = [&there, &line].into_iter().any(|way| {
                let pixels: Vec<f64> = way.channels[0].iter().copied().map(f64::from).collect();
                is_frozen(&pixels)
            });
            if judge.in_contact(rt.controller(), extreme_hz, frozen) {
                taken.end = FingerprintEnd::Contact;
                return Ok(taken);
            }
            // A tenth of the line at either end is bare Cu for certain.
            let edge = (shift_hz.len() / 10).max(1);
            let ends = shift_hz[..edge]
                .iter()
                .chain(&shift_hz[shift_hz.len() - edge..]);
            let bare_shift_hz = mean(ends.copied());

            let pixels: Vec<f32> = shift_hz.iter().map(|hz| *hz as f32).collect();
            let stop = check.push(shift_hz, z_m)?;
            let contrast = check.contrast();
            let in_sight = contrast.is_some() && check.sees_band();
            alike.extend(contrast.map(|c| c.correlation));
            rt.emit(Event::typed(&LineEvent {
                line: line.index,
                of,
                depth_m: taken.depth_m,
                bare_shift_hz,
                correlation: contrast.map(|c| c.correlation),
                shift_hz: pixels,
            }));
            match stop {
                Some(Stop::Repulsion { .. }) => taken.end = FingerprintEnd::Repulsion,
                Some(Stop::TipChange { .. }) => taken.end = FingerprintEnd::TipChange,
                None if config
                    .min_bare_shift_hz
                    .is_some_and(|min| bare_shift_hz < min) =>
                {
                    taken.end = FingerprintEnd::ShiftLimit;
                }
                None => {}
            }
            if taken.end != FingerprintEnd::NoStop {
                return Ok(taken);
            }

            let scanned = line.index + 1;
            seen = scanned;
            if scanned < WARM_UP_PERIODS * period {
                continue;
            }
            blind = if in_sight { 0 } else { blind + 1 };
            if blind >= config.blind_periods * period {
                taken.end = FingerprintEnd::NoBand;
                return Ok(taken);
            }
            // Never nearer without the band in sight, and slowly once the
            // oxygen has begun to tell.
            let telling = contrast.is_some_and(|c| c.grows_apart(config.metal_correlation));
            let rest = if telling { config.rest_periods } else { 1 };
            let rested = scanned.is_multiple_of(period) && scanned - stepped_at >= rest * period;
            if rested && in_sight && taken.depth_m < config.max_approach_m {
                taken.depth_m = (taken.depth_m + config.step_m).min(config.max_approach_m);
                rt.z()?.move_to(held_m + nearer * taken.depth_m)?;
                stepped_at = scanned;
                if taken.depth_m >= config.max_approach_m {
                    at_limit = Some(scanned);
                }
            }
        }
    }
}

/// NaN of nothing.
fn mean(values: impl Iterator<Item = f64>) -> f64 {
    let (sum, count) = values.fold((0.0, 0), |(sum, count), v| (sum + v, count + 1));
    sum / f64::from(count)
}

/// The routine around [`take`]: lands, and takes a fingerprint in the frame
/// it was given. See the [module docs](super).
pub struct Fingerprint {
    config: FingerprintConfig,
    signals: PickupSignals,
    frame: ScanFrame,
    landing: LandingGate,
    safe_tip_threshold_a: f64,
    approach_timeout: Duration,
    taken: Option<Taken>,
}

impl Fingerprint {
    /// `app` says how to approach, the same as for tip prep.
    pub fn new(
        app: &AppConfig,
        config: FingerprintConfig,
        signals: PickupSignals,
        frame: ScanFrame,
    ) -> Result<Self, SpmError> {
        config.validate().map_err(SpmError::Workflow)?;
        Ok(Self {
            landing: LandingGate::from_config(app, signals.current, config.z_setpoint_a),
            safe_tip_threshold_a: app.tip_prep.safe_tip_threshold,
            approach_timeout: Duration::from_millis(app.tip_prep.timing.approach_timeout_ms),
            taken: None,
            config,
            signals,
            frame,
        })
    }

    /// How the latest run ended, `None` if a stop, a budget or an error did
    /// it.
    pub fn taken(&self) -> Option<Taken> {
        self.taken
    }
}

impl Routine for Fingerprint {
    fn name(&self) -> &str {
        "fingerprint"
    }

    fn requires(&self) -> Vec<Requirement> {
        vec![
            Requirement::PllOn,
            Requirement::NoContact,
            Requirement::ScanIdle,
        ]
    }

    fn run_setup(&self) -> RunSetup {
        RunSetup {
            // Off, since the current rises as the tip comes nearer.
            safe_tip: Some(SafeTipSetup {
                threshold_a: self.safe_tip_threshold_a,
                disable: true,
            }),
            ..RunSetup::default()
        }
    }

    fn run(&mut self, rt: &mut Rt) -> Result<Outcome, SpmError> {
        self.taken = None;
        check_limits(&self.config, rt.controller())?;
        rt.bias()?.set(self.config.bias_v)?;
        rt.z()?.set_setpoint(self.config.z_setpoint_a)?;
        rt.z()?
            .calibrated_approach_within(self.approach_timeout, Some(self.landing.clone()))?;
        let taken = take(rt, &self.config, self.signals, self.frame)?;
        self.taken = Some(taken);
        Ok(match taken.end {
            FingerprintEnd::Repulsion => Outcome::Completed,
            other => Outcome::NotReached(other.reason()),
        })
    }
}
