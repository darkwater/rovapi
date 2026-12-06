//! Converts the parsed NDOV sources into one GTFS feed for the importer.
//!
//! Sources are added one file at a time so the whole country never has to be
//! in memory. Tables are written as CSV files in a work directory and packed
//! into an uncompressed zip at the end.
//!
//! Identifiers:
//! - quays and stop places keep their national CHB codes (`NL:Q:…`, `NL:S:…`);
//! - rail platforms are `{station}:{track}` below the station's CHB stop place
//!   (`NL:S:ut:5`), or below `IFF:{code}` for stations outside the register;
//! - NeTEx lines, journeys and shapes keep their NeTEx ids, made unique per
//!   file where a dataset's publications overlap;
//! - trains are `IFF:{service}`; their realtime id is `IFF:{train number}`,
//!   which NS InfoPlus messages refer to (with the operating date).

mod rows;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use zip::{ZipWriter, write::SimpleFileOptions};

use self::rows::{
    AgencyRow, CalendarDateRow, Coordinate, Degrees, FeedInfoRow, Metres, RouteRow, ShapePointRow,
    StopCodeRow, StopRow, StopTimeRow, Table, TrainNumberRow, TripRow,
};
use super::{
    chb::{ChbExport, StopAssignment},
    days::{DateRange, DaySet, DaySetId},
    iff::IffTimetable,
    netex::{NetexHeader, NetexTimetable},
    rail_shapes::{LegCache, RailNetwork},
};
use crate::geo::{LatLon, PathPoint};
use crate::gtfs::GtfsTime;
use crate::realtime::RealtimeTripId;

use crate::dutch_time::ZONE_NAME as TIMEZONE;

#[derive(Debug)]
pub struct BuildError(pub String);

impl std::fmt::Display for BuildError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "building the GTFS feed failed: {}", self.0)
    }
}

impl std::error::Error for BuildError {}

impl From<io::Error> for BuildError {
    fn from(error: io::Error) -> Self {
        Self(error.to_string())
    }
}

impl From<csv::Error> for BuildError {
    fn from(error: csv::Error) -> Self {
        Self(error.to_string())
    }
}

/// Counts of what went into the feed, for logs and comparisons.
#[derive(Clone, Debug, Default)]
pub struct BuildSummary {
    pub netex_files: usize,
    pub agencies: usize,
    pub routes: usize,
    pub trips: usize,
    pub stop_times: u64,
    pub stops: usize,
    /// NeTEx stop points without a usable CHB quay, kept with their own data.
    pub stops_outside_register: usize,
    pub rail_services: usize,
    pub rail_straight_legs: usize,
}

/// A NeTEx file and the operating days it is authoritative for.
#[derive(Clone, Debug)]
pub struct SelectedFile {
    pub path: PathBuf,
    pub days: DaySet,
}

/// Picks, per dataset (operator and area, from the file name) and per day of
/// `window`, the newest publication that covers that day.
pub fn select_netex(files: Vec<(PathBuf, NetexHeader)>, window: DateRange) -> Vec<SelectedFile> {
    let mut datasets: BTreeMap<String, Vec<(PathBuf, NetexHeader)>> = BTreeMap::new();
    for (path, header) in files {
        datasets
            .entry(dataset_key(&path))
            .or_default()
            .push((path, header));
    }
    let mut selected = Vec::new();
    for (_, mut publications) in datasets {
        // Newest first; a day goes to the first publication covering it.
        publications.sort_by_key(|(_, header)| std::cmp::Reverse(header.publication));
        let mut taken = HashSet::new();
        for (path, header) in publications {
            let days: DaySet = header
                .validity
                .intersection(window)
                .days()
                .filter(|date| taken.insert(*date))
                .collect();
            if !days.is_empty() {
                selected.push(SelectedFile { path, days });
            }
        }
    }
    selected
}

/// `NeTEx_{OPERATOR}_{AREA}_…` → `OPERATOR_AREA`; other names are their own dataset.
fn dataset_key(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let mut parts = name.split('_');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("NeTEx"), Some(operator), Some(area)) => format!("{operator}_{area}"),
        _ => name.to_owned(),
    }
}

/// A stop the feed needs, collected while timetables are added.
struct Stop {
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

/// Writes a GTFS feed from NDOV sources.
pub struct FeedBuilder {
    directory: PathBuf,
    /// The days the feed covers, from every source alike.
    window: DateRange,
    agencies: Table<AgencyRow>,
    routes: Table<RouteRow>,
    trips: Table<TripRow>,
    stop_times: Table<StopTimeRow>,
    shapes: Table<ShapePointRow>,
    calendar_dates: Table<CalendarDateRow>,
    stop_codes: Table<StopCodeRow>,
    train_numbers: Table<TrainNumberRow>,
    quays: HashMap<String, (String, Stop)>,
    stop_places: HashMap<String, Stop>,
    assignments: HashMap<(String, String), String>,
    stops: BTreeMap<String, Stop>,
    agency_ids: HashSet<String>,
    route_ids: HashSet<String>,
    trip_ids: HashSet<String>,
    shape_ids: HashSet<String>,
    services: HashMap<DaySet, String>,
    stop_code_rows: HashSet<(String, String, String)>,
    summary: BuildSummary,
}

impl FeedBuilder {
    /// Starts a feed in `directory` (created, and expected to be empty) with
    /// the stop register, covering the days of `window`.
    pub fn new(
        directory: impl Into<PathBuf>,
        window: DateRange,
        register: ChbExport,
        assignments: Vec<StopAssignment>,
    ) -> Result<Self, BuildError> {
        let directory = directory.into();
        fs::create_dir_all(&directory)?;
        let mut quays = HashMap::new();
        let mut stop_places = HashMap::new();
        for place in register.stop_places {
            let name = place.name.clone();
            let town = stop_town(&place.name, place.town.as_deref(), &place.kind);
            let positions: Vec<_> = place
                .quays
                .iter()
                .filter_map(|quay| quay.position)
                .collect();
            let centre = (!positions.is_empty()).then(|| {
                let count = positions.len() as f64;
                LatLon::new(
                    positions.iter().map(|position| position.lat).sum::<f64>() / count,
                    positions.iter().map(|position| position.lon).sum::<f64>() / count,
                )
            });
            for quay in place.quays {
                quays.insert(
                    quay.code.clone(),
                    (
                        place.code.clone(),
                        Stop {
                            name: name.clone(),
                            town: town.clone(),
                            position: quay.position,
                            location_type: 0,
                            parent: Some(place.code.clone()),
                            platform_code: quay.name.filter(|name| name.len() <= 4),
                            wheelchair: quay.wheelchair_accessible,
                            compass: quay.bearing,
                        },
                    ),
                );
            }
            stop_places.insert(
                place.code.clone(),
                Stop {
                    name,
                    town,
                    position: centre,
                    location_type: 1,
                    parent: None,
                    platform_code: None,
                    wheelchair: None,
                    compass: None,
                },
            );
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
        Ok(Self {
            agencies: Table::create(&directory)?,
            routes: Table::create(&directory)?,
            trips: Table::create(&directory)?,
            stop_times: Table::create(&directory)?,
            shapes: Table::create(&directory)?,
            calendar_dates: Table::create(&directory)?,
            stop_codes: Table::create(&directory)?,
            train_numbers: Table::create(&directory)?,
            directory,
            window,
            quays,
            stop_places,
            assignments,
            stops: BTreeMap::new(),
            agency_ids: HashSet::new(),
            route_ids: HashSet::new(),
            trip_ids: HashSet::new(),
            shape_ids: HashSet::new(),
            services: HashMap::new(),
            stop_code_rows: HashSet::new(),
            summary: BuildSummary::default(),
        })
    }

    /// Adds one NeTEx timetable, keeping only `days` (and those within the
    /// window).
    pub fn add_netex(
        &mut self,
        file_index: usize,
        timetable: &NetexTimetable,
        days: &DaySet,
    ) -> Result<(), BuildError> {
        self.summary.netex_files += 1;
        let operators: HashMap<&str, _> = timetable
            .operators
            .iter()
            .map(|operator| (operator.data_owner_code.as_str(), operator))
            .collect();
        let brands: HashMap<&str, _> = timetable
            .brands
            .iter()
            .map(|brand| (brand.id.as_str(), brand))
            .collect();
        let lines: HashMap<&str, _> = timetable
            .lines
            .iter()
            .map(|line| (line.id.as_str(), line))
            .collect();
        let points: HashMap<&str, _> = timetable
            .stop_points
            .iter()
            .map(|point| (point.id.as_str(), point))
            .collect();
        let mut written_shapes = HashMap::new();
        let mut used_lines = HashSet::new();
        let mut services = HashMap::new();
        let window = self.window;
        for journey in &timetable.journeys {
            if journey.calls.len() < 2 {
                continue;
            }
            let Some(line) = lines.get(journey.line.as_str()) else {
                continue;
            };
            // Trains come from the rail timetable (IFF), which covers every
            // rail operator; NeTEx copies would be duplicates.
            if line.mode == super::netex::Mode::Rail {
                continue;
            }
            let Some(service) = self.service(&mut services, journey.days, || {
                timetable.day_sets[journey.days]
                    .intersection(days)
                    .within(window)
            })?
            else {
                continue;
            };
            if used_lines.insert(line.id.as_str()) {
                // Riders know lines by their brand (U-OV, RRReis, Breng),
                // which can differ from the operator running them.
                let operator = operators.get(line.data_owner_code.as_str());
                let brand = line
                    .brand
                    .as_deref()
                    .and_then(|id| brands.get(id))
                    .filter(|brand| !brand.name.is_empty());
                let agency_id = match brand {
                    Some(brand) => format!("{}:{}", line.data_owner_code, brand.name),
                    None => line.data_owner_code.clone(),
                };
                self.agency(
                    &agency_id,
                    brand
                        .map(|brand| brand.name.as_str())
                        .or(operator.map(|operator| operator.name.as_str()))
                        .unwrap_or(&line.data_owner_code),
                    brand
                        .and_then(|brand| brand.url.as_deref())
                        .or(operator.and_then(|operator| operator.url.as_deref())),
                    operator.and_then(|operator| operator.phone.as_deref()),
                )?;
                self.route(RouteRow {
                    route_id: line.id.clone(),
                    agency_id,
                    route_short_name: line.public_code.clone(),
                    route_long_name: Some(line.name.clone()),
                    route_type: netex_route_type(line.mode),
                    route_color: line.colour.clone(),
                    route_text_color: line.text_colour.clone(),
                })?;
            }
            let shape = match &journey.shape {
                Some(shape_id) => match written_shapes.get(shape_id.as_str()) {
                    Some(id) => Some(String::clone(id)),
                    None => {
                        let shape = timetable.shapes.iter().find(|shape| &shape.id == shape_id);
                        let id = shape
                            .map(|shape| self.shape(&shape.id, file_index, &shape.points))
                            .transpose()?;
                        if let Some(id) = &id {
                            written_shapes.insert(shape_id.as_str(), id.clone());
                        }
                        id
                    }
                },
                None => None,
            };
            let trip_id = self.unique_trip_id(&journey.id, file_index);
            self.trips.push(&TripRow {
                route_id: line.id.clone(),
                service_id: service,
                trip_id: trip_id.clone(),
                realtime_trip_id: RealtimeTripId::Journey {
                    data_owner: line.data_owner_code.clone(),
                    line_planning_number: line.line_planning_number.clone().unwrap_or_default(),
                    journey_number: journey.journey_number,
                }
                .to_string(),
                trip_headsign: journey.headsign.clone(),
                trip_short_name: journey.journey_number,
                trip_long_name: None,
                direction_id: journey.direction,
                block_id: journey
                    .block
                    .as_deref()
                    .map(|block| format!("{}:{block}", line.data_owner_code)),
                shape_id: shape,
                wheelchair: journey.wheelchair_accessible,
            })?;
            self.summary.trips += 1;
            for (sequence, call) in journey.calls.iter().enumerate() {
                let Some(point) = points.get(call.stop_point.as_str()) else {
                    continue;
                };
                let stop_id = self.netex_stop(&line.data_owner_code, point);
                self.stop_times.push(&StopTimeRow {
                    trip_id: trip_id.clone(),
                    arrival_time: time(call.arrival.or(call.departure)),
                    departure_time: time(call.departure.or(call.arrival)),
                    stop_id,
                    stop_sequence: sequence as u32 + 1,
                    pickup: call.boarding,
                    drop_off: call.alighting,
                    shape_dist_traveled: call.distance.map(Metres),
                })?;
                self.summary.stop_times += 1;
            }
        }
        Ok(())
    }

    /// The stop for a NeTEx stop point: its CHB quay, or the point itself.
    fn netex_stop(&mut self, data_owner: &str, point: &super::netex::StopPoint) -> String {
        let quay = point.quay_code.clone().or_else(|| {
            point.user_stop_code.as_ref().and_then(|code| {
                self.assignments
                    .get(&(data_owner.to_owned(), code.clone()))
                    .cloned()
            })
        });
        let stop_id = match quay
            .filter(|code| self.stops.contains_key(code) || self.quays.contains_key(code))
        {
            Some(code) => {
                self.use_quay(&code);
                code
            }
            None => {
                let id = point.id.clone();
                if !self.stops.contains_key(&id) {
                    self.summary.stops_outside_register += 1;
                    self.stops.insert(
                        id.clone(),
                        Stop {
                            name: point.name.clone(),
                            town: None,
                            position: point.position,
                            location_type: 0,
                            parent: None,
                            platform_code: None,
                            wheelchair: None,
                            compass: None,
                        },
                    );
                }
                id
            }
        };
        if let Some(code) = &point.user_stop_code {
            self.stop_code(&stop_id, data_owner, code);
        }
        stop_id
    }

    fn use_quay(&mut self, code: &str) {
        if self.stops.contains_key(code) {
            return;
        }
        let Some((place, row)) = self.quays.remove(code) else {
            return;
        };
        if !self.stops.contains_key(&place)
            && let Some(parent) = self.stop_places.remove(&place)
        {
            self.stops.insert(place, parent);
        }
        self.stops.insert(code.to_owned(), row);
    }

    fn stop_code(&mut self, stop_id: &str, data_owner: &str, code: &str) {
        self.stop_code_rows
            .insert((stop_id.to_owned(), data_owner.to_owned(), code.to_owned()));
    }

    /// Adds the rail timetable, keeping the days within the window and
    /// routing train lines over `network` if given.
    pub fn add_iff(
        &mut self,
        timetable: &IffTimetable,
        network: Option<&RailNetwork>,
    ) -> Result<(), BuildError> {
        let companies: HashMap<u32, _> = timetable
            .companies
            .iter()
            .map(|company| (company.id, company))
            .collect();
        let stations: HashMap<&str, _> = timetable
            .stations
            .iter()
            .map(|station| (station.code.as_str(), station))
            .collect();
        let modes: HashMap<&str, &str> = timetable
            .transport_modes
            .iter()
            .map(|mode| (mode.code.as_str(), mode.description.as_str()))
            .collect();
        let mut legs = LegCache::default();
        // Per stop pattern: its shape and each call's distance along it, or
        // `None` when the pattern could not be drawn.
        let mut shapes: HashMap<Vec<String>, Option<(String, Vec<f64>)>> = HashMap::new();
        let mut services = HashMap::new();
        let window = self.window;
        for service in &timetable.services {
            let stops: Vec<usize> = (0..service.calls.len())
                .filter(|&index| !service.calls[index].passing)
                .collect();
            if stops.len() < 2 {
                continue;
            }
            let Some(company) = companies.get(&service.company) else {
                continue;
            };
            let Some(service_id) = self.service(&mut services, service.days, || {
                timetable.day_sets[service.days].within(window)
            })?
            else {
                continue;
            };
            let agency_id = format!("IFF:{}", company.code);
            self.agency(&agency_id, &company.name, None, None)?;
            let mode = service
                .modes
                .first()
                .map(|(mode, _)| mode.as_str())
                .unwrap_or("");
            let number = service
                .train_numbers
                .first()
                .map(|(number, _)| *number)
                .unwrap_or(0);
            let mode_name = modes.get(mode).copied().unwrap_or(mode);
            let route_type = iff_route_type(mode_name);
            let series = if number >= 100 {
                number / 100 * 100
            } else {
                number
            };
            let route_id = format!("IFF:{}:{mode}:{series}", company.code);
            if !self.route_ids.contains(&route_id) {
                let first = &service.calls[stops[0]].station;
                let last = &service.calls[*stops.last().unwrap_or(&0)].station;
                let name = |code: &str| {
                    stations
                        .get(code)
                        .map_or(code.to_owned(), |s| s.name.clone())
                };
                self.route(RouteRow {
                    route_id: route_id.clone(),
                    agency_id,
                    route_short_name: Some(mode_name.to_owned()),
                    route_long_name: Some(format!(
                        "{} – {} ({mode}{series})",
                        name(first),
                        name(last)
                    )),
                    route_type,
                    route_color: None,
                    route_text_color: None,
                })?;
            }

            let shape = match network.filter(|_| route_type == 2) {
                Some(network) => {
                    let codes: Vec<String> = service
                        .calls
                        .iter()
                        .map(|call| call.station.clone())
                        .collect();
                    if !shapes.contains_key(&codes) {
                        let positioned: Vec<(usize, LatLon)> = service
                            .calls
                            .iter()
                            .enumerate()
                            .filter_map(|(index, call)| {
                                stations
                                    .get(call.station.as_str())
                                    .and_then(|station| station.position)
                                    .map(|position| (index, position))
                            })
                            .collect();
                        let waypoints: Vec<_> =
                            positioned.iter().map(|(_, position)| *position).collect();
                        let line = network.route(&waypoints, &mut legs);
                        self.summary.rail_straight_legs += line.straight_legs;
                        let mut distances = vec![f64::NAN; service.calls.len()];
                        for ((index, _), distance) in
                            positioned.iter().zip(&line.waypoint_distances)
                        {
                            distances[*index] = *distance;
                        }
                        if line.points.len() < 2 {
                            shapes.insert(codes.clone(), None);
                        } else {
                            let id = format!("rail:{}", shapes.len() + 1);
                            self.shape_ids.insert(id.clone());
                            self.shape_points(&id, &line.points)?;
                            shapes.insert(codes.clone(), Some((id, distances)));
                        }
                    }
                    shapes.get(&codes).cloned().flatten()
                }
                None => None,
            };

            let trip_id = format!("IFF:{}", service.id);
            let last_call = &service.calls[*stops.last().unwrap_or(&0)];
            let headsign = stations
                .get(last_call.station.as_str())
                .map_or(last_call.station.as_str(), |station| station.name.as_str());
            self.trips.push(&TripRow {
                route_id,
                service_id,
                trip_id: trip_id.clone(),
                realtime_trip_id: RealtimeTripId::Train(number).to_string(),
                trip_headsign: Some(headsign.to_owned()),
                trip_short_name: number,
                trip_long_name: Some(mode_name.to_owned()),
                direction_id: None,
                block_id: None,
                shape_id: shape.as_ref().map(|(id, _)| id.clone()),
                wheelchair: None,
            })?;
            self.summary.trips += 1;
            self.summary.rail_services += 1;

            // Trains that change number on the way (e.g. 3182 continuing as
            // 3582): which number applies to which stops. The ranges in IFF
            // count all calls; translate them to stop sequences.
            if service.train_numbers.len() > 1 {
                for (number, range) in &service.train_numbers {
                    let sequences: Vec<usize> = stops
                        .iter()
                        .enumerate()
                        .filter(|(_, index)| range.contains(index))
                        .map(|(sequence, _)| sequence + 1)
                        .collect();
                    if let (Some(first), Some(last)) = (sequences.first(), sequences.last()) {
                        self.train_numbers.push(&TrainNumberRow {
                            trip_id: trip_id.clone(),
                            train_number: *number,
                            first_stop_sequence: *first as u32,
                            last_stop_sequence: *last as u32,
                        })?;
                    }
                }
            }

            for (sequence, &index) in stops.iter().enumerate() {
                let call = &service.calls[index];
                let track = call
                    .departure_track
                    .as_deref()
                    .or(call.arrival_track.as_deref());
                let stop_id = self.platform(
                    &call.station,
                    track,
                    stations.get(call.station.as_str()).copied(),
                );
                let distance = shape
                    .as_ref()
                    .map(|(_, distances)| distances[index])
                    .filter(|distance| distance.is_finite());
                let first = sequence == 0;
                let last = sequence + 1 == stops.len();
                self.stop_times.push(&StopTimeRow {
                    trip_id: trip_id.clone(),
                    arrival_time: time(call.arrival.or(call.departure)),
                    departure_time: time(call.departure.or(call.arrival)),
                    stop_id,
                    stop_sequence: sequence as u32 + 1,
                    pickup: !last,
                    drop_off: !first,
                    shape_dist_traveled: distance.map(Metres),
                })?;
                self.summary.stop_times += 1;
            }
        }
        Ok(())
    }

    /// The platform stop of a rail station, creating it and its station.
    fn platform(
        &mut self,
        station_code: &str,
        track: Option<&str>,
        station: Option<&super::iff::Station>,
    ) -> String {
        let register = format!("NL:S:{station_code}");
        let parent =
            if self.stops.contains_key(&register) || self.stop_places.contains_key(&register) {
                register
            } else {
                format!("IFF:{station_code}")
            };
        if !self.stops.contains_key(&parent) {
            let row = self.stop_places.remove(&parent).unwrap_or(Stop {
                name: station.map_or(station_code.to_owned(), |station| station.name.clone()),
                town: None,
                position: None,
                location_type: 1,
                parent: None,
                platform_code: None,
                wheelchair: None,
                compass: None,
            });
            self.stops.insert(parent.clone(), row);
        }
        let station_position = station.and_then(|station| station.position);
        if let Some(row) = self.stops.get_mut(&parent) {
            row.position = row.position.or(station_position);
            if let Some(station) = station {
                // Rail stations are known by their station name alone.
                row.name.clone_from(&station.name);
                row.town = None;
            }
        }
        let name = self.stops[&parent].name.clone();
        let id = format!("{parent}:{}", track.unwrap_or(""));
        self.stops.entry(id.clone()).or_insert(Stop {
            name,
            town: None,
            position: station_position,
            location_type: 0,
            parent: Some(parent),
            platform_code: track.map(str::to_owned),
            wheelchair: None,
            compass: None,
        });
        id
    }

    fn agency(
        &mut self,
        id: &str,
        name: &str,
        url: Option<&str>,
        phone: Option<&str>,
    ) -> Result<(), BuildError> {
        if self.agency_ids.insert(id.to_owned()) {
            self.agencies.push(&AgencyRow {
                agency_id: id.to_owned(),
                agency_name: name.to_owned(),
                agency_url: url
                    .filter(|url| !url.is_empty())
                    .unwrap_or("https://ndovloket.nl")
                    .to_owned(),
                agency_timezone: TIMEZONE,
                agency_phone: phone.map(str::to_owned),
            })?;
            self.summary.agencies += 1;
        }
        Ok(())
    }

    fn route(&mut self, row: RouteRow) -> Result<(), BuildError> {
        if self.route_ids.insert(row.route_id.clone()) {
            self.routes.push(&row)?;
            self.summary.routes += 1;
        }
        Ok(())
    }

    fn shape(
        &mut self,
        id: &str,
        file_index: usize,
        points: &[PathPoint],
    ) -> Result<String, BuildError> {
        let id = if self.shape_ids.contains(id) {
            format!("{id}@{file_index}")
        } else {
            id.to_owned()
        };
        self.shape_ids.insert(id.clone());
        self.shape_points(&id, points)?;
        Ok(id)
    }

    fn shape_points(&mut self, id: &str, points: &[PathPoint]) -> Result<(), BuildError> {
        for (sequence, point) in points.iter().enumerate() {
            self.shapes.push(&ShapePointRow {
                shape_id: id.to_owned(),
                shape_pt_lat: Coordinate(point.position.lat),
                shape_pt_lon: Coordinate(point.position.lon),
                shape_pt_sequence: sequence as u32 + 1,
                shape_dist_traveled: Metres(point.distance),
            })?;
        }
        Ok(())
    }

    /// The service for one of a timetable's day sets, given the days of it
    /// the feed keeps; `None` when it keeps none. `known` holds the answers
    /// for the timetable's day sets so far, so that each is worked out once
    /// rather than for every trip.
    fn service(
        &mut self,
        known: &mut HashMap<DaySetId, Option<String>>,
        days: DaySetId,
        kept: impl FnOnce() -> DaySet,
    ) -> Result<Option<String>, BuildError> {
        if let Some(service) = known.get(&days) {
            return Ok(service.clone());
        }
        let kept = kept();
        let service = (!kept.is_empty())
            .then(|| self.service_for(kept))
            .transpose()?;
        known.insert(days, service.clone());
        Ok(service)
    }

    /// One service per distinct set of days.
    fn service_for(&mut self, days: DaySet) -> Result<String, BuildError> {
        if let Some(id) = self.services.get(&days) {
            return Ok(id.clone());
        }
        let id = format!("s{}", self.services.len() + 1);
        for date in days.iter() {
            self.calendar_dates.push(&CalendarDateRow {
                service_id: id.clone(),
                date,
                exception_type: CalendarDateRow::ADDED,
            })?;
        }
        self.services.insert(days, id.clone());
        Ok(id)
    }

    fn unique_trip_id(&mut self, id: &str, file_index: usize) -> String {
        let id = if self.trip_ids.contains(id) {
            format!("{id}@{file_index}")
        } else {
            id.to_owned()
        };
        self.trip_ids.insert(id.clone());
        id
    }

    /// Writes the remaining tables and packs the feed into `output`.
    pub fn finish(mut self, output: &Path, version: &str) -> Result<BuildSummary, BuildError> {
        let mut stops = Table::<StopRow>::create(&self.directory)?;
        // Parents first is not required by GTFS, but keeps the file readable.
        let mut ordered: Vec<_> = self.stops.iter().collect();
        ordered.sort_by_key(|(id, stop)| (stop.location_type == 0, id.as_str()));
        for (id, stop) in ordered {
            stops.push(&stop.row(id))?;
        }
        self.summary.stops = self.stops.len();
        let mut codes: Vec<_> = self.stop_code_rows.into_iter().collect();
        codes.sort();
        for (stop_id, data_owner, user_stop_code) in codes {
            self.stop_codes.push(&StopCodeRow {
                stop_id,
                data_owner,
                user_stop_code,
            })?;
        }
        let mut feed_info = Table::<FeedInfoRow>::create(&self.directory)?;
        feed_info.push(&FeedInfoRow {
            feed_publisher_name: "NDOV Loket (via ROVAPI)",
            feed_publisher_url: "https://ndovloket.nl",
            feed_lang: "nl",
            feed_version: version.to_owned(),
        })?;

        let names = [
            self.agencies.finish()?,
            self.routes.finish()?,
            self.trips.finish()?,
            self.stop_times.finish()?,
            self.shapes.finish()?,
            self.calendar_dates.finish()?,
            self.stop_codes.finish()?,
            self.train_numbers.finish()?,
            stops.finish()?,
            feed_info.finish()?,
        ];
        pack(&self.directory, &names, output)?;
        let _ = fs::remove_dir(&self.directory);
        Ok(self.summary)
    }
}

/// Moves the finished tables in `directory` into an uncompressed zip.
fn pack(directory: &Path, names: &[&str], output: &Path) -> Result<(), BuildError> {
    let file = File::create(output)?;
    let mut zip = ZipWriter::new(BufWriter::new(file));
    let options = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .large_file(true);
    for name in names {
        zip.start_file(*name, options)
            .map_err(|error| BuildError(error.to_string()))?;
        let path = directory.join(name);
        let mut source = File::open(&path)?;
        let mut buffer = vec![0; 1 << 20];
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            zip.write_all(&buffer[..read])?;
        }
        fs::remove_file(path)?;
    }
    zip.finish()
        .map_err(|error| BuildError(error.to_string()))?;
    Ok(())
}

/// Bumped whenever the converter's output changes, so installed schedules
/// are rebuilt even when the sources have not changed.
pub const CONVERTER_VERSION: u32 = 3;

/// The town to show with a stop's name: for street stops whose name does
/// not already say where they are. Stations are known by name alone.
fn stop_town(name: &str, town: Option<&str>, kind: &str) -> Option<String> {
    let town = town?;
    (kind != "railStation" && !name.to_lowercase().contains(&town.to_lowercase()))
        .then(|| town.to_owned())
}

fn netex_route_type(mode: super::netex::Mode) -> u16 {
    use super::netex::Mode;
    match mode {
        Mode::Tram => 0,
        Mode::Metro => 1,
        Mode::Rail => 2,
        Mode::Ferry => 4,
        Mode::Bus | Mode::Other => 3,
    }
}

/// GTFS route type for an IFF transport mode, by its description: most
/// modes are trains, but some are buses, metros or trams replacing trains
/// ("Stopbus ipv trein", "Metro ipv trein", "Toegankelijke bus").
fn iff_route_type(description: &str) -> u16 {
    let description = description.to_lowercase();
    if description.contains("metro") {
        1
    } else if description.contains("tram") {
        0
    } else if description.contains("bus") {
        714
    } else {
        2
    }
}

fn time(seconds: Option<u32>) -> Option<GtfsTime> {
    seconds.map(GtfsTime::from_seconds)
}

#[cfg(test)]
mod tests;
