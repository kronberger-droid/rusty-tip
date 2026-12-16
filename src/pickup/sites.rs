//! Where on the bands to dip, and where to take the close-up.

use nanonis_rs::Position;
use nanonis_rs::scan::ScanFrame;

use crate::analyzer::rows::Band;

/// A place to dip at, and the way the band runs there.
#[derive(Debug, Clone, Copy)]
pub(super) struct Site {
    at: Position,
    /// Unit vector, zero for a band without a length.
    along: (f64, f64),
}

impl Site {
    /// The place this far along the band.
    pub fn shifted(&self, by_m: f64) -> Position {
        Position::new(
            self.at.x + by_m * self.along.0,
            self.at.y + by_m * self.along.1,
        )
    }
}

/// Up to `count` places to dip at: the middle of every band first, then
/// nearer to their ends.
pub(super) fn sites(
    bands: &[Band],
    frame: &ScanFrame,
    (width, lines): (usize, usize),
    count: usize,
) -> Vec<Site> {
    let along = [0.5, 0.25, 0.75, 0.375, 0.625, 0.125, 0.875];
    along
        .iter()
        .flat_map(|part| bands.iter().map(move |band| (part, band)))
        .map(|(part, Band { from, to, .. })| {
            let point = |part: f64| {
                let column = from.0 + part * (to.0 - from.0);
                let row = from.1 + part * (to.1 - from.1);
                on_sample(frame, column / width as f64, row / lines as f64)
            };
            let (start, end) = (point(0.0), point(1.0));
            let (x, y) = (end.x - start.x, end.y - start.y);
            let length = x.hypot(y).max(f64::MIN_POSITIVE);
            Site {
                at: point(*part),
                along: (x / length, y / length),
            }
        })
        .take(count)
        .collect()
}

/// What a close-up has to look like.
#[derive(Debug, Clone, Copy)]
pub(super) struct CloseUp {
    /// Length along the band.
    pub height_m: f64,
    /// Bare surface to either side of the band.
    pub margin_m: f64,
    /// Distance to keep from the mark of a dip.
    pub clearance_m: f64,
}

/// A frame laid onto a band: its lines run across the rows and its height
/// along them, as wide as the band and the margins. All of it lies inside the
/// image, since a band the edge cuts off looks narrower than it is, and as far
/// from the `dips` as there is room. `None` if nowhere fits.
pub(super) fn close_up_frame(
    bands: &[Band],
    image: &ScanFrame,
    (width, lines): (usize, usize),
    dips: &[Position],
    want: CloseUp,
) -> Option<ScanFrame> {
    const STEP_M: f64 = 0.25e-9;
    let m_per_px = f64::from(image.width_m) / width as f64;
    let mut best: Option<(f64, ScanFrame)> = None;
    for band in bands {
        let point =
            |(column, row): (f64, f64)| on_sample(image, column / width as f64, row / lines as f64);
        let (start, end) = (point(band.from), point(band.to));
        let (x, y) = (end.x - start.x, end.y - start.y);
        let length = x.hypot(y);
        let room = length - want.height_m;
        if room.is_nan() || room < 0.0 {
            continue;
        }
        let (x, y) = (x / length, y / length);
        // The frame turns clockwise, which takes up to (sin, cos). Either way
        // along the band will do, so it turns by a quarter at most.
        let mut angle = x.atan2(y).to_degrees();
        if angle > 90.0 {
            angle -= 180.0;
        } else if angle <= -90.0 {
            angle += 180.0;
        }
        let width_m = band.width * m_per_px + 2.0 * want.margin_m;

        for step in 0..=(room / STEP_M + 1e-6) as usize {
            let along = want.height_m / 2.0 + step as f64 * STEP_M;
            let center = Position::new(start.x + along * x, start.y + along * y);
            // How far outside the frame the nearest dip is.
            let distance = dips
                .iter()
                .map(|dip| {
                    let (dx, dy) = (dip.x - center.x, dip.y - center.y);
                    let beyond = (dx * x + dy * y).abs() - want.height_m / 2.0;
                    let beside = (dx * y - dy * x).abs() - width_m / 2.0;
                    beyond.max(beside)
                })
                .fold(f64::INFINITY, f64::min);
            if distance < want.clearance_m || best.is_some_and(|(most, _)| distance <= most) {
                continue;
            }
            let frame = ScanFrame::new(center, width_m as f32, want.height_m as f32, angle as f32);
            if lies_inside(&frame, image) {
                best = Some((distance, frame));
            }
        }
    }
    best.map(|(_, frame)| frame)
}

/// Whether all corners of `frame` are in `image`.
fn lies_inside(frame: &ScanFrame, image: &ScanFrame) -> bool {
    // What the rounding to f32 may cost.
    const SLACK_M: f64 = 1e-12;
    let (sin, cos) = f64::from(-image.angle_deg).to_radians().sin_cos();
    [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)]
        .into_iter()
        .all(|(right, down)| {
            let corner = on_sample(frame, right, down);
            let (x, y) = (corner.x - image.center.x, corner.y - image.center.y);
            (x * cos + y * sin).abs() <= f64::from(image.width_m) / 2.0 + SLACK_M
                && (y * cos - x * sin).abs() <= f64::from(image.height_m) / 2.0 + SLACK_M
        })
}

/// The place under a point of the image, given as parts of its width from
/// the left and of its height from the top. The frame turns clockwise.
fn on_sample(frame: &ScanFrame, right: f64, down: f64) -> Position {
    let right = (right - 0.5) * f64::from(frame.width_m);
    let up = (0.5 - down) * f64::from(frame.height_m);
    let (sin, cos) = f64::from(-frame.angle_deg).to_radians().sin_cos();
    Position::new(
        frame.center.x + right * cos - up * sin,
        frame.center.y + right * sin + up * cos,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(at: Position, x: f64, y: f64) {
        assert!(
            (at.x - x).hypot(at.y - y) < 1e-14,
            "{at:?} is not {x:e}, {y:e}"
        );
    }

    #[test]
    fn the_top_right_corner_is_where_it_is_on_the_sample() {
        let frame = |angle| ScanFrame::new(Position::new(1e-9, 2e-9), 10e-9, 6e-9, angle);
        close(on_sample(&frame(0.0), 1.0, 0.0), 6e-9, 5e-9);
        // A quarter turn clockwise takes right to down and up to right.
        close(on_sample(&frame(90.0), 1.0, 0.0), 4e-9, -3e-9);
    }

    #[test]
    fn every_band_is_tried_before_one_is_tried_twice() {
        let frame = ScanFrame::new(Position::new(0.0, 0.0), 10e-9, 10e-9, 0.0);
        let upright = |column| Band {
            from: (column, 0.0),
            to: (column, 100.0),
            width: 10.0,
        };
        let found = sites(&[upright(20.0), upright(80.0)], &frame, (100, 100), 3);
        assert_eq!(found.len(), 3);
        close(found[0].shifted(0.0), -3e-9, 0.0);
        close(found[1].shifted(0.0), 3e-9, 0.0);
        close(found[2].shifted(0.0), -3e-9, 2.5e-9);
        // Along the band, which runs down the image.
        close(found[0].shifted(1e-9), -3e-9, -1e-9);
        assert!(sites(&[], &frame, (100, 100), 3).is_empty());
    }

    const WANT: CloseUp = CloseUp {
        height_m: 6e-9,
        margin_m: 2e-9,
        clearance_m: 1e-9,
    };

    /// 20 nm in 200 pixels.
    fn image(angle: f32) -> ScanFrame {
        ScanFrame::new(Position::new(0.0, 0.0), 20e-9, 20e-9, angle)
    }

    fn band(from: (f64, f64), to: (f64, f64)) -> Band {
        Band {
            from,
            to,
            width: 35.0,
        }
    }

    #[test]
    fn a_close_up_is_as_wide_as_the_band_and_its_margins() {
        let upright = band((100.0, 0.0), (100.0, 200.0));
        let dip = Position::new(0.0, 1e-9);
        let frame = close_up_frame(&[upright], &image(0.0), (200, 200), &[dip], WANT).unwrap();
        assert!((frame.width_m - 7.5e-9).abs() < 1e-14, "{frame:?}");
        assert!((frame.height_m - 6e-9).abs() < 1e-14);
        assert_eq!(frame.angle_deg, 0.0);
        // As far from the dip as the image goes, on the band.
        close(frame.center, 0.0, -7e-9);
    }

    /// Whichever way the band and the image are turned, the ends of the
    /// frame's middle line are on the band.
    #[test]
    fn a_close_up_lies_along_the_band() {
        for turned in [0.0, 30.0, -75.0] {
            for (from, to) in [
                ((60.0, 0.0), (140.0, 200.0)),
                ((140.0, 0.0), (60.0, 200.0)),
                ((0.0, 100.0), (200.0, 100.0)),
            ] {
                let image = image(turned);
                let bands = [band(from, to)];
                let frame = close_up_frame(&bands, &image, (200, 200), &[], WANT).unwrap();
                assert!(frame.angle_deg.abs() <= 90.0);
                let start = on_sample(&image, from.0 / 200.0, from.1 / 200.0);
                let end = on_sample(&image, to.0 / 200.0, to.1 / 200.0);
                let length = (end.x - start.x).hypot(end.y - start.y);
                for down in [0.0, 1.0] {
                    let at = on_sample(&frame, 0.5, down);
                    let off =
                        (at.x - start.x) * (end.y - start.y) - (at.y - start.y) * (end.x - start.x);
                    assert!((off / length).abs() < 1e-14, "{turned} {from:?}: {frame:?}");
                }
            }
        }
    }

    #[test]
    fn a_close_up_keeps_clear_of_the_dips_or_is_not_taken() {
        let left = band((50.0, 0.0), (50.0, 200.0));
        let right = band((150.0, 0.0), (150.0, 200.0));
        let on = |x: f64| [-6e-9, 0.0, 6e-9].map(|y| Position::new(x, y));
        let find = |bands: &[Band], dips: &[Position]| {
            close_up_frame(bands, &image(0.0), (200, 200), dips, WANT)
        };
        assert!(find(&[left], &on(-5e-9)).is_none());
        let frame = find(&[left, right], &on(-5e-9)).unwrap();
        assert!((frame.center.x - 5e-9).abs() < 1e-14, "{frame:?}");
        // Cut off by the edge, and too short for the frame.
        assert!(find(&[band((20.0, 0.0), (20.0, 200.0))], &[]).is_none());
        assert!(find(&[band((50.0, 0.0), (50.0, 40.0))], &[]).is_none());
    }
}
