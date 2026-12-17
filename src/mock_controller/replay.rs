//! Recorded scans that the mock shows in place of the drawn surface, see
//! [`SurfaceScenario::recorded`](super::SurfaceScenario::recorded).

use std::io;
use std::path::Path;

use crate::line_reader::finished_rows;
use crate::sxm::{SxmFile, read_sxm};

/// Trace and retrace of one signal.
type Images = [Vec<Vec<f32>>; 2];

/// One recorded scan: the picture one tip makes.
///
/// It lies under the scanner with its middle at the origin and its edges
/// along X and Y, at its real size, whatever position and angle it was taken
/// at. Past its edges it goes on mirrored.
///
/// Only topography and frequency shift are replayed. The current is the
/// mock's own, at its setpoint.
#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    name: String,
    /// Width and height of the lines kept.
    size_m: (f64, f64),
    z_m: Images,
    z_mean_m: f64,
    freq_shift_hz: Images,
    freq_shift_mean_hz: f64,
}

impl Recording {
    /// Take the topography and the frequency shift out of a file. Lines that
    /// were not scanned to their end are left out. An error for a close-up
    /// with the Z loop open, since its topography shows nothing.
    pub fn new(name: impl Into<String>, file: &SxmFile) -> io::Result<Self> {
        let name = name.into();
        let invalid =
            |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("{name}: {what}"));
        if file.feedback_on() == Some(false) {
            return Err(invalid("was scanned with the Z loop open"));
        }
        let images = |signal: &str| {
            let channel = file
                .channels
                .iter()
                .find(|c| c.name.ends_with(signal))
                .ok_or_else(|| invalid(&format!("does not record {signal}")))?;
            let forward = &channel.forward;
            Ok::<_, io::Error>([forward, channel.backward.as_ref().unwrap_or(forward)])
        };
        let [z, z_back] = images("Z")?;
        let [shift, shift_back] = images("Freq._Shift")?;

        let finished = finished_rows(&[z, z_back, shift, shift_back]);
        let kept = finished.iter().filter(|done| **done).count();
        if kept == 0 {
            return Err(invalid("has no finished line"));
        }
        let keep = |image: &Vec<Vec<f32>>| {
            let lines = image.iter().zip(&finished);
            lines
                .filter(|(_, done)| **done)
                .map(|(line, _)| line.clone())
                .collect()
        };
        let z_m: Images = [keep(z), keep(z_back)];
        let freq_shift_hz: Images = [keep(shift), keep(shift_back)];
        Ok(Self {
            size_m: (
                f64::from(file.frame.width_m),
                f64::from(file.frame.height_m) * kept as f64 / finished.len() as f64,
            ),
            z_mean_m: mean(&z_m[0]),
            freq_shift_mean_hz: mean(&freq_shift_hz[0]),
            z_m,
            freq_shift_hz,
            name,
        })
    }

    /// Every `.sxm` in a folder that [`new`](Self::new) takes, by name. The
    /// others are logged and left out. An error if none is left.
    ///
    /// All of them stay in memory, at about 4 MB for 512 by 512 pixels.
    pub fn folder(folder: impl AsRef<Path>) -> io::Result<Vec<Self>> {
        let folder = folder.as_ref();
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(folder)? {
            let path = entry?.path();
            if path.extension().is_some_and(|e| e == "sxm") {
                paths.push(path);
            }
        }
        paths.sort();
        let mut recordings = Vec::new();
        for path in paths {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let file = read_sxm(&path)
                .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
            match Self::new(name, &file) {
                Ok(recording) => recordings.push(recording),
                Err(e) => log::warn!("not replayed: {e}"),
            }
        }
        if recordings.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no .sxm scanned with the loop closed in {}",
                    folder.display()
                ),
            ));
        }
        Ok(recordings)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Mean frequency shift of the trace.
    pub fn freq_shift_hz(&self) -> f64 {
        self.freq_shift_mean_hz
    }

    /// Height and frequency shift at a place under the scanner, both against
    /// the mean of the recording.
    pub(super) fn at(&self, x: f64, y: f64, forward: bool) -> (f64, f64) {
        let way = usize::from(!forward);
        let row = pixel(0.5 - y / self.size_m.1, self.z_m[way].len());
        let column = pixel(0.5 + x / self.size_m.0, self.z_m[way][row].len());
        (
            f64::from(self.z_m[way][row][column]) - self.z_mean_m,
            f64::from(self.freq_shift_hz[way][row][column]) - self.freq_shift_mean_hz,
        )
    }
}

/// The pixel at `part` of the way through `count` of them, mirrored outside
/// of 0 to 1.
fn pixel(part: f64, count: usize) -> usize {
    let there_and_back = part.rem_euclid(2.0);
    let part = there_and_back.min(2.0 - there_and_back);
    ((part * count as f64) as usize).min(count - 1)
}

fn mean(image: &[Vec<f32>]) -> f64 {
    let values = image.iter().flatten();
    values.clone().map(|v| f64::from(*v)).sum::<f64>() / values.count() as f64
}
