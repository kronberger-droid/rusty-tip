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

use super::{MockObservations, Rng};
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
pub(super) const RETRACE_OFFSET_M: f64 = 1e-12;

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
}

/// The surface and the scan over it. The tip is in the [`MockObservations`]
/// and nowhere else, so what is recorded is what draws.
#[derive(Debug, Clone)]
pub(super) struct SurfaceSim {
    scenario: SurfaceScenario,
    signals: SurfaceSignals,
    scan: Option<Scan>,
    scans_started: usize,
    rng: Rng,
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
            scenario,
            signals,
            scan: None,
            scans_started: 0,
            rng: Rng::new(seed),
        };
        sim.change_tip(tip, obs);
        sim
    }

    fn change_tip(&mut self, to: TipCondition, obs: &mut MockObservations) {
        obs.tip = Some(to);
        obs.tip_look = Some(TipLook::draw(to, self.scenario.contrast, &mut self.rng));
    }

    /// Begin a scan with the buffer in the observations.
    pub fn start(&mut self, frame: ScanFrame, up: bool, obs: &mut MockObservations) {
        self.begin(self.scans_started, frame, up, obs);
        self.scans_started += 1;
    }

    fn begin(&mut self, number: usize, frame: ScanFrame, up: bool, obs: &mut MockObservations) {
        obs.scanned_tips.clear();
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
    pub fn next_line(&mut self, obs: &mut MockObservations) -> Option<ScanLineEnd> {
        let mut scan = self.scan.take_if(|scan| !scan.finished())?;
        let (line, forward) = (scan.ends / 2, scan.ends.is_multiple_of(2));
        if forward {
            for i in 0..self.scenario.tip_changes.len() {
                let (in_scan, at, to) = self.scenario.tip_changes[i];
                if (in_scan, at) == (scan.number, line) {
                    self.change_tip(to, obs);
                }
            }
            obs.scanned_tips.extend(obs.tip);
        }
        if let Some(look) = obs.tip_look {
            self.draw_line(&mut scan, line, forward, &look, obs.z_setpoint);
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
        current_a: f64,
    ) {
        // Rows are in the order of the image, top first, so a scan going up
        // fills them from the last. Untested on an instrument.
        let (width, lines) = frame_size(&scan.buffer);
        let row = if scan.up { lines - 1 - line } else { line };
        let frame = &scan.frame;
        // The frame turns clockwise.
        let (sin, cos) = f64::from(-frame.angle_deg).to_radians().sin_cos();
        let down = (0.5 - (row as f64 + 0.5) / lines as f64) * f64::from(frame.height_m);

        let (surface, signals) = (&self.scenario.surface, self.signals);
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
            let height = surface.height(look, x, y);
            let z = height + surface.tilt.0 * x + surface.tilt.1 * y + offset;
            for channel in &scan.buffer.channels {
                let value = if *channel == signals.z {
                    z + self.rng.normal() * surface.noise_m
                } else if *channel == signals.freq_shift {
                    // A weak imprint of the rows, around the tip's own shift.
                    let imprint = 1.0 - 0.05 * height / surface.trough_depth_m;
                    look.freq_shift_hz * imprint + self.rng.normal() * 0.02
                } else if *channel == signals.current {
                    current_a * (1.0 + 0.02 * self.rng.normal())
                } else {
                    signals.other
                };
                if let Some(pixels) = scan.pixels.get_mut(&(*channel, forward)) {
                    pixels[row][column] = value as f32;
                }
            }
        }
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
