//! Reads a running scan line by line. Not public yet: nothing but the tests
//! and the replay uses it until the close-up does.
//!
//! ```no_run
//! # use std::time::Duration;
//! # use rusty_tip::{ScanAction, ScanDirection, Signal, spm_error::SpmError};
//! # use rusty_tip::{line_reader::LineReader, spm_controller::SpmController};
//! # fn f(controller: &mut dyn SpmController, z: Signal) -> Result<(), SpmError> {
//! let mut reader = LineReader::new(controller, &[z])?;
//! controller.scan_action(ScanAction::Start, ScanDirection::Down)?;
//! while let Some(lines) = reader.next_lines(controller, Duration::from_secs(5))? {
//!     for line in &lines {
//!         println!("line {} of {}", line.index, reader.context().lines);
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! What has been scanned is told from the frame itself, where rows still to
//! come read NaN, and not from the line numbers the controller reports. So a
//! line that ended while the caller was busy is not lost, and neither the
//! number of the first line nor the order of the rows in a scan going up has
//! to be known. Neither is documented.

use std::borrow::Borrow;
use std::time::Duration;

use crate::signal_registry::{Signal, SignalIndex};
use crate::spm_controller::SpmController;
use crate::spm_error::SpmError;

/// The pixels of one channel and direction, row by row.
type Pixels = Vec<Vec<f32>>;

/// How the lines of a scan are taken.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanContext {
    /// The recorded signals by name, `"Z (m)"`, in the order of
    /// [`ScanLine::channels`]. Values are in the unit of the signal.
    pub channels: Vec<String>,
    /// Width of a pixel along the line, in metres.
    pub pixel_m: f64,
    /// Distance between two lines, in metres.
    pub line_spacing_m: f64,
    /// Lines in a full frame.
    pub lines: usize,
    pub bias_v: f64,
}

/// One finished line.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanLine {
    /// Place in the frame, in the order scanned, from 0.
    pub index: usize,
    pub forward: bool,
    /// One row of finite values per channel, all of the same length, left to
    /// right on the surface in both directions.
    pub channels: Vec<Vec<f32>>,
}

/// Hands out every line of one scan once. See the [module docs](self).
#[derive(Debug, Clone)]
pub struct LineReader {
    channels: Vec<SignalIndex>,
    context: ScanContext,
    /// Whether the first line scanned is the first row of the frame, once
    /// that shows.
    first_row_first: Option<bool>,
    /// Lines handed out, by index: backward and forward.
    seen: [Vec<bool>; 2],
    grabbed: bool,
    /// The last frames were taken with the scan over, so nothing is left.
    drained: bool,
}

impl LineReader {
    /// A reader for the next scan, with the frame, buffer and bias set as
    /// they will be. Create it before the scan starts, and a new one for
    /// every scan.
    pub fn new(controller: &mut dyn SpmController, channels: &[Signal]) -> Result<Self, SpmError> {
        let buffer = controller.scan_buffer_get()?;
        let missing: Vec<&str> = channels
            .iter()
            .filter(|s| !buffer.channels.contains(&s.signal_index()))
            .map(|s| s.name.as_str())
            .collect();
        if !missing.is_empty() {
            return Err(SpmError::Workflow(format!(
                "the scan does not record {missing:?}, so its lines cannot be read"
            )));
        }
        let (Ok(pixels @ 1..), Ok(lines @ 1..)) = (
            usize::try_from(buffer.pixels),
            usize::try_from(buffer.lines),
        ) else {
            return Err(SpmError::Workflow(format!(
                "a scan of {} by {} pixels has no lines to read",
                buffer.pixels, buffer.lines
            )));
        };
        let frame = controller.scan_frame_get()?;
        Ok(Self {
            channels: channels.iter().map(Signal::signal_index).collect(),
            context: ScanContext {
                channels: channels.iter().map(|s| s.name.clone()).collect(),
                pixel_m: f64::from(frame.width_m) / pixels as f64,
                line_spacing_m: f64::from(frame.height_m) / lines as f64,
                lines,
                bias_v: controller.get_bias()?,
            },
            first_row_first: None,
            seen: [vec![false; lines], vec![false; lines]],
            grabbed: false,
            drained: false,
        })
    }

    /// How the lines are taken.
    pub fn context(&self) -> &ScanContext {
        &self.context
    }

    /// Wait up to `timeout` for a line to end, and take every line finished
    /// since the last call, in the order scanned.
    ///
    /// Empty when the time ran out first. `None` once no scan is running and
    /// nothing is left to read; after a pause the next call goes on.
    ///
    /// With a line to read this transfers the whole frame once per channel and
    /// direction, since a controller does not offer single lines.
    pub fn next_lines(
        &mut self,
        controller: &mut dyn SpmController,
        timeout: Duration,
    ) -> Result<Option<Vec<ScanLine>>, SpmError> {
        // With no scan running the wait would last its whole timeout.
        if self.drained && !controller.scan_status()? {
            return Ok(None);
        }
        let end = controller.scan_wait_end_of_line(timeout)?;
        // Asked before the pixels, so that a line finishing in between is
        // read by the next call rather than lost.
        let running = controller.scan_status()?;
        if end.timed_out && running {
            return Ok(Some(Vec::new()));
        }
        // Backward first: a line that finishes between the two then lacks its
        // backward half, never its forward one.
        let (backward, _) = self.grab(controller, false)?;
        let (forward, scan_up) = self.grab(controller, true)?;

        let done = [finished_rows(&backward), finished_rows(&forward)];
        let all = done.iter().flatten().all(|row| *row);
        if !self.grabbed && running && all && self.context.lines > 1 {
            return Err(SpmError::Workflow(
                "the scan has only begun and its frame is full: these are lines of an earlier scan"
                    .into(),
            ));
        }
        self.grabbed = true;
        self.drained = !running;
        if self.first_row_first.is_none() {
            self.first_row_first = first_row_first(&done[1], scan_up);
        }
        let Some(first_row_first) = self.first_row_first else {
            return Ok(running.then(Vec::new));
        };

        let mut new = Vec::new();
        for index in 0..self.context.lines {
            let row = if first_row_first {
                index
            } else {
                self.context.lines - 1 - index
            };
            for (way, frames) in [(1, &forward), (0, &backward)] {
                if done[way][row] && !self.seen[way][index] {
                    self.seen[way][index] = true;
                    new.push(ScanLine {
                        index,
                        forward: way == 1,
                        channels: frames.iter().map(|frame| frame[row].clone()).collect(),
                    });
                }
            }
        }
        Ok((running || !new.is_empty()).then_some(new))
    }

    /// The frame of every channel in one direction, and whether the scan
    /// goes up.
    fn grab(
        &self,
        controller: &mut dyn SpmController,
        forward: bool,
    ) -> Result<(Vec<Pixels>, bool), SpmError> {
        let mut scan_up = false;
        let mut frames = Vec::with_capacity(self.channels.len());
        for channel in &self.channels {
            let (_, frame, up) = controller.scan_frame_data_grab(*channel, forward)?;
            if frame.len() != self.context.lines {
                return Err(SpmError::Workflow(format!(
                    "the frame has {} lines where the scan was set to {}",
                    frame.len(),
                    self.context.lines
                )));
            }
            scan_up = up;
            frames.push(frame);
        }
        Ok((frames, scan_up))
    }
}

/// For every row whether all channels have all of it.
pub(crate) fn finished_rows<F: Borrow<Pixels>>(frames: &[F]) -> Vec<bool> {
    let rows = frames.first().map_or(0, |frame| frame.borrow().len());
    (0..rows)
        .map(|row| {
            frames
                .iter()
                .all(|frame| frame.borrow()[row].iter().all(|v| v.is_finite()))
        })
        .collect()
}

/// Which end of the frame filled first. `None` while nothing is finished.
/// A frame that is already full no longer shows it, and is taken to be in
/// the order of the image, top first.
fn first_row_first(done: &[bool], scan_up: bool) -> Option<bool> {
    match (done.first()?, done.last()?) {
        (true, true) => Some(!scan_up),
        (true, false) => Some(true),
        (false, true) => Some(false),
        (false, false) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mock keeps a scan going up in the order of the image. Should the
    /// instrument send the rows as scanned instead, they are read the same.
    #[test]
    fn the_end_that_filled_first_is_where_the_scan_began() {
        assert_eq!(first_row_first(&[false, false, false], true), None);
        assert_eq!(first_row_first(&[true, false, false], true), Some(true));
        assert_eq!(first_row_first(&[false, false, true], true), Some(false));
        assert_eq!(first_row_first(&[true, false, false], false), Some(true));
    }
}
