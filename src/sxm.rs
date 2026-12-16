//! Reader for Nanonis scan files (`.sxm`).
//!
//! A file is a text header, then every channel as big-endian `f32`:
//!
//! ```text
//! :SCAN_PIXELS:\n                  <- a key on a line of its own
//!        512       512\n           <- its value, one line or several
//! ...
//! :SCANIT_END:\n\n\n
//! \x1a\x04
//! <f32 pixels>                     <- channel by channel, trace then retrace
//! ```
//!
//! Lines are stored in the order scanned and the retrace from right to left.
//! Here both are turned into the image: the top line first, and every line
//! from left to right. What was not scanned before a stop is NaN.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::str::FromStr;

use ndarray::Array2;

use nanonis_rs::Position;
use nanonis_rs::scan::ScanFrame;

/// A scan file.
#[derive(Debug, Clone)]
pub struct SxmFile {
    pub frame: ScanFrame,
    pub channels: Vec<SxmChannel>,
    /// The whole header, as text. Values of several lines keep their breaks.
    pub settings: HashMap<String, String>,
}

/// One recorded signal. Rows are the lines of the image, top first.
#[derive(Debug, Clone, PartialEq)]
pub struct SxmChannel {
    /// As the file has it, with underscores: `OC_M1_Freq._Shift`.
    pub name: String,
    pub unit: String,
    pub forward: Vec<Vec<f32>>,
    /// `None` if only the trace was recorded.
    pub backward: Option<Vec<Vec<f32>>>,
}

impl SxmFile {
    pub fn channel(&self, name: &str) -> Option<&SxmChannel> {
        self.channels.iter().find(|c| c.name == name)
    }

    /// Whether the Z loop was closed, or `None` if the file does not say.
    pub fn feedback_on(&self) -> Option<bool> {
        match self
            .settings
            .get("Z-Controller>Controller status")?
            .as_str()
        {
            "ON" => Some(true),
            "OFF" => Some(false),
            _ => None,
        }
    }
}

impl SxmChannel {
    /// The trace as an array, row 0 at the top and column 0 on the left.
    pub fn forward_array(&self) -> Array2<f32> {
        let width = self.forward.first().map_or(0, Vec::len);
        Array2::from_shape_fn((self.forward.len(), width), |(r, c)| self.forward[r][c])
    }
}

pub fn read_sxm(path: impl AsRef<Path>) -> io::Result<SxmFile> {
    parse(&std::fs::read(path)?)
}

fn parse(bytes: &[u8]) -> io::Result<SxmFile> {
    const END: &[u8] = b":SCANIT_END:";
    const DATA: &[u8] = b"\x1a\x04";
    let find = |from: usize, what: &[u8]| {
        bytes[from..]
            .windows(what.len())
            .position(|w| w == what)
            .map(|at| from + at)
    };
    let end = find(0, END).ok_or_else(|| invalid("no end of the header; not an .sxm file"))?;
    let data = find(end, DATA).ok_or_else(|| invalid("no data after the header"))? + DATA.len();
    let settings = settings(&String::from_utf8_lossy(&bytes[..end]));

    let pixels = text(&settings, "SCANIT_TYPE")?;
    if !pixels.split_whitespace().eq(["FLOAT", "MSBFIRST"]) {
        return Err(invalid(&format!("pixels are {pixels}")));
    }
    let [width, lines]: [usize; 2] = numbers(&settings, "SCAN_PIXELS")?;
    let [width_m, height_m] = numbers(&settings, "SCAN_RANGE")?;
    let [x, y] = numbers(&settings, "SCAN_OFFSET")?;
    let [angle_deg] = numbers(&settings, "SCAN_ANGLE")?;
    let up = text(&settings, "SCAN_DIR")? == "up";

    let image_bytes = width
        .checked_mul(lines)
        .and_then(|n| n.checked_mul(4))
        .filter(|n| *n > 0)
        .ok_or_else(|| invalid("a frame of no size"))?;
    let mut images = bytes[data..].chunks_exact(image_bytes).map(|image| {
        let mut rows: Vec<Vec<f32>> = image
            .chunks_exact(4 * width)
            .map(|row| {
                row.as_chunks::<4>()
                    .0
                    .iter()
                    .map(|pixel| f32::from_be_bytes(*pixel))
                    .collect()
            })
            .collect();
        if up {
            rows.reverse();
        }
        rows
    });
    let mut image = || {
        images
            .next()
            .ok_or_else(|| invalid("the data ends too early"))
    };

    let mut channels = Vec::new();
    // Below a line that names the columns: number, name, unit, direction.
    for row in text(&settings, "DATA_INFO")?.lines().skip(1) {
        let columns: Vec<&str> = row.split('\t').map(str::trim).collect();
        let [_, name, unit, direction, ..] = columns[..] else {
            return Err(invalid("a channel without name, unit and direction"));
        };
        let forward = image()?;
        let backward = if direction == "both" {
            let mut rows = image()?;
            rows.iter_mut().for_each(|row| row.reverse());
            Some(rows)
        } else {
            None
        };
        channels.push(SxmChannel {
            name: name.into(),
            unit: unit.into(),
            forward,
            backward,
        });
    }

    Ok(SxmFile {
        frame: ScanFrame::new(Position::new(x, y), width_m, height_m, angle_deg),
        channels,
        settings,
    })
}

fn settings(header: &str) -> HashMap<String, String> {
    let mut settings = HashMap::new();
    let mut key = None;
    for line in header.lines() {
        match line.strip_prefix(':').and_then(|l| l.strip_suffix(':')) {
            Some(next) => key = Some(next),
            None => {
                let Some(key) = key else { continue };
                let value: &mut String = settings.entry(key.to_owned()).or_default();
                if !value.is_empty() {
                    value.push('\n');
                }
                value.push_str(line.trim());
            }
        }
    }
    settings
}

fn text<'a>(settings: &'a HashMap<String, String>, key: &str) -> io::Result<&'a str> {
    settings
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| invalid(&format!("no {key}")))
}

/// The numbers of a value, as many as there have to be.
fn numbers<T: FromStr, const N: usize>(
    settings: &HashMap<String, String>,
    key: &str,
) -> io::Result<[T; N]> {
    let text = text(settings, key)?;
    text.split_whitespace()
        .map(|v| v.parse().ok())
        .collect::<Option<Vec<T>>>()
        .and_then(|v| v.try_into().ok())
        .ok_or_else(|| invalid(&format!("{key} is {text:?}")))
}

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("SXM: {msg}"))
}
