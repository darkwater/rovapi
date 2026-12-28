//! Where a vehicle has been, packed: millions of positions are remembered,
//! but few are ever read, so they are stored small and unpacked on request.
//!
//! Points are kept in blocks of [`BLOCK_POSITIONS`] reported positions, each
//! point as its difference from the one before in variable-length integers:
//! some five bytes for a typical one. The oldest are forgotten by the block.

use std::collections::VecDeque;

use jiff::Timestamp;
use rovapi_models::{Bounds, MAX_TRAIL_SECONDS, Waypoint};

use crate::geo::LatLon;

/// Reported positions per block.
const BLOCK_POSITIONS: usize = 64;
/// Positions farther apart than this, without corners between them, are not
/// joined up.
pub(crate) const MAX_STEP_METRES: f64 = 2_000.0;

/// A place and time, in microdegrees and Unix seconds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Point {
    latitude: i32,
    longitude: i32,
    pub(super) at: i64,
}

impl Point {
    pub(super) fn new(position: LatLon, at: i64) -> Self {
        let micro = |degrees: f64| (degrees * 1e6).round() as i32;
        Self {
            latitude: micro(position.lat),
            longitude: micro(position.lon),
            at,
        }
    }

    pub(super) fn position(self) -> LatLon {
        LatLon::new(
            f64::from(self.latitude) / 1e6,
            f64::from(self.longitude) / 1e6,
        )
    }

    pub(super) fn waypoint(self) -> Waypoint {
        let position = self.position();
        Waypoint(
            position.lat,
            position.lon,
            Timestamp::from_second(self.at).unwrap_or(Timestamp::UNIX_EPOCH),
        )
    }
}

/// A vehicle's path, oldest first: the positions it reported, and the
/// corners it took between them.
#[derive(Debug, Default)]
pub(super) struct Path {
    blocks: VecDeque<Block>,
    last: Point,
    /// The point before the last one, which that is relative to.
    before_last: Point,
    /// Where the last point starts in the last block.
    last_start: usize,
    /// The rectangle around the longest trail there can be, as of the last
    /// position.
    trail_bounds: Option<Bounds>,
}

#[derive(Debug)]
struct Block {
    /// The point before the first one, which that is relative to.
    base: Point,
    /// When the last point was.
    until: i64,
    positions: u16,
    corners: u16,
    packed: Vec<u8>,
}

/// When a trail was last inside `bounds`, in Unix seconds: the end of the last
/// step through them, a step's surroundings counting as inside too.
pub(crate) fn last_inside(trail: &[Waypoint], bounds: &Bounds) -> Option<i64> {
    let place = |point: &Waypoint| (point.0, point.1);
    trail
        .array_windows()
        .rev()
        .find(|[from, to]| Bounds::spanning(place(from), place(to)).overlaps(bounds))
        .map(|[_, to]| to.2.as_second())
}

/// How much a [`Path`] holds.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct PathSize {
    pub positions: usize,
    pub corners: usize,
    pub bytes: usize,
}

impl Path {
    /// The last reported position.
    pub(super) fn last(&self) -> Option<Point> {
        (!self.blocks.is_empty()).then_some(self.last)
    }

    /// Adds a reported position and the corners taken to get there. At
    /// least the last `keep` positions are kept.
    pub(super) fn push(&mut self, corners: &[Point], position: Point, keep: usize) {
        let full = |block: &Block| usize::from(block.positions) >= BLOCK_POSITIONS;
        if self.blocks.back().is_none_or(full) {
            if let Some(block) = self.blocks.back_mut() {
                block.packed.shrink_to_fit();
            }
            self.blocks.push_back(Block {
                base: self.last,
                until: position.at,
                positions: 0,
                corners: 0,
                packed: Vec::new(),
            });
            // The new block and the full ones after the first suffice.
            while self.blocks.len().saturating_sub(2) * BLOCK_POSITIONS >= keep {
                self.blocks.pop_front();
            }
        }
        let block = self.blocks.back_mut().expect("just added");
        for &corner in corners {
            pack(&mut block.packed, self.last, corner, false);
            self.last = corner;
        }
        self.before_last = self.last;
        self.last_start = block.packed.len();
        pack(&mut block.packed, self.last, position, true);
        self.last = position;
        block.until = position.at;
        block.positions += 1;
        block.corners = block
            .corners
            .saturating_add(u16::try_from(corners.len()).unwrap_or(u16::MAX));
        self.measure_trail();
    }

    /// Moves the last reported position, now that it is known better.
    pub(super) fn move_last(&mut self, position: LatLon) {
        if let Some(block) = self.blocks.back_mut() {
            self.last = Point::new(position, self.last.at);
            block.packed.truncate(self.last_start);
            pack(&mut block.packed, self.before_last, self.last, true);
            self.measure_trail();
        }
    }

    fn measure_trail(&mut self) {
        let trail = self.since(self.last.at - i64::from(MAX_TRAIL_SECONDS));
        self.trail_bounds = trail
            .iter()
            .map(|point| Bounds::spanning((point.0, point.1), (point.0, point.1)))
            .reduce(|around, point| Bounds {
                min_lat: around.min_lat.min(point.min_lat),
                min_lon: around.min_lon.min(point.min_lon),
                max_lat: around.max_lat.max(point.max_lat),
                max_lon: around.max_lon.max(point.max_lon),
            });
    }

    /// Forgets blocks that ended before `oldest`, in Unix seconds.
    pub(super) fn prune(&mut self, oldest: i64) {
        while self
            .blocks
            .front()
            .is_some_and(|block| block.until < oldest)
        {
            self.blocks.pop_front();
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// The path since `start`, in Unix seconds, and the point before that. It
    /// starts over after a jump: a vehicle that was gone for a while.
    pub(super) fn since(&self, start: i64) -> Vec<Waypoint> {
        // The last block that begins at or before `start`.
        let first = self
            .blocks
            .iter()
            .rposition(|block| block.base.at <= start)
            .unwrap_or(0);
        let mut points: Vec<Point> = Vec::new();
        if first > 0 {
            // The last point of the block before it, a reported one.
            points.push(self.blocks[first].base);
        }
        let mut last_reported = true;
        for (point, reported) in self.blocks.range(first..).flat_map(Block::points) {
            if let Some(last) = points.last() {
                let jumped = last_reported
                    && reported
                    && last.position().distance(point.position()) > MAX_STEP_METRES;
                if jumped || point.at <= start {
                    points.clear();
                }
            }
            last_reported = reported;
            points.push(point);
        }
        points.into_iter().map(Point::waypoint).collect()
    }

    /// Whether the path since `start`, in Unix seconds and no more than
    /// [`MAX_TRAIL_SECONDS`] ago, comes through `bounds`.
    pub(super) fn crosses(&self, bounds: &Bounds, start: i64) -> bool {
        // Few come near, and only for those the path is unpacked.
        self.trail_bounds
            .is_some_and(|trail| trail.overlaps(bounds))
            && last_inside(&self.since(start), bounds).is_some()
    }

    pub(super) fn size(&self) -> PathSize {
        let mut size = PathSize::default();
        for block in &self.blocks {
            size.positions += usize::from(block.positions);
            size.corners += usize::from(block.corners);
            size.bytes += block.packed.capacity();
        }
        size.bytes += self.blocks.capacity() * size_of::<Block>();
        size
    }
}

impl Block {
    /// The points, each with whether it was reported rather than a corner.
    fn points(&self) -> impl Iterator<Item = (Point, bool)> {
        let mut packed = self.packed.as_slice();
        let mut last = self.base;
        std::iter::from_fn(move || {
            let (point, reported) = unpack(&mut packed, last)?;
            last = point;
            Some((point, reported))
        })
    }
}

/// Appends `point` relative to `last`.
fn pack(out: &mut Vec<u8>, last: Point, point: Point, reported: bool) {
    let latitude = i64::from(point.latitude) - i64::from(last.latitude);
    let longitude = i64::from(point.longitude) - i64::from(last.longitude);
    let seconds = point.at - last.at;
    write_integer(out, zigzag(latitude));
    write_integer(out, zigzag(longitude));
    write_integer(out, zigzag(seconds) << 1 | u64::from(reported));
}

/// Takes the next point off `packed`; `None` at the end.
fn unpack(packed: &mut &[u8], last: Point) -> Option<(Point, bool)> {
    let latitude = unzigzag(read_integer(packed)?);
    let longitude = unzigzag(read_integer(packed)?);
    let time = read_integer(packed)?;
    let point = Point {
        latitude: (i64::from(last.latitude) + latitude) as i32,
        longitude: (i64::from(last.longitude) + longitude) as i32,
        at: last.at + unzigzag(time >> 1),
    };
    Some((point, time & 1 == 1))
}

/// Small numbers of either sign as small unsigned ones.
fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

fn unzigzag(value: u64) -> i64 {
    (value >> 1) as i64 ^ -((value & 1) as i64)
}

/// Seven bits per byte, lowest first; the high bit says more follow.
fn write_integer(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn read_integer(packed: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    let mut shift = 0;
    loop {
        let (&byte, rest) = packed.split_first()?;
        *packed = rest;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Some(value);
        }
        shift += 7;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i64 = 1_796_378_400;

    fn point(step: i64) -> Point {
        // Back and forth, by over a hundred metres at a time.
        let away = f64::from(((step % 100) - 50).abs() as i32) * 0.0017;
        Point::new(LatLon::new(52.0 + away, 5.0 - away), START + step * 10)
    }

    #[test]
    fn paths_unpack_to_what_was_put_in() {
        let mut path = Path::default();
        assert_eq!(path.since(0), []);
        let mut expected = Vec::new();
        for step in 0..300 {
            let corners: Vec<Point> = (0..step % 3)
                .map(|corner| Point {
                    at: point(step).at - 3 + corner,
                    ..point(step * 7 + corner)
                })
                .collect();
            path.push(&corners, point(step), 1000);
            expected.extend(corners.iter().map(|corner| corner.waypoint()));
            expected.push(point(step).waypoint());
        }
        assert_eq!(path.since(0), expected);
        assert_eq!(path.last(), Some(point(299)));
        assert_eq!(
            (path.size().positions, path.size().corners),
            (300, expected.len() - 300)
        );
        // Any later start gives the point at or before it, and what follows.
        for step in [0, 1, 63, 64, 65, 128, 191, 192, 256, 298, 299] {
            for start in [point(step).at, point(step).at + 5] {
                let tail = path.since(start);
                assert_eq!(tail[0], point(step).waypoint());
                assert_eq!(tail, expected[expected.len() - tail.len()..]);
            }
        }
        assert_eq!(path.since(i64::MAX), [point(299).waypoint()]);
    }

    #[test]
    fn paths_start_over_after_a_jump() {
        let mut path = Path::default();
        let at = |latitude, step| Point::new(LatLon::new(latitude, 5.0), START + step);
        path.push(&[], at(52.0, 0), 100);
        path.push(&[], at(52.03, 10), 100);
        path.push(&[], at(52.031, 20), 100);
        assert_eq!(path.since(0).len(), 2);
        // Going far around a corner is not one.
        path.push(&[at(52.06, 40)], at(52.09, 60), 100);
        assert_eq!(path.since(0).len(), 4);
    }

    #[test]
    fn paths_cross_bounds_they_have_left() {
        // North for 300 steps, then east.
        let mut path = Path::default();
        for step in 0..600 {
            let north = f64::from(step.min(300)) * 0.001;
            let east = f64::from((step - 300).max(0)) * 0.001;
            let position = LatLon::new(52.0 + north, 5.0 + east);
            path.push(&[], Point::new(position, START + i64::from(step)), 1000);
        }
        let around = |lat: f64, lon: f64| {
            Bounds::spanning((lat - 0.0052, lon - 0.0052), (lat + 0.0052, lon + 0.0052))
        };
        let crosses = |lat, lon, step| path.crosses(&around(lat, lon), START + step);
        assert!(crosses(52.1, 5.0, 0));
        assert!(crosses(52.1, 5.0, 100));
        // Not since.
        assert!(!crosses(52.1, 5.0, 110));
        assert!(crosses(52.3, 5.2, 450));
        // Within the rectangle around all of it, but not on the way.
        assert!(!crosses(52.1, 5.2, 0));
        // Between two positions.
        let between = Bounds::spanning((52.1002, 4.9), (52.1008, 5.1));
        assert!(path.crosses(&between, START));
        // The rectangle follows the trail.
        let trail = path.trail_bounds.unwrap();
        assert_eq!((trail.min_lat, trail.max_lon), (52.0, 5.299));
        let later = START + 600 + i64::from(MAX_TRAIL_SECONDS);
        path.push(&[], Point::new(LatLon::new(52.3, 5.3), later), 1000);
        let trail = path.trail_bounds.unwrap();
        assert_eq!((trail.min_lat, trail.min_lon), (52.3, 5.299));
        assert!(!Path::default().crosses(&around(0.0, 0.0), 0));
    }

    #[test]
    fn old_blocks_are_forgotten() {
        let mut path = Path::default();
        for step in 0..1000 {
            path.push(&[], point(step), 200);
            let kept = path.size().positions as i64;
            assert!(kept >= 200.min(step + 1) && kept <= 200 + 2 * 64, "{kept}");
        }
        path.prune(point(990).at);
        assert_eq!(path.last(), Some(point(999)));
        assert!(path.size().positions <= 64);
        path.prune(point(1000).at);
        assert!(path.is_empty());
        assert_eq!(path.last(), None);
        path.push(&[], point(2000), 200);
        assert_eq!(path.since(0), [point(2000).waypoint()]);
    }

    #[test]
    fn typical_points_take_few_bytes() {
        let mut path = Path::default();
        for step in 0..1024 {
            let along = step as f64 * 0.001;
            let position = LatLon::new(52.0 + along, 5.0 + along);
            path.push(&[], Point::new(position, START + step * 15), 1024);
        }
        assert!(path.size().bytes < 1024 * 8, "{:?}", path.size());
    }

    #[test]
    fn the_last_position_can_be_moved() {
        let at = |lat: f64, at| Point::new(LatLon::new(lat, 5.0), at);
        let mut path = Path::default();
        path.move_last(LatLon::new(52.0, 5.0));
        assert!(path.is_empty());
        // Also when it is the first of a block.
        for count in 0..=BLOCK_POSITIONS as i64 {
            path.push(&[], at(52.0 + count as f64 * 0.001, count), 1000);
            path.move_last(LatLon::new(52.0 + count as f64 * 0.002, 5.0));
        }
        path.push(&[at(52.2, 100)], at(52.201, 101), 1000);
        path.move_last(LatLon::new(52.202, 5.0));
        let points = path.since(-1);
        assert_eq!(points.len(), BLOCK_POSITIONS + 3);
        assert!((points[1].0 - 52.002).abs() < 1e-9);
        assert!((points[BLOCK_POSITIONS].0 - 52.128).abs() < 1e-9);
        assert_eq!(path.last(), Some(at(52.202, 101)));
        assert!((points.last().unwrap().0 - 52.202).abs() < 1e-9);
        assert!((points[BLOCK_POSITIONS + 1].0 - 52.2).abs() < 1e-9);
    }
}
