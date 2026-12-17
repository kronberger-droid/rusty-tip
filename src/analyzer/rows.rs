//! Finding the bands of CuOx rows in a topography, whichever way.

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
    /// `rows` are the lines of the image, top first, and a pixel is
    /// `m_per_px` wide.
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
