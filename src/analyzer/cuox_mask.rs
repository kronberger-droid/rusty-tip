//! A per-pixel map of the CuOx rows in a topography frame of Cu(110).
//!
//! A pixel is on a row when it lies lower than the bare Cu on *both* sides of
//! it, by a depth that fits CuOx. A step edge or a tilt is lower on one side
//! only, so neither needs a segmentation of its own.

use std::collections::HashMap;

use ndarray::Array2;
use rayon::prelude::*;

/// Distance between neighbouring rows of the (2x1) reconstruction.
const ROW_SPACING_NM: f64 = 0.51;
/// Height above its surroundings from which a spot is an adsorbate.
const ADSORBATE_PM: f64 = 30.0;

/// What the map says about one pixel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaskPixel {
    Row,
    NoRow,
    /// Not scanned, so nothing is known.
    Unknown,
}

/// One connected piece of row.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct RowRegion {
    /// Centre in pixels, `(row, column)`.
    pub centre_px: (f64, f64),
    /// Both ends of the straight line closest to its middle, as `centre_px`.
    pub middle_px: [(f64, f64); 2],
    pub width_nm: f64,
    pub length_nm: f64,
    /// How far it lies below the bare Cu beside it.
    pub depth_pm: f64,
    /// Depth over its spread along the row.
    pub contrast: f64,
}

pub struct RowMask {
    pub pixels: Array2<MaskPixel>,
    /// Direction across the rows, from the image's y axis (as `CuoxRowDetector`):
    /// 0 for horizontal rows, 90 for vertical ones.
    pub angle_deg: f64,
    pub rows: Vec<RowRegion>,
    /// Whether the scan lines were aligned to each other.
    pub lines_aligned: bool,
    /// The levelled frame the map was made from, in pm.
    pub levelled_pm: Array2<f32>,
}

/// Finds CuOx rows. The limits were set on 70 scans, most at -200 mV and 100 pA,
/// with Cu and O tips. Other setpoints change the depth, and a CO tip shows the
/// rows higher than the Cu, so it finds none.
#[derive(Debug, Clone)]
pub struct CuoxMaskFinder {
    /// Accepted depth in pm, between the atomic rows and not their mean.
    pub depth_pm: (f64, f64),
    /// A row is followed down to this depth once it is found.
    pub follow_depth_pm: f64,
    /// Accepted width in nm. The lower end is three atomic rows.
    pub width_nm: (f64, f64),
    pub min_length_nm: f64,
    pub min_contrast: f64,
}

impl Default for CuoxMaskFinder {
    fn default() -> Self {
        Self {
            depth_pm: (8.0, 60.0),
            follow_depth_pm: 5.0,
            width_nm: (3.0 * ROW_SPACING_NM, 12.0),
            min_length_nm: 4.0,
            min_contrast: 3.0,
        }
    }
}

impl CuoxMaskFinder {
    /// `z_m` is the topography in metres, NaN where it was not scanned, and
    /// `size_m` the frame's width and height.
    pub fn find(&self, z_m: &Array2<f32>, size_m: [f64; 2]) -> RowMask {
        let plain = Frame::new(z_m, size_m);
        let aligned = plain.align_lines();
        // Aligning removes line offsets, but also rows that run along the scan
        // lines, so both are tried.
        let (a, b) = rayon::join(|| self.find_in(&plain), || self.find_in(&aligned));
        let (found, frame, lines_aligned) = if a.score > b.score {
            (a, plain, false)
        } else {
            (b, aligned, true)
        };
        let pixels = Array2::from_shape_fn(frame.z.dim(), |(r, c)| {
            if !frame.z[[r, c]].is_finite() {
                MaskPixel::Unknown
            } else if found.grid.contains(&frame, r, c, &found.on_row) {
                MaskPixel::Row
            } else {
                MaskPixel::NoRow
            }
        });
        RowMask {
            pixels,
            angle_deg: found.grid.angle_deg,
            rows: found.regions,
            lines_aligned,
            levelled_pm: frame.z.mapv(|v| v as f32),
        }
    }

    fn find_in(&self, frame: &Frame) -> Found {
        let angle = self.best_angle(frame);
        let grid = Grid::sample(frame, angle, 0.1)
            // Split in two, which together smooth 0.1 nm across the rows.
            .smooth(0.07, 0.1)
            .remove_adsorbates(self.min_length_nm)
            .smooth(0.07, 1.2)
            .open_across();
        let troughs: Vec<Vec<Trough>> = (0..grid.n_along)
            .into_par_iter()
            .map(|t| self.troughs(&grid, t, true))
            .collect();
        self.collect_regions(frame, grid, &troughs)
    }

    /// The angle at which the rows add up to the most.
    fn best_angle(&self, frame: &Frame) -> f64 {
        let score = |angle: f64, step: f64| {
            let grid = Grid::sample(frame, angle, step)
                .smooth(0.1, 3.0)
                .open_across();
            // Smoothed over 3 nm, so a line every 1.5 nm is enough.
            (0..grid.n_along)
                .step_by((1.5 / step) as usize)
                .flat_map(|t| self.troughs(&grid, t, false))
                .map(|t| t.depth * t.depth * t.width() as f64)
                .sum::<f64>()
                * step
                * step
        };
        let best = |angles: Vec<f64>, step: f64| {
            angles
                .into_par_iter()
                .map(|a| (score(a, step), a))
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map_or(0.0, |(_, a)| a)
        };
        let coarse = best((0..90).map(|i| f64::from(i) * 2.0).collect(), 0.2);
        best(
            (-8..=8).map(|i| coarse + f64::from(i) * 0.25).collect(),
            0.2,
        )
        .rem_euclid(180.0)
    }

    /// The troughs along one line across the rows, best first, not overlapping.
    /// With `cut_off`, also those that the frame cuts off on one side.
    fn troughs(&self, grid: &Grid, t: usize, cut_off: bool) -> Vec<Trough> {
        let n = grid.n_across;
        let cells = |nm: f64| ((nm / grid.step_nm).round() as usize).max(1);
        let (side, gap) = (cells(1.0), cells(0.2));
        let mut sum = vec![0.0; n + 1];
        let mut count = vec![0usize; n + 1];
        for u in 0..n {
            let v = grid.z[t * n + u];
            sum[u + 1] = sum[u] + if v.is_finite() { v } else { 0.0 };
            count[u + 1] = count[u] + usize::from(v.is_finite());
        }
        let mean = |lo: usize, hi: usize| {
            let k = count[hi] - count[lo];
            (k * 4 >= (hi - lo) * 3 && k > 0).then(|| (sum[hi] - sum[lo]) / k as f64)
        };

        let mut found = Vec::new();
        let mut width = cells(self.width_nm.0);
        while width <= cells(self.width_nm.1) {
            for lo in 0..(n + 1).saturating_sub(width) {
                let hi = lo + width;
                let left = (lo >= gap + side).then(|| mean(lo - gap - side, lo - gap));
                let right = (hi + gap + side <= n).then(|| mean(hi + gap, hi + gap + side));
                // A row cut off by the frame has Cu on one side only.
                let (copper, whole) = match (left.flatten(), right.flatten()) {
                    (Some(l), Some(r)) => (l.min(r), true),
                    (Some(one), None) | (None, Some(one)) if cut_off => (one, false),
                    _ => continue,
                };
                let Some(centre) = mean(lo, hi) else {
                    continue;
                };
                let depth = copper - centre;
                if (self.follow_depth_pm..=self.depth_pm.1).contains(&depth) {
                    found.push(Trough {
                        lo,
                        hi,
                        depth,
                        copper,
                        whole,
                    });
                }
            }
            width += (width / 8).max(1);
        }
        // Cut-off ones last: with one side to go by, a wide one through a row and
        // on to the border would win over the row itself.
        found
            .sort_unstable_by(|a, b| (b.whole.cmp(&a.whole)).then(b.score().total_cmp(&a.score())));
        let mut taken = vec![false; n];
        let part = cells(0.5);
        found.retain(|t| {
            // Every part of it has to be low, or it spans two rows and the Cu
            // between them, or a terrace that bends down towards a step.
            let low_throughout = || {
                (t.lo..t.hi)
                    .step_by(part)
                    .filter_map(|a| mean(a, (a + part).min(t.hi)))
                    .all(|v| t.copper - v >= 0.4 * t.depth)
            };
            // Beside a row the Cu is level at once. Beside a slope or a step it
            // goes on rising.
            let level = |near: Option<f64>, far: Option<f64>| match (near, far) {
                (Some(near), Some(far)) => far - near <= 0.2 * t.depth + 1.0,
                _ => true,
            };
            let window = |lo: Option<usize>| {
                lo.filter(|lo| lo + side <= n)
                    .and_then(|lo| mean(lo, lo + side))
            };
            let level_beside = || {
                level(
                    window(t.lo.checked_sub(gap + side)),
                    window(t.lo.checked_sub(gap + 2 * side)),
                ) && level(window(Some(t.hi + gap)), window(Some(t.hi + gap + side)))
            };
            let free = !taken[t.lo]
                && !taken[t.hi - 1]
                && !taken[t.lo..t.hi].contains(&true)
                && low_throughout()
                && level_beside();
            if free {
                taken[t.lo..t.hi].fill(true);
            }
            free
        });
        found
    }

    fn collect_regions(&self, frame: &Frame, grid: Grid, troughs: &[Vec<Trough>]) -> Found {
        let n = grid.n_across;
        let mut depth = vec![0.0f64; n * grid.n_along];
        let mut whole = vec![false; depth.len()];
        for (t, line) in troughs.iter().enumerate() {
            for trough in line {
                let cells = t * n + trough.lo..t * n + trough.hi;
                depth[cells.clone()].fill(trough.depth);
                whole[cells].fill(trough.whole);
            }
        }
        let depth = grid.majority_along(&depth, 2.0);
        let mut on_row = vec![false; depth.len()];
        let mut seen = vec![false; depth.len()];
        let (mut regions, mut score) = (Vec::new(), 0.0);
        for start in 0..depth.len() {
            if seen[start] || depth[start] == 0.0 {
                continue;
            }
            seen[start] = true;
            let mut cells = vec![start];
            let mut next = 0;
            while next < cells.len() {
                let here = depth[cells[next]];
                let (t, u) = (cells[next] / n, cells[next] % n);
                next += 1;
                for (dt, du) in [(0, 1), (0, -1), (1, 0), (-1, 0)] {
                    let (Some(t), Some(u)) = (t.checked_add_signed(dt), u.checked_add_signed(du))
                    else {
                        continue;
                    };
                    if t >= grid.n_along || u >= n || seen[t * n + u] {
                        continue;
                    }
                    // A jump in depth is where a row meets something else, such
                    // as the foot of a step.
                    let there = depth[t * n + u];
                    if there > 0.0 && here.max(there) < 1.5 * here.min(there) {
                        seen[t * n + u] = true;
                        cells.push(t * n + u);
                    }
                }
            }
            // Smoothing along the row carries it past its end, where the depth
            // falls off: the end is at half depth.
            let typical = median(cells.iter().map(|&c| depth[c]).collect());
            cells.retain(|&c| depth[c] >= 0.5 * typical);
            if let Some(region) = self.accept(frame, &grid, &cells, &depth) {
                let whole = cells.iter().filter(|&&c| whole[c]).count();
                if 2 * whole > cells.len() {
                    score += region.contrast * (region.length_nm * region.width_nm).sqrt();
                }
                regions.push(region);
                for c in cells {
                    on_row[c] = true;
                }
            }
        }
        // Cut-off rows alone say nothing: the angle came from the whole ones,
        // and a frame that bends at its border looks the same.
        if score == 0.0 {
            regions.clear();
            on_row.fill(false);
        }
        Found {
            grid,
            on_row,
            regions,
            score,
        }
    }

    fn accept(
        &self,
        frame: &Frame,
        grid: &Grid,
        cells: &[usize],
        depth: &[f64],
    ) -> Option<RowRegion> {
        let n = cells.len() as f64;
        // Cells of each line across the row, and the sum of their places in it.
        let mut lines: HashMap<usize, (f64, f64)> = HashMap::new();
        for c in cells {
            let line = lines.entry(c / grid.n_across).or_default();
            line.0 += 1.0;
            line.1 += (c % grid.n_across) as f64;
        }
        let length_nm = lines.len() as f64 * grid.step_nm;
        let width_nm = n * grid.step_nm / lines.len() as f64;
        let typical = median(cells.iter().map(|&c| depth[c]).collect());
        let spread = median(cells.iter().map(|&c| (depth[c] - typical).abs()).collect());
        // One pm stands in for the noise of a row that is perfectly even.
        let contrast = typical / (1.5 * spread + 1.0);
        let fits = length_nm >= self.min_length_nm
            && width_nm >= self.width_nm.0
            && (self.depth_pm.0..=self.depth_pm.1).contains(&typical)
            && contrast >= self.min_contrast;
        let (t, u) = cells.iter().fold((0.0, 0.0), |(t, u), c| {
            (
                t + (c / grid.n_across) as f64 / n,
                u + (c % grid.n_across) as f64 / n,
            )
        });
        // A bent row, or one a little off the common angle, has its middle
        // elsewhere than on a line through the centre at that angle.
        let middles = || lines.iter().map(|(&t, (n, u))| (t as f64, u / n));
        let count = lines.len() as f64;
        let mean_t = middles().map(|(t, _)| t).sum::<f64>() / count;
        let mean_u = middles().map(|(_, u)| u).sum::<f64>() / count;
        let var = middles().map(|(t, _)| (t - mean_t).powi(2)).sum::<f64>();
        let slope = middles()
            .map(|(t, u)| (t - mean_t) * (u - mean_u))
            .sum::<f64>()
            / var.max(1.0);
        let end = |t: f64| grid.to_pixel(frame, t, mean_u + slope * (t - mean_t));
        let first = middles().map(|(t, _)| t).fold(f64::INFINITY, f64::min);
        let last = middles().map(|(t, _)| t).fold(0.0, f64::max);
        fits.then(|| RowRegion {
            centre_px: grid.to_pixel(frame, t, u),
            middle_px: [end(first), end(last)],
            width_nm,
            length_nm,
            depth_pm: typical,
            contrast,
        })
    }
}

struct Found {
    grid: Grid,
    on_row: Vec<bool>,
    regions: Vec<RowRegion>,
    score: f64,
}

struct Trough {
    lo: usize,
    hi: usize,
    depth: f64,
    /// Height of the bare Cu beside it, the lower side.
    copper: f64,
    /// Cu on both sides of it.
    whole: bool,
}

impl Trough {
    fn width(&self) -> usize {
        self.hi - self.lo
    }

    /// Largest when the window is exactly as wide as the row.
    fn score(&self) -> f64 {
        self.depth * (self.width() as f64).sqrt()
    }
}

/// The frame in pm, levelled, with the size of a pixel in nm.
struct Frame {
    z: Array2<f64>,
    dy: f64,
    dx: f64,
}

impl Frame {
    fn new(z_m: &Array2<f32>, size_m: [f64; 2]) -> Self {
        let (rows, cols) = z_m.dim();
        let mut frame = Self {
            z: z_m.mapv(|v| f64::from(v) * 1e12),
            dy: size_m[1] * 1e9 / rows as f64,
            dx: size_m[0] * 1e9 / cols as f64,
        };
        frame.level();
        frame
    }

    /// Subtracts the plane through the largest part of the frame that lies on one.
    fn level(&mut self) {
        let points: Vec<(f64, f64, f64)> = self
            .z
            .indexed_iter()
            .step_by(7)
            .filter(|(_, v)| v.is_finite())
            .map(|((r, c), &v)| (r as f64, c as f64, v))
            .collect();
        let at = |p: [f64; 3], r: f64, c: f64| p[0] + p[1] * r + p[2] * c;
        // Starts from the typical slope over 1 nm, which a step hardly changes,
        // while a fit to all points would tilt the terraces to bridge it.
        let slope = |dr: usize, dc: usize| {
            let (rows, cols) = self.z.dim();
            let rise = (self.z.indexed_iter().step_by(7))
                .filter(|((r, c), _)| r + dr < rows && c + dc < cols)
                .map(|((r, c), v)| self.z[[r + dr, c + dc]] - v)
                .filter(|d| d.is_finite())
                .collect();
            median(rise) / (dr + dc) as f64
        };
        let pixels = |size: f64| ((1.0 / size).round() as usize).max(1);
        let mut plane = [0.0, slope(pixels(self.dy), 0), slope(0, pixels(self.dx))];
        plane[0] = median(
            points
                .iter()
                .map(|&(r, c, v)| v - at(plane, r, c))
                .collect(),
        );
        for _ in 0..10 {
            let off = |&(r, c, v): &(f64, f64, f64)| (v - at(plane, r, c)).abs();
            let limit = 1.5 * median(points.iter().map(off).collect()) + 1e-6;
            let near: Vec<_> = points.iter().copied().filter(|p| off(p) < limit).collect();
            match fit_plane(&near) {
                Some(p) => plane = p,
                None => break,
            }
        }
        for ((r, c), v) in self.z.indexed_iter_mut() {
            *v -= at(plane, r as f64, c as f64);
        }
    }

    /// Takes out the offset between neighbouring lines (median of differences).
    fn align_lines(&self) -> Self {
        let mut z = self.z.clone();
        let mut offset = 0.0;
        let mut last: Option<usize> = None;
        for r in 0..z.nrows() {
            if !self.z.row(r).iter().any(|v| v.is_finite()) {
                continue;
            }
            if let Some(last) = last {
                offset += median(
                    (self.z.row(r).iter().zip(self.z.row(last)))
                        .map(|(a, b)| a - b)
                        .filter(|d| d.is_finite())
                        .collect(),
                );
            }
            last = Some(r);
            z.row_mut(r).mapv_inplace(|v| v - offset);
        }
        let mut frame = Self { z, ..*self };
        frame.level();
        frame
    }
}

/// The frame turned so that rows run along one axis. Cells outside the frame
/// are NaN.
struct Grid {
    z: Vec<f64>,
    n_across: usize,
    n_along: usize,
    step_nm: f64,
    angle_deg: f64,
    /// Sine and cosine of the angle.
    turn: (f64, f64),
}

impl Grid {
    fn sample(frame: &Frame, angle_deg: f64, step_nm: f64) -> Self {
        let (rows, cols) = frame.z.dim();
        let (h, w) = (rows as f64 * frame.dy, cols as f64 * frame.dx);
        let (s, c) = angle_deg.to_radians().sin_cos();
        let cells = |nm: f64| (nm / step_nm).ceil() as usize + 1;
        let n_across = cells(h * c.abs() + w * s.abs());
        let n_along = cells(h * s.abs() + w * c.abs());
        // Each cell averages the pixels that fall into it.
        let mut sum = vec![0.0; n_across * n_along];
        let mut count = vec![0u32; sum.len()];
        let mut grid = Self {
            z: Vec::new(),
            n_across,
            n_along,
            step_nm,
            angle_deg,
            turn: (s, c),
        };
        for ((r, col), &v) in frame.z.indexed_iter() {
            if v.is_finite() {
                let cell = grid.cell(frame, r, col);
                sum[cell] += v;
                count[cell] += 1;
            }
        }
        grid.z = sum
            .iter()
            .zip(&count)
            .map(|(s, &k)| if k > 0 { s / f64::from(k) } else { f64::NAN })
            .collect();
        grid
    }

    fn cell(&self, frame: &Frame, r: usize, c: usize) -> usize {
        let (rows, cols) = frame.z.dim();
        let y = (r as f64 + 0.5 - rows as f64 / 2.0) * frame.dy;
        let x = (c as f64 + 0.5 - cols as f64 / 2.0) * frame.dx;
        let (sin, cos) = self.turn;
        let cell =
            |nm: f64, n: usize| ((nm / self.step_nm + n as f64 / 2.0).max(0.0) as usize).min(n - 1);
        cell(x * cos - y * sin, self.n_along) * self.n_across
            + cell(y * cos + x * sin, self.n_across)
    }

    fn contains(&self, frame: &Frame, r: usize, c: usize, cells: &[bool]) -> bool {
        cells[self.cell(frame, r, c)]
    }

    fn to_pixel(&self, frame: &Frame, t: f64, u: f64) -> (f64, f64) {
        let (rows, cols) = frame.z.dim();
        let along = (t + 0.5 - self.n_along as f64 / 2.0) * self.step_nm;
        let across = (u + 0.5 - self.n_across as f64 / 2.0) * self.step_nm;
        let (sin, cos) = self.turn;
        let y = across * cos - along * sin;
        let x = across * sin + along * cos;
        (
            y / frame.dy + rows as f64 / 2.0 - 0.5,
            x / frame.dx + cols as f64 / 2.0 - 0.5,
        )
    }

    /// Takes out what is bright and narrower than the row spacing (a grey
    /// opening), so that the depth is the one between the atomic rows. An O tip
    /// shows their tops almost as high as the Cu.
    fn open_across(mut self) -> Self {
        let reach = ((0.6 * ROW_SPACING_NM / self.step_nm).round() as usize).max(1);
        let n = self.n_across;
        for line in self.z.chunks_exact_mut(n) {
            for pick in [f64::min, f64::max] {
                let old = line.to_vec();
                for (u, v) in line.iter_mut().enumerate().filter(|(_, v)| v.is_finite()) {
                    // `min` and `max` skip NaN.
                    *v = old[u.saturating_sub(reach)..(u + reach + 1).min(n)]
                        .iter()
                        .copied()
                        .fold(f64::NAN, pick);
                }
            }
        }
        self
    }

    /// Takes out adsorbates: what is shorter along the rows than `length_nm` and
    /// stands out by more than `ADSORBATE_PM`. The Cu beside one is low against
    /// it, like a row. Lower bumps stay, since levelling those too would join
    /// the dark dots on the Cu.
    fn remove_adsorbates(mut self, length_nm: f64) -> Self {
        let reach = ((0.5 * length_nm / self.step_nm).round() as usize).max(1);
        let (n, m) = (self.n_across, self.n_along);
        let before = self.z.clone();
        for pick in [f64::min, f64::max] {
            let old = self.z.clone();
            for (i, v) in self.z.iter_mut().enumerate().filter(|(_, v)| v.is_finite()) {
                let (t, u) = (i / n, i % n);
                // `min` and `max` skip NaN.
                *v = (t.saturating_sub(reach)..(t + reach + 1).min(m))
                    .map(|t| old[t * n + u])
                    .fold(f64::NAN, pick);
            }
        }
        for (v, before) in self.z.iter_mut().zip(before) {
            if before - *v <= ADSORBATE_PM {
                *v = before;
            }
        }
        self
    }

    /// Along the rows, sets each cell to what most cells within `reach_nm` are:
    /// off a row (0), or on one with their typical depth. Takes out short bars
    /// and fills short gaps, but leaves slanted edges and row ends in place.
    fn majority_along(&self, depth: &[f64], reach_nm: f64) -> Vec<f64> {
        let reach = (reach_nm / self.step_nm).round() as usize;
        (0..depth.len())
            .into_par_iter()
            .map(|i| {
                let (t, u) = (i / self.n_across, i % self.n_across);
                if !self.z[i].is_finite() {
                    return 0.0;
                }
                let near = (t.saturating_sub(reach)..(t + reach + 1).min(self.n_along))
                    .map(|t| t * self.n_across + u)
                    .filter(|&c| self.z[c].is_finite());
                median(near.map(|c| depth[c]).collect())
            })
            .collect()
    }

    /// Gaussian smoothing, weakly across the rows and strongly along them.
    /// Empty cells inside the frame are filled, those outside stay NaN.
    fn smooth(mut self, across_nm: f64, along_nm: f64) -> Self {
        let (n, m) = (self.n_across, self.n_along);
        // Where the frame is: cells with data nearby, so a few empty ones
        // between the pixels do not count as outside.
        let near = |z: &[f64], t: usize, u: usize| {
            (t.saturating_sub(1)..(t + 2).min(m))
                .any(|t| (u.saturating_sub(1)..(u + 2).min(n)).any(|u| z[t * n + u].is_finite()))
        };
        let inside: Vec<bool> = (0..n * m).map(|i| near(&self.z, i / n, i % n)).collect();
        let weight: Vec<f64> = self
            .z
            .iter()
            .map(|v| f64::from(u8::from(v.is_finite())))
            .collect();
        let value: Vec<f64> = self
            .z
            .iter()
            .map(|v| if v.is_finite() { *v } else { 0.0 })
            .collect();
        let blur = |data: Vec<f64>| {
            let data = blur_axis(&data, m, n, 1, n, across_nm / self.step_nm);
            blur_axis(&data, n, m, n, 1, along_nm / self.step_nm)
        };
        let (value, weight) = (blur(value), blur(weight));
        for (i, v) in self.z.iter_mut().enumerate() {
            *v = if inside[i] && weight[i] > 1e-6 {
                value[i] / weight[i]
            } else {
                f64::NAN
            };
        }
        self
    }
}

/// Blurs `lines` lines of `len` values each, `step` apart within a line.
fn blur_axis(
    data: &[f64],
    lines: usize,
    len: usize,
    step: usize,
    line_step: usize,
    sigma: f64,
) -> Vec<f64> {
    let reach = (3.0 * sigma).ceil() as usize;
    let kernel: Vec<f64> = (0..=reach)
        .map(|i| (-0.5 * (i as f64 / sigma).powi(2)).exp())
        .collect();
    let mut out = vec![0.0; data.len()];
    for line in 0..lines {
        for i in 0..len {
            let at = |i: usize| data[line * line_step + i * step];
            let mut v = kernel[0] * at(i);
            for (d, k) in kernel.iter().enumerate().skip(1) {
                if i >= d {
                    v += k * at(i - d);
                }
                if i + d < len {
                    v += k * at(i + d);
                }
            }
            out[line * line_step + i * step] = v;
        }
    }
    out
}

fn median(mut values: Vec<f64>) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mid = values.len() / 2;
    *values.select_nth_unstable_by(mid, f64::total_cmp).1
}

/// Least squares for `v = p0 + p1 * r + p2 * c`.
fn fit_plane(points: &[(f64, f64, f64)]) -> Option<[f64; 3]> {
    let mut m = [[0.0; 4]; 3];
    for &(r, c, v) in points {
        let basis = [1.0, r, c];
        for i in 0..3 {
            for j in 0..3 {
                m[i][j] += basis[i] * basis[j];
            }
            m[i][3] += basis[i] * v;
        }
    }
    for i in 0..3 {
        let pivot = m[i][i];
        if pivot.abs() < 1e-9 {
            return None;
        }
        m[i].iter_mut().for_each(|v| *v /= pivot);
        let row = m[i];
        for (k, other) in m.iter_mut().enumerate() {
            if k != i {
                let f = other[i];
                other.iter_mut().zip(row).for_each(|(o, v)| *o -= f * v);
            }
        }
    }
    Some([m[0][3], m[1][3], m[2][3]])
}

#[cfg(test)]
mod tests {
    use super::*;

    const N: usize = 200;
    const SIZE_NM: f64 = 25.0;

    /// A frame of heights in pm, from a function of the position in nm. With
    /// 2 pm of noise that is the same in every run.
    fn frame(height: impl Fn(f64, f64) -> f64) -> Array2<f32> {
        let mut seed = 1u64;
        Array2::from_shape_fn((N, N), |(r, c)| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let noise = ((seed >> 33) as f64 / f64::from(1u32 << 31) - 0.5) * 4.0;
            let nm = |i: usize| (i as f64 + 0.5) * SIZE_NM / N as f64;
            ((height(nm(r), nm(c)) + noise) * 1e-12) as f32
        })
    }

    fn find(z: &Array2<f32>) -> RowMask {
        CuoxMaskFinder::default().find(z, [SIZE_NM * 1e-9; 2])
    }

    /// Share of the pixels where the mask agrees.
    fn agreement(found: &RowMask, on_row: impl Fn(f64, f64) -> bool) -> f64 {
        let nm = |i: usize| (i as f64 + 0.5) * SIZE_NM / N as f64;
        let same = found
            .pixels
            .indexed_iter()
            .filter(|((r, c), p)| (**p == MaskPixel::Row) == on_row(nm(*r), nm(*c)))
            .count();
        same as f64 / (N * N) as f64
    }

    #[test]
    fn rows_of_different_width_are_found_at_any_angle() {
        for angle in [0.0f64, 30.0, 90.0, 140.0] {
            let (s, c) = angle.to_radians().sin_cos();
            let on_row = |y: f64, x: f64| {
                let p = (y - 12.5) * c + (x - 12.5) * s;
                (-6.0..-3.0).contains(&p) || (3.0..8.0).contains(&p)
            };
            let found = find(&frame(|y, x| if on_row(y, x) { -45.0 } else { 0.0 }));
            let off = (found.angle_deg - angle).rem_euclid(180.0);
            assert!(off.min(180.0 - off) < 1.5, "{angle}: {}", found.angle_deg);
            assert_eq!(found.rows.len(), 2, "{angle}");
            assert!(agreement(&found, on_row) > 0.95, "{angle}");
        }
    }

    #[test]
    fn bright_atomic_rows_do_not_hide_the_row_of_an_o_tip() {
        let on_row = |_: f64, x: f64| (10.0..13.0).contains(&x);
        let found = find(&frame(|y, x| {
            let ripple = (std::f64::consts::TAU * x / ROW_SPACING_NM).cos();
            if on_row(y, x) {
                -10.0 + 10.0 * ripple
            } else {
                0.0
            }
        }));
        assert_eq!(found.rows.len(), 1);
        assert!(agreement(&found, on_row) > 0.95);
    }

    #[test]
    fn a_row_that_ends_in_the_frame_is_marked_up_to_its_end() {
        let on_row = |y: f64, x: f64| (10.0..13.0).contains(&x) && y < 14.0;
        let found = find(&frame(|y, x| if on_row(y, x) { -45.0 } else { 0.0 }));
        assert_eq!(found.rows.len(), 1);
        assert!((found.rows[0].length_nm - 14.0).abs() < 1.0);
        assert!(agreement(&found, on_row) > 0.97);
    }

    #[test]
    fn a_frame_without_rows_gives_an_empty_mask() {
        let empty: [fn(f64, f64) -> f64; 4] = [
            |_, _| 0.0,
            |y, x| 20.0 * x - 35.0 * y,
            // A Cu step, sharp and with the terrace bending towards it.
            |y, x| if x + 0.3 * y > 15.0 { 128.0 } else { 0.0 },
            |_, x| {
                if x > 15.0 {
                    128.0
                } else {
                    -60.0 * ((x - 15.0) / 5.0).exp()
                }
            },
        ];
        for (i, height) in empty.into_iter().enumerate() {
            let found = find(&frame(height));
            assert!(found.rows.is_empty(), "{i}: {:?}", found.rows);
            assert!(!found.pixels.iter().any(|p| *p == MaskPixel::Row), "{i}");
        }
    }

    #[test]
    fn rows_are_found_despite_tilt_line_offsets_and_a_step() {
        let on_row = |_: f64, x: f64| (4.0..7.0).contains(&x);
        let found = find(&frame(|y, x| {
            let line = 40.0 * (y * 37.0).sin();
            let step = if x > 17.0 { 128.0 } else { 0.0 };
            let row = if on_row(y, x) { -45.0 } else { 0.0 };
            row + step + line + 8.0 * x - 12.0 * y
        }));
        assert_eq!(found.rows.len(), 1);
        assert!(agreement(&found, on_row) > 0.95);
    }

    #[test]
    fn the_cu_between_an_adsorbate_and_the_border_is_no_row() {
        let on_row = |_: f64, x: f64| (6.0..9.0).contains(&x);
        let found = find(&frame(|y, x| {
            let bright = (10.8..13.2).contains(&y) && (17.0..20.0).contains(&x);
            match (bright, on_row(y, x)) {
                (true, _) => 80.0,
                (_, true) => -45.0,
                _ => 0.0,
            }
        }));
        assert_eq!(found.rows.len(), 1, "{:?}", found.rows);
        assert!(agreement(&found, on_row) > 0.95);
    }

    #[test]
    fn lines_that_were_not_scanned_are_unknown() {
        let mut z = frame(|_, x| {
            if (10.0..13.0).contains(&x) {
                -45.0
            } else {
                0.0
            }
        });
        z.slice_mut(ndarray::s![120.., ..]).fill(f32::NAN);
        let found = find(&z);
        assert_eq!(found.rows.len(), 1);
        assert_eq!(found.pixels[[60, 92]], MaskPixel::Row);
        assert_eq!(found.pixels[[60, 20]], MaskPixel::NoRow);
        assert!(
            found
                .pixels
                .rows()
                .into_iter()
                .skip(120)
                .flatten()
                .all(|p| *p == MaskPixel::Unknown)
        );
        let nothing = find(&Array2::from_elem((N, N), f32::NAN));
        assert!(nothing.rows.is_empty());
    }
}
