# Finding CuOx rows: `cuox-finder`

On Cu(110) with oxygen, the CuOx added rows form parallel stripes.
Which way they run and where they are is the first thing a routine needs before it can do anything on them, for example dip into one.
`CuoxRowDetector` finds them in a single image, and the `cuox-finder` binary runs it on an image file and prints what it found.

It finds the stripes with either tip.
A Cu tip shows them as dark bands, nearly flat or with lines along the rows; an O tip resolves the rows, with their tops close to the height of the bare Cu beside them ([Conti et al. 2026](https://doi.org/10.1021/acsnano.5c19629), Figure S8).
The two overlap, since a sharp Cu tip resolves the rows as well.
It does **not** tell the two tips apart; it only says where the bands are.

## A scan file: a mask of the rows

```bash
cuox-finder -i scan.sxm -o overlay.png -m mask.png
```

For an `.sxm` file `CuoxMaskFinder` marks every pixel of the topography as on a row, not on a row, or unknown (not scanned).
It finds several rows of different width and rows that end inside the frame, and gives an empty mask when there are none.

| Flag | Meaning |
|---|---|
| `-o, --overlay` | the levelled frame, and beside it the same with the rows in red |
| `-m, --mask` | the mask: white on a row, black off it, gray unknown |

The JSON on stdout lists each row with centre, width, length, depth and contrast, and the size, position and angle of the frame.

1. **Level.** A plane through the largest terrace, starting from the typical local slope so that a step does not tilt it.
   Everything below runs twice, with and without aligning the scan lines (median of differences), and the clearer result is kept: aligning removes line offsets, but also rows that run along the scan lines.
2. **Take out the atomic rows.** A grey opening across the rows, just wider than their 0.51 nm spacing, leaves the depth *between* them.
   An O tip shows their tops almost as high as the Cu, so their mean says little.
3. **Take out adsorbates.** Spots more than 30 pm high and shorter than 4 nm along the rows are levelled, or the Cu beside one would look low.
4. **Find troughs.** On each line across the rows, windows of 1.5 to 12 nm are compared with the Cu on both sides, and the lower side counts.
   A step or a tilt is lower on one side only.
   Every part of a trough has to be low, and the Cu beside it level.
5. **Direction.** The angle at which the troughs add up to the most, searched over 180° in every frame.
6. **Join and decide.** Troughs are joined along the rows by majority over 4 nm, cut at half depth, and kept if they are 8 to 60 pm deep, at least 1.5 nm wide and 4 nm long, and even in depth.

Limits:

- Set on 70 overview scans, most at -200 mV and 100 pA, and checked by eye on the same scans, so there is no independent test yet.
  On those, no false patch is left, but a few rows at the edge of the frame are missed.
- The depth changes with bias and current, and a CO tip shows the rows *higher* than the Cu, so they are not found.
- Rows cut off by the edge of the frame are sometimes missed or found only in part.
- Bright adsorbates on a row are marked as row.

As a library: `CuoxMaskFinder::default().find(&z, size_m)`, with `read_sxm` to read the file and `SxmChannel::forward_array` for `z`.
`z` has to grow away from the surface, as in the scan files looked at so far.
It is also a `RowFinder` (`src/analyzer/rows.rs`), which gives the middle line of each row; [`o-tip`](plans/o-tip-pickup.md) picks the spots to dip at from it.

## An image: bands across the frame

Any other image goes to the older `CuoxRowDetector`, which the rest of this page describes.

## Running it

```bash
cargo build --release --features cuox
cuox-finder -i frame.png -c 0.05
```

| Flag | Default | Meaning |
|---|---|---|
| `-i, --input` | required | image file (PNG, grayscale or RGB; RGB is reduced to luma) |
| `-c, --calibration` | none | nm per pixel; adds `center_nm` and `width_nm` to the output |
| `-a, --angle` | auto | fixed band angle in degrees, skips the angle search |
| `--var-radius` | 5 | texture window radius in px |
| `--threshold` | 0.3 | band threshold, as a fraction of the profile maximum |
| `--min-band-width` | 5 | narrowest band kept, in px |

The input is a raster image, not an `.sxm`: export the frame from your viewer first.
The output is JSON on stdout; nothing is written to disk and nothing is plotted.
The `cuox` feature only pulls in the `image` crate for decoding.

## How it works

```mermaid
flowchart TB
    img["image → grayscale<br/>values in 0..1"] --> score
    subgraph score ["score map: what looks like a band"]
        direction LR
        tex["texture<br/>local variance,<br/>radius r"] --> mx["keep the larger<br/>per pixel"]
        dark["darkness<br/>below local mean<br/>and global median,<br/>radius 3r"] --> mx
    end
    score --> angle
    subgraph angle ["band direction"]
        direction LR
        coarse["coarse sweep<br/>0–179° in 1° steps<br/>on a 4× smaller map"] --> fine["fine sweep<br/>±2° in 0.1° steps<br/>at full resolution"]
    end
    angle --> profile["project the score map<br/>across the bands"]
    profile --> bands["runs above threshold × max,<br/>at least min-band-width wide"]
    bands --> out["JSON: angle, bands<br/>(centre, edges, width, lines)"]
```

1. **Score map.** Every pixel gets two scores, each normalised to 0..1, and keeps the larger.
   *Texture* is the local variance in a (2r+1)² window, high on the O-tip checkerboard.
   *Darkness* is how far the pixel lies below its local mean (window radius 3r) plus how far below the image median, high on the dark bands a Cu tip sees.
   Summed-area tables keep both cheap.
2. **Direction.** Project the score map onto a line at angle θ, averaging pixels into 1 px bins.
   When θ is across the bands, the profile swings hard between band and gap, so the angle with the largest profile variance wins (a Radon-style search, not an FFT).
   A coarse sweep on a downsampled map finds the region; a fine sweep at full resolution pins it down.
3. **Bands.** At the chosen angle, every contiguous run of the profile above `threshold × max` is a band, if it is at least `min_band_width` bins wide.
   Its centre is the profile-weighted mean.
4. **Back to the image.** Each band's centre and edges become line segments across the image, clipped to its border.

The angle convention: θ is the direction of the projection axis, the band *normal*, measured from the image y axis. θ ≈ 0° means horizontal bands, θ ≈ 90° vertical ones.

## The output

```json
{
  "angle_deg": 1.3,
  "bands_count": 1,
  "bands": [
    {
      "center_px": 42.7,
      "edge_low_px": 38,
      "edge_high_px": 47,
      "width_px": 9,
      "center_line":    { "start": { "y": 0, "x": 0 }, "end": { "y": 0, "x": 255 } },
      "edge_low_line":  { "start": { "y": 0, "x": 0 }, "end": { "y": 0, "x": 255 } },
      "edge_high_line": { "start": { "y": 0, "x": 0 }, "end": { "y": 0, "x": 255 } },
      "center_nm": 2.1,
      "width_nm": 0.45
    }
  ]
}
```

(Values illustrative.)
Two kinds of coordinates:

- The `*_px` fields are positions **along the projection axis**, counted from the image corner with the smallest projection.
  They are not image coordinates.
  `edge_high_px` is exclusive.
- The `*_line` fields are in image pixels, `(y, x)`.
  A line that misses the image is `null`.

## As a library

`CuoxRowDetector` implements the `Analyzer` trait (`src/analyzer/`), which takes an `AnalyzerInput` (channel name, rows of `f32`, optional calibration in m/px) and returns an `AnalyzerOutput` with a JSON value.
It needs no controller, so it runs the same on a saved frame and on one just scanned.

```rust
use rusty_tip::analyzer::{Analyzer, AnalyzerInput, CuoxRowDetector};

let detector = CuoxRowDetector { threshold: 0.4, ..Default::default() };
let out = detector.analyze(&AnalyzerInput {
    channel_name: "Z".into(),
    data: frame,                     // Vec<Vec<f32>>
    calibration_m_per_px: Some(5e-11),
})?;
let bands = &out.data["bands"];
```

The JSON is the only result format; the band types are private.
No routine calls the detector yet: it is used offline by `cuox-finder`, and is the planned first step of the [O-tip pickup](plans/o-tip-pickup.md).

## Limitations

- One direction for the whole frame, straight parallel bands.
- No plane or line levelling: a tilted frame biases the darkness score.
  Level before exporting.
- The threshold is relative to the profile maximum, so a frame without rows still yields "bands" unless it is perfectly flat.
  Check `bands_count` against what you see.
- The darkness score only rewards dark bands.
- Too-small input (under 4×4 px) returns JSON with an `error` field and no bands, not a failure.
