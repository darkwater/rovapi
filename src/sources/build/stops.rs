//! The stops of the feed: register candidates, promoted into the feed on
//! first use.
//!
//! The stop register lists every quay and stop place in the country, far
//! more than one build's timetables use. They wait here as candidates; a
//! quay enters the feed (with its stop place) when a trip first calls at it.
//! Stops outside the register (NeTEx points without a known quay, rail
//! stations and their platforms) are added as they come.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use super::rows::{Coordinate, Degrees, StopCodeRow, StopRow};
use crate::{
    geo::LatLon,
    sources::{
        chb::{ChbExport, Quay, StopAssignment, StopPlace},
        iff, netex,
    },
};

/// GTFS `location_type` of a stop or platform.
const STOP: u8 = 0;
/// GTFS `location_type` of a station grouping stops.
const STATION: u8 = 1;

/// A stop the feed needs, collected while timetables are added.
pub(super) struct Stop {
    name: String,
    /// The town, where the name alone does not say where the stop is.
    town: Option<String>,
    position: Option<LatLon>,
    location_type: u8,
    parent: Option<String>,
    platform_code: Option<String>,
    wheelchair: Option<bool>,
    compass: Option<f64>,
}

impl Stop {
    /// A register quay below its stop place.
    fn quay(place: &StopPlace, town: Option<String>, quay: Quay) -> Self {
        Self {
            name: place.name.clone(),
            town,
            position: quay.position,
            location_type: STOP,
            parent: Some(place.code.clone()),
            // Longer quay names are descriptions, not platform codes.
            platform_code: quay.name.filter(|name| name.len() <= 4),
            wheelchair: quay.wheelchair_accessible,
            compass: quay.bearing,
        }
    }

    /// A station (or register stop place) grouping stops.
    fn station(name: String, town: Option<String>, position: Option<LatLon>) -> Self {
        Self {
            name,
            town,
            position,
            location_type: STATION,
            parent: None,
            platform_code: None,
            wheelchair: None,
            compass: None,
        }
    }

    /// A rail platform below its station.
    fn platform(
        station_id: String,
        name: String,
        position: Option<LatLon>,
        track: Option<&str>,
    ) -> Self {
        Self {
            parent: Some(station_id),
            platform_code: track.map(str::to_owned),
            ..Self::point(name, position)
        }
    }

    /// A stop known only from a timetable.
    fn point(name: String, position: Option<LatLon>) -> Self {
        Self {
            name,
            town: None,
            position,
            location_type: STOP,
            parent: None,
            platform_code: None,
            wheelchair: None,
            compass: None,
        }
    }

    fn row(&self, id: &str) -> StopRow {
        StopRow {
            stop_id: id.to_owned(),
            stop_name: self.name.clone(),
            stop_lat: self.position.map(|position| Coordinate(position.lat)),
            stop_lon: self.position.map(|position| Coordinate(position.lon)),
            location_type: self.location_type,
            parent_station: self.parent.clone(),
            platform_code: self.platform_code.clone(),
            wheelchair: self.wheelchair,
            compass_direction: self.compass.map(Degrees),
            stop_town: self.town.clone(),
        }
    }
}

/// The stops of the feed and the register stops it may still use.
pub(super) struct StopCatalogue {
    /// Register quays not used yet, by quay code.
    quays: HashMap<String, Stop>,
    /// Register stop places not used yet, by stop place code.
    stop_places: HashMap<String, Stop>,
    /// Quay code per (data owner, operator stop code).
    assignments: HashMap<(String, String), String>,
    /// The stops in the feed, by stop id.
    stops: BTreeMap<String, Stop>,
    /// (stop id, data owner, operator stop code), for `stop_codes.txt`.
    stop_codes: BTreeSet<(String, String, String)>,
    /// NeTEx stop points without a usable register quay.
    outside_register: usize,
}

impl StopCatalogue {
    pub fn new(register: ChbExport, assignments: Vec<StopAssignment>) -> Self {
        let mut quays = HashMap::new();
        let mut stop_places = HashMap::new();
        for mut place in register.stop_places {
            let town = stop_town(&place.name, place.town.as_deref(), &place.kind);
            let centre = centre(place.quays.iter().filter_map(|quay| quay.position));
            for quay in std::mem::take(&mut place.quays) {
                quays.insert(quay.code.clone(), Stop::quay(&place, town.clone(), quay));
            }
            stop_places.insert(place.code, Stop::station(place.name, town, centre));
        }
        let assignments = assignments
            .into_iter()
            .map(|assignment| {
                (
                    (assignment.data_owner, assignment.user_stop_code),
                    assignment.quay_code,
                )
            })
            .collect();
        Self {
            quays,
            stop_places,
            assignments,
            stops: BTreeMap::new(),
            stop_codes: BTreeSet::new(),
            outside_register: 0,
        }
    }

    /// The stop for a NeTEx stop point: its register quay (from the file or
    /// the operator's stop code), or else the point itself.
    pub fn netex_stop(&mut self, data_owner: &str, point: &netex::StopPoint) -> String {
        let quay = point.quay_code.clone().or_else(|| {
            let code = point.user_stop_code.as_ref()?;
            self.assignments
                .get(&(data_owner.to_owned(), code.clone()))
                .cloned()
        });
        let stop_id = match quay.filter(|code| self.use_quay(code)) {
            Some(code) => code,
            None => {
                if !self.stops.contains_key(&point.id) {
                    self.outside_register += 1;
                    self.stops.insert(
                        point.id.clone(),
                        Stop::point(point.name.clone(), point.position),
                    );
                }
                point.id.clone()
            }
        };
        if let Some(code) = &point.user_stop_code {
            self.stop_codes
                .insert((stop_id.clone(), data_owner.to_owned(), code.clone()));
        }
        stop_id
    }

    /// Puts a register quay and its stop place into the feed, unless they are
    /// already in. Returns whether the quay is known at all.
    fn use_quay(&mut self, code: &str) -> bool {
        if self.stops.contains_key(code) {
            return true;
        }
        let Some(quay) = self.quays.remove(code) else {
            return false;
        };
        if let Some(place) = &quay.parent {
            self.use_stop_place(place);
        }
        self.stops.insert(code.to_owned(), quay);
        true
    }

    /// Puts a register stop place into the feed, unless it is already in.
    /// Returns whether it is in the feed now.
    fn use_stop_place(&mut self, code: &str) -> bool {
        if self.stops.contains_key(code) {
            return true;
        }
        match self.stop_places.remove(code) {
            Some(place) => {
                self.stops.insert(code.to_owned(), place);
                true
            }
            None => false,
        }
    }

    /// The platform of a rail station, adding it and its station: the
    /// station's register stop place where it has one. Without a `position`
    /// of its own the platform is where the station is.
    pub fn platform(
        &mut self,
        station_code: &str,
        track: Option<&str>,
        station: Option<&iff::Station>,
        position: Option<LatLon>,
    ) -> String {
        let register = format!("NL:S:{station_code}");
        let station_id = if self.use_stop_place(&register) {
            register
        } else {
            let id = format!("IFF:{station_code}");
            self.stops.entry(id.clone()).or_insert_with(|| {
                let name = station.map_or(station_code.to_owned(), |station| station.name.clone());
                Stop::station(name, None, None)
            });
            id
        };
        let station_position = station.and_then(|station| station.position);
        let parent = self
            .stops
            .get_mut(&station_id)
            .expect("the station was just added");
        parent.position = parent.position.or(station_position);
        if let Some(station) = station {
            // Rail stations are known by their station name alone.
            parent.name.clone_from(&station.name);
            parent.town = None;
        }
        let name = parent.name.clone();
        let id = format!("{station_id}:{}", track.unwrap_or(""));
        let position = position.or(station_position);
        self.stops
            .entry(id.clone())
            .or_insert_with(|| Stop::platform(station_id, name, position, track));
        id
    }

    pub fn len(&self) -> usize {
        self.stops.len()
    }

    pub fn outside_register(&self) -> usize {
        self.outside_register
    }

    /// The rows of `stops.txt`, stations first. GTFS does not require that,
    /// but it keeps the file readable.
    pub fn rows(&self) -> impl Iterator<Item = StopRow> + '_ {
        let mut ordered: Vec<_> = self.stops.iter().collect();
        ordered.sort_by_key(|(id, stop)| (stop.location_type == STOP, id.as_str()));
        ordered.into_iter().map(|(id, stop)| stop.row(id))
    }

    /// The rows of `stop_codes.txt`, in order.
    pub fn code_rows(&self) -> impl Iterator<Item = StopCodeRow> + '_ {
        self.stop_codes
            .iter()
            .map(|(stop_id, data_owner, user_stop_code)| StopCodeRow {
                stop_id: stop_id.clone(),
                data_owner: data_owner.clone(),
                user_stop_code: user_stop_code.clone(),
            })
    }
}

/// The mean of `positions`, if there are any.
fn centre(positions: impl Iterator<Item = LatLon>) -> Option<LatLon> {
    let (count, lat, lon) = positions.fold((0.0, 0.0, 0.0), |(count, lat, lon), position| {
        (count + 1.0, lat + position.lat, lon + position.lon)
    });
    (count > 0.0).then(|| LatLon::new(lat / count, lon / count))
}

/// The town to show with a stop's name: for street stops whose name does
/// not already say where they are. Stations are known by name alone.
pub(super) fn stop_town(name: &str, town: Option<&str>, kind: &str) -> Option<String> {
    let town = town?;
    (kind != "railStation" && !name.to_lowercase().contains(&town.to_lowercase()))
        .then(|| town.to_owned())
}
