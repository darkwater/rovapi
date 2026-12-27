//! Route lines: NeTEx shapes as published, and train lines routed over the
//! railway network.

use std::{collections::HashMap, path::Path, rc::Rc};

use super::{
    BuildError,
    rows::{Coordinate, Metres, ShapePointRow, Table, UniqueIds},
};
use crate::{
    geo::{LatLon, PathPoint, Plane, line::needed},
    sources::{
        iff,
        rail_shapes::{LegCache, RailNetwork, Waypoint},
    },
};

/// How far train lines may be from the tracks they were routed over.
const RAIL_TOLERANCE_METRES: f64 = 1.0;

/// Writes `shapes.txt`.
pub(super) struct ShapeWriter {
    table: Table<ShapePointRow>,
    ids: UniqueIds,
    rail_shapes: usize,
}

impl ShapeWriter {
    pub fn create(directory: &Path) -> Result<Self, BuildError> {
        Ok(Self {
            table: Table::create(directory)?,
            ids: UniqueIds::default(),
            rail_shapes: 0,
        })
    }

    /// Writes a NeTEx shape under its own id, made unique per file. Returns
    /// the id it was written under.
    pub fn netex(
        &mut self,
        id: &str,
        file_index: usize,
        points: &[PathPoint],
    ) -> Result<String, BuildError> {
        let id = self.ids.unique(id, file_index);
        self.write(&id, points)?;
        Ok(id)
    }

    /// Writes a train's route line under the next `rail:{n}` id. There is one
    /// for every combination of platforms, so points that hardly matter are
    /// left out.
    pub fn rail(&mut self, points: &[PathPoint]) -> Result<String, BuildError> {
        self.rail_shapes += 1;
        let id = self.ids.unique(&format!("rail:{}", self.rail_shapes), 0);
        let plane = Plane::at(
            points
                .first()
                .map_or_else(LatLon::default, |at| at.position),
        );
        let projected: Vec<_> = points
            .iter()
            .map(|point| plane.project(point.position))
            .collect();
        let points: Vec<PathPoint> = points
            .iter()
            .zip(needed(&projected, RAIL_TOLERANCE_METRES))
            .filter_map(|(&point, needed)| needed.then_some(point))
            .collect();
        self.write(&id, &points)?;
        Ok(id)
    }

    fn write(&mut self, id: &str, points: &[PathPoint]) -> Result<(), BuildError> {
        for (point, sequence) in points.iter().zip(1..) {
            self.table.push(&ShapePointRow {
                shape_id: id.to_owned(),
                shape_pt_lat: Coordinate(point.position.lat),
                shape_pt_lon: Coordinate(point.position.lon),
                shape_pt_sequence: sequence,
                shape_dist_traveled: Metres(point.distance),
            })?;
        }
        Ok(())
    }

    pub fn finish(self) -> Result<&'static str, BuildError> {
        self.table.finish()
    }
}

/// A train's route line and how far along it each call lies.
pub(super) struct RailShape {
    pub id: String,
    /// Per call; `None` for passing points and stations without a position.
    pub call_distances: Vec<Option<f64>>,
}

/// A station on a train's way, and the track it stops at there; without one
/// when it passes.
type PatternCall = (String, bool, Option<String>);

/// Train route lines, routed once per pattern of stations and tracks.
pub(super) struct RailShapes<'a> {
    network: &'a RailNetwork,
    legs: LegCache,
    /// Per pattern (passing points included): its line, or `None` when it
    /// could not be drawn.
    patterns: HashMap<Vec<PatternCall>, Option<Rc<RailShape>>>,
    /// Legs drawn as straight lines for want of a track between them.
    pub straight_legs: usize,
    /// Legs that turn back at a switch for want of another way.
    pub turning_legs: usize,
}

impl<'a> RailShapes<'a> {
    pub fn new(network: &'a RailNetwork) -> Self {
        Self {
            network,
            legs: LegCache::default(),
            patterns: HashMap::new(),
            straight_legs: 0,
            turning_legs: 0,
        }
    }

    /// The route line of `service`, writing it the first time its pattern
    /// comes up.
    pub fn shape(
        &mut self,
        service: &iff::Service,
        position: impl Fn(&str) -> Option<LatLon>,
        writer: &mut ShapeWriter,
    ) -> Result<Option<Rc<RailShape>>, BuildError> {
        let pattern: Vec<PatternCall> = service
            .calls
            .iter()
            .map(|call| {
                let track = call.track().map(str::to_owned);
                (call.station.clone(), call.passing, track)
            })
            .collect();
        if let Some(shape) = self.patterns.get(&pattern) {
            return Ok(shape.clone());
        }
        let (indices, waypoints): (Vec<usize>, Vec<Waypoint>) = pattern
            .iter()
            .enumerate()
            .filter_map(|(index, (code, passing, track))| {
                let station = position(code)?;
                let waypoint = if *passing {
                    Waypoint::Passing(station)
                } else {
                    let track = track.as_deref();
                    Waypoint::Stop {
                        station,
                        track: track.and_then(|track| self.network.platform(station, track)),
                    }
                };
                Some((index, waypoint))
            })
            .unzip();
        let line = self.network.route(&waypoints, &mut self.legs);
        self.straight_legs += line.straight_legs;
        self.turning_legs += line.turning_legs;
        let shape = if line.points.len() < 2 {
            None
        } else {
            let mut call_distances = vec![None; pattern.len()];
            for (index, distance) in indices.into_iter().zip(&line.waypoint_distances) {
                call_distances[index] = *distance;
            }
            Some(Rc::new(RailShape {
                id: writer.rail(&line.points)?,
                call_distances,
            }))
        };
        self.patterns.insert(pattern, shape.clone());
        Ok(shape)
    }
}
