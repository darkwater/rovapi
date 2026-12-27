//! Train route lines, routed over the OpenStreetMap railway network.
//!
//! The rail timetable (IFF) has no geometry, only stations, platform numbers
//! and passing points. Each stop is placed on the track of its platform, and
//! consecutive stops are joined by the cheapest path along the tracks that a
//! train can follow: past the passing points between them, and without turning
//! back at switches. Sidings, yards and industrial spurs cost more than
//! running lines. Legs that cannot be routed plausibly fall back to a straight
//! line.
//!
//! Map data © OpenStreetMap contributors, ODbL.

use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap, HashSet},
    io::Read,
};

use serde::Deserialize;

use crate::geo::{LatLon, PathPoint, Plane};

/// Grid cell size of the snapping index, in degrees.
const CELL_DEGREES: f64 = 0.005;
/// Farthest a station may be from a running line to be snapped to it.
const MAX_SNAP_METRES: f64 = 400.0;
/// Farthest a platform's stopping point may be from its station's centre.
const MAX_PLATFORM_METRES: f64 = 700.0;
/// Farthest a track may be from the platform along it.
const MAX_PLATFORM_GAP_METRES: f64 = 15.0;
/// Where the map does not let a train reach its platform, the leg ends on a
/// track up to this far from it instead.
const NEXT_TRACK_METRES: f64 = 60.0;
/// A train passes a station on any track up to this much farther from its
/// centre than the nearest one.
const PASSING_MARGIN_METRES: f64 = 150.0;
/// The sharpest bend between two pieces of track a train can take: real ones
/// are under 40 degrees even where drawn coarsely, turning back at a switch is
/// 160 or more.
const MAX_BEND_DEGREES: f64 = 60.0;
/// A routed leg longer than this multiple of the straight distance (plus a
/// margin) is assumed to be a wrong detour and replaced by a straight line.
const MAX_DETOUR_FACTOR: f64 = 3.0;
const DETOUR_MARGIN_METRES: f64 = 3_000.0;

/// Overpass query for the network this module expects: the tracks, the places
/// trains stop on them, and the platforms.
pub const OVERPASS_QUERY: &str = r#"[out:json][timeout:600][bbox:50.70,3.30,53.60,7.25];(way["railway"="rail"];node["railway"="stop"];way["railway"~"^platform(_edge)?$"];);out body;>;out skel qt;"#;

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

/// The only tags looked at.
#[derive(Default, Deserialize)]
struct Tags {
    railway: Option<String>,
    usage: Option<String>,
    service: Option<String>,
    #[serde(rename = "ref")]
    reference: Option<String>,
    local_ref: Option<String>,
}

impl Tags {
    /// The platforms a stopping point or platform is for: `1;2` is both.
    fn platforms(&self) -> Vec<String> {
        [&self.local_ref, &self.reference]
            .into_iter()
            .flatten()
            .flat_map(|refs| refs.split([';', ',', '/', ' ']))
            .filter(|part| !part.is_empty())
            .map(str::to_lowercase)
            .collect()
    }
}

/// A piece of track between two nodes, in one direction.
#[derive(Clone, Copy)]
struct Edge {
    from: u32,
    to: u32,
    cost: f32,
}

/// The track graph.
pub struct RailNetwork {
    positions: Vec<LatLon>,
    /// In pairs: an edge and, at the index with the last bit flipped, the
    /// same track the other way.
    edges: Vec<Edge>,
    /// Indices of the edges leaving each node.
    leaving: Vec<Vec<u32>>,
    /// Whether a node lies on a running line (not only yards or sidings).
    running: Vec<bool>,
    grid: HashMap<(i32, i32), Vec<u32>>,
    /// Where trains stop, by platform: nodes on the tracks.
    stops: HashMap<String, Vec<u32>>,
    /// Where tracks run along a platform, by platform, for those without a
    /// stopping point.
    platforms: HashMap<String, Vec<u32>>,
}

/// A station on a train's way.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Waypoint {
    /// The train stops here, on this track when known.
    Stop {
        station: LatLon,
        track: Option<Track>,
    },
    /// The train passes through on any track.
    Passing(LatLon),
}

/// A place on a track.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Track(u32);

/// A route line through a sequence of waypoints.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutedLine {
    pub points: Vec<PathPoint>,
    /// Distance along the line at which each waypoint lies; `None` for those
    /// passed.
    pub waypoint_distances: Vec<Option<f64>>,
    /// Legs between stops that had to be drawn as straight lines.
    pub straight_legs: usize,
    /// Legs that turn back at a switch, for want of another way.
    pub turning_legs: usize,
}

/// How a leg between two stops was routed.
#[derive(Clone)]
struct Leg {
    nodes: Vec<u32>,
    turns: bool,
}

/// The legs routed so far, shared by trains using the same tracks: by the
/// nodes they join and the stations passed in between.
#[derive(Default)]
pub struct LegCache(HashMap<(u32, u32, Vec<u32>), Option<Leg>>);

/// A station to pass on the way: any track within `reach` metres.
struct Gate {
    centre: LatLon,
    reach: f64,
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
        let mut index: HashMap<i64, u32> = HashMap::new();
        let mut positions = Vec::new();
        for element in &response.elements {
            // Stopping points come twice: with their tags, and as part of
            // their track.
            if element.kind == ElementKind::Node && !index.contains_key(&element.id) {
                index.insert(element.id, positions.len() as u32);
                positions.push(LatLon::new(element.lat, element.lon));
            }
        }
        let mut network = Self {
            edges: Vec::new(),
            leaving: vec![Vec::new(); positions.len()],
            running: vec![false; positions.len()],
            grid: HashMap::new(),
            stops: HashMap::new(),
            platforms: HashMap::new(),
            positions,
        };
        let is = |element: &Element, kind: &str| element.tags.railway.as_deref() == Some(kind);
        for element in &response.elements {
            if element.kind == ElementKind::Way && is(element, "rail") {
                network.add_track(element, &index);
            }
        }
        for (node, &position) in network.positions.iter().enumerate() {
            if !network.leaving[node].is_empty() {
                let cell = network.grid.entry(cell(position)).or_default();
                cell.push(node as u32);
            }
        }
        if network.grid.is_empty() {
            return Err(NetworkError("no railway tracks".to_owned()));
        }
        for element in &response.elements {
            match element.kind {
                ElementKind::Node if is(element, "stop") => {
                    let node = index[&element.id];
                    // Those of metros and trams are on other tracks.
                    if !network.leaving[node as usize].is_empty() {
                        for platform in element.tags.platforms() {
                            network.stops.entry(platform).or_default().push(node);
                        }
                    }
                }
                ElementKind::Way if is(element, "platform") || is(element, "platform_edge") => {
                    let platforms = element.tags.platforms();
                    if platforms.is_empty() {
                        continue;
                    }
                    if let Some(node) = network.beside(element, &index) {
                        for platform in platforms {
                            network.platforms.entry(platform).or_default().push(node);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(network)
    }

    fn add_track(&mut self, way: &Element, index: &HashMap<i64, u32>) {
        let factor = cost_factor(&way.tags);
        let is_running = factor <= 1.5;
        for pair in way.nodes.windows(2) {
            let (Some(&from), Some(&to)) = (index.get(&pair[0]), index.get(&pair[1])) else {
                continue;
            };
            let length = self.position(from).distance(self.position(to));
            let cost = (length * factor) as f32;
            for (from, to) in [(from, to), (to, from)] {
                self.leaving[from as usize].push(self.edges.len() as u32);
                self.edges.push(Edge { from, to, cost });
                self.running[from as usize] |= is_running;
            }
        }
    }

    /// The node on a running line closest to the middle of a platform, of
    /// those on the track along it.
    fn beside(&self, platform: &Element, index: &HashMap<i64, u32>) -> Option<u32> {
        let outline: Vec<LatLon> = platform
            .nodes
            .iter()
            .filter_map(|node| Some(self.position(*index.get(node)?)))
            .collect();
        let plane = Plane::at(*outline.first()?);
        let corners: Vec<_> = outline.iter().map(|&at| plane.project(at)).collect();
        let count = outline.len() as f64;
        let middle = LatLon::new(
            outline.iter().map(|at| at.lat).sum::<f64>() / count,
            outline.iter().map(|at| at.lon).sum::<f64>() / count,
        );
        self.near(middle, MAX_SNAP_METRES)
            .filter(|&(_, node)| {
                let at = plane.project(self.position(node));
                corners
                    .windows(2)
                    .any(|side| at.onto_segment(side[0], side[1]).1 <= MAX_PLATFORM_GAP_METRES)
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, node)| node)
    }

    fn position(&self, node: u32) -> LatLon {
        self.positions[node as usize]
    }

    pub fn track_position(&self, track: Track) -> LatLon {
        self.position(track.0)
    }

    /// The nodes on running lines within `reach` metres, with their distance.
    fn near(&self, point: LatLon, reach: f64) -> impl Iterator<Item = (f64, u32)> {
        let (row, column) = cell(point);
        // Degrees of longitude are shorter, by less than half in Europe.
        let cells = (reach / 55_000.0 / CELL_DEGREES).ceil() as i32;
        (-cells..=cells)
            .flat_map(move |dr| (-cells..=cells).map(move |dc| (row + dr, column + dc)))
            .filter_map(|cell| self.grid.get(&cell))
            .flatten()
            .filter(|&&node| self.running[node as usize])
            .map(move |&node| (point.distance(self.position(node)), node))
            .filter(move |&(gap, _)| gap <= reach)
    }

    /// The nearest running-line node within [`MAX_SNAP_METRES`].
    fn snap(&self, point: LatLon) -> Option<u32> {
        self.near(point, MAX_SNAP_METRES)
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, node)| node)
    }

    /// Where trains stop at a platform of the station around `station`. A
    /// platform section (`7a`) that is not mapped is taken to be anywhere
    /// along its platform, and of a pair (`1-2`) the first one mapped.
    pub fn platform(&self, station: LatLon, platform: &str) -> Option<Track> {
        let platform = platform.to_lowercase();
        platform.split('-').find_map(|platform| {
            let number = platform.trim_end_matches(|letter: char| letter.is_ascii_lowercase());
            let nearest = |places: &HashMap<String, Vec<u32>>, name: &str| {
                places
                    .get(name)?
                    .iter()
                    .map(|&node| (station.distance(self.position(node)), node))
                    .filter(|&(gap, _)| gap <= MAX_PLATFORM_METRES)
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(_, node)| Track(node))
            };
            let anywhere_along = |places: &HashMap<String, Vec<u32>>| {
                if number.is_empty() {
                    return None;
                }
                let sections = ["", "a", "b", "c"].map(|section| format!("{number}{section}"));
                sections.iter().find_map(|name| nearest(places, name))
            };
            nearest(&self.stops, platform)
                .or_else(|| nearest(&self.platforms, platform))
                .or_else(|| anywhere_along(&self.stops))
                .or_else(|| anywhere_along(&self.platforms))
        })
    }

    /// Whether a train can go on from one edge to another that starts where
    /// it ends.
    fn can_follow(&self, edge: Edge, next: Edge) -> bool {
        let at = self.position(edge.to);
        let plane = Plane::at(at);
        let arriving = plane.project(at) - plane.project(self.position(edge.from));
        let leaving = plane.project(self.position(next.to)) - plane.project(at);
        let along = arriving.east * leaving.east + arriving.north * leaving.north;
        along >= arriving.length() * leaving.length() * MAX_BEND_DEGREES.to_radians().cos()
    }

    /// The cheapest path from one of the nodes `from` to one of `to`, all
    /// within [`NEXT_TRACK_METRES`] of the first, through all `gates` in order
    /// (A* over the edges, for each number of gates passed). A train stands
    /// still at both ends, so it can leave either way.
    fn path(&self, from: &[u32], to: &[u32], gates: &[Gate], may_turn: bool) -> Option<Vec<u32>> {
        if from[0] == to[0] && gates.is_empty() {
            return Some(vec![from[0]]);
        }
        // The least distance left after each gate.
        let goal = self.position(to[0]);
        let slack = if to.len() > 1 { NEXT_TRACK_METRES } else { 0.0 };
        let mut left = vec![0.0; gates.len() + 1];
        for (index, gate) in gates.iter().enumerate().rev() {
            let to_next = match gates.get(index + 1) {
                Some(next) => gate.centre.distance(next.centre) - next.reach,
                None => gate.centre.distance(goal) - slack,
            };
            left[index] = left[index + 1] + (to_next - gate.reach).max(0.0);
        }
        let remaining = |node: u32, passed: usize| {
            let at = self.position(node);
            match gates.get(passed) {
                Some(gate) => (at.distance(gate.centre) - gate.reach).max(0.0) + left[passed],
                None => (at.distance(goal) - slack).max(0.0),
            }
        };
        let passes = |edge: Edge, mut passed: usize| {
            while let Some(gate) = gates.get(passed) {
                let plane = Plane::at(gate.centre);
                let ends = [edge.from, edge.to].map(|node| plane.project(self.position(node)));
                let (_, gap) = plane.project(gate.centre).onto_segment(ends[0], ends[1]);
                if gap > gate.reach {
                    break;
                }
                passed += 1;
            }
            passed
        };

        type State = (u32, usize);
        let mut known: HashMap<State, (f64, Option<State>)> = HashMap::new();
        let mut done: HashSet<State> = HashSet::new();
        let mut queue = BinaryHeap::new();
        let reach = |known: &mut HashMap<State, (f64, Option<State>)>,
                     queue: &mut BinaryHeap<Candidate>,
                     index: u32,
                     passed: usize,
                     before: Option<(State, f64)>| {
            let edge = self.edges[index as usize];
            let state = (index, passes(edge, passed));
            let cost = before.map_or(0.0, |(_, cost)| cost) + f64::from(edge.cost);
            if known.get(&state).is_none_or(|&(least, _)| cost < least) {
                known.insert(state, (cost, before.map(|(state, _)| state)));
                queue.push(Candidate {
                    estimate: cost + remaining(edge.to, state.1),
                    state,
                });
            }
        };
        for &index in from.iter().flat_map(|&node| &self.leaving[node as usize]) {
            reach(&mut known, &mut queue, index, 0, None);
        }
        while let Some(Candidate { state, .. }) = queue.pop() {
            if !done.insert(state) {
                continue; // reached more cheaply before
            }
            let (index, passed) = state;
            let edge = self.edges[index as usize];
            if to.contains(&edge.to) && passed == gates.len() {
                let mut nodes = vec![edge.to];
                let mut current = Some(state);
                while let Some(state) = current {
                    nodes.push(self.edges[state.0 as usize].from);
                    current = known[&state].1;
                }
                nodes.reverse();
                return Some(nodes);
            }
            let cost = known[&state].0;
            for &next in &self.leaving[edge.to as usize] {
                // Turning back on the spot never helps.
                if next != index ^ 1
                    && (may_turn || self.can_follow(edge, self.edges[next as usize]))
                {
                    reach(&mut known, &mut queue, next, passed, Some((state, cost)));
                }
            }
        }
        None
    }

    fn leg(&self, from: u32, to: u32, passing: &[LatLon]) -> Option<Leg> {
        let gates: Vec<Gate> = passing
            .iter()
            .filter_map(|&centre| {
                let nearest = self.position(self.snap(centre)?);
                Some(Gate {
                    centre,
                    reach: centre.distance(nearest) + PASSING_MARGIN_METRES,
                })
            })
            .collect();
        let length = |points: &mut dyn Iterator<Item = LatLon>| {
            let mut length = 0.0;
            let mut last: Option<LatLon> = None;
            for point in points {
                length += last.map_or(0.0, |last| last.distance(point));
                last = Some(point);
            }
            length
        };
        let ends = [self.position(from), self.position(to)];
        let direct = length(
            &mut [ends[0]]
                .into_iter()
                .chain(gates.iter().map(|gate| gate.centre))
                .chain([ends[1]]),
        );
        let around = |node: u32| {
            let others = self
                .near(self.position(node), NEXT_TRACK_METRES)
                .map(|(_, other)| other)
                .filter(|&other| other != node);
            [node].into_iter().chain(others).collect::<Vec<_>>()
        };
        let attempts = [(false, false), (true, false), (false, true)];
        attempts.into_iter().find_map(|(next_track, turns)| {
            let nodes = if next_track {
                self.path(&around(from), &around(to), &gates, turns)
            } else {
                self.path(&[from], &[to], &gates, turns)
            }?;
            let driven = length(&mut nodes.iter().map(|&node| self.position(node)));
            (driven <= direct * MAX_DETOUR_FACTOR + DETOUR_MARGIN_METRES)
                .then_some(Leg { nodes, turns })
        })
    }

    /// Routes a line through `waypoints`, reusing legs from `cache` across
    /// calls. Those passed before the first stop or after the last one are
    /// left out.
    pub fn route(&self, waypoints: &[Waypoint], cache: &mut LegCache) -> RoutedLine {
        let mut points: Vec<LatLon> = Vec::new();
        let mut waypoint_indices = Vec::with_capacity(waypoints.len());
        let (mut straight_legs, mut turning_legs) = (0, 0);
        let mut last_stop: Option<Option<u32>> = None;
        let mut passing = Vec::new();
        for &waypoint in waypoints {
            let (station, track) = match waypoint {
                Waypoint::Stop { station, track } => (station, track),
                Waypoint::Passing(station) => {
                    passing.push(station);
                    waypoint_indices.push(None);
                    continue;
                }
            };
            let node = track.map(|track| track.0).or_else(|| self.snap(station));
            let leg = last_stop.flatten().zip(node).and_then(|(from, to)| {
                let key = passing.iter().filter_map(|&at| self.snap(at)).collect();
                cache
                    .0
                    .entry((from, to, key))
                    .or_insert_with(|| self.leg(from, to, &passing))
                    .as_ref()
            });
            match leg {
                Some(leg) => {
                    turning_legs += usize::from(leg.turns);
                    let nodes = leg.nodes.iter().map(|&node| self.position(node));
                    let last = points.last().copied();
                    points.extend(nodes.skip_while(|&at| Some(at) == last));
                    // Where it left from another track, or ends on one.
                    let stop = node.map_or(station, |node| self.position(node));
                    if points.last() != Some(&stop) {
                        points.push(stop);
                    }
                }
                None => {
                    straight_legs += usize::from(last_stop.is_some());
                    points.push(node.map_or(station, |node| self.position(node)));
                }
            }
            waypoint_indices.push(Some(points.len() - 1));
            last_stop = Some(node);
            passing.clear();
        }

        let mut along = 0.0;
        let mut measured = Vec::with_capacity(points.len());
        for (index, &point) in points.iter().enumerate() {
            if index > 0 {
                along += points[index - 1].distance(point);
            }
            measured.push(PathPoint {
                position: point,
                distance: (along * 10.0).round() / 10.0,
            });
        }
        RoutedLine {
            waypoint_distances: waypoint_indices
                .iter()
                .map(|index| index.map(|index| measured[index].distance))
                .collect(),
            points: measured,
            straight_legs,
            turning_legs,
        }
    }
}

/// An edge to go on from, with the number of gates passed.
#[derive(PartialEq)]
struct Candidate {
    estimate: f64,
    state: (u32, usize),
}

impl Eq for Candidate {}

impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed: BinaryHeap is a max-heap.
        other
            .estimate
            .total_cmp(&self.estimate)
            .then_with(|| self.state.cmp(&other.state))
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

fn cell(position: LatLon) -> (i32, i32) {
    (
        (position.lat / CELL_DEGREES).floor() as i32,
        (position.lon / CELL_DEGREES).floor() as i32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A main line west to east with a parallel yard, and a branch that
    /// leaves it eastwards and turns north.
    const NETWORK: &str = r#"{"elements":[
        {"type":"way","nodes":[1,2,3,4],"tags":{"railway":"rail","usage":"main"}},
        {"type":"way","nodes":[2,5,3],"tags":{"railway":"rail","service":"yard"}},
        {"type":"way","nodes":[3,6,7],"tags":{"railway":"rail","usage":"branch"}},
        {"type":"node","id":1,"lat":52.0,"lon":5.00},
        {"type":"node","id":2,"lat":52.0,"lon":5.01},
        {"type":"node","id":3,"lat":52.0,"lon":5.02},
        {"type":"node","id":4,"lat":52.0,"lon":5.03},
        {"type":"node","id":5,"lat":52.0001,"lon":5.015},
        {"type":"node","id":6,"lat":52.005,"lon":5.03},
        {"type":"node","id":7,"lat":52.02,"lon":5.035}
    ]}"#;

    /// Two tracks west to east, a switch from the southern to the northern
    /// one at each end of a station: for trains going east in the west, for
    /// trains going west in the east. Platform 1 is on the northern track and
    /// 2a and 2b on the southern one; platform 3 has no stopping point.
    const STATION: &str = r#"{"elements":[
        {"type":"node","id":13,"lat":52.0002,"lon":5.030,"tags":{"railway":"stop","ref":"1"}},
        {"type":"node","id":23,"lat":52.0,"lon":5.029,"tags":{"railway":"stop","local_ref":"2a"}},
        {"type":"node","id":24,"lat":52.0,"lon":5.031,"tags":{"railway":"stop","local_ref":"2b"}},
        {"type":"node","id":99,"lat":52.0,"lon":5.0301,"tags":{"railway":"stop","ref":"9"}},
        {"type":"way","nodes":[11,12,13,14,15],"tags":{"railway":"rail"}},
        {"type":"way","nodes":[21,22,23,24,25,26],"tags":{"railway":"rail"}},
        {"type":"way","nodes":[25,14],"tags":{"railway":"rail"}},
        {"type":"way","nodes":[31,32,33],"tags":{"railway":"rail"}},
        {"type":"way","nodes":[41,42],"tags":{"railway":"platform","ref":"3"}},
        {"type":"node","id":11,"lat":52.0002,"lon":5.00},
        {"type":"node","id":12,"lat":52.0002,"lon":5.02},
        {"type":"node","id":13,"lat":52.0002,"lon":5.030},
        {"type":"node","id":14,"lat":52.0002,"lon":5.037},
        {"type":"node","id":15,"lat":52.0002,"lon":5.06},
        {"type":"node","id":21,"lat":52.0,"lon":5.00},
        {"type":"node","id":22,"lat":52.0,"lon":5.02},
        {"type":"node","id":23,"lat":52.0,"lon":5.029},
        {"type":"node","id":24,"lat":52.0,"lon":5.031},
        {"type":"node","id":25,"lat":52.0,"lon":5.035},
        {"type":"node","id":26,"lat":52.0,"lon":5.06},
        {"type":"node","id":31,"lat":51.9990,"lon":5.00},
        {"type":"node","id":32,"lat":51.9990,"lon":5.0301},
        {"type":"node","id":33,"lat":51.9990,"lon":5.06},
        {"type":"node","id":41,"lat":51.9991,"lon":5.029},
        {"type":"node","id":42,"lat":51.9991,"lon":5.031}
    ]}"#;

    const CENTRE: LatLon = LatLon::new(52.0001, 5.0302);

    fn stop(lat: f64, lon: f64) -> Waypoint {
        Waypoint::Stop {
            station: LatLon::new(lat, lon),
            track: None,
        }
    }

    fn places(line: &RoutedLine) -> Vec<(f64, f64)> {
        line.points
            .iter()
            .map(|point| (point.position.lat, point.position.lon))
            .collect()
    }

    #[test]
    fn routes_along_running_lines_and_measures_waypoints() {
        let network = RailNetwork::from_overpass_json(NETWORK.as_bytes()).unwrap();
        let mut cache = LegCache::default();
        let line = network.route(&[stop(52.0001, 5.0001), stop(52.0199, 5.0351)], &mut cache);
        assert_eq!((line.straight_legs, line.turning_legs), (0, 0));
        // Stays on the main line rather than the yard, then turns north.
        assert_eq!(
            places(&line),
            [
                (52.0, 5.00),
                (52.0, 5.01),
                (52.0, 5.02),
                (52.005, 5.03),
                (52.02, 5.035)
            ]
        );
        assert_eq!(line.waypoint_distances[0], Some(0.0));
        let total = line.points.last().unwrap().distance;
        assert_eq!(line.waypoint_distances[1], Some(total));
        assert!((total - (1369.0 + 881.0 + 1703.0)).abs() < 20.0, "{total}");
    }

    #[test]
    fn unroutable_legs_become_straight_lines() {
        let network = RailNetwork::from_overpass_json(NETWORK.as_bytes()).unwrap();
        let mut cache = LegCache::default();
        // The second waypoint is far from any track.
        let line = network.route(&[stop(52.0, 5.0), stop(52.5, 5.5)], &mut cache);
        assert_eq!(line.straight_legs, 1);
        assert_eq!(line.points.len(), 2);
    }

    #[test]
    fn platforms_are_found_on_their_tracks() {
        let network = RailNetwork::from_overpass_json(STATION.as_bytes()).unwrap();
        let place = |platform: &str| {
            let track = network.platform(CENTRE, platform)?;
            let at = network.track_position(track);
            Some((at.lat, at.lon))
        };
        assert_eq!(place("1"), Some((52.0002, 5.030)));
        assert_eq!(place("2a"), Some((52.0, 5.029)));
        assert_eq!(place("2B"), Some((52.0, 5.031)));
        // Sections and platforms that are not told apart on the map.
        assert_eq!(place("1b"), Some((52.0002, 5.030)));
        assert_eq!(place("2"), Some((52.0, 5.029)));
        assert_eq!(place("1-2"), Some((52.0002, 5.030)));
        // The track along the platform.
        assert_eq!(place("3"), Some((51.9990, 5.0301)));
        // Stopping points off the tracks, and unknown platforms.
        assert_eq!(place("9"), None);
        assert_eq!(place("4"), None);
        assert_eq!(network.platform(LatLon::new(52.1, 5.03), "1"), None);
    }

    #[test]
    fn trains_do_not_turn_back_at_switches() {
        let network = RailNetwork::from_overpass_json(STATION.as_bytes()).unwrap();
        let mut cache = LegCache::default();
        let platform = |name| Waypoint::Stop {
            station: CENTRE,
            track: network.platform(CENTRE, name),
        };
        // East from platform 2, the switch leads to the northern track.
        let line = network.route(&[platform("2b"), stop(52.0002, 5.06)], &mut cache);
        assert_eq!((line.straight_legs, line.turning_legs), (0, 0));
        assert_eq!(
            places(&line)[1..],
            [(52.0, 5.035), (52.0002, 5.037), (52.0002, 5.06)]
        );
        // From the southern track in the west, platform 1 is only reached by
        // turning back there; it takes the northern track all the way instead.
        let line = network.route(&[stop(52.0, 5.0), platform("1")], &mut cache);
        assert_eq!((line.straight_legs, line.turning_legs), (0, 0));
        assert_eq!(
            places(&line),
            [
                (52.0, 5.0),
                (52.0002, 5.0),
                (52.0002, 5.02),
                (52.0002, 5.030)
            ]
        );
        let line = network.route(&[stop(52.0, 5.0), platform("2a")], &mut cache);
        assert_eq!((line.straight_legs, line.turning_legs), (0, 0));
    }

    #[test]
    fn stations_are_passed_on_any_track() {
        let network = RailNetwork::from_overpass_json(STATION.as_bytes()).unwrap();
        let mut cache = LegCache::default();
        // Nearest to the southern track, but passed on the northern one.
        let waypoints = [
            stop(52.0002, 5.0),
            Waypoint::Passing(LatLon::new(51.9999, 5.03)),
            stop(52.0002, 5.06),
        ];
        let line = network.route(&waypoints, &mut cache);
        assert!(places(&line).iter().all(|&(lat, _)| lat == 52.0002));
        assert_eq!(line.waypoint_distances[1], None);
        assert_eq!((line.straight_legs, line.turning_legs), (0, 0));
    }
}

#[cfg(test)]
mod live {
    use std::{
        collections::{BTreeMap, HashMap},
        fs::File,
        time::Instant,
    };

    use super::*;
    use crate::sources::iff;

    /// Routes every distinct pattern of the real timetable.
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
        let started = Instant::now();
        let mut cache = LegCache::default();
        let mut patterns = HashSet::new();
        let (mut calls, mut on_track, mut points) = (0, 0, 0);
        let mut bad: BTreeMap<(&str, String), usize> = BTreeMap::new();
        for service in &timetable.services {
            if service.modes.iter().any(|(mode, _)| mode.starts_with('B')) {
                continue;
            }
            let pattern: Vec<(&iff::Call, Waypoint)> = service
                .calls
                .iter()
                .filter_map(|call| {
                    let station = stations.get(call.station.as_str())?.position?;
                    if call.passing {
                        return Some((call, Waypoint::Passing(station)));
                    }
                    let track = call
                        .track()
                        .and_then(|track| network.platform(station, track));
                    calls += 1;
                    on_track += usize::from(track.is_some());
                    Some((call, Waypoint::Stop { station, track }))
                })
                .collect();
            let key: Vec<_> = pattern
                .iter()
                .map(|(call, _)| (call.station.as_str(), call.track()))
                .collect();
            if !patterns.insert(key) {
                continue;
            }
            let stops: Vec<_> = pattern
                .iter()
                .enumerate()
                .filter(|(_, (call, _))| !call.passing)
                .map(|(index, _)| index)
                .collect();
            for pair in stops.windows(2) {
                let leg = &pattern[pair[0]..=pair[1]];
                let waypoints: Vec<_> = leg.iter().map(|(_, waypoint)| *waypoint).collect();
                let line = network.route(&waypoints, &mut cache);
                points += line.points.len();
                let name =
                    |call: &iff::Call| format!("{} {}", call.station, call.track().unwrap_or("?"));
                let direct: f64 = waypoints
                    .windows(2)
                    .map(|pair| {
                        let [a, b] = [pair[0], pair[1]].map(|waypoint| match waypoint {
                            Waypoint::Stop { station, .. } | Waypoint::Passing(station) => station,
                        });
                        a.distance(b)
                    })
                    .sum();
                let driven = line.points.last().map_or(0.0, |point| point.distance);
                let what = match (line.straight_legs, line.turning_legs) {
                    (0, 0) if driven > direct * 1.3 + 1_500.0 => "long",
                    (0, 0) => continue,
                    (0, _) => "turns",
                    _ => "straight",
                };
                let ends = format!("{} - {}", name(leg[0].0), name(leg[leg.len() - 1].0));
                *bad.entry((what, ends)).or_default() += 1;
            }
        }
        for ((what, ends), count) in &bad {
            println!("{what}\t{ends}\t{count}");
        }
        let (straight, turning) =
            cache
                .0
                .values()
                .fold((0, 0), |(straight, turning), leg| match leg {
                    None => (straight + 1, turning),
                    Some(leg) => (straight, turning + usize::from(leg.turns)),
                });
        println!(
            "{} patterns of {points} points, {} legs, {straight} straight, {turning} turning back, {on_track} of {calls} calls on their track, routed in {:?}",
            patterns.len(),
            cache.0.len(),
            started.elapsed()
        );
    }
}
