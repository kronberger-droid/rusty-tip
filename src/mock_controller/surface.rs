//! What the mock shows when it scans: Cu(110) with bands of CuOx added rows,
//! seen by a tip that is clean metal, carries an O atom, or is damaged.
//!
//! Everything is drawn one line at a time, when the line is finished, by the
//! tip there is at that moment. A frame is the lines drawn so far, so what is
//! read during a scan and the finished frame cannot disagree, and a tip may
//! change in the middle of a scan as real ones do.
//!
//! **With the Z loop off** the tip keeps the height it was let go at, moved
//! by every `set_z_position` since, and the image is in the frequency shift:
//! the attraction of the whole sample, a band that attracts more, and the
//! rows, which grow as the tip comes nearer. On a tip with an O atom the rows
//! turn over on the lines across the oxygen atoms at a depth of its own; on a
//! metal tip they never do. The tilt of the sample is a change of distance
//! across the frame then. Pits of dips and recordings are left out of this,
//! and so is contact: that goes by how far the tip was sent, so the high side
//! of a tilted frame never touches, where on the instrument it would first.
//!
//! The sizes are made up after one recorded fingerprint, and the edge of the
//! band stands out a few times more than it does there. So this shows whether
//! a routine takes a fingerprint as it should, not whether its stop
//! conditions hold on the instrument.
//!
//! **What this is not good for:** telling how well a classifier does. The
//! ranges in [`Contrast::Overlapping`] come from few labelled frames, four of
//! them from a Cu tip, and the shapes are cosines. It shows whether a routine
//! copes with a verdict, right or wrong.

use std::collections::HashMap;
use std::f64::consts::TAU;
use std::sync::Arc;

use nanonis_rs::Position;
use nanonis_rs::scan::{ScanFrame, ScanLineEnd, ScanLineMovement};

use super::dip::{DipRules, MockDip};
use super::replay::Recording;
use super::{MockObservations, Rng};
use crate::loop_model::FREQ_SHIFT_DECAY_M;
use crate::machine_state::TipCondition;
use crate::signal_registry::SignalIndex;
use crate::spm_controller::ScanBuffer;

/// Distance between two added rows.
const ROW_SPACING_M: f64 = 0.51e-9;
/// Period along a row.
const ALONG_PERIOD_M: f64 = 0.36e-9;
/// Over which the height falls from the bare Cu to the first trough.
const EDGE_M: f64 = 0.25e-9;
/// With the loop off: how far the rows stand out on the copper lines at a
/// tip's [`rows_depth_m`](TipLook::rows_depth_m), and the distance over which
/// that grows by e.
pub const ROWS_HZ: f64 = 0.1;
const ROWS_DECAY_M: f64 = 60e-12;
/// Distance over which the repulsion of the oxygen grows by e.
const TURN_M: f64 = 30e-12;
/// How much stronger a band attracts the tip than the bare Cu does.
const BAND_ATTRACTS: f64 = 0.2;
/// How far the retrace sits above the trace.
pub(super) const RETRACE_OFFSET_M: f64 = 1e-12;

/// How far a tip that stays in contact has to back off to come free.
const RELEASE_M: f64 = 1e-9;
/// Radius of the pit a dip leaves.
const PIT_RADIUS_M: f64 = 0.5e-9;

/// The sample. Fixed in space, so moving the scan frame moves the view.
#[derive(Debug, Clone, PartialEq)]
pub struct CuOxSurface {
    /// Direction the rows run in, counter-clockwise from X.
    pub rows_angle_deg: f64,
    /// Added rows in a band. One band is centred on the origin.
    pub rows_per_band: usize,
    /// Distance from the middle of one band to the next.
    pub band_period_m: f64,
    /// Depth of the troughs between the rows below the bare Cu.
    pub trough_depth_m: f64,
    /// Slope of the sample along X and Y, metres per metre.
    pub tilt: (f64, f64),
    /// Scatter of a pixel's height, std dev.
    pub noise_m: f64,
}

impl Default for CuOxSurface {
    fn default() -> Self {
        Self {
            rows_angle_deg: 90.0,
            rows_per_band: 6,
            band_period_m: 9e-9,
            trough_depth_m: 50e-12,
            tilt: (4e-3, -2e-3),
            noise_m: 2e-12,
        }
    }
}

impl CuOxSurface {
    /// A place as seen from the nearest band: how far across it from its
    /// first trough, how far along it, and how far outside, negative within.
    fn locate(&self, x: f64, y: f64) -> (f64, f64, f64) {
        let (sin, cos) = self.rows_angle_deg.to_radians().sin_cos();
        let across = x * sin - y * cos;
        // Distance from the middle of the nearest band.
        let off = across - (across / self.band_period_m).round() * self.band_period_m;
        // A band begins and ends in a trough.
        let width = self.rows_per_band as f64 * ROW_SPACING_M;
        let into = off + width / 2.0;
        (into, x * cos + y * sin, (-into).max(into - width))
    }

    /// The height `look` sees at a place on the sample, without tilt or
    /// noise: 0 on the bare Cu, negative in a band.
    fn height(&self, look: &TipLook, x: f64, y: f64) -> f64 {
        let (into, along, outside) = self.locate(x, y);
        if outside >= EDGE_M {
            return 0.0;
        }
        if outside > 0.0 {
            return -self.trough_depth_m * (1.0 + (outside / EDGE_M * TAU / 2.0).cos()) / 2.0;
        }
        let row = (1.0 - (TAU * into / ROW_SPACING_M).cos()) / 2.0;
        let dip = look.along_over_across * (1.0 - (TAU * along / ALONG_PERIOD_M).cos()) / 2.0;
        self.trough_depth_m * (look.row_height * row * (1.0 - dip) - 1.0)
    }

    /// The frequency shift at a place on the sample with the loop off, for a
    /// tip `near_m` past the height the loop would hold over the bare Cu
    /// there. Never above zero: the attraction of all the rest is stronger
    /// than what the atoms under the tip do.
    fn shift_at_height(&self, look: &TipLook, near_m: f64, x: f64, y: f64) -> f64 {
        let (into, along, outside) = self.locate(x, y);
        let mean = look.freq_shift_hz * (near_m / FREQ_SHIFT_DECAY_M).exp();
        // 1 in the band and 0 beside it, the edge as wide as a tip shows it.
        let band = (1.0 - (outside / EDGE_M).tanh()) / 2.0;
        let rows = ROWS_HZ * ((near_m - look.rows_depth_m) / ROWS_DECAY_M).exp();
        let rows = rows.min(0.3 * mean.abs());
        // The rows on the oxygen lines over those on the copper lines: half
        // as strong far away, none where the repulsion sets in, and turned
        // over nearer than that.
        let repelled = look
            .turn_depth_m
            .map_or(0.0, |turn| ((near_m - turn) / TURN_M).exp());
        let on_oxygen = (0.5 * (1.0 - repelled)).max(-1.0);
        // 1 on an oxygen atom and -1 on the copper between two.
        let atom = (TAU * along / ALONG_PERIOD_M).cos();
        let across = (TAU * into / ROW_SPACING_M).cos();
        let profile = (1.0 + atom) / 2.0 * on_oxygen + (1.0 - atom) / 2.0;
        mean * (1.0 + BAND_ATTRACTS * band) + band * rows * (0.5 * atom - profile * across)
    }
}

/// How one tip images the surface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TipLook {
    /// Corrugation across the rows over the depth of the troughs: near 0 the
    /// band is a flat trough, at 1 its rows are as high as the bare Cu.
    pub row_height: f64,
    /// Corrugation along the rows over the one across them.
    pub along_over_across: f64,
    /// Mean frequency shift of the scan.
    pub freq_shift_hz: f64,
    /// How far whole lines jump in height, std dev.
    pub line_jumps_m: f64,
    /// With the loop off: how far past the height the loop held over bare Cu
    /// the rows show by [`ROWS_HZ`] on the copper lines. Infinite for a tip
    /// that never shows them.
    pub rows_depth_m: f64,
    /// With the loop off: the depth at which the oxygen atoms begin to repel
    /// the tip, so that the rows turn over on the oxygen lines. `None` for a
    /// tip they attract all the way into contact.
    pub turn_depth_m: Option<f64>,
}

/// How far a Cu and an O tip can be told apart by their [`TipLook`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Contrast {
    /// As on real frames: the ranges overlap, so even a good classifier is
    /// wrong at times.
    #[default]
    Overlapping,
    /// No number the two have in common. For tests of what a routine does
    /// with a verdict, never of the verdict.
    Clear,
}

impl TipLook {
    /// A tip in this condition, different each time. What it shows with the
    /// loop off comes from `open`, a source of its own, so that it does not
    /// decide what the next dip does.
    fn draw(condition: TipCondition, contrast: Contrast, rng: &mut Rng, open: &mut Rng) -> Self {
        use Contrast::{Clear, Overlapping};
        use TipCondition::{Damaged, Oxygen, Sharp};
        // Row height, along over across, size of the frequency shift, jumps.
        let [height, along, shift, jumps] = match (condition, contrast) {
            (Sharp, Overlapping) => [(0.05, 0.6), (0.31, 0.40), (0.3, 1.5), (1e-12, 3e-12)],
            (Oxygen, Overlapping) => [(0.4, 1.0), (0.2, 0.6), (0.6, 3.8), (1e-12, 3e-12)],
            (Sharp, Clear) => [(0.05, 0.15), (0.0, 0.1), (0.3, 0.6), (0.0, 0.0)],
            (Oxygen, Clear) => [(0.85, 1.0), (0.4, 0.6), (2.0, 3.8), (0.0, 0.0)],
            (Damaged, _) => [(0.0, 0.1), (0.0, 0.3), (8.0, 20.0), (1e-11, 4e-11)],
        };
        let mut pick = |(low, high): (f64, f64)| low + (high - low) * rng.uniform();
        let look = Self {
            row_height: pick(height),
            along_over_across: pick(along),
            freq_shift_hz: -pick(shift),
            line_jumps_m: pick(jumps),
            rows_depth_m: f64::INFINITY,
            turn_depth_m: None,
        };
        // Where the rows show, and how far from there the oxygen turns. An
        // oxygen tip may turn only beyond what a fingerprint dares, and a
        // metal tip is attracted by the oxygen all the way.
        let (rows, turn) = match (condition, contrast) {
            (Damaged, _) => return look,
            (Sharp, Overlapping) => ((200e-12, 400e-12), None),
            (Sharp, Clear) => ((220e-12, 260e-12), None),
            (Oxygen, Overlapping) => ((180e-12, 340e-12), Some((-20e-12, 20e-12))),
            (Oxygen, Clear) => ((200e-12, 240e-12), Some((0.0, 0.0))),
        };
        let mut pick = |(low, high): (f64, f64)| low + (high - low) * open.uniform();
        let rows_depth_m = pick(rows);
        Self {
            rows_depth_m,
            turn_depth_m: turn.map(|turn| rows_depth_m + pick(turn)),
            ..look
        }
    }
}

/// The sample, the tip a run starts with, and what happens to it by itself.
/// Set up with [`MockControllerBuilder::surface`](super::MockControllerBuilder::surface).
#[derive(Debug, Clone, PartialEq)]
pub struct SurfaceScenario {
    pub surface: CuOxSurface,
    pub tip: TipCondition,
    pub contrast: Contrast,
    /// Tip changes during scans: scan, line and what the tip is from there
    /// on. See [`tip_change`](Self::tip_change).
    pub tip_changes: Vec<(usize, usize, TipCondition)>,
    /// What a dip does to the tip.
    pub dips: DipRules,
    /// See [`conditioned_by_pulses`](Self::conditioned_by_pulses).
    pub sharp_hz: Option<(f64, f64)>,
    /// See [`recorded`](Self::recorded).
    pub recordings: Vec<(TipCondition, Arc<Recording>)>,
}

impl Default for SurfaceScenario {
    fn default() -> Self {
        Self {
            surface: CuOxSurface::default(),
            tip: TipCondition::Sharp,
            contrast: Contrast::default(),
            tip_changes: Vec::new(),
            dips: DipRules::default(),
            sharp_hz: None,
            recordings: Vec::new(),
        }
    }
}

impl SurfaceScenario {
    /// Start with a tip in this condition.
    pub fn tip(mut self, tip: TipCondition) -> Self {
        self.tip = tip;
        self
    }

    pub fn contrast(mut self, contrast: Contrast) -> Self {
        self.contrast = contrast;
        self
    }

    /// Turn the tip into `to` right before line `line` of scan `scan`, both
    /// counted from 0 in the order scanned. The same condition again is a
    /// change too: another tip of its kind, with another look.
    pub fn tip_change(mut self, scan: usize, line: usize, to: TipCondition) -> Self {
        self.tip_changes.push((scan, line, to));
        self
    }

    pub fn dips(mut self, dips: DipRules) -> Self {
        self.dips = dips;
        self
    }

    /// Let the [tip model](super::MockControllerBuilder::freq_shift) make the
    /// tip: from the start and after every pulse the frequency shift is the
    /// model's, and the tip is clean while that lies within `sharp_hz` and
    /// damaged otherwise. A dip that changes the tip takes over until the next
    /// pulse. Without this pulses leave the tip alone.
    pub fn conditioned_by_pulses(mut self, sharp_hz: (f64, f64)) -> Self {
        self.sharp_hz = Some(sharp_hz);
        self
    }

    /// Show a tip in this condition by real scans instead of drawing them.
    ///
    /// Every new tip gets one of them by chance, not the one before it if
    /// there is another, and keeps it until it changes or coarse steps bring
    /// a new area. Its frequency shift is the mean of the recording. A
    /// condition without recordings is drawn.
    ///
    /// Nothing says where the bands of a recording are, so every dip into one
    /// counts as in a band, but for those into an earlier pit.
    pub fn recorded(mut self, tip: TipCondition, recordings: Vec<Recording>) -> Self {
        let recordings = recordings.into_iter().map(|r| (tip, Arc::new(r)));
        self.recordings.extend(recordings);
        self
    }
}

/// The pixels of one channel and direction, NaN where not scanned yet.
type Pixels = Vec<Vec<f32>>;

/// Pixels in a line and lines in a frame, at least one of each.
pub(super) fn frame_size(buffer: &ScanBuffer) -> (usize, usize) {
    (buffer.pixels.max(1) as usize, buffer.lines.max(1) as usize)
}

fn nothing_scanned(buffer: &ScanBuffer) -> Pixels {
    let (width, lines) = frame_size(buffer);
    vec![vec![f32::NAN; width]; lines]
}

/// A scan as far as it has come.
#[derive(Debug, Clone)]
struct Scan {
    /// Which one since the run started.
    number: usize,
    frame: ScanFrame,
    buffer: ScanBuffer,
    up: bool,
    /// Line ends so far, two to a line.
    ends: usize,
    pixels: HashMap<(SignalIndex, bool), Pixels>,
}

impl Scan {
    fn new(number: usize, frame: ScanFrame, buffer: ScanBuffer, up: bool) -> Self {
        let empty = nothing_scanned(&buffer);
        let pixels = buffer
            .channels
            .iter()
            .flat_map(|c| [((*c, true), empty.clone()), ((*c, false), empty.clone())])
            .collect();
        Self {
            number,
            frame,
            buffer,
            up,
            ends: 0,
            pixels,
        }
    }

    fn finished(&self) -> bool {
        self.ends >= 2 * frame_size(&self.buffer).1
    }
}

/// Which signals the surface answers for.
#[derive(Debug, Clone, Copy)]
pub(super) struct SurfaceSignals {
    pub z: SignalIndex,
    pub current: SignalIndex,
    pub freq_shift: SignalIndex,
    /// What every other signal reads.
    pub other: f64,
    /// `1.0` where Z grows away from the surface, `-1.0` toward it.
    pub z_sign: f64,
}

/// Where the tip is and what the machine makes of it.
#[derive(Debug, Clone, Copy)]
pub(super) struct Instrument {
    /// Whether the Z loop is off, so that the tip keeps its height.
    pub open: bool,
    /// How far past the height the loop held, negative away from the surface.
    pub depth_m: f64,
    pub position: Position,
    pub pll_limit_hz: f64,
    pub current_a: f64,
}

/// The surface and the scan over it. The tip is in the [`MockObservations`]
/// and nowhere else, so what is recorded there is what draws. Only the pixels
/// of a [`Recording`] are kept here, and its name there.
#[derive(Debug, Clone)]
pub(super) struct SurfaceSim {
    scenario: SurfaceScenario,
    signals: SurfaceSignals,
    scan: Option<Scan>,
    scans_started: usize,
    /// For the pixels.
    rng: Rng,
    /// For the tip, apart so that the size of a scan does not decide the next
    /// dip.
    dice: Rng,
    /// Whether the tip model says what the tip is.
    pub from_pulses: bool,
    /// Whether the tip model has yet to be asked about the latest pulse.
    pub pulse_pending: bool,
    /// The deepest point of a touch under way.
    deepest_m: Option<f64>,
    /// In contact although the tip has retracted.
    stays_railed: bool,
    /// Where dips hit, and how deep the pits are.
    pits: Vec<(Position, f64)>,
    /// What coarse steps have moved the sample by.
    moved: (f64, f64),
    /// What scans show of this tip, if it is not drawn.
    recording: Option<Arc<Recording>>,
    /// For what a tip shows with the loop off.
    open_looks: Rng,
    /// Where the tip was when the loop let go of it, while it is off.
    let_go_at: Option<Position>,
}

impl SurfaceSim {
    pub fn new(
        scenario: SurfaceScenario,
        signals: SurfaceSignals,
        seed: u64,
        obs: &mut MockObservations,
    ) -> Self {
        let tip = scenario.tip;
        let mut sim = Self {
            from_pulses: scenario.sharp_hz.is_some(),
            pulse_pending: scenario.sharp_hz.is_some(),
            scenario,
            signals,
            scan: None,
            scans_started: 0,
            rng: Rng::new(seed),
            dice: Rng::new(seed ^ 0xD1CE_D1CE),
            deepest_m: None,
            stays_railed: false,
            pits: Vec::new(),
            moved: (0.0, 0.0),
            recording: None,
            open_looks: Rng::new(seed ^ 0x0FF0_0FF0),
            let_go_at: None,
        };
        sim.change_tip(tip, obs);
        sim
    }

    fn change_tip(&mut self, to: TipCondition, obs: &mut MockObservations) {
        obs.tip = Some(to);
        let contrast = self.scenario.contrast;
        let mut look = TipLook::draw(to, contrast, &mut self.dice, &mut self.open_looks);
        self.change_recording(to, obs);
        if let Some(recording) = &self.recording {
            look.freq_shift_hz = recording.freq_shift_hz();
        }
        obs.tip_look = Some(look);
    }

    /// Show a tip in this condition by another recording, if there is one.
    fn change_recording(&mut self, tip: TipCondition, obs: &mut MockObservations) {
        let mut fitting: Vec<_> = self
            .scenario
            .recordings
            .iter()
            .filter(|(of, _)| *of == tip)
            .map(|(_, recording)| recording)
            .collect();
        if let (Some(now), true) = (&self.recording, fitting.len() > 1) {
            fitting.retain(|r| !Arc::ptr_eq(r, now));
        }
        self.recording = (!fitting.is_empty()).then(|| {
            let pick = (self.dice.uniform() * fitting.len() as f64) as usize;
            fitting[pick].clone()
        });
        obs.recording = self.recording.as_ref().map(|r| r.name().to_owned());
    }

    /// A pulse hands the tip back to the tip model, if it is to have it.
    pub fn pulsed(&mut self) {
        self.from_pulses = self.scenario.sharp_hz.is_some();
        self.pulse_pending = self.from_pulses;
    }

    /// The tip model says this is the shift of the tip there is.
    pub fn condition(&mut self, freq_shift_hz: f64, obs: &mut MockObservations) {
        self.pulse_pending = false;
        let Some((low, high)) = self.scenario.sharp_hz else {
            return;
        };
        let to = if (low..=high).contains(&freq_shift_hz) {
            TipCondition::Sharp
        } else {
            TipCondition::Damaged
        };
        if obs.tip != Some(to) {
            self.change_tip(to, obs);
        }
        if let Some(look) = &mut obs.tip_look {
            look.freq_shift_hz = freq_shift_hz;
        }
    }

    /// Follow the tip to where it is now: into the surface, or back out of
    /// it, which is when a touch is decided.
    pub fn follow(&mut self, at: Instrument, obs: &mut MockObservations) {
        if !at.open {
            self.let_go_at = None;
        } else if self.let_go_at.is_none() {
            self.let_go_at = Some(at.position);
        }
        if self.touches(at.depth_m) {
            self.deepest_m = Some(self.deepest_m.unwrap_or(0.0).max(at.depth_m));
        } else if let Some(deepest) = self.deepest_m.take() {
            self.dipped(deepest, at.position, obs);
        }
        if at.depth_m <= -RELEASE_M {
            self.stays_railed = false;
        }
    }

    /// Whether a tip this far past the height the loop held is in contact.
    pub fn touches(&self, depth_m: f64) -> bool {
        depth_m >= self.scenario.dips.contact_depth_m
    }

    /// Record a dip to `depth_m` and let it act, if it got to the surface.
    pub fn dipped(&mut self, depth_m: f64, position: Position, obs: &mut MockObservations) {
        let Some(before) = obs.tip else {
            return;
        };
        let touched = self.touches(depth_m);
        let (x, y) = self.on_sample(position.x, position.y);
        let in_band = (self.recording.is_some() || self.scenario.surface.locate(x, y).2 <= 0.0)
            && self
                .pits
                .iter()
                .all(|(pit, _)| (pit.x - x).hypot(pit.y - y) > PIT_RADIUS_M);
        let mut outcome = None;
        if touched {
            let dice = [self.dice.uniform(), self.dice.uniform()];
            outcome = self.scenario.dips.outcome(before, in_band, depth_m, dice);
            let stays = self.dice.uniform() < self.scenario.dips.stays_railed;
            if let Some(to) = outcome {
                self.change_tip(to, obs);
                self.from_pulses = false;
                self.stays_railed = stays && to == TipCondition::Damaged;
            }
            let pit_m = 30e-12 + 0.2 * (depth_m - self.scenario.dips.contact_depth_m);
            self.pits.push((Position { x, y }, pit_m));
        }
        obs.dips.push(MockDip {
            position,
            depth_m,
            touched,
            in_band,
            before,
            after: outcome.unwrap_or(before),
            changed: outcome.is_some(),
        });
    }

    /// Coarse steps sideways bring another part of the sample under the tip,
    /// with the bands elsewhere and no pits.
    pub fn new_area(&mut self, obs: &mut MockObservations) {
        let period = self.scenario.surface.band_period_m;
        self.moved.0 += period * self.dice.uniform();
        self.moved.1 += period * self.dice.uniform();
        self.pits.clear();
        // The same tip, so its shift stays.
        if let Some(tip) = obs.tip {
            self.change_recording(tip, obs);
        }
    }

    /// A place under the scanner, on the sample.
    fn on_sample(&self, x: f64, y: f64) -> (f64, f64) {
        (x + self.moved.0, y + self.moved.1)
    }

    /// The frequency shift with the tip where it is, without noise. At the
    /// limit exactly when it is in contact.
    pub fn freq_shift_hz(&self, at: Instrument, obs: &MockObservations) -> f64 {
        if self.stays_railed || self.touches(at.depth_m) {
            return at.pll_limit_hz;
        }
        let own = obs.tip_look.map_or(0.0, |look| look.freq_shift_hz);
        (own * (at.depth_m / FREQ_SHIFT_DECAY_M).exp()).clamp(-at.pll_limit_hz, at.pll_limit_hz)
    }

    /// A height at a place on the sample, after the dips there.
    fn with_pits(&self, height: f64, x: f64, y: f64) -> f64 {
        self.pits.iter().fold(height, |height, (pit, pit_m)| {
            // In radii, squared. Beyond six nothing of a pit is left.
            let r2 = ((pit.x - x).powi(2) + (pit.y - y).powi(2)) / PIT_RADIUS_M.powi(2);
            if r2 > 36.0 {
                return height;
            }
            let gone = (-r2).exp();
            height * (1.0 - gone) - gone * (self.scenario.surface.trough_depth_m + pit_m)
        })
    }

    /// Begin a scan with the buffer in the observations.
    pub fn start(&mut self, frame: ScanFrame, up: bool, obs: &mut MockObservations) {
        self.begin(self.scans_started, frame, up, obs);
        self.scans_started += 1;
    }

    fn begin(&mut self, number: usize, frame: ScanFrame, up: bool, obs: &mut MockObservations) {
        // What a scan that is over was scanned with stays on record.
        if obs.scan_running || self.scan.is_none() {
            obs.scanned_tips.clear();
            obs.scanned_depths_m.clear();
        }
        self.scan = Some(Scan::new(number, frame, obs.scan_buffer.clone(), up));
    }

    /// Frame or buffer changed, so the pixels no longer belong to them: the
    /// scan begins again from its first line, as the same one.
    pub fn set_up_anew(&mut self, frame: ScanFrame, obs: &mut MockObservations) {
        if let Some(Scan { number, up, .. }) = self.scan {
            self.begin(number, frame, up, obs);
        }
    }

    /// Finish one line in one direction, and the scan with the last of them.
    /// `None` without a scan to go on with.
    pub fn next_line(&mut self, at: Instrument, obs: &mut MockObservations) -> Option<ScanLineEnd> {
        let mut scan = self.scan.take_if(|scan| !scan.finished())?;
        let (line, forward) = (scan.ends / 2, scan.ends.is_multiple_of(2));
        if forward {
            for i in 0..self.scenario.tip_changes.len() {
                let (in_scan, at, to) = self.scenario.tip_changes[i];
                if (in_scan, at) == (scan.number, line) {
                    self.change_tip(to, obs);
                    self.from_pulses = false;
                }
            }
            obs.scanned_tips.extend(obs.tip);
            obs.scanned_depths_m.push(at.depth_m);
        }
        if let Some(look) = obs.tip_look {
            let shift = self.freq_shift_hz(at, obs);
            self.draw_line(&mut scan, line, forward, &look, shift, at);
        }
        scan.ends += 1;
        obs.scan_running = !scan.finished();
        self.scan = Some(scan);
        Some(ScanLineEnd {
            timed_out: false,
            line: line as i32,
            movement: if forward {
                ScanLineMovement::Forward
            } else {
                ScanLineMovement::Backward
            },
            pass: 1,
        })
    }

    fn draw_line(
        &mut self,
        scan: &mut Scan,
        line: usize,
        forward: bool,
        look: &TipLook,
        freq_shift_hz: f64,
        at: Instrument,
    ) {
        // Rows are in the order of the image, top first, so a scan going up
        // fills them from the last, as the Nanonis demo does.
        let (width, lines) = frame_size(&scan.buffer);
        let row = if scan.up { lines - 1 - line } else { line };
        let frame = &scan.frame;
        // The frame turns clockwise.
        let (sin, cos) = f64::from(-frame.angle_deg).to_radians().sin_cos();
        let down = (0.5 - (row as f64 + 0.5) / lines as f64) * f64::from(frame.height_m);

        let signals = self.signals;
        let CuOxSurface {
            tilt,
            noise_m,
            trough_depth_m,
            ..
        } = self.scenario.surface;
        let recording = self.recording.clone();
        let (noise_m, shift_noise_hz) = match recording {
            Some(_) => (0.0, 0.0),
            None => (noise_m, 0.02),
        };
        let railed = freq_shift_hz.abs() >= at.pll_limit_hz;
        // With the loop off the tip keeps the height it was let go at, moved
        // by what it was told since. A recording shows what it shows.
        let let_go_m = self
            .let_go_at
            .filter(|_| at.open && recording.is_none())
            .map(|p| {
                let (on_x, on_y) = self.on_sample(p.x, p.y);
                let flat = self.scenario.surface.height(look, on_x, on_y);
                self.with_pits(flat, on_x, on_y) + tilt.0 * p.x + tilt.1 * p.y
            });
        let jump = self.rng.normal() * look.line_jumps_m;
        let offset = if forward {
            jump
        } else {
            jump + RETRACE_OFFSET_M
        };
        for column in 0..width {
            let right = ((column as f64 + 0.5) / width as f64 - 0.5) * f64::from(frame.width_m);
            let x = frame.center.x + right * cos - down * sin;
            let y = frame.center.y + right * sin + down * cos;
            let (on_x, on_y) = self.on_sample(x, y);
            // Height and frequency shift without the pixel's noise. A
            // recording has its own tilt, noise and jumps; drawn, the shift
            // has a weak imprint of the rows while the loop is on, and all
            // of the image while it is off.
            let (z, shift) = match (&recording, let_go_m) {
                (Some(recording), _) => {
                    let (height, shift) = recording.at(x, y, forward);
                    let z = height + self.with_pits(0.0, on_x, on_y);
                    (z, freq_shift_hz + shift)
                }
                (None, None) => {
                    let flat = self.scenario.surface.height(look, on_x, on_y);
                    let height = self.with_pits(flat, on_x, on_y);
                    let z = height + tilt.0 * x + tilt.1 * y + offset;
                    let shift = -0.05 * freq_shift_hz * height / trough_depth_m;
                    (z, freq_shift_hz + shift)
                }
                (None, Some(let_go_m)) => {
                    // Z reads what the tip was told. Where it really is
                    // wobbles as the lines of a closed loop jump, which only
                    // the frequency shift shows.
                    let z = let_go_m - at.depth_m;
                    let near_m = tilt.0 * x + tilt.1 * y - z - jump;
                    let surface = &self.scenario.surface;
                    let shift = surface.shift_at_height(look, near_m, on_x, on_y);
                    (z, shift.clamp(-at.pll_limit_hz, at.pll_limit_hz))
                }
            };
            for channel in &scan.buffer.channels {
                let value = if *channel == signals.z {
                    signals.z_sign * (z + self.rng.normal() * noise_m)
                } else if *channel == signals.freq_shift && railed {
                    freq_shift_hz
                } else if *channel == signals.freq_shift {
                    shift + self.rng.normal() * shift_noise_hz
                } else if *channel == signals.current {
                    at.current_a * (1.0 + 0.02 * self.rng.normal())
                } else {
                    signals.other
                };
                if let Some(pixels) = scan.pixels.get_mut(&(*channel, forward)) {
                    pixels[row][column] = value as f32;
                }
            }
        }
    }

    /// Whether a scan has been started, finished or not.
    pub fn has_scanned(&self) -> bool {
        self.scan.is_some()
    }

    /// The pixels of a channel and whether the scan goes up, or `None` if
    /// `buffer` does not record it.
    pub fn pixels(
        &self,
        channel: SignalIndex,
        forward: bool,
        buffer: &ScanBuffer,
    ) -> Option<(Pixels, bool)> {
        match &self.scan {
            Some(scan) => Some((scan.pixels.get(&(channel, forward))?.clone(), scan.up)),
            None => buffer
                .channels
                .contains(&channel)
                .then(|| (nothing_scanned(buffer), false)),
        }
    }
}
