use std::{
    collections::{BTreeSet, HashMap, HashSet, hash_map::Entry},
    fmt,
    io::{Read, Seek},
    time::Instant,
};

use rovapi_models::{LineRef, Mode};
use rusqlite::{Transaction, params};

use super::{
    SqliteStore, StorageError,
    bearing::{Bearings, Shape},
    queries::line_ref_order,
};
use crate::geo::LatLon;
use crate::gtfs::{
    Agency, Calendar, CalendarDate, FeedCounts, FeedInfo, GtfsArchive, GtfsDate, Route, ShapePoint,
    Stop, StopCode, StopTime, TrainNumber, Transfer, Trip, service_day, validate,
};

/// What an import loaded: the rows of each GTFS file, plus what it derived.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ImportSummary {
    /// Rows per core GTFS file, the same files validation counts.
    pub rows: FeedCounts,
    /// Rows of the ROVAPI extension `stop_codes.txt`.
    pub stop_codes: u64,
    /// Dates on which some service runs, from calendars and their exceptions.
    pub service_dates: u64,
    pub patterns: u64,
}

/// `name=count` pairs, for logging.
impl fmt::Display for ImportSummary {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let FeedCounts {
            feed_info,
            agencies,
            stops,
            routes,
            calendars,
            calendar_dates,
            shape_points,
            transfers,
            trips,
            stop_times,
        } = self.rows;
        write!(
            formatter,
            "feed_info={feed_info} agencies={agencies} stops={stops} routes={routes} \
             calendars={calendars} calendar_dates={calendar_dates} \
             service_dates={} shape_points={shape_points} transfers={transfers} \
             stop_codes={} trips={trips} stop_times={stop_times} patterns={}",
            self.service_dates, self.stop_codes, self.patterns
        )
    }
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
            agencies: IdMap::new("agency"),
            stops: IdMap::new("stop"),
            routes: IdMap::new("route"),
            services: IdMap::new("service"),
            shapes: IdMap::new("shape"),
            trips: IdMap::new("trip"),
            started,
        };
        importer.run(archive)?;
        let summary = importer.summary;
        transaction.commit()?;
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            %summary,
            "GTFS import completed"
        );
        Ok(summary)
    }
}

struct Importer<'a> {
    transaction: &'a Transaction<'a>,
    summary: ImportSummary,
    agencies: IdMap,
    stops: IdMap,
    routes: IdMap,
    services: IdMap,
    shapes: IdMap,
    trips: IdMap,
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
        let waits = self.derive_trip_patterns()?;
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
        self.derive_stop_lines(&waits)?;
        self.phase("derived what calls at stops");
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
        self.summary.rows.feed_info = archive.visit(|feed: FeedInfo| {
            statement.execute(params![
                feed.feed_publisher_name,
                feed.feed_publisher_url,
                feed.feed_lang,
                non_empty(&feed.default_lang),
                feed.feed_start_date.map(compact_date),
                feed.feed_end_date.map(compact_date),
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
        self.summary.rows.agencies = archive.visit(|agency: Agency| {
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
        self.summary.rows.stops = archive.visit(|stop: Stop| {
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
            parent_statement.execute(params![id, self.stops.get(&parent)?])?;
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
                route_type, url, color, text_color, on_demand, monitored
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        // agency_id may be omitted when the feed has a single agency.
        let only_agency = self.agencies.only();
        let agencies = &self.agencies;
        let routes = &mut self.routes;
        self.summary.rows.routes = archive.visit(|route: Route| {
            let agency = match route.agency_id.as_str() {
                "" => only_agency,
                id => Some(agencies.get(id)?),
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
                route.on_demand == Some(1),
                route.monitored.map(|monitored| monitored == 1),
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
        self.summary.rows.calendars = archive.visit(|calendar: Calendar| {
            let service_dates = calendar.dates().map(service_day::compact);
            dates
                .entry(calendar.service_id)
                .or_default()
                .extend(service_dates);
            Ok::<_, StorageError>(())
        })?;
        self.summary.rows.calendar_dates = archive.visit(|exception: CalendarDate| {
            let entry = dates.entry(exception.service_id).or_default();
            let date = service_day::compact(exception.date.to_civil());
            if exception.exception_type == 1 {
                entry.insert(date);
            } else {
                entry.remove(&date);
            }
            Ok::<_, StorageError>(())
        })?;

        let mut date_statement = self
            .transaction
            .prepare("INSERT INTO service_dates(date, service_id) VALUES (?1, ?2)")?;
        for (source_id, dates) in dates {
            let id = self.services.get_or_insert(source_id, |source_id| {
                insert_source_id(self.transaction, INSERT_SERVICE, source_id)
            })?;
            for date in dates {
                date_statement.execute(params![date, id])?;
                self.summary.service_dates += 1;
            }
        }
        Ok(())
    }

    fn shapes<R: Read + Seek>(&mut self, archive: &mut GtfsArchive<R>) -> Result<(), StorageError> {
        let mut point_statement = self.transaction.prepare(
            "INSERT INTO shape_points(shape_id, sequence, latitude, longitude, distance_traveled)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let shapes = &mut self.shapes;
        self.summary.rows.shape_points = archive.visit(|point: ShapePoint| {
            let shape = shapes.get_or_insert(point.shape_id, |source_id| {
                insert_source_id(self.transaction, INSERT_SHAPE, source_id)
            })?;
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
        let (routes, shapes, services, trips) = (
            &self.routes,
            &self.shapes,
            &mut self.services,
            &mut self.trips,
        );
        self.summary.rows.trips = archive.visit(|trip: Trip| {
            // A service without any dates is valid GTFS; its trips never run.
            let service = services.get_or_insert(trip.service_id, |source_id| {
                insert_source_id(self.transaction, INSERT_SERVICE, source_id)
            })?;
            let shape = shapes.get_optional(&trip.shape_id)?;
            statement.execute(params![
                trip.trip_id,
                routes.get(&trip.route_id)?,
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
        self.summary.rows.stop_times = archive.visit(|stop_time: StopTime| {
            statement.execute(params![
                trips.get(&stop_time.trip_id)?,
                stop_time.stop_sequence,
                stops.get(&stop_time.stop_id)?,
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
        self.summary.stop_codes = archive.visit(|code: StopCode| {
            statement.execute(params![
                code.data_owner,
                code.user_stop_code,
                stops.get(&code.stop_id)?,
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
        archive.visit(|number: TrainNumber| {
            statement.execute(params![
                trips.get(&number.trip_id)?,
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
        self.summary.rows.transfers = archive.visit(|transfer: Transfer| {
            statement.execute(params![
                stops.get_optional(&transfer.from_stop_id)?,
                stops.get_optional(&transfer.to_stop_id)?,
                routes.get_optional(&transfer.from_route_id)?,
                routes.get_optional(&transfer.to_route_id)?,
                trips.get_optional(&transfer.from_trip_id)?,
                trips.get_optional(&transfer.to_trip_id)?,
                transfer.transfer_type(),
                transfer.min_transfer_time,
            ])?;
            Ok::<_, StorageError>(())
        })?;
        Ok(())
    }

    /// Groups trips into patterns (route, direction, ordered stops) and records
    /// each trip's first and last call.
    /// Returns where trips wait, for [`Self::derive_stop_lines`].
    fn derive_trip_patterns(&mut self) -> Result<Waits, StorageError> {
        let (patterns, spans, waits) = self.group_trips_into_patterns()?;
        self.insert_patterns(&patterns)?;
        self.summary.patterns = patterns.len() as u64;
        self.derive_stop_bearings(&patterns)?;
        self.update_trip_spans(spans)?;
        Ok(waits)
    }

    /// Streams the trips and their calls (both ordered by trip) once,
    /// numbering patterns in the order their first trip appears.
    fn group_trips_into_patterns(
        &self,
    ) -> Result<(PatternMap, Vec<TripSpan>, Waits), StorageError> {
        let mut patterns = PatternMap::new();
        let mut waits = Waits::new();
        let mut spans = Vec::with_capacity(self.trips.len());

        let mut trip_statement = self.transaction.prepare(
            "SELECT id, route_id, direction_id, headsign, shape_id FROM trips ORDER BY id",
        )?;
        let mut trips = trip_statement.query_map([], read_trip)?;
        let mut call_statement = self.transaction.prepare(
            "SELECT trip_id, stop_sequence, stop_id, arrival_seconds, departure_seconds,
                    shape_dist_traveled, timepoint
             FROM stop_times ORDER BY trip_id, stop_sequence",
        )?;
        let mut calls = call_statement.query([])?;

        for_each_run(&mut calls, read_call, |trip_id, calls| {
            // Trips without calls have no run and are passed over.
            let trip = loop {
                match trips.next().transpose()? {
                    Some(trip) if trip.id == trip_id => break trip,
                    Some(trip) if trip.id < trip_id => continue,
                    _ => {
                        return Err(StorageError::Integrity(format!(
                            "stop times refer to unknown trip {trip_id}"
                        )));
                    }
                }
            };
            let (first, last) = (calls[0], calls[calls.len() - 1]);
            let stops = calls.iter().map(|call| call.stop_id).collect();
            let on_the_way = calls.iter().skip(1).take(calls.len().saturating_sub(2));
            waits.extend(
                on_the_way
                    .filter(|call| call.waits)
                    .map(|call| (call.stop_id, trip.route_id)),
            );
            let next_id = patterns.len() as i64 + 1;
            let pattern = patterns
                .entry((trip.route_id, trip.direction_id, stops))
                .or_insert_with(|| PatternAccumulator {
                    id: next_id,
                    trip_count: 0,
                    headsigns: HashMap::new(),
                    geometry: None,
                });
            pattern.trip_count += 1;
            if pattern.geometry.is_none() {
                pattern.geometry = trip.shape_id.map(|shape| {
                    let distances = calls.iter().map(|call| call.shape_distance).collect();
                    (shape, distances)
                });
            }
            *pattern.headsigns.entry(trip.headsign).or_default() += 1;
            spans.push(TripSpan {
                trip_id,
                pattern_id: pattern.id,
                first_sequence: first.sequence,
                last_sequence: last.sequence,
                first_departure: first.departure.or(first.arrival),
                last_arrival: last.arrival.or(last.departure),
            });
            Ok(())
        })?;
        Ok((patterns, spans, waits))
    }

    fn insert_patterns(&self, patterns: &PatternMap) -> Result<(), StorageError> {
        let mut pattern_statement = self.transaction.prepare(
            "INSERT INTO patterns(id, route_id, direction_id, headsign, stop_count, trip_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut stop_statement = self.transaction.prepare(
            "INSERT INTO pattern_stops(pattern_id, position, stop_id) VALUES (?1, ?2, ?3)",
        )?;
        for ((route_id, direction_id, stops), pattern) in patterns {
            pattern_statement.execute(params![
                pattern.id,
                route_id,
                direction_id,
                pattern.most_common_headsign(),
                stops.len() as i64,
                pattern.trip_count,
            ])?;
            for (position, stop_id) in stops.iter().enumerate() {
                stop_statement.execute(params![pattern.id, position as i64, stop_id])?;
            }
        }
        Ok(())
    }

    fn update_trip_spans(&self, spans: Vec<TripSpan>) -> Result<(), StorageError> {
        let mut statement = self.transaction.prepare(
            "UPDATE trips SET pattern_id = ?2, first_sequence = ?3, last_sequence = ?4,
                              first_departure = ?5, last_arrival = ?6
             WHERE id = ?1",
        )?;
        for span in spans {
            statement.execute(params![
                span.trip_id,
                span.pattern_id,
                span.first_sequence,
                span.last_sequence,
                span.first_departure,
                span.last_arrival,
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
        let read_point = |row: &rusqlite::Row<'_>| {
            let point = (LatLon::new(row.get(1)?, row.get(2)?), row.get(3)?);
            Ok((row.get(0)?, point))
        };
        for_each_run(&mut rows, read_point, |shape_id, points| {
            apply(shape_id, points);
            Ok(())
        })?;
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

    /// Sets what calls at each stop: its modes, its lines, and whether it is
    /// a major one. A line is an operator's
    /// public line number, whose directions can be several routes.
    fn derive_stop_lines(&self, waits: &Waits) -> Result<(), StorageError> {
        #[derive(Default)]
        struct Calling {
            modes: BTreeSet<Mode>,
            /// By the ID of the line; a colour of any of its routes counts.
            lines: HashMap<i64, LineRef>,
        }
        self.transaction.execute_batch(
            "CREATE TEMP TABLE route_lines AS
                 SELECT id AS route_id,
                        min(id) OVER (PARTITION BY agency_id, COALESCE(short_name, source_id))
                            AS line_id
                 FROM main.routes;
             CREATE UNIQUE INDEX temp.route_lines_by_route ON route_lines(route_id);
             CREATE TEMP TABLE waits(stop_id INTEGER NOT NULL, route_id INTEGER NOT NULL);",
        )?;
        let mut insert = self
            .transaction
            .prepare("INSERT INTO temp.waits(stop_id, route_id) VALUES (?1, ?2)")?;
        for (stop, route) in waits {
            insert.execute(params![stop, route])?;
        }
        drop(insert);
        let mut statement = self.transaction.prepare(
            "SELECT DISTINCT ps.stop_id, s.parent_id, r.route_type, r.color,
                             l.line_id, r.short_name
             FROM pattern_stops AS ps
             JOIN patterns AS p ON p.id = ps.pattern_id
             JOIN routes AS r ON r.id = p.route_id
             JOIN route_lines AS l ON l.route_id = r.id
             JOIN stops AS s ON s.id = ps.stop_id
             ORDER BY r.id",
        )?;
        let mut rows = statement.query([])?;
        let mut calling: HashMap<i64, Calling> = HashMap::new();
        while let Some(row) = rows.next()? {
            let (stop, parent): (i64, Option<i64>) = (row.get(0)?, row.get(1)?);
            let mode = Mode::from_route_type(row.get(2)?);
            let color: Option<String> = row.get(3)?;
            let line_id: i64 = row.get(4)?;
            let name: Option<String> = row.get(5)?;
            for place in std::iter::once(stop).chain(parent) {
                let calling = calling.entry(place).or_default();
                calling.modes.insert(mode);
                let line = calling.lines.entry(line_id).or_insert_with(|| LineRef {
                    name: name.clone(),
                    mode,
                    color: None,
                });
                if line.color.is_none() {
                    line.color.clone_from(&color);
                }
            }
        }
        drop(rows);
        let mut update = self
            .transaction
            .prepare("UPDATE stops SET modes = ?2, lines = ?3 WHERE id = ?1")?;
        for (stop, calling) in calling {
            let mut lines: Vec<LineRef> = calling.lines.into_values().collect();
            lines.sort_by(line_ref_order);
            // Two operators' lines can look the same.
            lines.dedup();
            let lines = serde_json::to_string(&lines).expect("lines serialize");
            let modes = serde_json::to_string(&calling.modes).expect("modes serialize");
            update.execute(params![stop, modes, lines])?;
        }
        drop(update);

        // A trip waits at the stops it is marked to on its way; where it
        // starts, it waits by itself. Lines starting somewhere only now and
        // then, such as a first trip from the depot, do not count.
        self.transaction.execute(
            "WITH waiting AS (
                 SELECT COALESCE(s.parent_id, s.id) AS place_id, l.line_id
                 FROM temp.waits AS w
                 JOIN stops AS s ON s.id = w.stop_id
                 JOIN route_lines AS l ON l.route_id = w.route_id
             ),
             starts AS (
                 SELECT COALESCE(s.parent_id, s.id) AS place_id, l.line_id, t.service_id,
                        count(*) AS trips
                 FROM trips AS t
                 JOIN pattern_stops AS ps ON ps.pattern_id = t.pattern_id AND ps.position = 0
                 JOIN stops AS s ON s.id = ps.stop_id
                 JOIN route_lines AS l ON l.route_id = t.route_id
                 GROUP BY 1, 2, 3
             ),
             regular_starts AS (
                 SELECT DISTINCT place_id, line_id FROM (
                     SELECT starts.place_id, starts.line_id
                     FROM starts JOIN service_dates AS sd ON sd.service_id = starts.service_id
                     GROUP BY starts.place_id, starts.line_id, sd.date
                     HAVING sum(starts.trips) >= ?1
                 )
             ),
             timed AS (SELECT * FROM waiting UNION SELECT * FROM regular_starts)
             UPDATE stops SET major = 1
             WHERE id IN (SELECT place_id FROM timed GROUP BY place_id HAVING count(*) >= 2)",
            [REGULAR_STARTS],
        )?;
        self.transaction
            .execute_batch("DROP TABLE temp.route_lines; DROP TABLE temp.waits;")?;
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

/// How many trips of a line must start at a stop on some day for the line to
/// count as starting there.
const REGULAR_STARTS: u32 = 5;

struct PatternAccumulator {
    id: i64,
    trip_count: u32,
    headsigns: HashMap<Option<String>, u32>,
    /// Shape and stop shape distances of the first trip with a shape.
    geometry: Option<(i64, Vec<Option<f64>>)>,
}

impl PatternAccumulator {
    /// The headsign most trips show; ties go to the alphabetically first.
    fn most_common_headsign(&self) -> Option<String> {
        self.headsigns
            .iter()
            .max_by(|left, right| left.1.cmp(right.1).then_with(|| right.0.cmp(left.0)))
            .and_then(|(headsign, _)| headsign.clone())
    }
}

/// Patterns keyed by (route, direction, ordered stops).
type PatternMap = HashMap<(i64, Option<i64>, Vec<i64>), PatternAccumulator>;

/// The stops where trips of a route wait on their way when they are early, as
/// (stop, route).
type Waits = HashSet<(i64, i64)>;

/// A trip's place in the derived tables: its pattern and its first and last
/// call.
struct TripSpan {
    trip_id: i64,
    pattern_id: i64,
    first_sequence: i64,
    last_sequence: i64,
    first_departure: Option<i64>,
    last_arrival: Option<i64>,
}

struct TripRow {
    id: i64,
    route_id: i64,
    direction_id: Option<i64>,
    headsign: Option<String>,
    shape_id: Option<i64>,
}

fn read_trip(row: &rusqlite::Row<'_>) -> rusqlite::Result<TripRow> {
    Ok(TripRow {
        id: row.get(0)?,
        route_id: row.get(1)?,
        direction_id: row.get(2)?,
        headsign: row.get(3)?,
        shape_id: row.get(4)?,
    })
}

#[derive(Clone, Copy)]
struct Call {
    sequence: i64,
    stop_id: i64,
    arrival: Option<i64>,
    departure: Option<i64>,
    shape_distance: Option<f64>,
    /// Whether a vehicle that is early waits here.
    waits: bool,
}

/// A stop time keyed by its trip.
fn read_call(row: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, Call)> {
    let call = Call {
        sequence: row.get(1)?,
        stop_id: row.get(2)?,
        arrival: row.get(3)?,
        departure: row.get(4)?,
        shape_distance: row.get(5)?,
        waits: row.get::<_, Option<u8>>(6)? == Some(1),
    };
    Ok((row.get(0)?, call))
}

/// Calls `each` with every run of consecutive rows that share a key, so a
/// query ordered by that key is processed a group at a time without holding
/// all its rows.
fn for_each_run<K: PartialEq, T>(
    rows: &mut rusqlite::Rows<'_>,
    mut read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<(K, T)>,
    mut each: impl FnMut(K, &[T]) -> Result<(), StorageError>,
) -> Result<(), StorageError> {
    let mut current = None;
    let mut run = Vec::new();
    while let Some(row) = rows.next()? {
        let (key, item) = read(row)?;
        if current.as_ref() != Some(&key) {
            if let Some(previous) = current.replace(key) {
                each(previous, &run)?;
            }
            run.clear();
        }
        run.push(item);
    }
    if let Some(previous) = current {
        each(previous, &run)?;
    }
    Ok(())
}

fn compact_date(date: GtfsDate) -> u32 {
    service_day::compact(date.to_civil())
}

fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

const INSERT_SERVICE: &str = "INSERT INTO services(source_id) VALUES (?1)";
const INSERT_SHAPE: &str = "INSERT INTO shapes(source_id) VALUES (?1)";

/// Inserts a row that holds only a source id (`INSERT_SERVICE`,
/// `INSERT_SHAPE`) and returns its database id.
fn insert_source_id(
    transaction: &Transaction<'_>,
    sql: &'static str,
    source_id: &str,
) -> rusqlite::Result<i64> {
    transaction.prepare_cached(sql)?.execute([source_id])?;
    Ok(transaction.last_insert_rowid())
}

/// Database ids by GTFS id, for one kind of record.
struct IdMap {
    /// The kind of record, for errors about unknown references.
    entity: &'static str,
    ids: HashMap<String, i64>,
}

impl IdMap {
    fn new(entity: &'static str) -> Self {
        Self {
            entity,
            ids: HashMap::new(),
        }
    }

    fn len(&self) -> usize {
        self.ids.len()
    }

    fn insert(&mut self, source_id: String, id: i64) {
        self.ids.insert(source_id, id);
    }

    /// The database id of a referenced record, which must exist.
    fn get(&self, source_id: &str) -> Result<i64, StorageError> {
        self.ids
            .get(source_id)
            .copied()
            .ok_or_else(|| StorageError::InvalidReference {
                entity: self.entity,
                source_id: source_id.to_owned(),
            })
    }

    /// Like [`get`](Self::get), but an empty reference means none.
    fn get_optional(&self, source_id: &str) -> Result<Option<i64>, StorageError> {
        match source_id {
            "" => Ok(None),
            source_id => self.get(source_id).map(Some),
        }
    }

    /// The database id of `source_id`, inserting its row with `insert` the
    /// first time it is seen.
    fn get_or_insert(
        &mut self,
        source_id: String,
        insert: impl FnOnce(&str) -> rusqlite::Result<i64>,
    ) -> Result<i64, StorageError> {
        match self.ids.entry(source_id) {
            Entry::Occupied(entry) => Ok(*entry.get()),
            Entry::Vacant(entry) => {
                let id = insert(entry.key())?;
                Ok(*entry.insert(id))
            }
        }
    }

    /// The id of the only record, when there is exactly one.
    fn only(&self) -> Option<i64> {
        let mut ids = self.ids.values();
        match (ids.next(), ids.next()) {
            (Some(&id), None) => Some(id),
            _ => None,
        }
    }
}
