//! Classifying the tip from a scan, line by line, while the scan runs.
//!
//! A [`LineClassifier`] gets every line as it is finished and scores the tip
//! after each, so a routine can stop a scan as soon as the answer is clear.
//! What it can recognise and which channels it needs are its own to say, in
//! [`ClassifierInfo`]; which label matters and from which score on is the
//! routine's.
//!
//! It keeps a memory: a dip is announced with
//! [`tip_changed`](LineClassifier::tip_changed) rather than by starting over,
//! so what the surface looked like before it can count.
//!
//! The types are serialisable, since a classifier may be a model in another
//! process.

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::spm_error::SpmError;

/// What a classifier recognises, and what it needs for that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifierInfo {
    pub name: String,
    pub version: String,
    /// What it scores, such as `"oxygen"`.
    pub labels: Vec<String>,
    /// The signals every line has to carry, by name.
    pub channels: Vec<String>,
}

impl ClassifierInfo {
    /// Whether this classifier can answer for `label` from a scan recording
    /// `channels`. To be asked before a run starts.
    pub fn check(&self, label: &str, channels: &[String]) -> Result<(), SpmError> {
        if !self.labels.iter().any(|l| l == label) {
            return Err(SpmError::Workflow(format!(
                "classifier {} {} has no label {label:?}; it has {:?}",
                self.name, self.version, self.labels
            )));
        }
        let missing: Vec<_> = self
            .channels
            .iter()
            .filter(|c| !channels.contains(c))
            .collect();
        if !missing.is_empty() {
            return Err(SpmError::Workflow(format!(
                "classifier {} {} needs {missing:?}, which the scan does not record",
                self.name, self.version
            )));
        }
        Ok(())
    }
}

/// How the lines that follow are taken.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScanLine {
    /// Place in the frame, in the order scanned, from 0.
    pub index: usize,
    pub forward: bool,
    /// One row of finite values per channel, all of the same length, left to
    /// right on the surface in both directions.
    pub channels: Vec<Vec<f32>>,
}

/// A probability from 0 to 1 for each label. They need not add up to 1,
/// since a tip can be several things at once.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Scores(pub BTreeMap<String, f64>);

impl Scores {
    pub fn get(&self, label: &str) -> Option<f64> {
        self.0.get(label).copied()
    }
}

/// A classifier of the tip. See the [module docs](self).
pub trait LineClassifier: Send {
    fn info(&self) -> &ClassifierInfo;

    /// A scan begins. Memory of earlier scans stays.
    fn begin_scan(&mut self, context: &ScanContext) -> Result<(), SpmError>;

    /// The tip may have changed since the last line, by a dip or a pulse.
    fn tip_changed(&mut self) -> Result<(), SpmError>;

    /// Take one line and score the tip as of now, from everything seen so
    /// far. `None` until that is enough to say.
    fn classify(&mut self, line: &ScanLine) -> Result<Option<Scores>, SpmError>;

    /// Forget everything: another tip or another sample.
    fn reset(&mut self) -> Result<(), SpmError>;
}

/// A classifier with its answers written out in advance, for tests and mock
/// runs: one score of one label per tip, given after `lines_needed` lines of
/// a scan. Past the last one it has no opinion.
#[derive(Debug, Clone)]
pub struct ScriptedClassifier {
    info: ClassifierInfo,
    scores: VecDeque<f64>,
    lines_needed: usize,
    seen: usize,
}

impl ScriptedClassifier {
    pub fn new(label: &str, scores: impl IntoIterator<Item = f64>, lines_needed: usize) -> Self {
        Self {
            info: ClassifierInfo {
                name: "scripted".into(),
                version: "1".into(),
                labels: vec![label.into()],
                channels: Vec::new(),
            },
            scores: scores.into_iter().collect(),
            lines_needed,
            seen: 0,
        }
    }
}

impl LineClassifier for ScriptedClassifier {
    fn info(&self) -> &ClassifierInfo {
        &self.info
    }

    fn begin_scan(&mut self, _context: &ScanContext) -> Result<(), SpmError> {
        self.seen = 0;
        Ok(())
    }

    fn tip_changed(&mut self) -> Result<(), SpmError> {
        self.scores.pop_front();
        self.seen = 0;
        Ok(())
    }

    fn classify(&mut self, _line: &ScanLine) -> Result<Option<Scores>, SpmError> {
        self.seen += 1;
        if self.seen < self.lines_needed {
            return Ok(None);
        }
        Ok(self
            .scores
            .front()
            .map(|&score| Scores([(self.info.labels[0].clone(), score)].into())))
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
    fn a_scripted_classifier_answers_per_tip_once_it_has_its_lines() {
        let mut classifier = ScriptedClassifier::new("oxygen", [0.1, 0.9], 2);
        let line = ScanLine {
            index: 0,
            forward: true,
            channels: vec![vec![0.0; 4]],
        };
        let ask = |classifier: &mut ScriptedClassifier| {
            let scores = classifier.classify(&line).unwrap();
            scores.and_then(|s| s.get("oxygen"))
        };

        assert_eq!(ask(&mut classifier), None);
        assert_eq!(ask(&mut classifier), Some(0.1));
        classifier.tip_changed().unwrap();
        assert_eq!(ask(&mut classifier), None);
        assert_eq!(ask(&mut classifier), Some(0.9));
        classifier.tip_changed().unwrap();
        assert_eq!(ask(&mut classifier), None);
        assert_eq!(ask(&mut classifier), None, "the script has run out");
    }

    #[test]
    fn a_missing_label_or_channel_is_named_before_the_run() {
        let info = ClassifierInfo {
            name: "rows".into(),
            version: "2".into(),
            labels: vec!["oxygen".into(), "double_tip".into()],
            channels: vec!["Z (m)".into(), "Current (A)".into()],
        };
        let both = ["Current (A)", "Z (m)", "Bias (V)"].map(String::from);
        info.check("double_tip", &both).unwrap();

        let error = info.check("blunt", &both).unwrap_err().to_string();
        assert!(error.contains("blunt"), "{error}");
        let error = info.check("oxygen", &both[1..]).unwrap_err().to_string();
        assert!(error.contains("Current (A)"), "{error}");
        assert!(!error.contains("Z (m)"), "{error}");
    }

    /// The other process need not be Rust, so the shape on the wire counts.
    #[test]
    fn scores_go_over_the_wire_as_a_plain_map() {
        let scores = Scores([("oxygen".to_string(), 0.5)].into());
        let json = serde_json::to_string(&scores).unwrap();
        assert_eq!(json, r#"{"oxygen":0.5}"#);
        assert_eq!(serde_json::from_str::<Scores>(&json).unwrap(), scores);
    }
}
