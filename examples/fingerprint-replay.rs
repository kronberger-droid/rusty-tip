//! Replay saved fingerprints through the stop conditions, line by line in the
//! order they were scanned, and print where each would have stopped.
//!
//! ```text
//! cargo run --example fingerprint-replay -- scan.sxm [more.sxm ...]
//! cargo run --example fingerprint-replay -- --trace scan.sxm
//! ```

use rusty_tip::analyzer::fingerprint::{StopCheck, StopConfig};
use rusty_tip::sxm::{SxmFile, read_sxm};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const SHIFT: &str = "OC_M1_Freq._Shift";

fn main() {
    let (flags, files): (Vec<String>, Vec<String>) =
        std::env::args().skip(1).partition(|a| a == "--trace");
    for file in files {
        match replay(&file, !flags.is_empty()) {
            Ok(end) => println!("{file}: {end}"),
            Err(e) => println!("{file}: skipped, {e}"),
        }
    }
}

fn replay(file: &str, trace: bool) -> Result<String> {
    let scan = read_sxm(file)?;
    let lines = lines(&scan)?;
    let width = lines.first().ok_or("no finished line")?.0.len();
    let total = scan.channels[0].forward.len();
    let mut check = StopCheck::new(
        StopConfig::default(),
        f64::from(scan.frame.width_m) / width as f64,
        f64::from(scan.frame.height_m) / total as f64,
    )?;
    let count = lines.len();
    let start = lines[0].1;
    for (line, (shift_hz, z_m)) in lines.into_iter().enumerate() {
        let stop = check.push(shift_hz, z_m)?;
        if trace && let Some(contrast) = check.contrast() {
            println!("{line} {:.0} pm {contrast:.3?}", (z_m - start) * 1e12);
        }
        if let Some(stop) = stop {
            return Ok(format!(
                "line {line} of {count}, {:.0} pm: {stop:.3?}",
                (z_m - start) * 1e12
            ));
        }
    }
    Ok(format!("no stop in {count} lines"))
}

/// The finished lines, first one scanned first: the frequency shift as the
/// mean of both directions, and the mean height.
fn lines(scan: &SxmFile) -> Result<Vec<(Vec<f64>, f64)>> {
    let shift = scan.channel(SHIFT).ok_or("no frequency shift")?;
    let z = scan.channel("Z").ok_or("no Z")?;
    let backward = shift.backward.as_ref().unwrap_or(&shift.forward);
    let mut lines: Vec<(Vec<f64>, f64)> = (shift.forward.iter().zip(backward))
        .zip(&z.forward)
        .map(|((forward, backward), z)| {
            let both = forward.iter().zip(backward);
            let shift = both.map(|(f, b)| f64::from(f + b) / 2.0).collect();
            let sum: f64 = z.iter().copied().map(f64::from).sum();
            (shift, sum / z.len() as f64)
        })
        .collect();
    // The file reader gives the image, top line first.
    if scan.settings.get("SCAN_DIR").is_some_and(|d| d == "up") {
        lines.reverse();
    }
    lines.retain(|(shift, z)| z.is_finite() && shift.iter().all(|v: &f64| v.is_finite()));
    Ok(lines)
}
