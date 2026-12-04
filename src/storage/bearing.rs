//! Stop bearings: the compass heading of vehicles at a stop, measured along
//! the route shapes passing it.
//!
//! For every pattern (distinct stop sequence of a route) the stop is located
//! on the pattern's shape, and the shape's heading over a short stretch
//! around that point is taken. Headings from all patterns calling at a stop
//! are averaged, weighted by trip count. A stop whose headings disagree, such
//! as one served in both directions, gets no bearing.

use std::collections::HashMap;

const EARTH_RADIUS_METRES: f64 = 6_371_000.0;
/// Half the length of the shape stretch whose direction is the heading.
const HEADING_HALF_SPAN_METRES: f64 = 15.0;
/// How far a stop may be from its shape and still be placed on it.
const MAX_SNAP_METRES: f64 = 75.0;
/// When projecting geometrically, the earliest segment within this margin of
/// the nearest one wins, so a loop is matched on its first pass.
const FIRST_PASS_MARGIN_METRES: f64 = 20.0;
/// Mean resultant length below which headings count as disagreeing.
pub(super) const MIN_AGREEMENT: f64 = 0.8;

/// A shape in a local flat projection, with arc length along it.
pub(super) struct Shape {
    origin: (f64, f64),
    points: Vec<(f64, f64)>,
    /// Arc length at each point, in metres.
    arc: Vec<f64>,
    /// The feed's `shape_dist_traveled` at each point, when every point has one.
    feed_distance: Option<Vec<f64>>,
}

impl Shape {
    /// Builds a shape from `(latitude, longitude, shape_dist_traveled)` points.
    pub(super) fn new(points: &[(f64, f64, Option<f64>)]) -> Option<Self> {
        let &(latitude, longitude, _) = points.first()?;
        let origin = (latitude, longitude);
        let projected: Vec<_> = points
            .iter()
            .map(|&(latitude, longitude, _)| project(origin, (latitude, longitude)))
            .collect();
        let mut arc = Vec::with_capacity(projected.len());
        let mut length = 0.0;
        for (index, point) in projected.iter().enumerate() {
            if index > 0 {
                length += distance(projected[index - 1], *point);
            }
            arc.push(length);
        }
        let feed_distance = points
            .iter()
            .map(|point| point.2)
            .collect::<Option<Vec<_>>>()
            .filter(|distances| distances.windows(2).all(|pair| pair[0] <= pair[1]));
        (length > 0.0).then_some(Self {
            origin,
            points: projected,
            arc,
            feed_distance,
        })
    }

    fn length(&self) -> f64 {
        *self.arc.last().unwrap_or(&0.0)
    }

    /// The position at arc length `at`, clamped to the shape.
    fn point_at(&self, at: f64) -> (f64, f64) {
        let at = at.clamp(0.0, self.length());
        let index = self
            .arc
            .partition_point(|&arc| arc <= at)
            .clamp(1, self.arc.len() - 1);
        let (start, end) = (self.points[index - 1], self.points[index]);
        let span = self.arc[index] - self.arc[index - 1];
        let fraction = if span > 0.0 {
            (at - self.arc[index - 1]) / span
        } else {
            0.0
        };
        (
            start.0 + (end.0 - start.0) * fraction,
            start.1 + (end.1 - start.1) * fraction,
        )
    }

    /// Heading in radians clockwise from north at arc length `at`.
    fn heading_at(&self, at: f64) -> Option<f64> {
        let from = self.point_at(at - HEADING_HALF_SPAN_METRES);
        let to = self.point_at(at + HEADING_HALF_SPAN_METRES);
        (distance(from, to) >= 1.0).then(|| (to.0 - from.0).atan2(to.1 - from.1))
    }

    /// Arc length of the feed distance `value`, if the feed gives distances.
    fn arc_at_feed_distance(&self, value: f64) -> Option<f64> {
        let feed = self.feed_distance.as_ref()?;
        if value < feed[0] || value > *feed.last()? {
            return None;
        }
        let index = feed
            .partition_point(|&distance| distance <= value)
            .clamp(1, feed.len() - 1);
        let span = feed[index] - feed[index - 1];
        let fraction = if span > 0.0 {
            (value - feed[index - 1]) / span
        } else {
            0.0
        };
        Some(self.arc[index - 1] + (self.arc[index] - self.arc[index - 1]) * fraction)
    }

    /// Projects `point` onto the shape at or after arc length `after`,
    /// preferring the first pass when the shape comes near it more than once.
    fn project_after(&self, point: (f64, f64), after: f64) -> Option<f64> {
        let first = self
            .arc
            .partition_point(|&arc| arc <= after)
            .saturating_sub(1);
        let candidates: Vec<(f64, f64)> = (first..self.points.len() - 1)
            .map(|index| {
                let (start, end) = (self.points[index], self.points[index + 1]);
                let (offset, gap) = project_onto_segment(point, start, end);
                (gap, self.arc[index] + offset)
            })
            .filter(|&(_, at)| at >= after)
            .collect();
        let nearest = candidates
            .iter()
            .map(|&(gap, _)| gap)
            .fold(f64::INFINITY, f64::min);
        if nearest > MAX_SNAP_METRES {
            return None;
        }
        candidates
            .into_iter()
            .find(|&(gap, _)| gap <= nearest + FIRST_PASS_MARGIN_METRES)
            .map(|(_, at)| at)
    }

    /// Headings at each stop of a pattern along this shape. `stops` are
    /// `(latitude, longitude)` positions and `feed_distances` their
    /// `shape_dist_traveled`, both in calling order.
    pub(super) fn stop_headings(
        &self,
        stops: &[Option<(f64, f64)>],
        feed_distances: &[Option<f64>],
    ) -> Vec<Option<f64>> {
        let mut progress = 0.0;
        stops
            .iter()
            .zip(feed_distances)
            .map(|(&stop, &feed_distance)| {
                let stop = project(self.origin, stop?);
                let by_distance = feed_distance
                    .and_then(|value| self.arc_at_feed_distance(value))
                    .filter(|&at| {
                        at >= progress - MAX_SNAP_METRES
                            && distance(self.point_at(at), stop) <= MAX_SNAP_METRES
                    });
                let at = by_distance.or_else(|| self.project_after(stop, progress))?;
                progress = progress.max(at);
                self.heading_at(at)
            })
            .collect()
    }
}

/// Trip-weighted circular mean of headings per stop.
#[derive(Default)]
pub(super) struct Bearings(HashMap<i64, (f64, f64, f64)>);

impl Bearings {
    pub(super) fn add(&mut self, stop: i64, heading: f64, weight: f64) {
        let entry = self.0.entry(stop).or_default();
        entry.0 += weight * heading.sin();
        entry.1 += weight * heading.cos();
        entry.2 += weight;
    }

    /// Stops with agreeing headings and their bearing in degrees `[0, 360)`.
    pub(super) fn finish(self) -> impl Iterator<Item = (i64, f64)> {
        self.0
            .into_iter()
            .filter(|&(_, (east, north, weight))| east.hypot(north) / weight >= MIN_AGREEMENT)
            .map(|(stop, (east, north, _))| {
                let degrees = east.atan2(north).to_degrees().rem_euclid(360.0);
                (stop, ((degrees * 10.0).round() / 10.0) % 360.0)
            })
    }
}

/// Equirectangular projection around `origin`: metres east and north.
fn project(origin: (f64, f64), point: (f64, f64)) -> (f64, f64) {
    let scale = origin.0.to_radians().cos();
    (
        (point.1 - origin.1).to_radians() * EARTH_RADIUS_METRES * scale,
        (point.0 - origin.0).to_radians() * EARTH_RADIUS_METRES,
    )
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    (b.0 - a.0).hypot(b.1 - a.1)
}

/// Offset along the segment of the closest point, and the distance to it.
fn project_onto_segment(point: (f64, f64), start: (f64, f64), end: (f64, f64)) -> (f64, f64) {
    let (dx, dy) = (end.0 - start.0, end.1 - start.1);
    let length_squared = dx * dx + dy * dy;
    let t = if length_squared > 0.0 {
        (((point.0 - start.0) * dx + (point.1 - start.1) * dy) / length_squared).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let closest = (start.0 + t * dx, start.1 + t * dy);
    (t * length_squared.sqrt(), distance(point, closest))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Roughly 111 m per 0.001° latitude; at 52°N, 0.001° longitude is 68 m.
    const LAT: f64 = 52.0;
    const LON: f64 = 5.0;

    fn degrees(heading: Option<f64>) -> f64 {
        heading.unwrap().to_degrees().rem_euclid(360.0)
    }

    fn shape(points: &[(f64, f64)]) -> Shape {
        let points: Vec<_> = points.iter().map(|&(lat, lon)| (lat, lon, None)).collect();
        Shape::new(&points).unwrap()
    }

    #[test]
    fn heading_follows_the_road_not_the_next_stop() {
        // East along a street, then a sharp turn north 40 m after the stop.
        let street = shape(&[(LAT, LON), (LAT, LON + 0.002), (LAT + 0.003, LON + 0.002)]);
        let stops = [
            Some((LAT + 0.0001, LON + 0.0014)),
            Some((LAT + 0.002, LON + 0.0021)),
        ];
        let headings = street.stop_headings(&stops, &[None, None]);
        assert!((degrees(headings[0]) - 90.0).abs() < 1.0);
        assert!(degrees(headings[1]).min(360.0 - degrees(headings[1])) < 1.0);
    }

    #[test]
    fn loops_match_each_stop_on_the_right_pass() {
        // Out east on the south side, back west 20 m further north.
        let line = shape(&[
            (LAT, LON),
            (LAT, LON + 0.004),
            (LAT + 0.0002, LON + 0.004),
            (LAT + 0.0002, LON),
        ]);
        // The same kerb position is visited outbound first, then inbound.
        let stops = [
            Some((LAT + 0.00005, LON + 0.002)),
            Some((LAT + 0.00015, LON + 0.001)),
        ];
        let headings = line.stop_headings(&stops, &[None, None]);
        assert!((degrees(headings[0]) - 90.0).abs() < 1.0);
        assert!((degrees(headings[1]) - 270.0).abs() < 1.0);
    }

    #[test]
    fn feed_distances_place_stops_when_consistent() {
        let points = [
            (LAT, LON, Some(0.0)),
            (LAT, LON + 0.002, Some(137.0)),
            (LAT + 0.002, LON + 0.002, Some(359.0)),
        ];
        let line = Shape::new(&points).unwrap();
        // The stop sits near the corner; its feed distance says it is on the
        // northbound leg, which geometry alone could not decide.
        let stops = [Some((LAT + 0.0001, LON + 0.002))];
        let heading = line.stop_headings(&stops, &[Some(160.0)])[0];
        assert!(degrees(heading).min(360.0 - degrees(heading)) < 1.0);
        // A distance that would place it far away is ignored.
        let heading = line.stop_headings(&[Some((LAT, LON + 0.0005))], &[Some(300.0)])[0];
        assert!((degrees(heading) - 90.0).abs() < 1.0);
    }

    #[test]
    fn stops_far_from_the_shape_are_skipped() {
        let line = shape(&[(LAT, LON), (LAT, LON + 0.002)]);
        assert_eq!(
            line.stop_headings(&[Some((LAT + 0.01, LON))], &[None]),
            [None]
        );
    }

    #[test]
    fn opposing_headings_cancel_and_agreeing_ones_average() {
        let mut bearings = Bearings::default();
        bearings.add(1, 0.0_f64.to_radians(), 3.0);
        bearings.add(1, 180.0_f64.to_radians(), 3.0);
        bearings.add(2, 350.0_f64.to_radians(), 1.0);
        bearings.add(2, 10.0_f64.to_radians(), 1.0);
        bearings.add(3, 80.0_f64.to_radians(), 10.0);
        bearings.add(3, 260.0_f64.to_radians(), 1.0);
        let mut result: Vec<_> = bearings.finish().collect();
        result.sort_by_key(|&(stop, _)| stop);
        assert_eq!(result, [(2, 0.0), (3, 80.0)]);
    }
}
