use std::{
    collections::{BTreeSet, HashMap, hash_map::Entry},
    io::{Read, Seek},
    time::Instant,
};

use rusqlite::{Transaction, params};

use super::{
    SqliteStore, StorageError,
    bearing::{Bearings, Shape},
};
use crate::geo::LatLon;
use crate::gtfs::{GtfsArchive, GtfsDate, service_day, validate};

/// Rows imported per GTFS file, plus derived counts.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ImportSummary {
    pub feed_info: u64,
    pub agencies: u64,
    pub stops: u64,
    pub routes: u64,
    pub calendars: u64,
    pub calendar_dates: u64,
    pub service_dates: u64,
    pub shape_points: u64,
    pub transfers: u64,
    pub stop_codes: u64,
    pub trips: u64,
    pub stop_times: u64,
    pub patterns: u64,
}

/// Indexes that are cheaper to build once after the bulk load.
const POST_LOAD_INDEXES: &str = "
    CREATE INDEX stop_times_by_stop ON stop_times(stop_id, departure_seconds);
    CREATE INDEX trips_by_route ON trips(route_id, first_departure);
    CREATE INDEX service_dates_by_service ON service_dates(service_id, date);
    CREATE INDEX transfers_by_from_stop ON transfers(from_stop_id) WHERE from_stop_id IS NOT NULL;
    CREATE INDEX transfers_by_from_trip ON transfers(from_trip_id) WHERE from_trip_id IS NOT NULL;
";

impl SqliteStore {
    /// Validates and imports a GTFS archive in one transaction.
    ///
    /// The target should be a newly created schedule database. Validation is
    /// mandatory; any validation, parsing, reference, or SQLite error leaves the
    /// database unchanged.
    pub fn import_gtfs<R: Read + Seek>(
        &mut self,
        archive: &mut GtfsArchive<R>,
    ) -> Result<ImportSummary, StorageError> {
        let started = Instant::now();
        tracing::info!("validating GTFS archive");
        let validation = validate(archive)?;
        if !validation.is_valid() {
            return Err(StorageError::Validation(validation));
        }
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            stop_times = validation.counts.stop_times,
            "GTFS validation completed; importing"
        );

        let transaction = self.connection.transaction()?;
        let mut importer = Importer {
            transaction: &transaction,
            summary: ImportSummary::default(),
            agencies: HashMap::new(),
            stops: HashMap::new(),
            routes: HashMap::new(),
            services: HashMap::new(),
            shapes: HashMap::new(),
            trips: HashMap::new(),
            started,
        };
        importer.run(archive)?;
        let summary = importer.summary;
        transaction.commit()?;
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            ?summary,
            "GTFS import completed"
        );
        Ok(summary)
    }
}

struct Importer<'a> {
    transaction: &'a Transaction<'a>,
    summary: ImportSummary,
    agencies: HashMap<String, i64>,
    stops: HashMap<String, i64>,
    routes: HashMap<String, i64>,
    services: HashMap<String, i64>,
    shapes: HashMap<String, i64>,
    trips: HashMap<String, i64>,
    started: Instant,
}

impl Importer<'_> {
    fn run<R: Read + Seek>(&mut self, archive: &mut GtfsArchive<R>) -> Result<(), StorageError> {
        self.feed_info(archive)?;
        self.agencies(archive)?;
        self.stops(archive)?;
        self.routes(archive)?;
        self.services(archive)?;
        self.shapes(archive)?;
        self.trips(archive)?;
        self.stop_times(archive)?;
        self.transfers(archive)?;
        self.stop_codes(archive)?;
        self.train_numbers(archive)?;
        self.phase("loaded GTFS files");
        self.derive_trip_patterns()?;
        self.phase("derived trip patterns");
        self.transaction.execute_batch(POST_LOAD_INDEXES)?;
        self.phase("built indexes");
        self.transaction.execute_batch(
            "UPDATE stops SET departure_count = (
                 SELECT count(*) FROM stop_times AS st
                 WHERE st.stop_id = stops.id AND st.departure_seconds IS NOT NULL
             );
             UPDATE stops SET departure_count = departure_count + (
                 SELECT COALESCE(sum(child.departure_count), 0) FROM stops AS child
                 WHERE child.parent_id = stops.id
             )
             WHERE location_type = 1;",
        )?;
        self.phase("counted departures");
        self.metadata()?;
        Ok(())
    }

    fn phase(&self, name: &str) {
        tracing::info!(elapsed_ms = self.started.elapsed().as_millis(), "{name}");
    }

    fn feed_info<R: Read + Seek>(
        &mut self,
        archive: &mut GtfsArchive<R>,
    ) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "INSERT INTO feed_info(
                singleton, publisher_name, publisher_url, feed_lang, default_lang,
                start_date, end_date, source_version, contact_email, contact_url
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        self.summary.feed_info = archive.visit_feed_info(|feed| {
            statement.execute(params![
                feed.feed_publisher_name,
                feed.feed_publisher_url,
                feed.feed_lang,
                non_empty(&feed.default_lang),
                feed.feed_start_date.map(GtfsDate::compact),
                feed.feed_end_date.map(GtfsDate::compact),
                non_empty(&feed.feed_version),
                non_empty(&feed.feed_contact_email),
                non_empty(&feed.feed_contact_url),
            ])?;
            Ok::<_, StorageError>(())
        })?;
        Ok(())
    }

    fn agencies<R: Read + Seek>(
        &mut self,
        archive: &mut GtfsArchive<R>,
    ) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "INSERT INTO agencies(source_id, name, url, timezone, phone)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut timezone = None;
        let agencies = &mut self.agencies;
        self.summary.agencies = archive.visit_agencies(|agency| {
            statement.execute(params![
                agency.agency_id,
                agency.agency_name,
                agency.agency_url,
                agency.agency_timezone,
                non_empty(&agency.agency_phone),
            ])?;
            agencies.insert(agency.agency_id, self.transaction.last_insert_rowid());
            // GTFS requires every agency to share one timezone.
            timezone.get_or_insert(agency.agency_timezone);
            Ok::<_, StorageError>(())
        })?;
        let timezone = timezone.unwrap_or_default();
        jiff::tz::TimeZone::get(&timezone).map_err(|error| {
            StorageError::Integrity(format!("unknown agency timezone {timezone:?}: {error}"))
        })?;
        self.transaction.execute(
            "INSERT INTO metadata(key, value) VALUES ('timezone', ?1)",
            [timezone],
        )?;
        Ok(())
    }

    fn stops<R: Read + Seek>(&mut self, archive: &mut GtfsArchive<R>) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "INSERT INTO stops(
                source_id, code, name, latitude, longitude, location_type,
                platform_code, wheelchair_boarding, official_bearing, town
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut parents = Vec::new();
        let stops = &mut self.stops;
        self.summary.stops = archive.visit_stops(|stop| {
            // Some feeds use (0, 0) for "unknown"; nothing in this feed is there.
            let position = stop
                .stop_lat
                .zip(stop.stop_lon)
                .filter(|&(latitude, longitude)| latitude != 0.0 || longitude != 0.0);
            statement.execute(params![
                stop.stop_id,
                non_empty(&stop.stop_code),
                stop.stop_name,
                position.map(|position| position.0),
                position.map(|position| position.1),
                stop.location_type.unwrap_or(0),
                non_empty(&stop.platform_code),
                stop.wheelchair_boarding,
                stop.compass_direction
                    .filter(|degrees| degrees.is_finite())
                    .map(|degrees| degrees.rem_euclid(360.0)),
                non_empty(&stop.stop_town),
            ])?;
            let id = self.transaction.last_insert_rowid();
            if !stop.parent_station.is_empty() {
                parents.push((id, stop.parent_station));
            }
            stops.insert(stop.stop_id, id);
            Ok::<_, StorageError>(())
        })?;

        let mut parent_statement = self
            .transaction
            .prepare("UPDATE stops SET parent_id = ?2 WHERE id = ?1")?;
        for (id, parent) in parents {
            parent_statement.execute(params![id, lookup(&self.stops, "stop", &parent)?])?;
        }
        self.transaction.execute_batch(
            "INSERT INTO place_search(rowid, name, town, code)
             SELECT id, name, town, code FROM stops
             WHERE location_type = 1 OR (location_type = 0 AND parent_id IS NULL);
             INSERT INTO stop_spatial(stop_id, min_latitude, max_latitude, min_longitude, max_longitude)
             SELECT id, latitude, latitude, longitude, longitude FROM stops
             WHERE latitude IS NOT NULL;",
        )?;
        Ok(())
    }

    fn routes<R: Read + Seek>(&mut self, archive: &mut GtfsArchive<R>) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "INSERT INTO routes(
                source_id, agency_id, short_name, long_name, description,
                route_type, url, color, text_color
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        // agency_id may be omitted when the feed has a single agency.
        let only_agency = (self.agencies.len() == 1)
            .then(|| self.agencies.values().next().copied())
            .flatten();
        let agencies = &self.agencies;
        let routes = &mut self.routes;
        self.summary.routes = archive.visit_routes(|route| {
            let agency = match route.agency_id.as_str() {
                "" => only_agency,
                id => Some(lookup(agencies, "agency", id)?),
            };
            statement.execute(params![
                route.route_id,
                agency,
                non_empty(&route.route_short_name),
                non_empty(&route.route_long_name),
                non_empty(&route.route_desc),
                route.route_type,
                non_empty(&route.route_url),
                non_empty(&route.route_color),
                non_empty(&route.route_text_color),
            ])?;
            routes.insert(route.route_id, self.transaction.last_insert_rowid());
            Ok::<_, StorageError>(())
        })?;
        Ok(())
    }

    /// Materializes calendar.txt and calendar_dates.txt into service_dates.
    fn services<R: Read + Seek>(
        &mut self,
        archive: &mut GtfsArchive<R>,
    ) -> Result<(), StorageError> {
        let mut dates: HashMap<String, BTreeSet<u32>> = HashMap::new();
        self.summary.calendars = archive.visit_calendars(|calendar| {
            let weekdays = [
                calendar.monday,
                calendar.tuesday,
                calendar.wednesday,
                calendar.thursday,
                calendar.friday,
                calendar.saturday,
                calendar.sunday,
            ];
            let entry = dates.entry(calendar.service_id).or_default();
            let end = calendar.end_date.to_civil();
            let mut date = calendar.start_date.to_civil();
            while date <= end {
                if weekdays[date.weekday().to_monday_zero_offset() as usize] == 1 {
                    entry.insert(service_day::compact(date));
                }
                let Ok(next) = date.tomorrow() else { break };
                date = next;
            }
            Ok::<_, StorageError>(())
        })?;
        self.summary.calendar_dates = archive.visit_calendar_dates(|exception| {
            let entry = dates.entry(exception.service_id).or_default();
            let date = exception.date.compact();
            if exception.exception_type == 1 {
                entry.insert(date);
            } else {
                entry.remove(&date);
            }
            Ok::<_, StorageError>(())
        })?;

        let mut service_statement = self
            .transaction
            .prepare("INSERT INTO services(source_id) VALUES (?1)")?;
        let mut date_statement = self
            .transaction
            .prepare("INSERT INTO service_dates(date, service_id) VALUES (?1, ?2)")?;
        for (source_id, dates) in dates {
            service_statement.execute([&source_id])?;
            let id = self.transaction.last_insert_rowid();
            self.services.insert(source_id, id);
            for date in dates {
                date_statement.execute(params![date, id])?;
                self.summary.service_dates += 1;
            }
        }
        Ok(())
    }

    fn shapes<R: Read + Seek>(&mut self, archive: &mut GtfsArchive<R>) -> Result<(), StorageError> {
        let mut shape_statement = self
            .transaction
            .prepare("INSERT INTO shapes(source_id) VALUES (?1)")?;
        let mut point_statement = self.transaction.prepare(
            "INSERT INTO shape_points(shape_id, sequence, latitude, longitude, distance_traveled)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let shapes = &mut self.shapes;
        self.summary.shape_points = archive.visit_shape_points(|point| {
            let shape = match shapes.entry(point.shape_id) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    shape_statement.execute([entry.key()])?;
                    *entry.insert(self.transaction.last_insert_rowid())
                }
            };
            point_statement.execute(params![
                shape,
                point.shape_pt_sequence,
                point.shape_pt_lat,
                point.shape_pt_lon,
                point.shape_dist_traveled,
            ])?;
            Ok::<_, StorageError>(())
        })?;
        Ok(())
    }

    fn trips<R: Read + Seek>(&mut self, archive: &mut GtfsArchive<R>) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "INSERT INTO trips(
                source_id, route_id, service_id, realtime_id, headsign, short_name,
                long_name, direction_id, block_id, shape_id, wheelchair_accessible,
                bikes_allowed
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
        )?;
        let mut service_statement = self
            .transaction
            .prepare("INSERT INTO services(source_id) VALUES (?1)")?;
        let (routes, shapes, services, trips) = (
            &self.routes,
            &self.shapes,
            &mut self.services,
            &mut self.trips,
        );
        self.summary.trips = archive.visit_trips(|trip| {
            // A service without any dates is valid GTFS; its trips never run.
            let service = match services.entry(trip.service_id) {
                Entry::Occupied(entry) => *entry.get(),
                Entry::Vacant(entry) => {
                    service_statement.execute([entry.key()])?;
                    *entry.insert(self.transaction.last_insert_rowid())
                }
            };
            let shape = match trip.shape_id.as_str() {
                "" => None,
                id => Some(lookup(shapes, "shape", id)?),
            };
            statement.execute(params![
                trip.trip_id,
                lookup(routes, "route", &trip.route_id)?,
                service,
                non_empty(&trip.realtime_trip_id),
                non_empty(&trip.trip_headsign),
                non_empty(&trip.trip_short_name),
                non_empty(&trip.trip_long_name),
                trip.direction_id,
                non_empty(&trip.block_id),
                shape,
                trip.wheelchair_accessible,
                trip.bikes_allowed,
            ])?;
            trips.insert(trip.trip_id, self.transaction.last_insert_rowid());
            Ok::<_, StorageError>(())
        })?;
        Ok(())
    }

    fn stop_times<R: Read + Seek>(
        &mut self,
        archive: &mut GtfsArchive<R>,
    ) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "INSERT INTO stop_times(
                trip_id, stop_sequence, stop_id, arrival_seconds, departure_seconds,
                stop_headsign, pickup_type, drop_off_type, timepoint, shape_dist_traveled
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let (trips, stops) = (&self.trips, &self.stops);
        self.summary.stop_times = archive.visit_stop_times(|stop_time| {
            statement.execute(params![
                lookup(trips, "trip", &stop_time.trip_id)?,
                stop_time.stop_sequence,
                lookup(stops, "stop", &stop_time.stop_id)?,
                stop_time
                    .arrival_time
                    .map(|time| time.seconds_since_service_day_start()),
                stop_time
                    .departure_time
                    .map(|time| time.seconds_since_service_day_start()),
                non_empty(&stop_time.stop_headsign),
                stop_time.pickup_type,
                stop_time.drop_off_type,
                stop_time.timepoint,
                stop_time.shape_dist_traveled,
            ])?;
            Ok::<_, StorageError>(())
        })?;
        Ok(())
    }

    fn stop_codes<R: Read + Seek>(
        &mut self,
        archive: &mut GtfsArchive<R>,
    ) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "INSERT OR IGNORE INTO stop_codes(data_owner, user_stop_code, stop_id) VALUES (?1, ?2, ?3)",
        )?;
        let stops = &self.stops;
        self.summary.stop_codes = archive.visit_stop_codes(|code| {
            statement.execute(params![
                code.data_owner,
                code.user_stop_code,
                lookup(stops, "stop", &code.stop_id)?,
            ])?;
            Ok::<_, StorageError>(())
        })?;
        Ok(())
    }

    fn train_numbers<R: Read + Seek>(
        &mut self,
        archive: &mut GtfsArchive<R>,
    ) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "INSERT INTO train_numbers(trip_id, train_number, first_sequence, last_sequence)
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        let trips = &self.trips;
        archive.visit_train_numbers(|number| {
            statement.execute(params![
                lookup(trips, "trip", &number.trip_id)?,
                number.train_number,
                number.first_stop_sequence,
                number.last_stop_sequence,
            ])?;
            Ok::<_, StorageError>(())
        })?;
        Ok(())
    }

    fn transfers<R: Read + Seek>(
        &mut self,
        archive: &mut GtfsArchive<R>,
    ) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "INSERT INTO transfers(
                from_stop_id, to_stop_id, from_route_id, to_route_id,
                from_trip_id, to_trip_id, transfer_type, min_transfer_time
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let (stops, routes, trips) = (&self.stops, &self.routes, &self.trips);
        self.summary.transfers = archive.visit_transfers(|transfer| {
            statement.execute(params![
                optional_lookup(stops, "stop", &transfer.from_stop_id)?,
                optional_lookup(stops, "stop", &transfer.to_stop_id)?,
                optional_lookup(routes, "route", &transfer.from_route_id)?,
                optional_lookup(routes, "route", &transfer.to_route_id)?,
                optional_lookup(trips, "trip", &transfer.from_trip_id)?,
                optional_lookup(trips, "trip", &transfer.to_trip_id)?,
                transfer.transfer_type(),
                transfer.min_transfer_time,
            ])?;
            Ok::<_, StorageError>(())
        })?;
        Ok(())
    }

    /// Groups trips into patterns (route, direction, ordered stops) and records
    /// each trip's first and last call.
    fn derive_trip_patterns(&mut self) -> Result<(), StorageError> {
        struct TripCalls {
            first_sequence: i64,
            last_sequence: i64,
            first_departure: Option<i64>,
            last_arrival: Option<i64>,
            stops: Vec<i64>,
            shape_distances: Vec<Option<f64>>,
        }

        let mut patterns = PatternMap::new();
        let mut trip_updates = Vec::with_capacity(self.trips.len());

        let mut trip_statement = self.transaction.prepare(
            "SELECT id, route_id, direction_id, headsign, shape_id FROM trips ORDER BY id",
        )?;
        let mut trips = trip_statement.query([])?;
        let mut call_statement = self.transaction.prepare(
            "SELECT trip_id, stop_sequence, stop_id, arrival_seconds, departure_seconds,
                    shape_dist_traveled
             FROM stop_times ORDER BY trip_id, stop_sequence",
        )?;
        let mut calls = call_statement.query([])?;
        let mut pending_call = calls.next()?.map(read_call).transpose()?;

        while let Some(trip) = trips.next()? {
            let trip_id: i64 = trip.get(0)?;
            let route_id: i64 = trip.get(1)?;
            let direction_id: Option<i64> = trip.get(2)?;
            let headsign: Option<String> = trip.get(3)?;
            let shape_id: Option<i64> = trip.get(4)?;

            let mut current: Option<TripCalls> = None;
            while let Some(call) = pending_call.filter(|call| call.trip_id == trip_id) {
                let calls_so_far = current.get_or_insert_with(|| TripCalls {
                    first_sequence: call.sequence,
                    last_sequence: call.sequence,
                    first_departure: call.departure.or(call.arrival),
                    last_arrival: None,
                    stops: Vec::new(),
                    shape_distances: Vec::new(),
                });
                calls_so_far.last_sequence = call.sequence;
                calls_so_far.last_arrival = call.arrival.or(call.departure);
                calls_so_far.stops.push(call.stop_id);
                calls_so_far.shape_distances.push(call.shape_distance);
                pending_call = calls.next()?.map(read_call).transpose()?;
            }
            let Some(trip_calls) = current else {
                continue;
            };

            let next_id = patterns.len() as i64 + 1;
            let pattern = patterns
                .entry((route_id, direction_id, trip_calls.stops))
                .or_insert_with(|| PatternAccumulator {
                    id: next_id,
                    trip_count: 0,
                    headsigns: HashMap::new(),
                    geometry: None,
                });
            pattern.trip_count += 1;
            if pattern.geometry.is_none() {
                pattern.geometry = shape_id.map(|shape| (shape, trip_calls.shape_distances));
            }
            *pattern.headsigns.entry(headsign).or_default() += 1;
            trip_updates.push((
                trip_id,
                pattern.id,
                trip_calls.first_sequence,
                trip_calls.last_sequence,
                trip_calls.first_departure,
                trip_calls.last_arrival,
            ));
        }
        drop(trips);
        drop(calls);
        drop(trip_statement);
        drop(call_statement);

        let mut pattern_statement = self.transaction.prepare(
            "INSERT INTO patterns(id, route_id, direction_id, headsign, stop_count, trip_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut stop_statement = self.transaction.prepare(
            "INSERT INTO pattern_stops(pattern_id, position, stop_id) VALUES (?1, ?2, ?3)",
        )?;
        for ((route_id, direction_id, stops), pattern) in &patterns {
            let headsign = pattern
                .headsigns
                .iter()
                .max_by(|left, right| left.1.cmp(right.1).then_with(|| right.0.cmp(left.0)))
                .and_then(|(headsign, _)| headsign.clone());
            pattern_statement.execute(params![
                pattern.id,
                route_id,
                direction_id,
                headsign,
                stops.len() as i64,
                pattern.trip_count,
            ])?;
            for (position, stop_id) in stops.iter().enumerate() {
                stop_statement.execute(params![pattern.id, position as i64, stop_id])?;
            }
        }
        self.summary.patterns = patterns.len() as u64;
        self.derive_stop_bearings(&patterns)?;

        let mut update_statement = self.transaction.prepare(
            "UPDATE trips SET pattern_id = ?2, first_sequence = ?3, last_sequence = ?4,
                              first_departure = ?5, last_arrival = ?6
             WHERE id = ?1",
        )?;
        for update in trip_updates {
            update_statement.execute(params![
                update.0, update.1, update.2, update.3, update.4, update.5
            ])?;
        }
        Ok(())
    }

    /// Sets each stop's bearing from the shapes of the patterns calling
    /// there; see [`super::bearing`]. Shapes are streamed one at a time.
    fn derive_stop_bearings(&self, patterns: &PatternMap) -> Result<(), StorageError> {
        let mut positions = HashMap::new();
        let mut statement = self
            .transaction
            .prepare("SELECT id, latitude, longitude FROM stops WHERE latitude IS NOT NULL")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            positions.insert(row.get::<_, i64>(0)?, LatLon::new(row.get(1)?, row.get(2)?));
        }
        drop(rows);

        // Per shape: the patterns using it, as (stops, shape distances, trips).
        type ShapeUsers<'p> = Vec<(&'p [i64], &'p [Option<f64>], u32)>;
        let mut by_shape: HashMap<i64, ShapeUsers> = HashMap::new();
        for ((_, _, stops), pattern) in patterns {
            if let Some((shape, distances)) = &pattern.geometry {
                by_shape
                    .entry(*shape)
                    .or_default()
                    .push((stops, distances, pattern.trip_count));
            }
        }

        let mut bearings = Bearings::default();
        let mut apply = |shape_id: i64, points: &[(LatLon, Option<f64>)]| {
            let (Some(users), Some(shape)) = (by_shape.get(&shape_id), Shape::new(points)) else {
                return;
            };
            for (stops, distances, trip_count) in users {
                let stop_positions: Vec<_> = stops
                    .iter()
                    .map(|stop| positions.get(stop).copied())
                    .collect();
                let headings = shape.stop_headings(&stop_positions, distances);
                for (stop, heading) in stops.iter().zip(headings) {
                    if let Some(heading) = heading {
                        bearings.add(*stop, heading, f64::from(*trip_count));
                    }
                }
            }
        };
        let mut statement = self.transaction.prepare(
            "SELECT shape_id, latitude, longitude, distance_traveled
             FROM shape_points ORDER BY shape_id, sequence",
        )?;
        let mut rows = statement.query([])?;
        let mut current: Option<i64> = None;
        let mut points = Vec::new();
        while let Some(row) = rows.next()? {
            let shape_id: i64 = row.get(0)?;
            if current != Some(shape_id) {
                if let Some(previous) = current {
                    apply(previous, &points);
                }
                current = Some(shape_id);
                points.clear();
            }
            points.push((LatLon::new(row.get(1)?, row.get(2)?), row.get(3)?));
        }
        if let Some(previous) = current {
            apply(previous, &points);
        }
        drop(rows);

        let mut update = self
            .transaction
            .prepare("UPDATE stops SET bearing = ?2 WHERE id = ?1")?;
        for (stop, degrees) in bearings.finish() {
            update.execute(params![stop, degrees])?;
        }
        // Where the shapes say nothing, use the stop register's direction.
        // Exactly 0 is left out: it is several times more common than any
        // other value, so mostly an unset default rather than due north.
        self.transaction.execute(
            "UPDATE stops SET bearing = official_bearing
             WHERE bearing IS NULL AND official_bearing IS NOT NULL AND official_bearing != 0",
            [],
        )?;
        Ok(())
    }

    fn metadata(&self) -> Result<(), StorageError> {
        let (first, last): (Option<u32>, Option<u32>) = self.transaction.query_row(
            "SELECT min(date), max(date) FROM service_dates",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let mut statement = self
            .transaction
            .prepare("INSERT INTO metadata(key, value) VALUES (?1, ?2)")?;
        if let (Some(first), Some(last)) = (first, last) {
            statement.execute(params!["first_service_date", first.to_string()])?;
            statement.execute(params!["last_service_date", last.to_string()])?;
        }
        Ok(())
    }
}

struct PatternAccumulator {
    id: i64,
    trip_count: u32,
    headsigns: HashMap<Option<String>, u32>,
    /// Shape and stop shape distances of the first trip with a shape.
    geometry: Option<(i64, Vec<Option<f64>>)>,
}

/// Patterns keyed by (route, direction, ordered stops).
type PatternMap = HashMap<(i64, Option<i64>, Vec<i64>), PatternAccumulator>;

#[derive(Clone, Copy)]
struct Call {
    trip_id: i64,
    sequence: i64,
    stop_id: i64,
    arrival: Option<i64>,
    departure: Option<i64>,
    shape_distance: Option<f64>,
}

fn read_call(row: &rusqlite::Row<'_>) -> rusqlite::Result<Call> {
    Ok(Call {
        trip_id: row.get(0)?,
        sequence: row.get(1)?,
        stop_id: row.get(2)?,
        arrival: row.get(3)?,
        departure: row.get(4)?,
        shape_distance: row.get(5)?,
    })
}

fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

fn lookup(ids: &HashMap<String, i64>, entity: &'static str, id: &str) -> Result<i64, StorageError> {
    ids.get(id)
        .copied()
        .ok_or_else(|| StorageError::InvalidReference {
            entity,
            source_id: id.to_owned(),
        })
}

fn optional_lookup(
    ids: &HashMap<String, i64>,
    entity: &'static str,
    id: &str,
) -> Result<Option<i64>, StorageError> {
    match id {
        "" => Ok(None),
        id => lookup(ids, entity, id).map(Some),
    }
}
