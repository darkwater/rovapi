//! A route's line on the ground, and vehicles' movements along it.

use super::{LatLon, Plane, Xy};

/// Vertices of a [`Line`] closer than this to it without them are left out.
const TOLERANCE_METRES: f64 = 1.0;
/// The most a vehicle can drive along its line between two positions: this
/// many times the distance between them, plus some for hairpins and loops.
const MAX_DETOUR_FACTOR: f64 = 3.0;
const MAX_DETOUR_METRES: f64 = 200.0;
/// What a metre driven beyond the straight distance weighs against a metre
/// between a position and the line, when a movement fits in several places.
const DETOUR_WEIGHT: f64 = 0.1;

/// A polyline in a local flat projection, simplified, with the distance
/// along it at each vertex.
#[derive(Clone, Debug)]
pub struct Line {
    plane: Plane,
    vertices: Vec<Vertex>,
}

#[derive(Clone, Copy, Debug)]
struct Vertex {
    at: Xy,
    /// Metres along the line.
    along: f64,
}

/// A place where the line passes a position.
#[derive(Clone, Copy, Debug)]
struct Pass {
    along: f64,
    /// Metres between the position and the line.
    gap: f64,
}

/// A movement along a line, in metres along it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Stretch {
    pub start: f64,
    pub end: f64,
}

impl Line {
    /// `None` when the points do not make a line.
    pub fn new(points: &[LatLon]) -> Option<Self> {
        let plane = Plane::at(*points.first()?);
        let projected: Vec<Xy> = points.iter().map(|&point| plane.project(point)).collect();
        let mut vertices: Vec<Vertex> = Vec::new();
        let needed = needed(&projected, TOLERANCE_METRES);
        for at in projected
            .into_iter()
            .zip(needed)
            .filter_map(|(at, needed)| needed.then_some(at))
        {
            let along = match vertices.last() {
                Some(last) if last.at == at => continue,
                Some(last) => last.along + last.at.distance(at),
                None => 0.0,
            };
            vertices.push(Vertex { at, along });
        }
        vertices.shrink_to_fit();
        (vertices.len() > 1).then_some(Self { plane, vertices })
    }

    /// A line through points at known distances along it, in order.
    pub fn measured(points: &[(LatLon, f64)]) -> Option<Self> {
        let plane = Plane::at(points.first()?.0);
        let projected: Vec<Xy> = points.iter().map(|&(at, _)| plane.project(at)).collect();
        let needed = needed(&projected, TOLERANCE_METRES);
        let mut vertices: Vec<Vertex> = Vec::new();
        for ((at, &(_, along)), needed) in projected.into_iter().zip(points).zip(needed) {
            if needed && vertices.last().is_none_or(|last| last.along < along) {
                vertices.push(Vertex { at, along });
            }
        }
        vertices.shrink_to_fit();
        (vertices.len() > 1).then_some(Self { plane, vertices })
    }

    pub fn vertex_count(&self) -> usize {
        self.vertices.len()
    }

    /// The position `along` metres along the line.
    pub fn position_at(&self, along: f64) -> LatLon {
        let next = self
            .vertices
            .partition_point(|vertex| vertex.along <= along)
            .clamp(1, self.vertices.len() - 1);
        let (from, to) = (self.vertices[next - 1], self.vertices[next]);
        let fraction = ((along - from.along) / (to.along - from.along)).clamp(0.0, 1.0);
        self.plane.unproject(from.at.lerp(to.at, fraction))
    }

    /// The place on the line nearest to `position`, if within `reach` metres.
    pub fn nearest(&self, position: LatLon, reach: f64) -> Option<f64> {
        self.passes(position, reach)
            .into_iter()
            .min_by(|a, b| a.gap.total_cmp(&b.gap))
            .map(|pass| pass.along)
    }

    /// Which stretch a vehicle that went between two positions followed.
    /// `None` when either is more than `reach` metres from the line, or it
    /// cannot have followed the line between them. Vehicles do not go back
    /// along their line: one that seems to, by no more than `jitter` metres,
    /// stayed where it was.
    pub fn follow(&self, from: LatLon, to: LatLon, reach: f64, jitter: f64) -> Option<Stretch> {
        let distance = from.distance(to);
        let starts = self.passes(from, reach);
        if starts.is_empty() {
            return None;
        }
        let ends = self.passes(to, reach);
        let mut best: Option<(f64, Stretch)> = None;
        for start in &starts {
            for end in &ends {
                let driven = end.along - start.along;
                if driven < -jitter || driven > distance * MAX_DETOUR_FACTOR + MAX_DETOUR_METRES {
                    continue;
                }
                let detour = if driven < 0.0 {
                    -driven
                } else {
                    (driven - distance).max(0.0) * DETOUR_WEIGHT
                };
                let cost = start.gap + end.gap + detour;
                if best.is_none_or(|(least, _)| cost < least) {
                    let stretch = Stretch {
                        start: start.along,
                        end: end.along.max(start.along),
                    };
                    best = Some((cost, stretch));
                }
            }
        }
        best.map(|(_, stretch)| stretch)
    }

    /// The vertices strictly inside a stretch, each with the fraction of the
    /// stretch before it.
    pub fn vertices_in(&self, stretch: Stretch) -> impl Iterator<Item = (LatLon, f64)> {
        let Stretch { start, end } = stretch;
        let first = self
            .vertices
            .partition_point(|vertex| vertex.along <= start);
        self.vertices[first..]
            .iter()
            .take_while(move |vertex| vertex.along < end)
            .map(move |vertex| {
                (
                    self.plane.unproject(vertex.at),
                    (vertex.along - start) / (end - start),
                )
            })
    }

    /// Every place where the line comes closest to `position` for a while
    /// and is within `reach` metres of it: several where it loops, or goes
    /// back the way it came.
    fn passes(&self, position: LatLon, reach: f64) -> Vec<Pass> {
        let point = self.plane.project(position);
        let mut segments = self
            .vertices
            .windows(2)
            .map(|pair| {
                let (offset, gap) = point.onto_segment(pair[0].at, pair[1].at);
                Pass {
                    along: pair[0].along + offset,
                    gap,
                }
            })
            .peekable();
        let mut passes = Vec::new();
        let mut before = f64::INFINITY;
        while let Some(pass) = segments.next() {
            let after = segments.peek().map_or(f64::INFINITY, |next| next.gap);
            if pass.gap <= reach && pass.gap < before && pass.gap <= after {
                passes.push(pass);
            }
            before = pass.gap;
        }
        passes
    }
}

/// Which points are needed for a line through them to stay within `tolerance`
/// metres of all of them (Douglas–Peucker); the first and last always are.
pub fn needed(points: &[Xy], tolerance: f64) -> Vec<bool> {
    if points.is_empty() {
        return Vec::new();
    }
    let mut keep = vec![false; points.len()];
    keep[0] = true;
    keep[points.len() - 1] = true;
    let mut spans = vec![(0, points.len() - 1)];
    while let Some((first, last)) = spans.pop() {
        let farthest = (first + 1..last)
            .map(|index| {
                let (_, gap) = points[index].onto_segment(points[first], points[last]);
                (index, gap)
            })
            .max_by(|a, b| a.1.total_cmp(&b.1));
        if let Some((index, gap)) = farthest
            && gap > tolerance
        {
            keep[index] = true;
            spans.push((first, index));
            spans.push((index, last));
        }
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;

    const REACH: f64 = 30.0;
    const JITTER: f64 = 50.0;

    /// A position in metres east and north of a corner in Utrecht.
    fn at(east: f64, north: f64) -> LatLon {
        Plane::at(LatLon::new(52.0, 5.0)).unproject(Xy { east, north })
    }

    fn line(points: &[(f64, f64)]) -> Line {
        let points: Vec<_> = points
            .iter()
            .map(|&(east, north)| at(east, north))
            .collect();
        Line::new(&points).unwrap()
    }

    fn assert_stretch(stretch: Option<Stretch>, start: f64, end: f64) {
        let stretch = stretch.expect("a stretch");
        assert!(
            (stretch.start - start).abs() < 0.5 && (stretch.end - end).abs() < 0.5,
            "{stretch:?} is not {start}..{end}"
        );
    }

    #[test]
    fn corners_between_positions_are_found() {
        let line = line(&[(0.0, 0.0), (500.0, 0.0), (500.0, 500.0)]);
        let stretch = line.follow(at(400.0, 5.0), at(495.0, 300.0), REACH, JITTER);
        assert_stretch(stretch, 400.0, 800.0);
        let vertices: Vec<_> = line.vertices_in(stretch.unwrap()).collect();
        assert_eq!(vertices.len(), 1);
        assert!(vertices[0].0.distance(at(500.0, 0.0)) < 0.1);
        assert!((vertices[0].1 - 0.25).abs() < 0.01);
        assert!(line.position_at(800.0).distance(at(500.0, 300.0)) < 0.1);
    }

    #[test]
    fn positions_away_from_the_line_do_not_follow_it() {
        let line = line(&[(0.0, 0.0), (1000.0, 0.0)]);
        assert_eq!(
            line.follow(at(100.0, 0.0), at(200.0, 40.0), REACH, JITTER),
            None
        );
        assert_eq!(line.nearest(at(200.0, 40.0), REACH), None);
        // Nor does driving it the wrong way, beyond some jitter.
        assert_eq!(
            line.follow(at(500.0, 0.0), at(300.0, 0.0), REACH, JITTER),
            None
        );
        let jitter = line.follow(at(500.0, 0.0), at(490.0, 0.0), REACH, JITTER);
        assert_stretch(jitter, 500.0, 500.0);
        assert_eq!(line.vertices_in(jitter.unwrap()).count(), 0);
    }

    #[test]
    fn lines_that_go_back_the_way_they_came_match_the_right_leg() {
        let line = line(&[(0.0, 0.0), (1000.0, 0.0), (1000.0, 4.0), (0.0, 4.0)]);
        let out = line.follow(at(300.0, 2.0), at(400.0, 2.0), REACH, JITTER);
        assert_stretch(out, 300.0, 400.0);
        let back = line.follow(at(400.0, 2.0), at(300.0, 2.0), REACH, JITTER);
        assert_stretch(back, 1604.0, 1704.0);
    }

    #[test]
    fn hairpins_are_driven_around() {
        let line = line(&[(0.0, 0.0), (1000.0, 0.0), (1000.0, 40.0), (0.0, 40.0)]);
        let around = line.follow(at(950.0, 0.0), at(900.0, 40.0), REACH, JITTER);
        assert_stretch(around, 950.0, 1140.0);
        assert_eq!(line.vertices_in(around.unwrap()).count(), 2);
    }

    #[test]
    fn shortcuts_off_a_long_way_round_are_not_filled_in() {
        let line = line(&[(0.0, 0.0), (0.0, 2000.0), (100.0, 2000.0), (100.0, 0.0)]);
        assert_eq!(
            line.follow(at(0.0, 0.0), at(100.0, 0.0), REACH, JITTER),
            None
        );
    }

    #[test]
    fn needless_vertices_are_dropped() {
        let line = line(&[
            (0.0, 0.0),
            (100.0, 0.5),
            (100.0, 0.5),
            (200.0, 0.0),
            (200.0, 50.0),
        ]);
        assert_eq!(line.vertex_count(), 3);
        assert!(Line::new(&[]).is_none());
        assert!(Line::new(&[at(0.0, 0.0), at(0.0, 0.0)]).is_none());
    }
}
