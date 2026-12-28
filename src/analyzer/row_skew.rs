//! How far the rows of a band are turned against the slow axis of a scan.
//!
//! Every line that crosses the band carries the rows as a wave of their
//! spacing, whatever the height of the tip and whichever of the rows and the
//! gaps is the brighter. Where that wave sits on a line is its phase, and
//! rows that are turned against the slow axis move it by the same amount
//! from every line to the next.
//!
//! Only the lines themselves are used, each along the fast axis, so what
//! comes out is the turn as the scan saw it: that of the frame and that of
//! the drift while it was scanned.

use std::f64::consts::TAU;
use std::ops::Range;

use super::fingerprint::{least_squares, powers};

/// The turn of the rows, and how sure it is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RowSkew {
    /// The angle between the rows and the slow axis. Positive when the rows
    /// move toward higher pixels from a line to the next one scanned.
    pub angle_deg: f64,
    /// How well the lines agree on it: 1 if all pairs of lines say the same,
    /// near 0 where no rows show.
    pub coherence: f64,
}

/// The wave of the rows on one line: `(cos, sin)` of where it sits, as long
/// as the wave is high.
fn wave(line: &[f64], wave_pixels: f64) -> Option<(f64, f64)> {
    let phase = |pixel: usize| TAU * pixel as f64 / wave_pixels;
    let mut basis = vec![
        (0..line.len()).map(|p| phase(p).cos()).collect(),
        (0..line.len()).map(|p| phase(p).sin()).collect(),
    ];
    // The edges of the band and the attraction from farther away.
    basis.extend(powers(line.len(), 5));
    let fit = least_squares(&basis, line)?;
    Some((fit[0], fit[1]))
}

/// The turn of the rows from `lines`, in the order they were scanned, over
/// the pixels `columns` of each, which have to lie in the band on all of
/// them. Lines `lag` apart are compared: the farther, the finer, as long as
/// the rows move by less than a quarter of their spacing in between.
///
/// A line that is turned so far that it passes from the oxygen atoms to the
/// copper between them within `columns` carries a wave that changes along
/// it, where the two look different. The angle then comes out too small and
/// the coherence stays high: on the mock a tip that the oxygen repels reads
/// 6 degrees at 9. Up to 5 degrees it is right, and the height with the
/// loop on is right at any angle tried.
///
/// `None` if there are fewer than three rows to see or fewer lines than
/// `lag` and one.
pub fn row_skew(
    lines: &[Vec<f64>],
    columns: Range<usize>,
    lag: usize,
    pixel_m: f64,
    line_spacing_m: f64,
    row_spacing_m: f64,
) -> Option<RowSkew> {
    let wave_pixels = row_spacing_m / pixel_m;
    if lag == 0 || lines.len() <= lag || (columns.len() as f64) < 3.0 * wave_pixels {
        return None;
    }
    // Squared, a wave and the same one turned over are alike, so rows that
    // go from dark to bright where the oxygen repels the tip do not count as
    // moved by half their spacing.
    let squared = lines
        .iter()
        .map(|line| {
            let (cos, sin) = wave(line.get(columns.clone())?, wave_pixels)?;
            Some((cos * cos - sin * sin, 2.0 * cos * sin))
        })
        .collect::<Option<Vec<_>>>()?;

    // Every pair times how high both waves are, so lines without rows say
    // nothing.
    let (mut re, mut im, mut weight) = (0.0, 0.0, 0.0);
    for (earlier, later) in squared.iter().zip(&squared[lag..]) {
        re += later.0 * earlier.0 + later.1 * earlier.1;
        im += later.1 * earlier.0 - later.0 * earlier.1;
        weight += later.0.hypot(later.1) * earlier.0.hypot(earlier.1);
    }
    if weight <= 0.0 {
        return None;
    }
    // Twice the phase the rows move by in `lag` lines.
    let moved = im.atan2(re) / 2.0 / lag as f64;
    let sin = moved * row_spacing_m / (TAU * line_spacing_m);
    Some(RowSkew {
        angle_deg: sin.clamp(-1.0, 1.0).asin().to_degrees(),
        coherence: re.hypot(im) / weight,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PIXEL_M: f64 = 0.02e-9;
    const ROW_M: f64 = 0.51e-9;

    /// Lines over a band whose rows are turned by `angle_deg`, the rows on
    /// line `l` as high as `rows_hz(l)`.
    fn lines(angle_deg: f64, rows_hz: impl Fn(usize) -> f64) -> Vec<Vec<f64>> {
        let (sin, cos) = angle_deg.to_radians().sin_cos();
        (0..72)
            .map(|line| {
                (0..150)
                    .map(|pixel| {
                        let (u, v) = (pixel as f64 * PIXEL_M, line as f64 * PIXEL_M);
                        let across = u * cos - v * sin;
                        let x = pixel as f64 / 150.0;
                        -10.0 - 2.0 * x * x + rows_hz(line) * (TAU * across / ROW_M).cos()
                    })
                    .collect()
            })
            .collect()
    }

    fn skew(lines: &[Vec<f64>]) -> RowSkew {
        row_skew(lines, 0..150, 18, PIXEL_M, PIXEL_M, ROW_M).unwrap()
    }

    #[test]
    fn the_turn_of_the_rows_is_found_either_way() {
        for angle in [-9.0, -3.0, -0.5, 0.0, 0.5, 3.0, 9.0] {
            let found = skew(&lines(angle, |_| 0.05));
            assert!((found.angle_deg - angle).abs() < 0.1, "{angle}: {found:?}");
            assert!(found.coherence > 0.99, "{angle}: {found:?}");
        }
    }

    #[test]
    fn rows_that_turn_from_dark_to_bright_have_not_moved() {
        let found = skew(&lines(2.0, |line| if line < 40 { 0.05 } else { -0.03 }));
        assert!((found.angle_deg - 2.0).abs() < 0.1, "{found:?}");
    }

    #[test]
    fn lines_without_rows_say_nothing() {
        let found = skew(&lines(2.0, |line| if line % 18 < 9 { 0.05 } else { 0.0 }));
        assert!((found.angle_deg - 2.0).abs() < 0.1, "{found:?}");
    }

    #[test]
    fn too_few_rows_or_lines_give_no_turn() {
        let lines = lines(2.0, |_| 0.05);
        assert_eq!(row_skew(&lines, 0..70, 18, PIXEL_M, PIXEL_M, ROW_M), None);
        assert_eq!(
            row_skew(&lines[..18], 0..150, 18, PIXEL_M, PIXEL_M, ROW_M),
            None
        );
    }
}
