//! What the pickup does on the instrument in each [`State`].

use std::time::{Duration, Instant};

use nanonis_rs::Position;
use nanonis_rs::scan::ScanFrame;

use super::PickupConfig;
use super::events::{CloseUpEvent, DipEvent, EndEvent, ImageEvent, ScanEvent, StateEvent};
use super::machine::{PickupEnd, Seen, State, Step, next};
use super::sites::{CloseUp, MARK_M, Site, close_up_frame, on_sample, sites};
use crate::action::scan::ScanDirectionParam;
use crate::action::signals::StableRead;
use crate::analyzer::rows::{Band, RowFinder};
use crate::config::AppConfig;
use crate::event::Event;
use crate::fingerprint::{self, FingerprintEnd, Taken};
use crate::guarded::{GuardedController, ShiftJudge, unless_in_contact};
use crate::machine_state::{Command, Requirement, TipCondition, TowardSurface};
use crate::routine::{
    DipSpec, LandingGate, Outcome, RepositionSpec, Routine, Rt, RunSetup, SafeTipSetup,
    StableReadSpec,
};
use crate::signal_registry::{SignalIndex, SignalRegistry};
use crate::spm_controller::SpmController;
use crate::spm_error::SpmError;

/// The signals a pickup goes by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PickupSignals {
    pub z: SignalIndex,
    pub freq_shift: SignalIndex,
    /// The Z loop's input, which landings are judged on.
    pub current: SignalIndex,
}

impl PickupSignals {
    pub fn resolve(registry: &SignalRegistry) -> Result<Self, SpmError> {
        Ok(Self {
            z: registry.require("z")?,
            freq_shift: registry.require("freq shift")?,
            current: registry.require("current")?,
        })
    }
}

/// The bands of a scan, and what it takes to place them on the sample.
struct Found {
    bands: Vec<Band>,
    frame: ScanFrame,
    /// Columns and lines.
    pixels: (usize, usize),
}

/// The pickup routine, see [`crate::pickup`].
pub struct Pickup<'a> {
    config: PickupConfig,
    signals: PickupSignals,
    finder: &'a dyn RowFinder,
    read_spec: StableReadSpec,
    landing: LandingGate,
    safe_tip_threshold_a: f64,
    approach_timeout: Duration,
    /// Where the latest overview says to dip.
    sites: Vec<Site>,
    /// Every dip in this area.
    dips: Vec<Position>,
    /// Where a tip changed in a fingerprint, to take the next one elsewhere
    /// if there is room.
    changes: Vec<Position>,
    judge: ShiftJudge,
    end: Option<PickupEnd>,
    /// Fingerprints taken in this run, and how the latest ended.
    fingerprints: usize,
    fingerprint: Option<Taken>,
    /// Whether the next run moves on before its first scan.
    new_area_first: bool,
    /// The latest scan: its frame and its heights, rows from the top.
    scanned: Option<(ScanFrame, Vec<Vec<f32>>)>,
}

impl<'a> Pickup<'a> {
    /// `app` says how to approach and what a stable reading is, the same as
    /// for tip prep.
    pub fn new(
        app: &AppConfig,
        config: PickupConfig,
        signals: PickupSignals,
        finder: &'a dyn RowFinder,
    ) -> Result<Self, SpmError> {
        config.validate().map_err(SpmError::Workflow)?;
        Ok(Self {
            landing: LandingGate::from_config(app, signals.current, config.z_setpoint_a),
            read_spec: StableReadSpec::from_config(app),
            safe_tip_threshold_a: app.tip_prep.safe_tip_threshold,
            approach_timeout: Duration::from_millis(app.tip_prep.timing.approach_timeout_ms),
            sites: Vec::new(),
            dips: Vec::new(),
            changes: Vec::new(),
            judge: ShiftJudge::default(),
            end: None,
            fingerprints: 0,
            fingerprint: None,
            new_area_first: false,
            scanned: None,
            config,
            signals,
            finder,
        })
    }

    /// How the latest run ended, `None` if a budget, a stop or an error did
    /// it. The job that joins this to tip prep goes by it.
    pub fn end(&self) -> Option<PickupEnd> {
        self.end
    }

    /// How the latest fingerprint of the latest run ended, if one was taken.
    pub fn fingerprint(&self) -> Option<Taken> {
        self.fingerprint
    }

    /// Have the next run move to a new area before its first scan, for a tip
    /// that has dipped where it is already.
    pub fn start_in_a_new_area(&mut self, new: bool) {
        self.new_area_first = new;
    }

    /// Whether the controller's limits allow what the pickup is set to do, for
    /// a job to ask before it does anything else. The run asks as well.
    pub fn check_limits(&self, controller: &GuardedController) -> Result<(), SpmError> {
        let config = &self.config;
        controller.within_limits(Command::SetBias {
            volts: config.bias_v,
        })?;
        controller.within_limits(Command::SetZSetpoint {
            setpoint: config.z_setpoint_a,
        })?;
        if config.max_areas > 1 {
            let [x, y] = config.area_steps.map(i32::from);
            controller.within_limits(Command::CoarseMove { x, y, z: 0 })?;
        }
        controller.within_limits(Command::Dip {
            depth_m: config.max_depth_m,
            peak_bias_v: config.bias_v,
        })?;
        match &config.fingerprint {
            Some(fingerprint) => fingerprint::check_limits(fingerprint, controller),
            None => Ok(()),
        }
    }

    /// Check what the run is bound to need later, and land.
    fn prepare(&mut self, rt: &mut Rt) -> Result<(), SpmError> {
        self.check_limits(rt.controller())?;
        let needed_m = self.config.band_for_both_m();
        if needed_m > self.config.scan_size_m {
            log::warn!(
                "Dips and fingerprint need {:.1} nm of one band and a scan has {:.1} nm: \
                 without a second band the tip stays unverified",
                needed_m * 1e9,
                self.config.scan_size_m * 1e9,
            );
        }
        self.judge = ShiftJudge::read(rt.controller())?;
        rt.bias()?.set(self.config.bias_v)?;
        rt.z()?.set_setpoint(self.config.z_setpoint_a)?;
        // Not down among the marks of its own dips first.
        if self.new_area_first {
            return self.move_to_new_area(rt);
        }
        rt.z()?
            .calibrated_approach_within(self.approach_timeout, Some(self.landing.clone()))
    }

    /// From state to state until one ends it.
    fn go(&mut self, rt: &mut Rt) -> Result<Outcome, SpmError> {
        let limit = self.config.max_duration_secs.map(Duration::from_secs);
        let mut steps = rt.cycles(None, limit);
        let mut state = State::Overview { area: 0 };
        while steps.next().is_some() {
            rt.emit(Event::typed(&StateEvent { state }));
            let seen = self.perform(state, rt)?;
            log::info!("{state:?}: {seen:?}");
            match next(state, seen, &self.config) {
                Step::Go(to) => state = to,
                Step::End(end) => {
                    log::info!("Pickup over: {}", end.reason());
                    // Without a fingerprint, at least where one belongs. The
                    // tip has passed, with or without a place for it.
                    if end == PickupEnd::Passed
                        && self.config.fingerprint.is_none()
                        && let Err(e) = self.place_close_up(rt)
                    {
                        log::error!("No place for a close-up: {e}");
                    }
                    rt.emit(Event::typed(&EndEvent {
                        end,
                        needs_tip_prep: end.needs_tip_prep(),
                    }));
                    self.end = Some(end);
                    // A tip that passed without a fingerprint may carry an
                    // O atom or not, so nothing is claimed about it. With
                    // one, the fingerprint has said so.
                    match end {
                        PickupEnd::Contact | PickupEnd::OutOfRange | PickupEnd::Unstable => {
                            rt.controller().set_tip(TipCondition::Damaged);
                        }
                        PickupEnd::NotOxygen => rt.controller().set_tip(TipCondition::Sharp),
                        _ => {}
                    }
                    return Ok(if end.finished() {
                        Outcome::Completed
                    } else {
                        Outcome::NotReached(end.reason())
                    });
                }
            }
        }
        Ok(steps.outcome())
    }

    /// Scan a square of the configured size around where the frame is.
    fn set_scan(&self, rt: &mut Rt, frame: ScanFrame) -> Result<(), SpmError> {
        let size_m = self.config.scan_size_m as f32;
        rt.scan()?.set_frame(ScanFrame {
            width_m: size_m,
            height_m: size_m,
            ..frame
        })?;
        let mut buffer = rt
            .scan()?
            .ensure_channels(&[self.signals.z, self.signals.freq_shift])?;
        let pixels = i32::from(self.config.scan_pixels);
        if (buffer.pixels, buffer.lines) != (pixels, pixels) {
            (buffer.pixels, buffer.lines) = (pixels, pixels);
            rt.scan()?.set_buffer(&buffer)?;
        }
        Ok(())
    }

    /// Do what `state` is about, and say what came of it.
    fn perform(&mut self, state: State, rt: &mut Rt) -> Result<Seen, SpmError> {
        match state {
            State::Overview { area } => {
                if area > 0 {
                    self.move_to_new_area(rt)?;
                    self.dips.clear();
                }
                // Not a whole scan with a tip that landed in contact.
                let landed = self.read_shift(rt)?;
                if self.contact(rt, landed.value, landed.frozen) {
                    return Ok(Seen::Contact);
                }
                let hz = self.scan(rt, false)?;
                if self.contact(rt, hz, false) {
                    return Ok(Seen::Contact);
                }
                let found = self.find_bands()?;
                self.sites = sites(
                    &found.bands,
                    &found.frame,
                    found.pixels,
                    self.config.max_spots,
                    self.config.reach_m(),
                    self.config.keep_free_m(),
                );
                Ok(Seen::Sites(self.sites.len()))
            }
            State::Dip { site, dip, .. } => {
                let along_m = dip as f64 * self.config.step_along_m;
                self.dip(rt, self.sites[site].shifted(along_m), dip)
            }
            State::Check => {
                let hz = self.scan(rt, true)?;
                if self.contact(rt, hz, false) {
                    return Ok(Seen::Contact);
                }
                Ok(Seen::Mean { hz })
            }
            State::Fingerprint => {
                let Some(config) = self.config.fingerprint.clone() else {
                    return Err(SpmError::Workflow(
                        "a fingerprint without a config for it".into(),
                    ));
                };
                // On the check scan, which has the least drift since. A
                // search that fails leaves the tip as it is, like no place.
                let frame = self.place_close_up(rt).unwrap_or_else(|e| {
                    log::warn!("No close-up placed: {e}");
                    None
                });
                let Some(frame) = frame else {
                    return Ok(Seen::NoCloseUp);
                };
                let taken = fingerprint::take(rt, &config, self.signals, frame)?;
                self.fingerprints += 1;
                self.fingerprint = Some(taken);
                // Where a tip changed it may have left something, like a dip.
                if let (FingerprintEnd::TipChange, Some(line)) = (taken.end, taken.line) {
                    let lines = f64::from(frame.height_m) / config.pixel_m;
                    let down = 1.0 - (line as f64 + 0.5) / lines;
                    self.changes.push(on_sample(&frame, 0.5, down));
                }
                Ok(Seen::Fingerprint {
                    end: taken.end,
                    taken: self.fingerprints,
                    reached: taken.reached,
                })
            }
        }
    }

    /// The bands in the latest scan.
    fn find_bands(&self) -> Result<Found, SpmError> {
        let Some((frame, z)) = &self.scanned else {
            return Err(SpmError::Workflow("no scan to find bands in".into()));
        };
        let frame = *frame;
        let pixels = (z.first().map_or(0, Vec::len), z.len());
        let m_per_px = f64::from(frame.width_m) / pixels.0.max(1) as f64;
        Ok(Found {
            bands: self.finder.find(z, m_per_px)?,
            frame,
            pixels,
        })
    }

    /// Say where the close-up belongs, going by the check scan: it has the
    /// least drift since.
    fn place_close_up(&self, rt: &mut Rt) -> Result<Option<ScanFrame>, SpmError> {
        let found = self.find_bands()?;
        let want = CloseUp {
            height_m: self.config.close_up_height_m,
            margin_m: self.config.close_up_margin_m,
            clearance_m: MARK_M,
        };
        let place = |avoid: &[Position]| {
            close_up_frame(&found.bands, &found.frame, found.pixels, avoid, want)
        };
        // A dip leaves a mark for sure, a tip that changed only may have.
        let frame = place(&[&self.dips[..], &self.changes[..]].concat()).or_else(|| {
            (!self.changes.is_empty())
                .then(|| place(&self.dips))
                .flatten()
        });
        match frame {
            Some(frame) => rt.emit(Event::typed(&CloseUpEvent {
                x_m: frame.center.x,
                y_m: frame.center.y,
                width_m: frame.width_m.into(),
                height_m: frame.height_m.into(),
                angle_deg: frame.angle_deg.into(),
            })),
            None => log::warn!("No stretch of a band is free for a close-up"),
        }
        Ok(frame)
    }

    fn move_to_new_area(&self, rt: &mut Rt) -> Result<(), SpmError> {
        let [x_steps, y_steps] = self.config.area_steps;
        rt.motor()?.reposition(&RepositionSpec {
            x_steps,
            y_steps,
            // The reading before the scan settles.
            post_approach_settle_ms: 0,
            approach_timeout_ms: self.approach_timeout.as_millis() as u64,
            landing: Some(self.landing.clone()),
            ..Default::default()
        })
    }

    fn dip(&mut self, rt: &mut Rt, at: Position, dip: usize) -> Result<Seen, SpmError> {
        rt.tip()?.move_to(at)?;
        // Twice, since one reading alone can be off by as much as a dip
        // changes.
        let mut before_hz = [0.0; 2];
        for hz in &mut before_hz {
            let read = self.read_shift(rt)?;
            if self.contact(rt, read.value, read.frozen) {
                return Ok(Seen::Contact);
            }
            *hz = read.value;
        }

        let depth_m = self.config.depth_m(dip);
        let started = Instant::now();
        let dipped = rt.tip()?.dip(&DipSpec {
            depth_m,
            retract_m: self.config.retract_m,
            bias_v: self.config.bias_v,
            ramp_ms: self.config.ramp_ms,
        });
        if unless_in_contact(dipped)?.is_none() {
            return Ok(Seen::Contact);
        }
        self.dips.push(at);
        let trace = rt.controller().stream_since(started);

        let after = [self.read_shift(rt)?, self.read_shift(rt)?];
        let after_hz = after.map(|read| read.value);
        let hz = change(before_hz, after_hz);
        log::info!(
            "Dip to {:.0} pm: {before_hz:.3?} Hz -> {after_hz:.3?} Hz, a change of {hz:.3} Hz",
            depth_m * 1e12,
        );
        rt.emit(Event::typed(&DipEvent {
            x_m: at.x,
            y_m: at.y,
            depth_m,
            before_hz,
            after_hz,
            change_hz: hz,
            after_stable: after.iter().all(|read| read.stable),
            trace,
        }));
        let in_contact = after
            .iter()
            .any(|read| self.contact(rt, read.value, read.frozen));
        Ok(if in_contact {
            Seen::Contact
        } else {
            Seen::Change { hz }
        })
    }

    /// The frequency shift where the tip is, with the loop closed. An
    /// unstable one is used as it is: after a dip that may be what changed.
    fn read_shift(&self, rt: &mut Rt) -> Result<StableRead, SpmError> {
        rt.settle(self.config.settle_ms)?;
        rt.signals()?.clear_buffer();
        let read = rt
            .signals()?
            .read_stable(self.signals.freq_shift, &self.read_spec)?;
        if !read.stable {
            log::warn!("Frequency shift {:.3} Hz is not stable", read.value);
        }
        Ok(read)
    }

    fn contact(&self, rt: &mut Rt, hz: f64, frozen: bool) -> bool {
        self.judge.in_contact(rt.controller(), hz, frozen)
    }

    /// One scan with the loop closed, `check` if it is the one after a dip.
    /// Returns its mean frequency shift.
    fn scan(&mut self, rt: &mut Rt, check: bool) -> Result<f64, SpmError> {
        rt.scan()?.run_once(ScanDirectionParam::Down)?;
        let mean_hz = mean(&rt.scan()?.grab(self.signals.freq_shift, true)?);
        rt.emit(Event::typed(&ScanEvent {
            mean_freq_shift_hz: mean_hz,
        }));
        let frame = rt.scan()?.frame()?;
        let mut z_m = rt.scan()?.grab(self.signals.z, true)?;
        // Heights, whichever way Z counts: upside down, the Cu between two
        // bands would look like one.
        if rt.controller().toward() == TowardSurface::Increasing {
            z_m.iter_mut().flatten().for_each(|z| *z = -*z);
        }
        self.scanned = Some((frame, z_m.clone()));
        rt.emit(Event::typed(&ImageEvent {
            check,
            width_m: frame.width_m.into(),
            height_m: frame.height_m.into(),
            z_m,
        }));
        Ok(mean_hz)
    }
}

/// By how much the readings after a dip differ from those before for certain:
/// the gap between the two pairs, or 0 if they overlap.
fn change(before: [f64; 2], after: [f64; 2]) -> f64 {
    let low = |[a, b]: [f64; 2]| a.min(b);
    let high = |[a, b]: [f64; 2]| a.max(b);
    if low(after) > high(before) {
        low(after) - high(before)
    } else if high(after) < low(before) {
        high(after) - low(before)
    } else {
        0.0
    }
}

/// Mean of what was scanned, NaN if nothing was.
fn mean(image: &[Vec<f32>]) -> f64 {
    let scanned = image.iter().flatten().filter(|v| v.is_finite());
    let count = scanned.clone().count();
    scanned.map(|v| f64::from(*v)).sum::<f64>() / count as f64
}

impl Routine for Pickup<'_> {
    fn name(&self) -> &str {
        "pickup"
    }

    fn requires(&self) -> Vec<Requirement> {
        vec![
            Requirement::PllOn,
            Requirement::NoContact,
            Requirement::ScanIdle,
            Requirement::TipSharp,
        ]
    }

    fn run_setup(&self) -> RunSetup {
        RunSetup {
            // Off, since a dip is a current spike by design.
            safe_tip: Some(SafeTipSetup {
                threshold_a: self.safe_tip_threshold_a,
                disable: true,
            }),
            ..RunSetup::default()
        }
    }

    fn run(&mut self, rt: &mut Rt) -> Result<Outcome, SpmError> {
        self.end = None;
        self.fingerprints = 0;
        self.fingerprint = None;
        self.dips.clear();
        self.changes.clear();
        self.prepare(rt)?;
        // The operator's, put back afterwards: tip prep scans with them too.
        let frame = rt.scan()?.frame()?;
        let buffer = rt.scan()?.buffer()?;
        let speed = match self.config.scan_speed_m_s {
            Some(m_s) => Some(rt.scan()?.set_linear_speed(m_s)?),
            None => None,
        };
        rt.guarded(
            |rt| {
                self.set_scan(rt, frame)?;
                self.go(rt)
            },
            |rt| {
                if let Some(speed) = speed {
                    rt.scan()?.speed_set(speed)?;
                }
                rt.scan()?.set_frame(frame)?;
                rt.scan()?.set_buffer(&buffer)
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::change;

    #[test]
    fn only_the_gap_between_the_readings_counts() {
        for (before, after, expected) in [
            ([-1.0, -1.5], [-3.0, -2.0], -0.5),
            ([-2.0, -3.0], [-1.0, -1.5], 0.5),
            ([-1.0, -2.0], [-1.5, -4.0], 0.0),
            ([-1.0, -2.0], [-1.5, -1.5], 0.0),
        ] {
            assert_eq!(change(before, after), expected, "{before:?} {after:?}");
        }
    }
}
