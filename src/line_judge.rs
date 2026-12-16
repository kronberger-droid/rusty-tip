//! Judging the tip from a scan, line by line, while the scan runs.
//!
//! A [`LineJudge`] gets every line as it is finished and says after each how
//! likely the apex carries an O atom, so a routine can stop a scan as soon as
//! the answer is clear. It keeps a memory of its own: a dip is announced with
//! [`tip_changed`](LineJudge::tip_changed) rather than by starting over, so
//! what the surface looked like before it can count.
//!
//! The types are serialisable, since a judge may be a model in another
//! process.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::spm_error::SpmError;

/// How the lines that follow are taken.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanContext {
    /// The recorded signal's name, `"Z (m)"`. Values are in its unit.
    pub channel: String,
    /// Width of a pixel along the line, in metres.
    pub pixel_m: f64,
    /// Distance between two lines, in metres.
    pub line_spacing_m: f64,
    /// Lines in a full frame.
    pub lines: usize,
    pub bias_v: f64,
}

/// One finished line.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanLine {
    /// Place in the frame, in the order scanned, from 0.
    pub index: usize,
    pub forward: bool,
    /// Finite values, left to right on the surface in both directions.
    pub values: Vec<f32>,
}

/// What a judge makes of everything it has seen so far.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LineVerdict {
    /// Probability that the apex carries an O atom, 0 to 1. `None` while the
    /// judge has not seen enough to say.
    pub oxygen: Option<f64>,
}

/// A judge of the tip. See the [module docs](self).
pub trait LineJudge: Send {
    /// Name and version, for the log.
    fn name(&self) -> &str;

    /// A scan begins. Memory of earlier scans stays.
    fn begin_scan(&mut self, context: &ScanContext) -> Result<(), SpmError>;

    /// The tip may have changed since the last line, by a dip or a pulse.
    fn tip_changed(&mut self) -> Result<(), SpmError>;

    /// Take one line and judge the tip as of now.
    fn judge(&mut self, line: &ScanLine) -> Result<LineVerdict, SpmError>;

    /// Forget everything: another tip or another sample.
    fn reset(&mut self) -> Result<(), SpmError>;
}

/// A judge with its answers written out in advance, for tests and mock runs:
/// one per tip, given after `lines_needed` lines of a scan. Past the last one
/// it has no opinion.
#[derive(Debug, Clone)]
pub struct ScriptedJudge {
    answers: VecDeque<f64>,
    lines_needed: usize,
    seen: usize,
}

impl ScriptedJudge {
    pub fn new(answers: impl IntoIterator<Item = f64>, lines_needed: usize) -> Self {
        Self {
            answers: answers.into_iter().collect(),
            lines_needed,
            seen: 0,
        }
    }
}

impl LineJudge for ScriptedJudge {
    fn name(&self) -> &str {
        "scripted"
    }

    fn begin_scan(&mut self, _context: &ScanContext) -> Result<(), SpmError> {
        self.seen = 0;
        Ok(())
    }

    fn tip_changed(&mut self) -> Result<(), SpmError> {
        self.answers.pop_front();
        self.seen = 0;
        Ok(())
    }

    fn judge(&mut self, _line: &ScanLine) -> Result<LineVerdict, SpmError> {
        self.seen += 1;
        Ok(LineVerdict {
            oxygen: self
                .answers
                .front()
                .copied()
                .filter(|_| self.seen >= self.lines_needed),
        })
    }

    /// Only the line count: the script is the future, not the memory.
    fn reset(&mut self) -> Result<(), SpmError> {
        self.seen = 0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scripted_judge_answers_per_tip_once_it_has_its_lines() {
        let mut judge = ScriptedJudge::new([0.1, 0.9], 2);
        let line = ScanLine {
            index: 0,
            forward: true,
            values: vec![0.0; 4],
        };
        let ask = |judge: &mut ScriptedJudge| judge.judge(&line).unwrap().oxygen;

        assert_eq!(ask(&mut judge), None);
        assert_eq!(ask(&mut judge), Some(0.1));
        judge.tip_changed().unwrap();
        assert_eq!(ask(&mut judge), None);
        assert_eq!(ask(&mut judge), Some(0.9));
        judge.tip_changed().unwrap();
        assert_eq!(ask(&mut judge), None);
        assert_eq!(ask(&mut judge), None, "the script has run out");
    }
}
