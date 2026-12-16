//! Finding the bands of CuOx rows in a topography, whichever way.

use ndarray::Array2;

use super::cuox_mask::CuoxMaskFinder;
use super::cuox_rows::CuoxRowDetector;
use super::{Analyzer, AnalyzerInput};
use crate::spm_error::SpmError;

/// A band of CuOx rows, in pixels of the image.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Band {
    /// Both ends of its middle line, as column and row, top left first.
    pub from: (f64, f64),
    pub to: (f64, f64),
    /// From edge to edge, square to the middle line.
    pub width: f64,
}

/// Finds bands in a topography.
pub trait RowFinder: Send {
    /// `rows` are the lines of the image, top first, as heights in metres that
    /// grow away from the surface. A pixel is `m_per_px` wide.
    fn find(&self, rows: &[Vec<f32>], m_per_px: f64) -> Result<Vec<Band>, SpmError>;
}

impl RowFinder for CuoxRowDetector {
    fn find(&self, rows: &[Vec<f32>], m_per_px: f64) -> Result<Vec<Band>, SpmError> {
        let found = self.analyze(&AnalyzerInput {
            channel_name: "Z".into(),
            data: rows.to_vec(),
            calibration_m_per_px: Some(m_per_px),
        })?;
        // An image it cannot look at is not one without bands.
        if let Some(error) = found.data["error"].as_str() {
            return Err(SpmError::Workflow(format!("finding the rows: {error}")));
        }
        let bands = found.data["bands"].as_array().into_iter().flatten();
        // A band whose middle lies outside the image has no line.
        Ok(bands
            .filter_map(|band| {
                let end = |which: &str| {
                    let point = &band["center_line"][which];
                    Some((point["x"].as_f64()?, point["y"].as_f64()?))
                };
                Some(Band {
                    from: end("start")?,
                    to: end("end")?,
                    width: band["width_px"].as_f64()?,
                })
            })
            .collect())
    }
}

impl RowFinder for CuoxMaskFinder {
    fn find(&self, rows: &[Vec<f32>], m_per_px: f64) -> Result<Vec<Band>, SpmError> {
        let (lines, width) = (rows.len(), rows.first().map_or(0, Vec::len));
        let z = Array2::from_shape_vec((lines, width), rows.concat())
            .map_err(|e| SpmError::Workflow(format!("finding the rows: {e}")))?;
        // An image it cannot look at is not one without bands.
        if !z.iter().any(|v| v.is_finite()) {
            return Err(SpmError::Workflow(
                "finding the rows: an empty image".into(),
            ));
        }
        let size_m = [width, lines].map(|n| n as f64 * m_per_px);
        // From the middle of the first pixel to the edge of the image.
        let edge = |(row, column): (f64, f64)| (column + 0.5, row + 0.5);
        Ok(CuoxMaskFinder::find(self, &z, size_m)
            .rows
            .iter()
            .map(|row| Band {
                from: edge(row.middle_px[0]),
                to: edge(row.middle_px[1]),
                width: row.width_nm * 1e-9 / m_per_px,
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 25 nm wide, with a row 3 nm wide whose middle is at `middle(y)`.
    fn image(middle: impl Fn(f64) -> f64) -> Vec<Vec<f32>> {
        let nm = |i: usize| (i as f64 + 0.5) / 8.0;
        let height = |y: f64, x: f64| {
            if (x - middle(y)).abs() < 1.5 {
                -45e-12
            } else {
                0.0
            }
        };
        (0..200)
            .map(|r| (0..200).map(|c| height(nm(r), nm(c)) as f32).collect())
            .collect()
    }

    fn bands(rows: &[Vec<f32>]) -> Vec<Band> {
        RowFinder::find(&CuoxMaskFinder::default(), rows, 0.125e-9).unwrap()
    }

    #[test]
    fn the_middle_line_stays_on_a_row_that_bends() {
        let middle = |y: f64| 10.0 + 0.005 * y * y;
        let found = bands(&image(middle));
        assert_eq!(found.len(), 1);
        let Band { from, to, width } = found[0];
        assert!((width / 8.0 - 3.0).abs() < 0.5, "{width}");
        assert!((to.1 - from.1).abs() > 180.0, "{from:?} {to:?}");
        for part in [0.125, 0.5, 0.875] {
            let x = (from.0 + part * (to.0 - from.0)) / 8.0;
            let y = (from.1 + part * (to.1 - from.1)) / 8.0;
            assert!((x - middle(y)).abs() < 1.0, "{part}: {x} at {y}");
        }
    }

    #[test]
    fn no_band_is_not_the_same_as_no_image() {
        assert!(bands(&image(|_| -10.0)).is_empty());
        let finder = CuoxMaskFinder::default();
        for nothing in [
            vec![],
            vec![vec![f32::NAN; 8]; 8],
            vec![vec![0.0; 8], vec![0.0; 7]],
        ] {
            assert!(RowFinder::find(&finder, &nothing, 0.125e-9).is_err());
        }
    }
}
