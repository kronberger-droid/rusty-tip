//! What the mock shows when it scans: Cu(110) with bands of CuOx added rows,
//! seen by a tip that is clean metal, carries an O atom, or is damaged.
//!
//! Everything is drawn one line at a time, when the line is finished, by the
//! tip there is at that moment. A frame is the lines drawn so far, so what is
//! read during a scan and the finished frame cannot disagree, and a tip may
//! change in the middle of a scan as real ones do.
//!
//! **What this is not good for:** telling how well a classifier does. The
//! ranges in [`Contrast::Overlapping`] come from few labelled frames, four of
//! them from a Cu tip, and the shapes are cosines. It shows whether a routine
//! copes with a verdict, right or wrong.

use std::collections::HashMap;
use std::f64::consts::TAU;

use nanonis_rs::scan::{ScanFrame, ScanLineEnd, ScanLineMovement};

use super::Rng;
use crate::machine_state::TipCondition;
use crate::signal_registry::SignalIndex;
use crate::spm_controller::ScanBuffer;

/// Distance between two added rows.
const ROW_SPACING_M: f64 = 0.51e-9;
/// Period along a row.
const ALONG_PERIOD_M: f64 = 0.36e-9;
/// Over which the height falls from the bare Cu to the first trough.
const EDGE_M: f64 = 0.25e-9;
/// How far the retrace sits above the trace.
const RETRACE_OFFSET_M: f64 = 1e-12;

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
            trough_depth_m: 100e-12,
            tilt: (4e-3, -2e-3),
            noise_m: 2e-12,
        }
    }
}

impl CuOxSurface {
    /// The height `look` sees at a place on the sample, without tilt or
    /// noise: 0 on the bare Cu, negative in a band.
    fn height(&self, look: &TipLook, x: f64, y: f64) -> f64 {
        let (sin, cos) = self.rows_angle_deg.to_radians().sin_cos();
        let along = x * cos + y * sin;
        let across = x * sin - y * cos;
        // Distance from the middle of the nearest band.
        let off = across - (across / self.band_period_m).round() * self.band_period_m;
        // A band begins and ends in a trough.
        let width = self.rows_per_band as f64 * ROW_SPACING_M;
        let into = off + width / 2.0;
        let outside = (-into).max(into - width);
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
    /// A tip in this condition, different each time.
    fn draw(condition: TipCondition, contrast: Contrast, rng: &mut Rng) -> Self {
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
        Self {
            row_height: pick(height),
            along_over_across: pick(along),
            freq_shift_hz: -pick(shift),
            line_jumps_m: pick(jumps),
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
}

impl Default for SurfaceScenario {
    fn default() -> Self {
        Self {
            surface: CuOxSurface::default(),
            tip: TipCondition::Sharp,
            contrast: Contrast::default(),
            tip_changes: Vec::new(),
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
}

/// The pixels of one channel and direction, NaN where not scanned yet.
type Pixels = Vec<Vec<f32>>;

/// A scan as far as it has come.
#[derive(Debug, Clone)]
struct Scan {
    /// Which one since the run started; `None` for the frame that was there
    /// before the first.
    number: Option<usize>,
    frame: ScanFrame,
    buffer: ScanBuffer,
    up: bool,
    /// Line ends so far, two to a line.
    ends: usize,
    pixels: HashMap<(SignalIndex, bool), Pixels>,
}

impl Scan {
    fn new(number: Option<usize>, frame: ScanFrame, buffer: ScanBuffer, up: bool) -> Self {
        let empty =
            vec![vec![f32::NAN; buffer.pixels.max(1) as usize]; buffer.lines.max(1) as usize];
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

    fn lines(&self) -> usize {
        self.buffer.lines.max(1) as usize
    }

    fn finished(&self) -> bool {
        self.ends >= 2 * self.lines()
    }
}

/// Which signals the surface answers for.
#[derive(Debug, Clone, Copy)]
pub(super) struct SurfaceSignals {
    pub z: SignalIndex,
    pub current: SignalIndex,
    pub freq_shift: SignalIndex,
    /// The current the loop holds.
    pub current_a: f64,
    /// What every other signal reads.
    pub other: f64,
}

/// The surface, the tip over it, and the scan.
#[derive(Debug, Clone)]
pub(super) struct SurfaceSim {
    scenario: SurfaceScenario,
    pub tip: TipCondition,
    pub look: TipLook,
    scan: Option<Scan>,
    scans_started: usize,
    /// The tip behind every line of the scan, in the order scanned.
    pub scanned_tips: Vec<TipCondition>,
    rng: Rng,
}

impl SurfaceSim {
    pub fn new(scenario: SurfaceScenario, seed: u64) -> Self {
        let mut rng = Rng::new(seed);
        let tip = scenario.tip;
        Self {
            look: TipLook::draw(tip, scenario.contrast, &mut rng),
            tip,
            scenario,
            scan: None,
            scans_started: 0,
            scanned_tips: Vec::new(),
            rng,
        }
    }

    fn change_tip(&mut self, to: TipCondition) {
        self.tip = to;
        self.look = TipLook::draw(to, self.scenario.contrast, &mut self.rng);
    }

    pub fn start(&mut self, frame: ScanFrame, buffer: ScanBuffer, up: bool) {
        self.begin(Some(self.scans_started), frame, buffer, up);
        self.scans_started += 1;
    }

    fn begin(&mut self, number: Option<usize>, frame: ScanFrame, buffer: ScanBuffer, up: bool) {
        self.scanned_tips.clear();
        self.scan = Some(Scan::new(number, frame, buffer, up));
    }

    /// Frame or buffer changed, so the pixels no longer belong to them: the
    /// scan begins again from its first line, as the same one.
    pub fn set_up_anew(&mut self, frame: ScanFrame, buffer: ScanBuffer) {
        if let Some(Scan { number, up, .. }) = self.scan.take()
            && number.is_some()
        {
            self.begin(number, frame, buffer, up);
        }
    }

    /// Finish one line in one direction. Returns its end and whether the scan
    /// ended with it, or `None` without a scan to go on with.
    pub fn next_line(&mut self, signals: SurfaceSignals) -> Option<(ScanLineEnd, bool)> {
        if self.scan.as_ref()?.finished() {
            return None;
        }
        let mut scan = self.scan.take()?;
        let (line, forward) = (scan.ends / 2, scan.ends.is_multiple_of(2));
        if forward {
            let due: Vec<TipCondition> = self
                .scenario
                .tip_changes
                .iter()
                .filter(|(s, l, _)| Some(*s) == scan.number && *l == line)
                .map(|(_, _, to)| *to)
                .collect();
            for to in due {
                self.change_tip(to);
            }
            self.scanned_tips.push(self.tip);
        }
        self.draw_line(&mut scan, line, forward, signals);
        scan.ends += 1;
        let finished = scan.finished();
        self.scan = Some(scan);
        let end = ScanLineEnd {
            timed_out: false,
            line: line as i32,
            movement: if forward {
                ScanLineMovement::Forward
            } else {
                ScanLineMovement::Backward
            },
            pass: 1,
        };
        Some((end, finished))
    }

    fn draw_line(&mut self, scan: &mut Scan, line: usize, forward: bool, signals: SurfaceSignals) {
        // Rows are in the order of the image, top first, so a scan going up
        // fills them from the last. Untested on an instrument.
        let lines = scan.lines();
        let row = if scan.up { lines - 1 - line } else { line };
        let width = scan.buffer.pixels.max(1) as usize;
        let frame = &scan.frame;
        // The frame turns clockwise.
        let (sin, cos) = f64::from(-frame.angle_deg).to_radians().sin_cos();
        let down = (0.5 - (row as f64 + 0.5) / lines as f64) * f64::from(frame.height_m);

        let surface = &self.scenario.surface;
        let jump = self.rng.normal() * self.look.line_jumps_m;
        let offset = if forward {
            jump
        } else {
            jump + RETRACE_OFFSET_M
        };
        for column in 0..width {
            let right = ((column as f64 + 0.5) / width as f64 - 0.5) * f64::from(frame.width_m);
            let x = frame.center.x + right * cos - down * sin;
            let y = frame.center.y + right * sin + down * cos;
            let height = surface.height(&self.look, x, y);
            let z = height + surface.tilt.0 * x + surface.tilt.1 * y + offset;
            for channel in &scan.buffer.channels {
                let value = if *channel == signals.z {
                    z + self.rng.normal() * surface.noise_m
                } else if *channel == signals.freq_shift {
                    // A weak imprint of the rows, around the tip's own shift.
                    let imprint = 1.0 - 0.05 * height / surface.trough_depth_m;
                    self.look.freq_shift_hz * imprint + self.rng.normal() * 0.02
                } else if *channel == signals.current {
                    signals.current_a * (1.0 + 0.02 * self.rng.normal())
                } else {
                    signals.other
                };
                if let Some(pixels) = scan.pixels.get_mut(&(*channel, forward)) {
                    pixels[row][column] = value as f32;
                }
            }
        }
    }

    /// The pixels of a recorded channel and whether the scan goes up. Before
    /// the first scan this is a finished frame, as left by an earlier one.
    pub fn pixels(
        &mut self,
        channel: SignalIndex,
        forward: bool,
        frame: ScanFrame,
        buffer: ScanBuffer,
        signals: SurfaceSignals,
    ) -> Option<(Pixels, bool)> {
        if self.scan.is_none() {
            self.begin(None, frame, buffer, false);
            while self.next_line(signals).is_some() {}
        }
        let scan = self.scan.as_ref()?;
        Some((scan.pixels.get(&(channel, forward))?.clone(), scan.up))
    }
}
