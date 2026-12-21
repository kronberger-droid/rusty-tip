//! Where on the bands to dip, and where to take the close-up.

use nanonis_rs::Position;
use nanonis_rs::scan::ScanFrame;

use crate::analyzer::rows::Band;

/// Distance to keep from the mark of a dip. The rows are gone there.
pub(super) const MARK_M: f64 = 1e-9;

/// How far the dips stay from the ends of a band.
const END_M: f64 = 0.5e-9;

/// Length a band needs for one spot whose dips cover `reach_m`.
pub(super) fn shortest_band(reach_m: f64) -> f64 {
    reach_m + 2.0 * END_M
}

/// Where the dips of one spot start, and the way they go along the band.
#[derive(Debug, Clone, Copy)]
pub(super) struct Site {
    at: Position,
    /// Unit vector.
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

/// Places to dip at, as many as the bands have room for and `most` allows:
/// the middle of every band first, then nearer to their ends. The dips at one
/// go on for `reach_m` along the band, and all of that lies on it. A band
/// with no room for that gets none.
///
/// Every place has a circle around its dips and their marks, and no two
/// circles overlap, on one band or on two that lie close.
///
/// The first `keep_free_m` of a band stay without a dip, for a close-up, if
/// the band has room for both. A shorter one is dipped into all the same: the
/// close-up may fit on another.
pub(super) fn sites(
    bands: &[Band],
    frame: &ScanFrame,
    pixels: (usize, usize),
    most: Option<usize>,
    reach_m: f64,
    keep_free_m: f64,
) -> Vec<Site> {
    let most = most.unwrap_or(usize::MAX);
    let on_bands: Vec<Vec<Site>> = bands
        .iter()
        .map(|band| {
            let (first, length) = start_and_length(band, frame, pixels);
            starts(length, reach_m, most, keep_free_m)
                .into_iter()
                .map(|start_m| Site {
                    at: first.shifted(start_m),
                    ..first
                })
                .collect()
        })
        .collect();
    let ranks = on_bands.iter().map(Vec::len).max().unwrap_or(0);
    let by_rank =
        (0..ranks).flat_map(|rank| on_bands.iter().filter_map(move |sites| sites.get(rank)));
    // Circles that touch are a mark apart, as two places on one band are.
    let apart_m = reach_m + MARK_M - 1e-12;
    let mut clear: Vec<Site> = Vec::new();
    for site in by_rank {
        if clear.len() == most {
            break;
        }
        let middle = site.shifted(reach_m / 2.0);
        let free = clear.iter().all(|taken| {
            let other = taken.shifted(reach_m / 2.0);
            (middle.x - other.x).hypot(middle.y - other.y) >= apart_m
        });
        if free {
            clear.push(*site);
        }
    }
    clear
}

/// The start of a band on the sample, and its length.
fn start_and_length(band: &Band, frame: &ScanFrame, (width, lines): (usize, usize)) -> (Site, f64) {
    let point =
        |(column, row): (f64, f64)| on_sample(frame, column / width as f64, row / lines as f64);
    let (at, end) = (point(band.from), point(band.to));
    let (x, y) = (end.x - at.x, end.y - at.y);
    let length = x.hypot(y);
    let along = (x / length, y / length);
    (Site { at, along }, length)
}

/// Where along a band of this length up to `count` spots start, the one
/// nearest to its middle first.
fn starts(length_m: f64, reach_m: f64, count: usize, keep_free_m: f64) -> Vec<f64> {
    // What rounding leaves of an exact fit still counts as one.
    const SLACK_M: f64 = 1e-15;
    let needed = shortest_band(reach_m);
    let kept = if length_m - keep_free_m + SLACK_M >= needed {
        keep_free_m
    } else {
        0.0
    };
    let (band_m, length_m) = (length_m, length_m - kept);
    let room = length_m - needed + SLACK_M;
    if room.is_nan() || room < 0.0 {
        return Vec::new();
    }
    let pitch = reach_m + MARK_M;
    let fit = ((room / pitch) as usize + 1).min(count);
    let mut from_middle: Vec<f64> = (0..fit)
        .map(|i| (i as f64 - (fit - 1) as f64 / 2.0) * pitch)
        .collect();
    from_middle.sort_by(|a, b| a.abs().total_cmp(&b.abs()));
    from_middle
        .into_iter()
        .map(|offset| kept + (length_m - reach_m) / 2.0 + offset)
        .inspect(|start_m| debug_assert!(start_m + reach_m <= band_m + SLACK_M))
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
    pixels: (usize, usize),
    dips: &[Position],
    want: CloseUp,
) -> Option<ScanFrame> {
    const STEP_M: f64 = 0.25e-9;
    let m_per_px = f64::from(image.width_m) / pixels.0 as f64;
    let mut best: Option<(f64, ScanFrame)> = None;
    for band in bands {
        let (start, length) = start_and_length(band, image, pixels);
        let room = length - want.height_m;
        if room.is_nan() || room < 0.0 {
            continue;
        }
        let (x, y) = start.along;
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
            let center = start.shifted(along);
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
pub(crate) fn on_sample(frame: &ScanFrame, right: f64, down: f64) -> Position {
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
        let bands = [upright(20.0), upright(80.0)];
        let found = sites(&bands, &frame, (100, 100), Some(3), 2e-9, 0.0);
        assert_eq!(found.len(), 3);
        // The middle of the three on a band, then the one before it. The
        // dips go down the image, 1 nm to either side of the middle.
        close(found[0].shifted(0.0), -3e-9, 1e-9);
        close(found[0].shifted(2e-9), -3e-9, -1e-9);
        close(found[1].shifted(0.0), 3e-9, 1e-9);
        close(found[2].shifted(0.0), -3e-9, 4e-9);
        assert!(sites(&[], &frame, (100, 100), None, 2e-9, 0.0).is_empty());
    }

    /// Whatever the length: on the band, and no dip in the mark of another.
    #[test]
    fn as_many_places_as_fit_and_none_in_the_circle_of_another() {
        let frame = ScanFrame::new(Position::new(0.0, 0.0), 20e-9, 20e-9, 0.0);
        let upright = |column| Band {
            from: (column, 0.0),
            to: (column, 100.0),
            width: 10.0,
        };
        let count = |bands: &[Band], most| sites(bands, &frame, (100, 100), most, 4e-9, 0.0).len();
        // 20 nm hold four places of 4 nm, a mark apart.
        assert_eq!(count(&[upright(50.0)], None), 4);
        assert_eq!(count(&[upright(50.0)], Some(3)), 3);
        // Two bands far apart have room for as many each.
        assert_eq!(count(&[upright(20.0), upright(80.0)], None), 8);
        // 2 nm apart the circles of 5 nm overlap, so the second band gets
        // none beside a place of the first.
        let close_by = [upright(50.0), upright(60.0)];
        assert_eq!(count(&close_by, None), 4);
        let found = sites(&close_by, &frame, (100, 100), None, 4e-9, 0.0);
        for (i, a) in found.iter().enumerate() {
            for b in &found[i + 1..] {
                let (a, b) = (a.shifted(2e-9), b.shifted(2e-9));
                assert!((a.x - b.x).hypot(a.y - b.y) >= 5e-9 - 1e-12);
            }
        }
    }

    #[test]
    fn the_start_of_a_band_stays_free_if_the_dips_fit_beside_it() {
        // 9 nm kept of 20 nm: two spots in the rest, where three fit before.
        assert_eq!(starts(20e-9, 4e-9, 3, 9e-9), [10e-9, 15e-9]);
        assert_eq!(starts(20e-9, 4e-9, 3, 0.0).len(), 3);
        // No room for both, so the dips get the band.
        assert_eq!(starts(12e-9, 4e-9, 3, 9e-9), starts(12e-9, 4e-9, 3, 0.0));
        assert_eq!(starts(12e-9, 4e-9, 3, 0.0).len(), 2);
    }

    #[test]
    fn the_dips_stay_on_the_band_and_off_each_other() {
        const REACH_M: f64 = 4e-9;
        let mut most = 0;
        for tenths_nm in 0..250 {
            let length = f64::from(tenths_nm) * 1e-10;
            let mut starts = starts(length, REACH_M, 3, 0.0);
            assert_eq!(starts.is_empty(), tenths_nm < 50, "{length}");
            assert!(starts.len() >= most, "{length}");
            most = starts.len();
            starts.sort_by(f64::total_cmp);
            for start in &starts {
                let end = start + REACH_M;
                assert!(*start > 0.49e-9 && end < length - 0.49e-9, "{length}");
            }
            for next in starts.windows(2) {
                assert!(next[1] - next[0] > REACH_M + 0.99e-9, "{length}");
            }
        }
        assert_eq!(most, 3);
        assert!(starts(f64::NAN, REACH_M, 3, 0.0).is_empty());
        // Every dip at a spot into the mark of the one before.
        assert_eq!(starts(1.5e-9, 0.0, 3, 0.0).len(), 1);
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
