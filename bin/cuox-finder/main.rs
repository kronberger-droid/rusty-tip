use clap::Parser;
use image::{GrayImage, ImageReader, Luma, Rgb, RgbImage};
use ndarray::Array2;
use rusty_tip::analyzer::cuox_mask::{CuoxMaskFinder, MaskPixel, RowMask};
use rusty_tip::analyzer::cuox_rows::CuoxRowDetector;
use rusty_tip::analyzer::{Analyzer, AnalyzerInput};
use rusty_tip::sxm::read_sxm;
use serde_json::{Value, json};
use std::error::Error;
use std::path::{Path, PathBuf};

/// Find CuOx rows in STM images of Cu(110).
///
/// For a Nanonis .sxm file every pixel of the topography is marked as on a row
/// or not. For any other image the older detector looks for bands that cross
/// the whole frame. Results are printed as JSON.
#[derive(Parser)]
#[command(name = "cuox-finder", version)]
struct Cli {
    /// Scan file (.sxm) or image (PNG, grayscale or RGB)
    #[arg(short = 'i', long)]
    input: PathBuf,

    /// .sxm only: write the frame next to the same frame with the rows marked
    #[arg(short = 'o', long)]
    overlay: Option<PathBuf>,

    /// .sxm only: write the mask, white on a row, black off it, gray unknown
    #[arg(short = 'm', long)]
    mask: Option<PathBuf>,

    /// Image only: calibration in nm/pixel (enables nm readouts)
    #[arg(short = 'c', long)]
    calibration: Option<f64>,

    /// Image only: fix angle (degrees) instead of auto-detecting
    #[arg(short = 'a', long)]
    angle: Option<f32>,

    /// Image only: local variance window radius
    #[arg(long, default_value_t = 5)]
    var_radius: usize,

    /// Image only: detection threshold as fraction of max
    #[arg(long, default_value_t = 0.3)]
    threshold: f32,

    /// Image only: minimum band width in pixels
    #[arg(long, default_value_t = 5)]
    min_band_width: usize,
}

fn main() {
    let cli = Cli::parse();
    let is_sxm = cli
        .input
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("sxm"));
    let result = if is_sxm {
        mask_scan(&cli)
    } else {
        bands_in_image(&cli)
    };
    match result {
        Ok(json) => println!("{}", serde_json::to_string_pretty(&json).unwrap()),
        Err(e) => {
            eprintln!("{}: {e}", cli.input.display());
            std::process::exit(1);
        }
    }
}

fn mask_scan(cli: &Cli) -> Result<Value, Box<dyn Error>> {
    let sxm = read_sxm(&cli.input)?;
    let z = sxm.channel("Z").ok_or("no Z channel")?.forward_array();
    let frame = &sxm.frame;
    let size_m = [frame.width_m, frame.height_m].map(f64::from);
    let centre_m = [frame.center.x, frame.center.y];
    let found = CuoxMaskFinder::default().find(&z, size_m);
    if let Some(path) = &cli.overlay {
        overlay(&found).save(path)?;
    }
    if let Some(path) = &cli.mask {
        save_mask(&found.pixels, path)?;
    }
    let count = |p| found.pixels.iter().filter(|&&q| q == p).count();
    let (on, off) = (count(MaskPixel::Row), count(MaskPixel::NoRow));
    Ok(json!({
        "rows_count": found.rows.len(),
        "coverage": on as f64 / (on + off).max(1) as f64,
        "angle_deg": found.angle_deg,
        "lines_aligned": found.lines_aligned,
        "rows": found.rows,
        "frame": {
            "size_nm": size_m.map(|v| v * 1e9),
            "centre_nm": centre_m.map(|v| v * 1e9),
            "angle_deg": frame.angle_deg,
        },
    }))
}

fn save_mask(mask: &Array2<MaskPixel>, path: &Path) -> image::ImageResult<()> {
    let (h, w) = mask.dim();
    GrayImage::from_fn(w as u32, h as u32, |x, y| {
        Luma([match mask[[y as usize, x as usize]] {
            MaskPixel::Row => 255,
            MaskPixel::NoRow => 0,
            MaskPixel::Unknown => 128,
        }])
    })
    .save(path)
}

/// The levelled frame, and beside it the same with the rows tinted.
fn overlay(found: &RowMask) -> RgbImage {
    let z = &found.levelled_pm;
    let (h, w) = z.dim();
    let mut sorted: Vec<f32> = z.iter().copied().filter(|v| v.is_finite()).collect();
    sorted.sort_unstable_by(f32::total_cmp);
    let at = |q: f32| {
        let i = (sorted.len() as f32 * q) as usize;
        sorted.get(i).copied().unwrap_or(0.0)
    };
    let (lo, hi) = (at(0.02), at(0.98));
    let gray = |r: usize, c: usize| {
        let v = (z[[r, c]] - lo) / (hi - lo).max(1e-6);
        (v.clamp(0.0, 1.0) * 255.0) as u8
    };
    let gap = 8;
    RgbImage::from_fn((2 * w + gap) as u32, h as u32, |x, y| {
        let (x, r) = (x as usize, y as usize);
        if (w..w + gap).contains(&x) {
            return Rgb([255, 255, 255]);
        }
        let (c, marked) = if x < w {
            (x, false)
        } else {
            (x - w - gap, true)
        };
        if found.pixels[[r, c]] == MaskPixel::Unknown {
            return Rgb([60, 60, 90]);
        }
        let g = gray(r, c);
        if marked && found.pixels[[r, c]] == MaskPixel::Row {
            Rgb([g / 2 + 127, g / 2 + 20, g / 2])
        } else {
            Rgb([g, g, g])
        }
    })
}

fn bands_in_image(cli: &Cli) -> Result<Value, Box<dyn Error>> {
    if cli.overlay.is_some() || cli.mask.is_some() {
        return Err("--overlay and --mask need an .sxm file".into());
    }
    let gray = ImageReader::open(&cli.input)?.decode()?.to_luma32f();
    let (width, height) = gray.dimensions();
    let data = (0..height)
        .map(|y| (0..width).map(|x| gray.get_pixel(x, y).0[0]).collect())
        .collect();
    let detector = CuoxRowDetector {
        var_radius: cli.var_radius,
        threshold: cli.threshold,
        min_band_width: cli.min_band_width,
        fixed_angle: cli.angle,
    };
    let output = detector.analyze(&AnalyzerInput {
        channel_name: "grayscale".into(),
        data,
        calibration_m_per_px: cli.calibration.map(|nm| nm * 1e-9),
    })?;
    Ok(output.data)
}
