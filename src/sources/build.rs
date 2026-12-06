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

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use jiff::civil::Date;
use zip::{ZipWriter, write::SimpleFileOptions};

use super::{
    chb::{ChbExport, StopAssignment},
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
    pub dates: BTreeSet<Date>,
}

/// Picks, per dataset (operator and area, from the file name) and per day,
/// the newest publication that covers that day. Days before `from` are left
/// out.
pub fn select_netex(files: Vec<(PathBuf, NetexHeader)>, from: Date) -> Vec<SelectedFile> {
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
        let mut taken = BTreeSet::new();
        for (path, header) in publications {
            let mut dates = BTreeSet::new();
            let mut date = header.valid_from.max(from);
            while date <= header.valid_to {
                if taken.insert(date) {
                    dates.insert(date);
                }
                let Ok(next) = date.tomorrow() else { break };
                date = next;
            }
            if !dates.is_empty() {
                selected.push(SelectedFile { path, dates });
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

/// One CSV table being written.
struct Table {
    name: &'static str,
    writer: csv::Writer<BufWriter<File>>,
}

impl Table {
    fn create(directory: &Path, name: &'static str, header: &[&str]) -> Result<Self, BuildError> {
        let mut writer =
            csv::Writer::from_writer(BufWriter::new(File::create(directory.join(name))?));
        writer.write_record(header)?;
        Ok(Self { name, writer })
    }

    fn row<I, T>(&mut self, fields: I) -> Result<(), BuildError>
    where
        I: IntoIterator<Item = T>,
        T: AsRef<[u8]>,
    {
        self.writer.write_record(fields)?;
        Ok(())
    }
}

/// A stop the feed needs, collected while timetables are added.
struct StopRow {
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

/// Writes a GTFS feed from NDOV sources.
pub struct FeedBuilder {
    directory: PathBuf,
    agencies: Table,
    routes: Table,
    trips: Table,
    stop_times: Table,
    shapes: Table,
    calendar_dates: Table,
    stop_codes: Table,
    train_numbers: Table,
    quays: HashMap<String, (String, StopRow)>,
    stop_places: HashMap<String, StopRow>,
    assignments: HashMap<(String, String), String>,
    stops: BTreeMap<String, StopRow>,
    agency_ids: HashSet<String>,
    route_ids: HashSet<String>,
    trip_ids: HashSet<String>,
    shape_ids: HashSet<String>,
    services: HashMap<Vec<Date>, String>,
    stop_code_rows: HashSet<(String, String, String)>,
    summary: BuildSummary,
}

impl FeedBuilder {
    /// Starts a feed in `directory` (created, and expected to be empty) with
    /// the stop register.
    pub fn new(
        directory: impl Into<PathBuf>,
        register: ChbExport,
        assignments: Vec<StopAssignment>,
    ) -> Result<Self, BuildError> {
        let directory = directory.into();
        fs::create_dir_all(&directory)?;
        let table = |name, header: &[&str]| Table::create(&directory, name, header);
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
                        StopRow {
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
                StopRow {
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
            agencies: table(
                "agency.txt",
                &[
                    "agency_id",
                    "agency_name",
                    "agency_url",
                    "agency_timezone",
                    "agency_phone",
                ],
            )?,
            routes: table(
                "routes.txt",
                &[
                    "route_id",
                    "agency_id",
                    "route_short_name",
                    "route_long_name",
                    "route_type",
                    "route_color",
                    "route_text_color",
                ],
            )?,
            trips: table(
                "trips.txt",
                &[
                    "route_id",
                    "service_id",
                    "trip_id",
                    "realtime_trip_id",
                    "trip_headsign",
                    "trip_short_name",
                    "trip_long_name",
                    "direction_id",
                    "block_id",
                    "shape_id",
                    "wheelchair_accessible",
                ],
            )?,
            stop_times: table(
                "stop_times.txt",
                &[
                    "trip_id",
                    "arrival_time",
                    "departure_time",
                    "stop_id",
                    "stop_sequence",
                    "pickup_type",
                    "drop_off_type",
                    "shape_dist_traveled",
                ],
            )?,
            shapes: table(
                "shapes.txt",
                &[
                    "shape_id",
                    "shape_pt_lat",
                    "shape_pt_lon",
                    "shape_pt_sequence",
                    "shape_dist_traveled",
                ],
            )?,
            calendar_dates: table(
                "calendar_dates.txt",
                &["service_id", "date", "exception_type"],
            )?,
            stop_codes: table(
                "stop_codes.txt",
                &["stop_id", "data_owner", "user_stop_code"],
            )?,
            train_numbers: table(
                "train_numbers.txt",
                &[
                    "trip_id",
                    "train_number",
                    "first_stop_sequence",
                    "last_stop_sequence",
                ],
            )?,
            directory,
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

    /// Adds one NeTEx timetable, keeping only `dates`.
    pub fn add_netex(
        &mut self,
        file_index: usize,
        timetable: &NetexTimetable,
        dates: &BTreeSet<Date>,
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
        for journey in &timetable.journeys {
            let journey_dates: Vec<Date> = journey
                .dates
                .iter()
                .copied()
                .filter(|date| dates.contains(date))
                .collect();
            if journey_dates.is_empty() || journey.calls.len() < 2 {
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
                self.route(
                    &line.id,
                    &agency_id,
                    line.public_code.as_deref(),
                    Some(line.name.as_str()),
                    netex_route_type(line.mode),
                    line.colour.as_deref(),
                    line.text_colour.as_deref(),
                )?;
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
            let service = self.service(journey_dates)?;
            let trip_id = self.unique_trip_id(&journey.id, file_index);
            self.trips.row([
                line.id.as_str(),
                service.as_str(),
                trip_id.as_str(),
                &RealtimeTripId::Journey {
                    data_owner: line.data_owner_code.clone(),
                    line_planning_number: line.line_planning_number.clone().unwrap_or_default(),
                    journey_number: journey.journey_number,
                }
                .to_string(),
                journey.headsign.as_deref().unwrap_or(""),
                &journey.journey_number.to_string(),
                "",
                &journey
                    .direction
                    .map(|direction| direction.to_string())
                    .unwrap_or_default(),
                &journey
                    .block
                    .as_deref()
                    .map(|block| format!("{}:{block}", line.data_owner_code))
                    .unwrap_or_default(),
                shape.as_deref().unwrap_or(""),
                tristate(journey.wheelchair_accessible),
            ])?;
            self.summary.trips += 1;
            for (sequence, call) in journey.calls.iter().enumerate() {
                let Some(point) = points.get(call.stop_point.as_str()) else {
                    continue;
                };
                let stop_id = self.netex_stop(&line.data_owner_code, point);
                self.stop_times.row([
                    trip_id.as_str(),
                    &time(call.arrival.or(call.departure)),
                    &time(call.departure.or(call.arrival)),
                    stop_id.as_str(),
                    &(sequence + 1).to_string(),
                    if call.boarding { "" } else { "1" },
                    if call.alighting { "" } else { "1" },
                    &call
                        .distance
                        .map(|distance| format!("{distance:.1}"))
                        .unwrap_or_default(),
                ])?;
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
                        StopRow {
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

    /// Adds the rail timetable, routing train lines over `network` if given.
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
        for service in &timetable.services {
            let stops: Vec<usize> = (0..service.calls.len())
                .filter(|&index| !service.calls[index].passing)
                .collect();
            if stops.len() < 2 || service.dates.is_empty() {
                continue;
            }
            let Some(company) = companies.get(&service.company) else {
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
                self.route(
                    &route_id,
                    &agency_id,
                    Some(mode_name),
                    Some(&format!(
                        "{} – {} ({mode}{series})",
                        name(first),
                        name(last)
                    )),
                    route_type,
                    None,
                    None,
                )?;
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
                            for (sequence, point) in line.points.iter().enumerate() {
                                self.shapes.row([
                                    id.as_str(),
                                    &format!("{:.6}", point.position.lat),
                                    &format!("{:.6}", point.position.lon),
                                    &(sequence + 1).to_string(),
                                    &format!("{:.1}", point.distance),
                                ])?;
                            }
                            shapes.insert(codes.clone(), Some((id, distances)));
                        }
                    }
                    shapes.get(&codes).cloned().flatten()
                }
                None => None,
            };

            let service_id = self.service(service.dates.clone())?;
            let trip_id = format!("IFF:{}", service.id);
            let last_call = &service.calls[*stops.last().unwrap_or(&0)];
            let headsign = stations
                .get(last_call.station.as_str())
                .map_or(last_call.station.as_str(), |station| station.name.as_str());
            self.trips.row([
                route_id.as_str(),
                service_id.as_str(),
                trip_id.as_str(),
                &RealtimeTripId::Train(number).to_string(),
                headsign,
                &number.to_string(),
                mode_name,
                "",
                "",
                shape.as_ref().map_or("", |(id, _)| id.as_str()),
                "",
            ])?;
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
                        self.train_numbers.row([
                            trip_id.as_str(),
                            &number.to_string(),
                            &first.to_string(),
                            &last.to_string(),
                        ])?;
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
                self.stop_times.row([
                    trip_id.as_str(),
                    &time(call.arrival.or(call.departure)),
                    &time(call.departure.or(call.arrival)),
                    stop_id.as_str(),
                    &(sequence + 1).to_string(),
                    if last { "1" } else { "" },
                    if first { "1" } else { "" },
                    &distance
                        .map(|distance| format!("{distance:.1}"))
                        .unwrap_or_default(),
                ])?;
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
            let row = self.stop_places.remove(&parent).unwrap_or(StopRow {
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
        self.stops.entry(id.clone()).or_insert(StopRow {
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
            self.agencies.row([
                id,
                name,
                url.filter(|url| !url.is_empty())
                    .unwrap_or("https://ndovloket.nl"),
                TIMEZONE,
                phone.unwrap_or(""),
            ])?;
            self.summary.agencies += 1;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn route(
        &mut self,
        id: &str,
        agency: &str,
        short_name: Option<&str>,
        long_name: Option<&str>,
        route_type: u16,
        colour: Option<&str>,
        text_colour: Option<&str>,
    ) -> Result<(), BuildError> {
        if self.route_ids.insert(id.to_owned()) {
            self.routes.row([
                id,
                agency,
                short_name.unwrap_or(""),
                long_name.unwrap_or(""),
                &route_type.to_string(),
                colour.unwrap_or(""),
                text_colour.unwrap_or(""),
            ])?;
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
        for (sequence, point) in points.iter().enumerate() {
            self.shapes.row([
                id.as_str(),
                &format!("{:.6}", point.position.lat),
                &format!("{:.6}", point.position.lon),
                &(sequence + 1).to_string(),
                &format!("{:.1}", point.distance),
            ])?;
        }
        Ok(id)
    }

    /// One service per distinct set of dates.
    fn service(&mut self, mut dates: Vec<Date>) -> Result<String, BuildError> {
        dates.sort_unstable();
        dates.dedup();
        if let Some(id) = self.services.get(&dates) {
            return Ok(id.clone());
        }
        let id = format!("s{}", self.services.len() + 1);
        for date in &dates {
            self.calendar_dates
                .row([id.as_str(), &date.strftime("%Y%m%d").to_string(), "1"])?;
        }
        self.services.insert(dates, id.clone());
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
        let mut stops = Table::create(
            &self.directory,
            "stops.txt",
            &[
                "stop_id",
                "stop_name",
                "stop_lat",
                "stop_lon",
                "location_type",
                "parent_station",
                "platform_code",
                "wheelchair_boarding",
                "compass_direction",
                "stop_town",
            ],
        )?;
        // Parents first is not required by GTFS, but keeps the file readable.
        let mut ordered: Vec<_> = self.stops.iter().collect();
        ordered.sort_by_key(|(id, row)| (row.location_type == 0, id.as_str()));
        for (id, row) in ordered {
            stops.row([
                id.as_str(),
                row.name.as_str(),
                &row.position
                    .map(|p| format!("{:.6}", p.lat))
                    .unwrap_or_default(),
                &row.position
                    .map(|p| format!("{:.6}", p.lon))
                    .unwrap_or_default(),
                &row.location_type.to_string(),
                row.parent.as_deref().unwrap_or(""),
                row.platform_code.as_deref().unwrap_or(""),
                tristate(row.wheelchair),
                &row.compass
                    .map(|degrees| format!("{degrees:.0}"))
                    .unwrap_or_default(),
                row.town.as_deref().unwrap_or(""),
            ])?;
        }
        self.summary.stops = self.stops.len();
        let mut codes: Vec<_> = self.stop_code_rows.iter().collect();
        codes.sort();
        for (stop_id, owner, code) in codes {
            self.stop_codes
                .row([stop_id.as_str(), owner.as_str(), code.as_str()])?;
        }
        let mut feed_info = Table::create(
            &self.directory,
            "feed_info.txt",
            &[
                "feed_publisher_name",
                "feed_publisher_url",
                "feed_lang",
                "feed_version",
            ],
        )?;
        feed_info.row([
            "NDOV Loket (via ROVAPI)",
            "https://ndovloket.nl",
            "nl",
            version,
        ])?;

        let mut tables = vec![
            self.agencies,
            self.routes,
            self.trips,
            self.stop_times,
            self.shapes,
            self.calendar_dates,
            self.stop_codes,
            self.train_numbers,
            stops,
            feed_info,
        ];
        for table in &mut tables {
            table.writer.flush()?;
        }
        let names: Vec<&str> = tables.iter().map(|table| table.name).collect();
        drop(tables);

        let file = File::create(output)?;
        let mut zip = ZipWriter::new(BufWriter::new(file));
        let options = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .large_file(true);
        for name in names {
            zip.start_file(name, options)
                .map_err(|error| BuildError(error.to_string()))?;
            let path = self.directory.join(name);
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
        let _ = fs::remove_dir(&self.directory);
        Ok(self.summary)
    }
}

/// Bumped whenever the converter's output changes, so installed schedules
/// are rebuilt even when the sources have not changed.
pub const CONVERTER_VERSION: u32 = 2;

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

fn tristate(value: Option<bool>) -> &'static str {
    match value {
        Some(true) => "1",
        Some(false) => "2",
        None => "",
    }
}

fn time(seconds: Option<u32>) -> String {
    seconds
        .map(|seconds| GtfsTime::from_seconds(seconds).to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use jiff::{Timestamp, civil::date};

    use super::*;

    fn header(publication: &str, from: Date, to: Date) -> NetexHeader {
        NetexHeader {
            publication: publication.parse::<Timestamp>().unwrap(),
            valid_from: from,
            valid_to: to,
        }
    }

    #[test]
    fn newer_publications_take_the_days_they_cover() {
        let selected = select_netex(
            vec![
                (
                    PathBuf::from("NeTEx_CXX_AML_20261130_x.xml.gz"),
                    header(
                        "2026-11-30T15:00:00Z",
                        date(2026, 11, 30),
                        date(2026, 12, 3),
                    ),
                ),
                (
                    PathBuf::from("NeTEx_CXX_AML_20261202_y.xml.gz"),
                    header(
                        "2026-12-02T16:00:00Z",
                        date(2026, 12, 2),
                        date(2026, 12, 13),
                    ),
                ),
                (
                    PathBuf::from("NeTEx_CXX_GOOI_20261127_z.xml.gz"),
                    header(
                        "2026-11-27T15:00:00Z",
                        date(2026, 11, 27),
                        date(2026, 11, 28),
                    ),
                ),
            ],
            date(2026, 12, 1),
        );
        let days = |name: &str| {
            selected
                .iter()
                .find(|file| file.path.to_str() == Some(name))
                .map(|file| file.dates.iter().copied().collect::<Vec<_>>())
        };
        assert_eq!(
            days("NeTEx_CXX_AML_20261130_x.xml.gz"),
            Some(vec![date(2026, 12, 1)])
        );
        assert_eq!(
            days("NeTEx_CXX_AML_20261202_y.xml.gz").map(|dates| dates.len()),
            Some(12)
        );
        // Entirely in the past.
        assert_eq!(days("NeTEx_CXX_GOOI_20261127_z.xml.gz"), None);
    }

    #[test]
    fn street_stops_get_their_town() {
        assert_eq!(
            stop_town("Hoofdstation", Some("Groningen"), "onstreetBus").as_deref(),
            Some("Groningen")
        );
        assert_eq!(
            stop_town("Utrecht Centraal", Some("Utrecht"), "railStation"),
            None
        );
        assert_eq!(
            stop_town("Amersfoort Centraal", Some("Amersfoort"), "busStation"),
            None
        );
        assert_eq!(stop_town("Oudenoord", None, "onstreetBus"), None);
    }
}

#[cfg(test)]
mod route_types {
    use super::iff_route_type;

    #[test]
    fn replacement_services_are_not_trains() {
        assert_eq!(iff_route_type("Intercity"), 2);
        assert_eq!(iff_route_type("Stopbus ipv trein"), 714);
        assert_eq!(iff_route_type("Toegankelijke bus"), 714);
        assert_eq!(iff_route_type("Metro ipv trein"), 1);
        assert_eq!(iff_route_type("Tram ipv trein"), 0);
        assert_eq!(iff_route_type("Nightjet"), 2);
    }
}
