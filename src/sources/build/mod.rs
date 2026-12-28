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
mod shapes;
mod stops;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{self, File},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
};

use zip::{ZipWriter, write::SimpleFileOptions};

use self::{
    rows::{
        AgencyRow, CalendarDateRow, FeedInfoRow, Metres, OnceTable, RouteRow, StopCodeRow, StopRow,
        StopTimeRow, Table, TrainNumberRow, TripRow, UniqueIds,
    },
    shapes::{RailShapes, ShapeWriter},
    stops::StopCatalogue,
};
use super::{
    chb::{ChbExport, StopAssignment},
    days::{DateRange, DaySet, DaySetId},
    iff::IffTimetable,
    netex::{NetexHeader, NetexTimetable},
    rail_shapes::RailNetwork,
};
use crate::dutch_time::ZONE_NAME as TIMEZONE;
use crate::gtfs::GtfsTime;
use crate::realtime::RealtimeTripId;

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
    /// Train legs that turn back at a switch, for want of another way.
    pub rail_turning_legs: usize,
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

/// Writes a GTFS feed from NDOV sources.
pub struct FeedBuilder {
    directory: PathBuf,
    /// The days the feed covers, from every source alike.
    window: DateRange,
    stops: StopCatalogue,
    agencies: OnceTable<AgencyRow>,
    routes: OnceTable<RouteRow>,
    trips: Table<TripRow>,
    stop_times: Table<StopTimeRow>,
    shapes: ShapeWriter,
    calendar_dates: Table<CalendarDateRow>,
    train_numbers: Table<TrainNumberRow>,
    trip_ids: UniqueIds,
    /// The service id of each distinct set of days.
    services: HashMap<DaySet, String>,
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
        Ok(Self {
            stops: StopCatalogue::new(register, assignments),
            agencies: OnceTable::create(&directory)?,
            routes: OnceTable::create(&directory)?,
            trips: Table::create(&directory)?,
            stop_times: Table::create(&directory)?,
            shapes: ShapeWriter::create(&directory)?,
            calendar_dates: Table::create(&directory)?,
            train_numbers: Table::create(&directory)?,
            directory,
            window,
            trip_ids: UniqueIds::default(),
            services: HashMap::new(),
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
        let shapes: HashMap<&str, _> = timetable
            .shapes
            .iter()
            .map(|shape| (shape.id.as_str(), shape))
            .collect();
        // The id each shape of this file was written under.
        let mut written_shapes: HashMap<&str, String> = HashMap::new();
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
                    on_demand: u8::from(line.on_demand),
                    monitored: line.monitored.map(u8::from),
                })?;
            }
            let shape = match journey
                .shape
                .as_deref()
                .and_then(|id| shapes.get(id).copied())
            {
                Some(shape) => match written_shapes.get(shape.id.as_str()) {
                    Some(id) => Some(id.clone()),
                    None => {
                        let id = self.shapes.netex(&shape.id, file_index, &shape.points)?;
                        written_shapes.insert(shape.id.as_str(), id.clone());
                        Some(id)
                    }
                },
                None => None,
            };
            let trip_id = self.trip_ids.unique(&journey.id, file_index);
            let trip = TripRow {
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
            };
            let mut stop_times = Vec::with_capacity(journey.calls.len());
            for (call, sequence) in journey.calls.iter().zip(1..) {
                let Some(point) = points.get(call.stop_point.as_str()) else {
                    continue;
                };
                stop_times.push(StopTimeRow {
                    trip_id: trip_id.clone(),
                    arrival_time: time(call.arrival.or(call.departure)),
                    departure_time: time(call.departure.or(call.arrival)),
                    stop_id: self.stops.netex_stop(&line.data_owner_code, point),
                    stop_sequence: sequence,
                    pickup: call.boarding,
                    drop_off: call.alighting,
                    waits: call.waits,
                    shape_dist_traveled: call.distance.map(Metres),
                });
            }
            self.write_trip(&trip, &stop_times)?;
        }
        Ok(())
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
        let station_name = |code: &str| -> String {
            stations
                .get(code)
                .map_or(code.to_owned(), |station| station.name.clone())
        };
        let modes: HashMap<&str, &str> = timetable
            .transport_modes
            .iter()
            .map(|mode| (mode.code.as_str(), mode.description.as_str()))
            .collect();
        let mut rail_shapes = network.map(RailShapes::new);
        let mut services = HashMap::new();
        let window = self.window;
        for service in &timetable.services {
            let (Some(&first_stop), Some(&last_stop)) =
                (service.stops.first(), service.stops.last())
            else {
                continue;
            };
            if service.stops.len() < 2 {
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
            let (first, last) = (
                &service.calls[first_stop].station,
                &service.calls[last_stop].station,
            );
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
            // By line; without one, trains numbered in the same hundred are
            // likely to belong together.
            let line = service.line.as_deref();
            let group = line.map_or_else(|| series.to_string(), ToOwned::to_owned);
            let route_id = format!("IFF:{}:{mode}:{group}", company.code);
            if !self.routes.contains(&route_id) {
                self.route(RouteRow {
                    route_id: route_id.clone(),
                    agency_id,
                    route_short_name: Some(line.unwrap_or(mode_name).to_owned()),
                    route_long_name: Some(match line {
                        Some(_) => format!("{} – {}", station_name(first), station_name(last)),
                        None => format!(
                            "{} – {} ({mode}{series})",
                            station_name(first),
                            station_name(last)
                        ),
                    }),
                    route_type,
                    route_color: None,
                    on_demand: 0,
                    monitored: None,
                    route_text_color: None,
                })?;
            }

            let shape = match rail_shapes.as_mut().filter(|_| route_type == 2) {
                Some(rail_shapes) => rail_shapes.shape(
                    service,
                    |code| stations.get(code).and_then(|station| station.position),
                    &mut self.shapes,
                )?,
                None => None,
            };

            let trip_id = format!("IFF:{}", service.id);
            let trip = TripRow {
                route_id,
                service_id,
                trip_id: trip_id.clone(),
                realtime_trip_id: RealtimeTripId::Train(number).to_string(),
                trip_headsign: Some(station_name(last)),
                trip_short_name: number,
                trip_long_name: Some(mode_name.to_owned()),
                direction_id: None,
                block_id: None,
                shape_id: shape.as_ref().map(|shape| shape.id.clone()),
                wheelchair: None,
            };
            self.summary.rail_services += 1;

            // Trains that change number on the way (e.g. 3182 continuing as
            // 3582): which number applies to which stops.
            if service.train_numbers.len() > 1 {
                for (number, span) in &service.train_numbers {
                    self.train_numbers.push(&TrainNumberRow {
                        trip_id: trip_id.clone(),
                        train_number: *number,
                        first_stop_sequence: span.first,
                        last_stop_sequence: span.last,
                    })?;
                }
            }

            let stop_count = service.stops.len() as u32;
            let mut stop_times = Vec::with_capacity(service.stops.len());
            for (&index, sequence) in service.stops.iter().zip(1..) {
                let call = &service.calls[index];
                let track = call.track();
                let station = stations.get(call.station.as_str()).copied();
                let platform = network.filter(|_| route_type == 2).and_then(|network| {
                    let track = network.platform(station?.position?, track?)?;
                    Some(network.track_position(track))
                });
                stop_times.push(StopTimeRow {
                    trip_id: trip_id.clone(),
                    arrival_time: time(call.arrival.or(call.departure)),
                    departure_time: time(call.departure.or(call.arrival)),
                    stop_id: self.stops.platform(&call.station, track, station, platform),
                    stop_sequence: sequence,
                    // Riders board everywhere but at the last stop, and
                    // alight everywhere but at the first.
                    pickup: sequence < stop_count,
                    drop_off: sequence > 1,
                    waits: None,
                    shape_dist_traveled: shape
                        .as_ref()
                        .and_then(|shape| shape.call_distances[index])
                        .map(Metres),
                });
            }
            self.write_trip(&trip, &stop_times)?;
        }
        if let Some(rail_shapes) = rail_shapes {
            self.summary.rail_straight_legs += rail_shapes.straight_legs;
            self.summary.rail_turning_legs += rail_shapes.turning_legs;
        }
        Ok(())
    }

    /// Writes a trip and its stop times.
    fn write_trip(&mut self, trip: &TripRow, stop_times: &[StopTimeRow]) -> Result<(), BuildError> {
        self.trips.push(trip)?;
        self.summary.trips += 1;
        for stop_time in stop_times {
            self.stop_times.push(stop_time)?;
        }
        self.summary.stop_times += stop_times.len() as u64;
        Ok(())
    }

    fn agency(
        &mut self,
        id: &str,
        name: &str,
        url: Option<&str>,
        phone: Option<&str>,
    ) -> Result<(), BuildError> {
        let written = self.agencies.push_once(id, || AgencyRow {
            agency_id: id.to_owned(),
            agency_name: name.to_owned(),
            agency_url: url
                .filter(|url| !url.is_empty())
                .unwrap_or("https://ndovloket.nl")
                .to_owned(),
            agency_timezone: TIMEZONE,
            agency_phone: phone.map(str::to_owned),
        })?;
        if written {
            self.summary.agencies += 1;
        }
        Ok(())
    }

    fn route(&mut self, row: RouteRow) -> Result<(), BuildError> {
        let id = row.route_id.clone();
        if self.routes.push_once(&id, || row)? {
            self.summary.routes += 1;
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

    /// Writes the remaining tables and packs the feed into `output`.
    pub fn finish(mut self, output: &Path, version: &str) -> Result<BuildSummary, BuildError> {
        let mut stops = Table::<StopRow>::create(&self.directory)?;
        for row in self.stops.rows() {
            stops.push(&row)?;
        }
        let mut stop_codes = Table::<StopCodeRow>::create(&self.directory)?;
        for row in self.stops.code_rows() {
            stop_codes.push(&row)?;
        }
        self.summary.stops = self.stops.len();
        self.summary.stops_outside_register = self.stops.outside_register();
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
            stop_codes.finish()?,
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
pub const CONVERTER_VERSION: u32 = 8;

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
