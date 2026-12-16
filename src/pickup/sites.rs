//! Where on the bands to dip.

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
        .map(|(part, Band { from, to })| {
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
}
