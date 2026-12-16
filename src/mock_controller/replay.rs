//! Recorded scans that the mock shows in place of the drawn surface, see
//! [`SurfaceScenario::recorded`](super::SurfaceScenario::recorded).

use std::io;
use std::path::Path;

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
    /// were not scanned to their end are left out.
    pub fn new(name: impl Into<String>, file: &SxmFile) -> io::Result<Self> {
        let name = name.into();
        let invalid =
            |what: &str| io::Error::new(io::ErrorKind::InvalidData, format!("{name}: {what}"));
        let images = |signal: &str| -> io::Result<Images> {
            let channel = file
                .channels
                .iter()
                .find(|c| c.name.ends_with(signal))
                .ok_or_else(|| invalid(&format!("does not record {signal}")))?;
            let forward = channel.forward.clone();
            let backward = channel.backward.clone().unwrap_or_else(|| forward.clone());
            Ok([forward, backward])
        };
        let mut z_m = images("Z")?;
        let mut freq_shift_hz = images("Freq._Shift")?;

        let recorded = z_m[0].len();
        let whole: Vec<bool> = (0..recorded)
            .map(|line| {
                z_m.iter()
                    .chain(&freq_shift_hz)
                    .all(|image| image[line].iter().all(|v| v.is_finite()))
            })
            .collect();
        for image in z_m.iter_mut().chain(&mut freq_shift_hz) {
            let mut whole = whole.iter();
            image.retain(|_| whole.next() == Some(&true));
        }
        let kept = z_m[0].len();
        if kept == 0 {
            return Err(invalid("has no finished line"));
        }
        Ok(Self {
            size_m: (
                f64::from(file.frame.width_m),
                f64::from(file.frame.height_m) * kept as f64 / recorded as f64,
            ),
            z_mean_m: mean(&z_m[0]),
            freq_shift_mean_hz: mean(&freq_shift_hz[0]),
            z_m,
            freq_shift_hz,
            name,
        })
    }

    /// Every `.sxm` in a folder that was scanned with the Z loop closed, by
    /// name. Close-ups are scanned with it open, where the topography shows
    /// nothing. Neither are files used without a finished line of both signals,
    /// which is logged. An error if none is left.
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
            if file.feedback_on() != Some(false) {
                match Self::new(name, &file) {
                    Ok(recording) => recordings.push(recording),
                    Err(e) => log::warn!("not replayed: {e}"),
                }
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
