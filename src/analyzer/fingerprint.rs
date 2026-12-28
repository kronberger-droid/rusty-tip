//! When to stop a fingerprint: the close-up of a band of CuOx rows that is
//! scanned with the Z loop off while the tip comes nearer.
//!
//! The lines of the scan run across the rows, so along the scan they pass over oxygen and
//! copper in turn, one period every 0.361 nm. [`StopCheck`] takes the lines
//! as they are scanned and looks for two things:
//!
//! - **Repulsion over oxygen.** Far away the profile across the rows looks the
//!   same on the oxygen lines and on the copper lines. Once the oxygen atoms
//!   repel the tip, their profile turns over and the other does not, so the
//!   correlation of the two goes below zero. The frequency shift itself does
//!   not have to turn: the attraction of all the rest hides that.
//! - **A change of the tip.** The frequency shift on the bare copper beside
//!   the band jumps although the height stood still.
//!
//! Which lines are oxygen is told by their being the brighter ones. The
//! correlation is the same with the two swapped, so it cannot tell them apart.

use std::f64::consts::TAU;
use std::ops::Range;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::spm_error::SpmError;

/// Units are SI, the frequency shift in Hz.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct StopConfig {
    /// Distance of two oxygen atoms along a row.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub along_row_m: f64,
    /// Distance between two rows.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub row_spacing_m: f64,
    /// Rows at each edge of the band whose profile is compared, fewer on a
    /// band too narrow for them.
    pub rows: usize,
    /// How far past the edge of the band that profile reaches, onto the bare
    /// copper. Below 0 it begins inside the band: the edge looks the same on
    /// all lines and pulls the correlation up, so without it the turn shows
    /// clearer, but weak rows are sooner taken for turned ones.
    #[schemars(extend("x-unit" = "m", "x-display-unit" = "pm"))]
    pub past_edge_m: f64,
    /// Jump of the frequency shift on the bare copper from which the tip has
    /// changed. It has to stand out of the noise too.
    #[schemars(extend("x-unit" = "Hz"))]
    pub min_tip_change_hz: f64,
}

impl Default for StopConfig {
    fn default() -> Self {
        Self {
            along_row_m: 0.361e-9,
            row_spacing_m: 0.51e-9,
            rows: 3,
            past_edge_m: 0.4e-9,
            min_tip_change_hz: 0.1,
        }
    }
}

/// Why to stop.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Stop {
    /// The oxygen repels the tip: this is the fingerprint.
    Repulsion { correlation: f64 },
    /// The tip is no longer the one the fingerprint began with.
    TipChange { jump_hz: f64 },
}

/// The profiles on the oxygen and on the copper lines of the last two
/// periods, compared. Means of both edges of the band.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Contrast {
    /// Pearson correlation of the two profiles.
    pub correlation: f64,
    /// Standard deviation of each profile along the line.
    pub oxygen_hz: f64,
    pub copper_hz: f64,
    /// How far the oxygen profile repeats from line to line.
    pub noise_hz: f64,
}

impl Contrast {
    /// Whether the rows show on the copper lines and the oxygen lines are
    /// less like them than `alike`: the oxygen has begun to tell. Far away,
    /// where no rows show, two profiles of noise are unlike each other too.
    pub fn grows_apart(&self, alike: f64) -> bool {
        self.correlation < alike && self.copper_hz > 5.0 * self.noise_hz
    }

    /// Turned over, and by more than noise does.
    fn turned_over(&self) -> bool {
        self.correlation < 0.0
            && self.oxygen_hz > 2.5 * self.noise_hz
            && self.copper_hz > 3.0 * self.noise_hz
    }
}

/// Lines averaged before and after a jump.
const JUMP_LINES: usize = 3;
/// Lines before a jump over which the tip must have kept its height, and the
/// most it may have moved in them.
const STILL_LINES: usize = 9;
const STILL_M: f64 = 1.5e-12;
/// The most heights the tip may rest at within the lines compared for each
/// to get an offset of its own.
const MOST_RESTS: usize = 5;
/// Periods compared at once. Only every second line counts as oxygen or
/// copper, so one period alone is too noisy.
const PERIODS: usize = 2;

/// Periods along the rows a [`StopCheck`] needs before it sees the band.
pub const SIGHT_PERIODS: usize = 4;

/// Judges the lines of one fingerprint as they come. A new one for every scan.
#[derive(Debug, Clone)]
pub struct StopCheck {
    config: StopConfig,
    pixel_m: f64,
    /// Lines in one period along the rows.
    period: usize,
    lines: Vec<Vec<f64>>,
    heights_m: Vec<f64>,
    contrast: Option<Contrast>,
    /// Lines in a row on which the contrast was turned over.
    turned: usize,
}

impl StopCheck {
    /// Lines in one period along the rows.
    pub fn period(&self) -> usize {
        self.period
    }

    /// `pixel_m` is the width of a pixel, `line_spacing_m` the distance
    /// between two lines. An error if the scan is too coarse to show the rows.
    pub fn new(config: StopConfig, pixel_m: f64, line_spacing_m: f64) -> Result<Self, SpmError> {
        let period = (config.along_row_m / line_spacing_m).round();
        let per_row = config.row_spacing_m / pixel_m;
        // A quarter of a period each has to hold a few lines of oxygen and of
        // copper. NaN and 0 end here as well.
        if !(period.is_finite() && per_row.is_finite() && period >= 8.0 && per_row >= 6.0) {
            return Err(SpmError::Workflow(format!(
                "a fingerprint needs 8 lines per {:.0} pm and 6 pixels per {:.0} pm; \
                 this scan has {period:.0} and {per_row:.1}",
                config.along_row_m * 1e12,
                config.row_spacing_m * 1e12,
            )));
        }
        Ok(Self {
            config,
            pixel_m,
            period: period as usize,
            lines: Vec::new(),
            heights_m: Vec::new(),
            contrast: None,
            turned: 0,
        })
    }

    /// Judge the next line, given the frequency shift along it and the height
    /// of the tip. The mean of both directions is less noisy than one.
    pub fn push(&mut self, shift_hz: Vec<f64>, z_m: f64) -> Result<Option<Stop>, SpmError> {
        let width = self.lines.first().map_or(shift_hz.len(), Vec::len);
        if shift_hz.len() != width || shift_hz.iter().any(|v| !v.is_finite()) || !z_m.is_finite() {
            return Err(SpmError::Workflow(format!(
                "a line of a fingerprint needs {width} finite pixels and a height"
            )));
        }
        self.lines.push(shift_hz);
        self.heights_m.push(z_m);

        // The change first: a new tip makes the contrast meaningless.
        if let Some(jump_hz) = self.tip_change() {
            return Ok(Some(Stop::TipChange { jump_hz }));
        }
        self.contrast = self.compare();
        match self.contrast {
            Some(contrast) if contrast.turned_over() => {
                self.turned += 1;
                if self.turned >= self.period {
                    return Ok(Some(Stop::Repulsion {
                        correlation: contrast.correlation,
                    }));
                }
            }
            _ => self.turned = 0,
        }
        Ok(None)
    }

    /// The contrast at the last line, for the log. `None` until four periods
    /// are scanned, and where no band shows.
    pub fn contrast(&self) -> Option<Contrast> {
        self.contrast
    }

    /// Whether the last four periods show a band with bare copper to either
    /// side of it, as a fingerprint is framed. A tilted piece of bare copper
    /// has a dark side too, but that one reaches the end of the lines.
    ///
    /// The stops do not go by this: they take whatever is darkest for the
    /// band. It is for whoever moves the tip, not to move it blind.
    pub fn sees_band(&self) -> bool {
        let Some(from) = self.lines.len().checked_sub(SIGHT_PERIODS * self.period) else {
            return false;
        };
        // From the first dark column to the last, since rows that stand out
        // more than the band does cut it into pieces.
        let columns = column_means(&self.lines[from..]);
        let Some(edge) = dark_below(&columns) else {
            return false;
        };
        let mut dark = (0..columns.len()).filter(|c| columns[*c] < edge);
        let Some(first) = dark.next() else {
            return false;
        };
        let last = dark.next_back().unwrap_or(first);
        // Noise alone has dark columns all over, up to the ends.
        let row = self.pixels(self.config.row_spacing_m);
        let inside = first >= row / 2 && last + row / 2 < columns.len();
        inside && last - first >= row
    }

    fn pixels(&self, m: f64) -> usize {
        (m / self.pixel_m) as usize
    }

    fn compare(&self) -> Option<Contrast> {
        let n = self.lines.len();
        // Enough periods that the edges are clear.
        let recent = &self.lines[n.checked_sub(SIGHT_PERIODS * self.period)?..];
        let band = band(&column_means(recent))?;
        let lines = &recent[recent.len() - PERIODS * self.period..];
        let heights = &self.heights_m[n - lines.len()..];

        // To the middle between two rows.
        let row = self.config.row_spacing_m;
        let rows = ((band.len() as f64 * self.pixel_m - 0.25e-9) / row) as usize;
        let inside = self.pixels(0.25e-9 + rows.clamp(1, self.config.rows.max(1)) as f64 * row);
        let width = lines[0].len();
        let past = (self.config.past_edge_m / self.pixel_m) as isize;
        let left = band.start.saturating_add_signed(-past)..(band.start + inside).min(width);
        let right =
            band.end.saturating_sub(inside)..band.end.saturating_add_signed(past).min(width);
        // Enough for the slow part and something left of it.
        if left.len() < 8 || right.len() < 8 {
            return None;
        }

        let [a, b] = [left, right].map(|columns| self.compare_at(lines, heights, columns));
        let (a, b) = (a?, b?);
        let mean = |of: fn(&Contrast) -> f64| (of(&a) + of(&b)) / 2.0;
        Some(Contrast {
            correlation: mean(|c| c.correlation),
            oxygen_hz: mean(|c| c.oxygen_hz),
            copper_hz: mean(|c| c.copper_hz),
            noise_hz: mean(|c| c.noise_hz),
        })
    }

    fn compare_at(
        &self,
        lines: &[Vec<f64>],
        heights: &[f64],
        columns: Range<usize>,
    ) -> Option<Contrast> {
        let (oxygen, copper) = self.oxygen_and_copper(lines, heights, &columns)?;
        // What is left of each line without its slow part, which the edge of
        // the band and the attraction from farther away make.
        let slow = powers(columns.len(), 4);
        let ripple = |line: usize| -> Option<Vec<f64>> {
            let values = &lines[line][columns.clone()];
            let fit = least_squares(&slow, values)?;
            Some(subtract(values, &combine(&slow, &fit)))
        };
        let ripples = |of: &[usize]| of.iter().map(|l| ripple(*l)).collect::<Option<Vec<_>>>();
        let (on_oxygen, on_copper) = (ripples(&oxygen)?, ripples(&copper)?);
        let (o, cu) = (column_means(&on_oxygen), column_means(&on_copper));

        // Two halves of the same lines differ by noise alone.
        let half = |from: usize| {
            let half: Vec<_> = on_oxygen.iter().skip(from).step_by(2).cloned().collect();
            column_means(&half)
        };
        let between = subtract(&half(0), &half(1));
        let squares = between.iter().map(|v| v * v).sum::<f64>();
        let noise_hz = (squares / between.len() as f64).sqrt() / 2.0;
        Some(Contrast {
            correlation: correlation(&o, &cu)?,
            oxygen_hz: deviation(&o),
            copper_hz: deviation(&cu),
            noise_hz,
        })
    }

    /// Which lines pass over the oxygen atoms and which over the copper
    /// between them: the crests and the troughs of a wave fitted to the mean
    /// of every line. What lies in between belongs to neither.
    ///
    /// A step nearer shifts the mean of all lines after it by more than the
    /// atoms do, so every height the tip rested at gets an offset of its own.
    fn oxygen_and_copper(
        &self,
        lines: &[Vec<f64>],
        heights: &[f64],
        columns: &Range<usize>,
    ) -> Option<(Vec<usize>, Vec<usize>)> {
        let means: Vec<f64> = lines.iter().map(|l| mean(&l[columns.clone()])).collect();
        let phase = |line: usize| TAU * line as f64 / self.period as f64;
        let mut basis = vec![
            (0..lines.len()).map(|l| phase(l).cos()).collect(),
            (0..lines.len()).map(|l| phase(l).sin()).collect(),
        ];
        basis.extend(powers(lines.len(), 3));
        basis.extend(rests(heights));
        let fit = least_squares(&basis, &means)?;
        let wave = combine(&basis[..2], &fit[..2]);
        let edge = 0.6 * fit[0].hypot(fit[1]);

        let lines_where = |keep: &dyn Fn(f64) -> bool| -> Vec<usize> {
            (0..wave.len()).filter(|l| keep(wave[*l])).collect()
        };
        let oxygen = lines_where(&|v| v > edge);
        let copper = lines_where(&|v| v < -edge);
        (oxygen.len() >= 2 && copper.len() >= 2).then_some((oxygen, copper))
    }

    /// The jump of the frequency shift on the bare copper, if the tip made it.
    fn tip_change(&self) -> Option<f64> {
        let n = self.lines.len();
        if n < self.period / 2 + 7 {
            return None;
        }
        // The last lines may be of another tip, so they do not say where the
        // band is.
        let band = band(&column_means(&self.lines[..n - JUMP_LINES]))?;
        let clear = self.pixels(0.45e-9);
        let (left, right) = (band.start.saturating_sub(clear), band.end + clear);
        let width = self.lines[0].len();
        if left + width.saturating_sub(right) <= 10 {
            return None;
        }
        let bare: Vec<f64> = self
            .lines
            .iter()
            .map(|line| {
                let beside = line[..left].iter().chain(line.iter().skip(right));
                let (sum, count) = beside.fold((0.0, 0), |(s, n), v| (s + v, n + 1));
                sum / f64::from(count)
            })
            .collect();

        // The jump at every line before and after which the height stood still.
        let jumps: Vec<(usize, f64)> = (JUMP_LINES..=n - JUMP_LINES)
            .filter(|&at| {
                let around = &self.heights_m[at.saturating_sub(STILL_LINES)..at + JUMP_LINES];
                let high = around.iter().copied().fold(f64::NEG_INFINITY, f64::max);
                let low = around.iter().copied().fold(f64::INFINITY, f64::min);
                high - low < STILL_M
            })
            .map(|at| {
                let after = mean(&bare[at..at + JUMP_LINES]);
                (at, after - mean(&bare[at - JUMP_LINES..at]))
            })
            .collect();
        let (&(at, jump), before) = jumps.split_last()?;
        if at != n - JUMP_LINES || before.len() < 10 {
            return None;
        }
        let before: Vec<f64> = before.iter().map(|(_, jump)| *jump).collect();
        let middle = median(&before);
        let spread: Vec<f64> = before.iter().map(|v| (v - middle).abs()).collect();
        // 1.48 medians of the spread are one standard deviation.
        let noise = 1.48 * median(&spread);
        (jump.abs() > self.config.min_tip_change_hz.max(6.0 * noise)).then_some(jump)
    }
}

/// One column for every height the tip rested at after the first: 1 on its
/// lines and 0 elsewhere. None for a tip that kept one height, and none for
/// one that moved every few lines, whose mean changes as smoothly as the slow
/// part does anyway.
fn rests(heights: &[f64]) -> Vec<Vec<f64>> {
    let mut starts = vec![0];
    for line in 1..heights.len() {
        if (heights[line] - heights[line - 1]).abs() >= STILL_M {
            starts.push(line);
        }
    }
    if starts.len() < 2 || starts.len() > MOST_RESTS {
        return Vec::new();
    }
    starts[1..]
        .iter()
        .enumerate()
        .map(|(rest, from)| {
            let to = starts.get(rest + 2).copied().unwrap_or(heights.len());
            (0..heights.len())
                .map(|line| f64::from(u8::from((*from..to).contains(&line))))
                .collect()
        })
        .collect()
}

/// Halfway between the darkest column and the bare copper.
fn dark_below(columns: &[f64]) -> Option<f64> {
    let mut sorted = columns.to_vec();
    sorted.sort_by(f64::total_cmp);
    let bare = sorted.get(sorted.len() * 9 / 10)?;
    Some((sorted[0] + bare) / 2.0)
}

/// Where the band is: the longest stretch that is darker than halfway between
/// its darkest column and the bare copper. Gaps of up to two columns belong
/// to it.
fn band(columns: &[f64]) -> Option<Range<usize>> {
    let edge = dark_below(columns)?;

    let mut longest: Option<Range<usize>> = None;
    let mut run: Option<Range<usize>> = None;
    for at in (0..columns.len()).filter(|c| columns[*c] < edge) {
        run = match run {
            Some(run) if at - run.end <= 2 => Some(run.start..at + 1),
            _ => Some(at..at + 1),
        };
        if run.as_ref().map(Range::len) > longest.as_ref().map(Range::len) {
            longest.clone_from(&run);
        }
    }
    longest
}

fn mean(values: &[f64]) -> f64 {
    values.iter().sum::<f64>() / values.len() as f64
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    (sorted[(n - 1) / 2] + sorted[n / 2]) / 2.0
}

fn deviation(values: &[f64]) -> f64 {
    let middle = mean(values);
    mean(
        &values
            .iter()
            .map(|v| (v - middle).powi(2))
            .collect::<Vec<_>>(),
    )
    .sqrt()
}

fn correlation(a: &[f64], b: &[f64]) -> Option<f64> {
    let (ma, mb) = (mean(a), mean(b));
    let products: Vec<f64> = a.iter().zip(b).map(|(a, b)| (a - ma) * (b - mb)).collect();
    let r = mean(&products) / (deviation(a) * deviation(b));
    r.is_finite().then_some(r)
}

fn column_means(rows: &[Vec<f64>]) -> Vec<f64> {
    let mut sums = vec![0.0; rows.first().map_or(0, Vec::len)];
    for row in rows {
        sums.iter_mut().zip(row).for_each(|(sum, v)| *sum += v);
    }
    sums.iter_mut().for_each(|sum| *sum /= rows.len() as f64);
    sums
}

fn subtract(a: &[f64], b: &[f64]) -> Vec<f64> {
    a.iter().zip(b).map(|(a, b)| a - b).collect()
}

/// The first `count` powers of a coordinate from -1 to 1 along `n` points.
pub(super) fn powers(n: usize, count: i32) -> Vec<Vec<f64>> {
    let at = |i: usize| 2.0 * i as f64 / (n - 1).max(1) as f64 - 1.0;
    (0..count)
        .map(|power| (0..n).map(|i| at(i).powi(power)).collect())
        .collect()
}

/// The sum of the functions of `basis`, each times its factor.
fn combine(basis: &[Vec<f64>], factors: &[f64]) -> Vec<f64> {
    let mut sum = vec![0.0; basis[0].len()];
    for (function, factor) in basis.iter().zip(factors) {
        sum.iter_mut()
            .zip(function)
            .for_each(|(sum, v)| *sum += factor * v);
    }
    sum
}

/// The factors with which `basis` comes nearest to `values`. `None` if they
/// are not settled by the points there are.
pub(super) fn least_squares(basis: &[Vec<f64>], values: &[f64]) -> Option<Vec<f64>> {
    let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
    let n = basis.len();
    // The normal equations, with the right-hand side as the last column.
    let mut m: Vec<Vec<f64>> = basis
        .iter()
        .map(|f| {
            let row = basis.iter().map(|g| dot(f, g));
            row.chain([dot(f, values)]).collect()
        })
        .collect();
    for i in 0..n {
        let pivot = m[i][i];
        if pivot.is_nan() || pivot < 1e-9 {
            return None;
        }
        m[i].iter_mut().for_each(|v| *v /= pivot);
        let row = m[i].clone();
        for (_, other) in m.iter_mut().enumerate().filter(|(k, _)| *k != i) {
            let factor = other[i];
            other
                .iter_mut()
                .zip(&row)
                .for_each(|(v, r)| *v -= factor * r);
        }
    }
    Some(m.iter().map(|row| row[n]).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIXEL_M: f64 = 0.02e-9;
    /// Lines of one period along the rows at [`PIXEL_M`] between lines.
    const PERIOD: usize = 18;

    /// A fingerprint of six rows on copper, 6 nm wide.
    struct Surface {
        /// How strong the rows show on the oxygen lines: 1 as on copper, and
        /// below 0 where the oxygen repels.
        oxygen: fn(usize) -> f64,
        /// What the tip adds to the frequency shift everywhere.
        tip_hz: fn(usize) -> f64,
        height_m: fn(usize) -> f64,
    }

    impl Default for Surface {
        fn default() -> Self {
            Self {
                oxygen: |_| 1.0,
                tip_hz: |_| 0.0,
                height_m: |_| 0.0,
            }
        }
    }

    /// Noise of 3 mHz, the same in every run.
    fn noise(line: usize, pixel: usize) -> f64 {
        let hash = (line * 7919 + pixel * 104_729 + 13).wrapping_mul(2_654_435_761) % 10_007;
        (hash as f64 / 10_007.0 - 0.5) * 0.01
    }

    impl Surface {
        fn line(&self, line: usize) -> Vec<f64> {
            // 1 on the oxygen atoms and -1 between them.
            let along = (TAU * line as f64 * PIXEL_M / 0.361e-9).cos();
            let rows = 0.15 * ((1.0 + along) / 2.0 * (self.oxygen)(line) + (1.0 - along) / 2.0);
            (0..300)
                .map(|pixel| {
                    let x_nm = pixel as f64 * PIXEL_M * 1e9;
                    // 1 on the band and 0 beside it, the edges as smooth as
                    // a real tip shows them.
                    let step = |from_nm: f64| ((x_nm - from_nm) / 0.5).tanh();
                    let band = (step(1.5) - step(4.5)) / 2.0;
                    let on_band = -2.0 + 0.1 * along - rows * (TAU * (x_nm - 1.5) / 0.51).cos();
                    -10.0 + band * on_band + (self.tip_hz)(line) + noise(line, pixel)
                })
                .collect()
        }

        /// The line a check stops at and why, within 300 lines.
        fn scan(&self) -> Option<(usize, Stop)> {
            let mut check = StopCheck::new(StopConfig::default(), PIXEL_M, PIXEL_M).unwrap();
            (0..300).find_map(|line| {
                let stop = check.push(self.line(line), (self.height_m)(line)).unwrap();
                stop.map(|stop| (line, stop))
            })
        }
    }

    #[test]
    fn repulsion_is_seen_within_three_periods_of_the_oxygen_turning() {
        let surface = Surface {
            oxygen: |line| if line < 150 { 1.0 } else { -0.5 },
            ..Surface::default()
        };
        match surface.scan() {
            Some((line, Stop::Repulsion { correlation })) => {
                assert!((150 + PERIOD..150 + 3 * PERIOD).contains(&line), "{line}");
                assert!(correlation < 0.0);
            }
            other => panic!("{other:?}"),
        }
    }

    /// A step nearer every period shifts all lines by more than the atoms
    /// do, and must not hide which lines are the oxygen ones.
    #[test]
    fn repulsion_is_seen_while_the_tip_steps_nearer() {
        let surface = Surface {
            oxygen: |line| if line < 150 { 1.0 } else { -0.5 },
            tip_hz: |line| (line / PERIOD) as f64 * -0.4,
            height_m: |line| (line / PERIOD) as f64 * -20e-12,
        };
        match surface.scan() {
            Some((line, Stop::Repulsion { .. })) => {
                assert!((150 + PERIOD..150 + 3 * PERIOD).contains(&line), "{line}");
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_tip_that_sees_the_rows_alike_everywhere_never_stops() {
        assert_eq!(Surface::default().scan(), None);
    }

    /// With no contrast on the oxygen lines the correlation is that of noise
    /// and goes below zero now and then.
    #[test]
    fn noise_is_not_taken_for_repulsion() {
        let surface = Surface {
            oxygen: |_| 0.0,
            ..Surface::default()
        };
        assert_eq!(surface.scan(), None);
    }

    #[test]
    fn a_jump_on_bare_copper_at_one_height_is_a_change_of_the_tip() {
        let surface = Surface {
            tip_hz: |line| if line < 120 { 0.0 } else { 0.4 },
            ..Surface::default()
        };
        match surface.scan() {
            Some((line, Stop::TipChange { jump_hz })) => {
                assert!((120..125).contains(&line), "{line}");
                assert!(jump_hz > 0.0);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_jump_that_comes_with_a_step_nearer_is_not_the_tip() {
        let surface = Surface {
            tip_hz: |line| (line / 36) as f64 * -0.4,
            height_m: |line| (line / 36) as f64 * -10e-12,
            ..Surface::default()
        };
        assert_eq!(surface.scan(), None);
    }

    #[test]
    fn a_band_is_seen_only_with_copper_on_both_sides() {
        let seen = |line: fn(usize) -> Vec<f64>| {
            let mut check = StopCheck::new(StopConfig::default(), PIXEL_M, PIXEL_M).unwrap();
            for l in 0..4 * PERIOD {
                assert!(!check.sees_band(), "before four periods");
                check.push(line(l), 0.0).unwrap();
            }
            check.sees_band()
        };
        assert!(seen(|l| Surface::default().line(l)));
        // Bare copper that slopes by 0.3 Hz over the line.
        assert!(!seen(|l| {
            let slope = |pixel: usize| -10.0 - pixel as f64 * 1e-3 + noise(l, pixel);
            (0..300).map(slope).collect()
        }));
        assert!(!seen(|l| (0..300)
            .map(|pixel| -10.0 + noise(l, pixel))
            .collect()));
    }

    #[test]
    fn a_scan_too_coarse_for_the_rows_is_refused() {
        assert!(StopCheck::new(StopConfig::default(), PIXEL_M, 0.1e-9).is_err());
        assert!(StopCheck::new(StopConfig::default(), 0.1e-9, PIXEL_M).is_err());
        assert!(StopCheck::new(StopConfig::default(), PIXEL_M, 0.0).is_err());
    }

    #[test]
    fn a_line_with_missing_pixels_is_an_error() {
        let mut check = StopCheck::new(StopConfig::default(), PIXEL_M, PIXEL_M).unwrap();
        check.push(vec![0.0; 300], 0.0).unwrap();
        assert!(check.push(vec![0.0; 299], 0.0).is_err());
        assert!(check.push(vec![f64::NAN; 300], 0.0).is_err());
    }
}
