//! Train route lines, routed over the OpenStreetMap railway network.
//!
//! The rail timetable (IFF) has no geometry. Each train's stations and
//! passing points are snapped to the track network and joined by the
//! cheapest path along the tracks, where sidings, yards and industrial spurs
//! cost more than running lines. Legs that cannot be routed plausibly fall
//! back to a straight line.
//!
//! Map data © OpenStreetMap contributors, ODbL.

use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap},
    io::Read,
};

use serde::Deserialize;

const EARTH_RADIUS_METRES: f64 = 6_371_000.0;
/// Grid cell size of the snapping index, in degrees.
const CELL_DEGREES: f64 = 0.005;
/// Farthest a station may be from a running line to be snapped to it.
const MAX_SNAP_METRES: f64 = 400.0;
/// A routed leg longer than this multiple of the straight distance (plus a
/// margin) is assumed to be a wrong detour and replaced by a straight line.
const MAX_DETOUR_FACTOR: f64 = 3.0;
const DETOUR_MARGIN_METRES: f64 = 3_000.0;

/// Overpass query for the network this module expects (`out body; >; out skel qt;`).
pub const OVERPASS_QUERY: &str = r#"[out:json][timeout:600];way["railway"="rail"](50.70,3.30,53.60,7.25);out body;>;out skel qt;"#;

#[derive(Debug)]
pub struct NetworkError(pub String);

impl std::fmt::Display for NetworkError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "invalid railway network: {}", self.0)
    }
}

impl std::error::Error for NetworkError {}

#[derive(Deserialize)]
struct OverpassResponse {
    elements: Vec<Element>,
}

/// An Overpass element. Kept flat: an internally tagged enum would make
/// serde buffer every element, which is several times slower.
#[derive(Deserialize)]
struct Element {
    #[serde(rename = "type")]
    kind: ElementKind,
    #[serde(default)]
    id: i64,
    #[serde(default)]
    lat: f64,
    #[serde(default)]
    lon: f64,
    #[serde(default)]
    nodes: Vec<i64>,
    #[serde(default)]
    tags: Tags,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum ElementKind {
    Node,
    Way,
    #[serde(other)]
    Other,
}

/// The only tags routing looks at.
#[derive(Default, Deserialize)]
struct Tags {
    usage: Option<String>,
    service: Option<String>,
}

/// The track graph.
pub struct RailNetwork {
    positions: Vec<(f64, f64)>,
    /// Outgoing edges per node: (target, cost, length in metres).
    edges: Vec<Vec<(u32, f32, f32)>>,
    /// Whether a node lies on a running line (not only yards or sidings).
    running: Vec<bool>,
    grid: HashMap<(i32, i32), Vec<u32>>,
}

/// A route line through a sequence of waypoints.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutedLine {
    /// `(latitude, longitude, metres along the line)`.
    pub points: Vec<(f64, f64, f64)>,
    /// Distance along the line at which each waypoint lies.
    pub waypoint_distances: Vec<f64>,
    /// Waypoint legs that had to be drawn as straight lines.
    pub straight_legs: usize,
}

impl RailNetwork {
    /// Builds the graph from an Overpass JSON response for [`OVERPASS_QUERY`].
    pub fn from_overpass_json(mut reader: impl Read) -> Result<Self, NetworkError> {
        // Parsing from a slice is much faster than from an unbuffered reader.
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .map_err(|error| NetworkError(error.to_string()))?;
        let response: OverpassResponse =
            serde_json::from_slice(&bytes).map_err(|error| NetworkError(error.to_string()))?;
        drop(bytes);
        let mut index = HashMap::new();
        let mut positions = Vec::new();
        for element in &response.elements {
            if element.kind == ElementKind::Node {
                index.insert(element.id, positions.len() as u32);
                positions.push((element.lat, element.lon));
            }
        }
        let mut edges = vec![Vec::new(); positions.len()];
        let mut running = vec![false; positions.len()];
        for element in &response.elements {
            if element.kind != ElementKind::Way {
                continue;
            }
            let (nodes, factor) = (&element.nodes, cost_factor(&element.tags));
            let is_running = factor <= 1.5;
            for pair in nodes.windows(2) {
                let (Some(&from), Some(&to)) = (index.get(&pair[0]), index.get(&pair[1])) else {
                    continue;
                };
                let length = distance(positions[from as usize], positions[to as usize]) as f32;
                let cost = length * factor as f32;
                edges[from as usize].push((to, cost, length));
                edges[to as usize].push((from, cost, length));
                if is_running {
                    running[from as usize] = true;
                    running[to as usize] = true;
                }
            }
        }
        let mut grid: HashMap<(i32, i32), Vec<u32>> = HashMap::new();
        for (node, &position) in positions.iter().enumerate() {
            if !edges[node].is_empty() {
                grid.entry(cell(position)).or_default().push(node as u32);
            }
        }
        if grid.is_empty() {
            return Err(NetworkError("no railway tracks".to_owned()));
        }
        Ok(Self {
            positions,
            edges,
            running,
            grid,
        })
    }

    /// The nearest running-line node within [`MAX_SNAP_METRES`].
    fn snap(&self, point: (f64, f64)) -> Option<u32> {
        let (row, column) = cell(point);
        let reach = (MAX_SNAP_METRES / 111_000.0 / CELL_DEGREES).ceil() as i32 + 1;
        let mut best: Option<(f64, u32)> = None;
        for dr in -reach..=reach {
            for dc in -reach..=reach {
                for &node in self
                    .grid
                    .get(&(row + dr, column + dc))
                    .into_iter()
                    .flatten()
                {
                    if !self.running[node as usize] {
                        continue;
                    }
                    let gap = distance(point, self.positions[node as usize]);
                    if gap <= MAX_SNAP_METRES && best.is_none_or(|(nearest, _)| gap < nearest) {
                        best = Some((gap, node));
                    }
                }
            }
        }
        best.map(|(_, node)| node)
    }

    /// The cheapest node path from `from` to `to` (A*).
    fn path(&self, from: u32, to: u32) -> Option<Vec<u32>> {
        if from == to {
            return Some(vec![from]);
        }
        let goal = self.positions[to as usize];
        let mut cost: HashMap<u32, f32> = HashMap::from([(from, 0.0)]);
        let mut previous: HashMap<u32, u32> = HashMap::new();
        let mut queue = BinaryHeap::from([Candidate {
            estimate: distance(self.positions[from as usize], goal) as f32,
            node: from,
        }]);
        while let Some(Candidate { node, estimate }) = queue.pop() {
            if node == to {
                let mut path = vec![to];
                let mut current = to;
                while let Some(&before) = previous.get(&current) {
                    path.push(before);
                    current = before;
                }
                path.reverse();
                return Some(path);
            }
            let so_far = cost[&node];
            let remaining = distance(self.positions[node as usize], goal) as f32;
            if estimate > so_far + remaining + 0.5 {
                continue; // stale queue entry
            }
            for &(next, step, _) in &self.edges[node as usize] {
                let candidate = so_far + step;
                if cost.get(&next).is_none_or(|&known| candidate < known) {
                    cost.insert(next, candidate);
                    previous.insert(next, node);
                    queue.push(Candidate {
                        estimate: candidate + distance(self.positions[next as usize], goal) as f32,
                        node: next,
                    });
                }
            }
        }
        None
    }

    /// Routes a line through `waypoints` (latitude, longitude), reusing legs
    /// from `cache` across calls.
    pub fn route(&self, waypoints: &[(f64, f64)], cache: &mut LegCache) -> RoutedLine {
        let snapped: Vec<Option<u32>> = waypoints.iter().map(|&point| self.snap(point)).collect();
        let mut points: Vec<(f64, f64)> = Vec::new();
        let mut waypoint_indices = Vec::with_capacity(waypoints.len());
        let mut straight_legs = 0;
        for (index, &waypoint) in waypoints.iter().enumerate() {
            if index == 0 {
                points.push(snapped[0].map_or(waypoint, |node| self.positions[node as usize]));
                waypoint_indices.push(0);
                continue;
            }
            let leg = snapped[index - 1]
                .zip(snapped[index])
                .and_then(|(from, to)| {
                    cache
                        .0
                        .entry((from, to))
                        .or_insert_with(|| {
                            self.path(from, to).filter(|path| {
                                let length: f64 = path
                                    .windows(2)
                                    .map(|pair| {
                                        distance(
                                            self.positions[pair[0] as usize],
                                            self.positions[pair[1] as usize],
                                        )
                                    })
                                    .sum();
                                let direct = distance(
                                    self.positions[from as usize],
                                    self.positions[to as usize],
                                );
                                length <= direct * MAX_DETOUR_FACTOR + DETOUR_MARGIN_METRES
                            })
                        })
                        .clone()
                });
            match leg {
                Some(path) => {
                    points.extend(
                        path.iter()
                            .skip(1)
                            .map(|&node| self.positions[node as usize]),
                    );
                }
                None => {
                    straight_legs += 1;
                    points.push(
                        snapped[index].map_or(waypoint, |node| self.positions[node as usize]),
                    );
                }
            }
            waypoint_indices.push(points.len() - 1);
        }

        let mut along = 0.0;
        let mut measured = Vec::with_capacity(points.len());
        for (index, &point) in points.iter().enumerate() {
            if index > 0 {
                along += distance(points[index - 1], point);
            }
            measured.push((point.0, point.1, (along * 10.0).round() / 10.0));
        }
        RoutedLine {
            waypoint_distances: waypoint_indices
                .iter()
                .map(|&index| measured[index].2)
                .collect(),
            points: measured,
            straight_legs,
        }
    }
}

/// Routed legs between snapped nodes, shared by trains using the same tracks.
#[derive(Default)]
pub struct LegCache(HashMap<(u32, u32), Option<Vec<u32>>>);

#[derive(PartialEq)]
struct Candidate {
    estimate: f32,
    node: u32,
}

impl Eq for Candidate {}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed: BinaryHeap is a max-heap.
        other
            .estimate
            .total_cmp(&self.estimate)
            .then_with(|| self.node.cmp(&other.node))
    }
}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// How much more a metre of this track costs than a running line.
fn cost_factor(tags: &Tags) -> f64 {
    let usage = tags.usage.as_deref();
    let service = tags.service.as_deref();
    match (service, usage) {
        (_, Some("tourism" | "military" | "test")) => 10.0,
        (Some("yard" | "spur"), _) | (_, Some("industrial")) => 5.0,
        (Some("siding"), _) => 3.0,
        (Some("crossover"), _) => 1.5,
        _ => 1.0,
    }
}

fn cell((latitude, longitude): (f64, f64)) -> (i32, i32) {
    (
        (latitude / CELL_DEGREES).floor() as i32,
        (longitude / CELL_DEGREES).floor() as i32,
    )
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    let scale = ((a.0 + b.0) / 2.0).to_radians().cos();
    let north = (b.0 - a.0).to_radians() * EARTH_RADIUS_METRES;
    let east = (b.1 - a.1).to_radians() * EARTH_RADIUS_METRES * scale;
    east.hypot(north)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A main line west to east with a parallel yard, and a branch north.
    const NETWORK: &str = r#"{"elements":[
        {"type":"way","nodes":[1,2,3,4],"tags":{"railway":"rail","usage":"main"}},
        {"type":"way","nodes":[2,5,3],"tags":{"railway":"rail","service":"yard"}},
        {"type":"way","nodes":[3,6,7],"tags":{"railway":"rail","usage":"branch"}},
        {"type":"node","id":1,"lat":52.0,"lon":5.00},
        {"type":"node","id":2,"lat":52.0,"lon":5.01},
        {"type":"node","id":3,"lat":52.0,"lon":5.02},
        {"type":"node","id":4,"lat":52.0,"lon":5.03},
        {"type":"node","id":5,"lat":52.0001,"lon":5.015},
        {"type":"node","id":6,"lat":52.01,"lon":5.02},
        {"type":"node","id":7,"lat":52.02,"lon":5.02}
    ]}"#;

    #[test]
    fn routes_along_running_lines_and_measures_waypoints() {
        let network = RailNetwork::from_overpass_json(NETWORK.as_bytes()).unwrap();
        let mut cache = LegCache::default();
        let line = network.route(&[(52.0001, 5.0001), (52.0199, 5.0201)], &mut cache);
        assert_eq!(line.straight_legs, 0);
        let path: Vec<_> = line
            .points
            .iter()
            .map(|&(lat, lon, _)| (lat, lon))
            .collect();
        // Stays on the main line rather than the yard, then turns north.
        assert_eq!(
            path,
            [
                (52.0, 5.00),
                (52.0, 5.01),
                (52.0, 5.02),
                (52.01, 5.02),
                (52.02, 5.02)
            ]
        );
        assert_eq!(line.waypoint_distances[0], 0.0);
        let total = line.points.last().unwrap().2;
        assert_eq!(line.waypoint_distances[1], total);
        assert!((total - (1369.0 + 2224.0)).abs() < 20.0, "{total}");
    }

    #[test]
    fn unroutable_legs_become_straight_lines() {
        let network = RailNetwork::from_overpass_json(NETWORK.as_bytes()).unwrap();
        let mut cache = LegCache::default();
        // The second waypoint is far from any track.
        let line = network.route(&[(52.0, 5.0), (52.5, 5.5)], &mut cache);
        assert_eq!(line.straight_legs, 1);
        assert_eq!(line.points.len(), 2);
    }
}

#[cfg(test)]
mod live {
    use std::{collections::HashMap, fs::File, time::Instant};

    use super::*;
    use crate::sources::iff;

    /// Routes every distinct stopping/passing pattern of the real timetable.
    /// `OSM_RAIL=<overpass json> IFF_ZIP=<zip> cargo test --release -- --ignored rail_full --nocapture`
    #[test]
    #[ignore = "needs downloaded data"]
    fn rail_full() {
        let started = Instant::now();
        let network = RailNetwork::from_overpass_json(
            File::open(std::env::var("OSM_RAIL").unwrap()).unwrap(),
        )
        .unwrap();
        println!("network built in {:?}", started.elapsed());
        let timetable = iff::parse(File::open(std::env::var("IFF_ZIP").unwrap()).unwrap()).unwrap();
        let stations: HashMap<_, _> = timetable
            .stations
            .iter()
            .map(|station| (station.code.as_str(), station))
            .collect();
        let mut patterns: HashMap<Vec<&str>, usize> = HashMap::new();
        for service in &timetable.services {
            let rail = service.modes.iter().all(|(mode, _)| !mode.starts_with('B'));
            if rail {
                let codes: Vec<_> = service
                    .calls
                    .iter()
                    .map(|call| call.station.as_str())
                    .collect();
                *patterns.entry(codes).or_default() += 1;
            }
        }
        let started = Instant::now();
        let mut cache = LegCache::default();
        let (mut legs, mut straight, mut unpositioned) = (0, 0, 0);
        for codes in patterns.keys() {
            let waypoints: Vec<(f64, f64)> = codes
                .iter()
                .filter_map(|code| stations.get(code).and_then(|station| station.position))
                .collect();
            unpositioned += codes.len() - waypoints.len();
            let line = network.route(&waypoints, &mut cache);
            legs += waypoints.len().saturating_sub(1);
            straight += line.straight_legs;
        }
        println!(
            "{} patterns, {legs} legs, {straight} straight, {unpositioned} waypoints without position, routed in {:?}",
            patterns.len(),
            started.elapsed()
        );
    }
}
