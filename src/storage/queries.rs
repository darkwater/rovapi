//! Read queries. Each returns API models directly; `Ok(None)` means the
//! requested entity does not exist.

use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    rc::Rc,
};

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use rovapi_models::{
    Agency, BoardingRule, Departure, DeparturesPage, DestinationCall, FeedInfo, LocationType, Mode,
    NearbyStop, Pattern, Route, RouteDetails, RouteSummary, RouteTripsPage, ScheduleMetadata,
    ScheduledTrip, Stop, StopCall, StopDetails, StopLine, StopRef, StopWithLines, StopsInRect,
    TripDetails, TripShape, TripSummary, gtfs_tristate,
};
use rusqlite::{OptionalExtension, Row, named_params, params, types::Value};

use super::{SqliteStore, StorageError};
use crate::gtfs::service_day;

const EARTH_RADIUS_METRES: f64 = 6_371_000.0;
/// Departures are looked up this far ahead of the requested start.
const DEPARTURE_HORIZON: SignedDuration = SignedDuration::from_hours(24);

const STOP_COLUMNS: &str = "s.source_id, s.name, s.code, s.latitude, s.longitude,
    s.location_type, parent.source_id, s.platform_code, s.wheelchair_boarding, s.bearing,
    s.town";
const STOP_JOIN: &str = "LEFT JOIN stops AS parent ON parent.id = s.parent_id";
const ROUTE_COLUMNS: &str = "r.source_id, a.source_id, r.short_name, r.long_name,
    r.route_type, r.color, r.text_color";
const ROUTE_JOIN: &str = "LEFT JOIN agencies AS a ON a.id = r.agency_id";

/// A scheduled trip run: the trip, its route and its final stop.
pub type ScheduledRun = (TripSummary, RouteSummary, Option<StopRef>);

/// A trip on a service date, with when and between where it runs.
#[derive(Clone, Debug, PartialEq)]
pub struct DayTrip {
    pub service_date: Date,
    pub trip: TripSummary,
    pub route: RouteSummary,
    pub origin: Option<StopRef>,
    pub destination: Option<StopRef>,
    pub departure: Option<Timestamp>,
    pub arrival: Option<Timestamp>,
    pub departure_seconds: Option<u32>,
    pub arrival_seconds: Option<u32>,
}

/// A referenced entity that does not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotFound(pub &'static str);

pub type Lookup<T> = Result<Result<T, NotFound>, StorageError>;

#[derive(Clone, Debug)]
pub enum DepartureWindow {
    /// Departures in the 24 hours from an instant.
    From(Timestamp),
    /// Departures in `[from, until)`.
    Between(Timestamp, Timestamp),
    /// Every departure of trips belonging to an operating day.
    OperatingDay(Date),
}

/// The look-ahead for lines listed with stops.
#[derive(Clone, Copy, Debug)]
pub struct LinesWindow {
    pub from: Timestamp,
    pub until: Timestamp,
}

/// A position in a departure list: after this (instant, trip, stop sequence).
pub type DepartureCursor = (Timestamp, String, u32);

#[derive(Clone, Debug)]
pub struct DepartureFilter {
    pub window: DepartureWindow,
    pub after: Option<DepartureCursor>,
    pub limit: usize,
    pub routes: Option<Vec<String>>,
    pub direction: Option<u8>,
    pub to: Option<String>,
    pub include_terminating: bool,
}

#[derive(Clone, Debug)]
pub struct RouteTripsFilter {
    /// Operating day; see [`service_day::OPERATING_DAY_START`].
    pub date: Date,
    pub direction: Option<u8>,
    /// Continue after this (first departure instant, trip ID).
    pub after: Option<(Timestamp, String)>,
    pub limit: usize,
}

impl SqliteStore {
    pub fn schedule_metadata(&self) -> Result<ScheduleMetadata, StorageError> {
        let date = |key| -> Result<Option<Date>, StorageError> {
            Ok(self
                .metadata(key)?
                .and_then(|value| value.parse().ok())
                .and_then(service_day::from_compact))
        };
        let feed = self
            .connection
            .query_row(
                "SELECT publisher_name, publisher_url, feed_lang, default_lang, start_date,
                        end_date, source_version, contact_email, contact_url
                 FROM feed_info",
                [],
                |row| {
                    Ok(FeedInfo {
                        publisher_name: row.get(0)?,
                        publisher_url: row.get(1)?,
                        feed_lang: row.get(2)?,
                        default_lang: row.get(3)?,
                        start_date: row
                            .get::<_, Option<u32>>(4)?
                            .and_then(service_day::from_compact),
                        end_date: row
                            .get::<_, Option<u32>>(5)?
                            .and_then(service_day::from_compact),
                        source_version: row.get(6)?,
                        contact_email: row.get(7)?,
                        contact_url: row.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(ScheduleMetadata {
            schedule_version: self.metadata("schedule_version")?,
            imported_at: self
                .metadata("imported_at_unix")?
                .and_then(|value| value.parse().ok())
                .and_then(|seconds| Timestamp::from_second(seconds).ok()),
            timezone: self.metadata("timezone")?.unwrap_or_default(),
            first_service_date: date("first_service_date")?,
            last_service_date: date("last_service_date")?,
            feed,
        })
    }

    pub fn agencies(&self) -> Result<Vec<Agency>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT source_id, name, url, timezone, phone FROM agencies ORDER BY name",
        )?;
        let rows = statement.query_map([], map_agency)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn stop(&self, source_id: &str) -> Result<Option<Stop>, StorageError> {
        Ok(self
            .connection
            .prepare_cached(&format!(
                "SELECT {STOP_COLUMNS} FROM stops AS s {STOP_JOIN} WHERE s.source_id = ?1"
            ))?
            .query_row([source_id], map_stop)
            .optional()?)
    }

    pub fn stop_details(
        &self,
        source_id: &str,
        window: LinesWindow,
    ) -> Result<Option<StopDetails>, StorageError> {
        let Some((id, parent_id)) = self
            .connection
            .prepare_cached("SELECT id, parent_id FROM stops WHERE source_id = ?1")?
            .query_row([source_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
            })
            .optional()?
        else {
            return Ok(None);
        };
        let stop = self.stop_by_id(id)?;
        let parent = parent_id.map(|id| self.stop_by_id(id)).transpose()?;
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT {STOP_COLUMNS} FROM stops AS s {STOP_JOIN}
             WHERE s.parent_id = ?1
             ORDER BY s.platform_code IS NULL, length(s.platform_code), s.platform_code, s.source_id"
        ))?;
        let children = statement
            .query_map([id], map_stop)?
            .collect::<Result<Vec<_>, _>>()?;
        let lines = self
            .lines_departing(&[id], window)?
            .remove(&id)
            .unwrap_or_default();
        Ok(Some(StopDetails {
            stop,
            parent,
            children,
            lines,
            alerts: Vec::new(),
        }))
    }

    pub fn search_places(
        &self,
        query: &str,
        limit: usize,
        window: LinesWindow,
    ) -> Result<Vec<StopWithLines>, StorageError> {
        let Some(query) = fts_prefix_query(query) else {
            return Ok(Vec::new());
        };
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT s.id, {STOP_COLUMNS}
             FROM place_search JOIN stops AS s ON s.id = place_search.rowid {STOP_JOIN}
             WHERE place_search MATCH ?1
             ORDER BY s.departure_count = 0, bm25(place_search), s.departure_count DESC,
                      length(s.name), s.source_id
             LIMIT ?2"
        ))?;
        let stops = statement
            .query_map(params![query, limit as i64], map_stop_with_id)?
            .collect::<Result<Vec<_>, _>>()?;
        self.with_lines(stops, Some(window))
    }

    /// Stops (not stations) with departing lines within `radius_metres`, nearest first.
    pub fn nearby_stops(
        &self,
        latitude: f64,
        longitude: f64,
        radius_metres: f64,
        limit: usize,
        window: LinesWindow,
    ) -> Result<Vec<NearbyStop>, StorageError> {
        let latitude_delta = (radius_metres / EARTH_RADIUS_METRES).to_degrees();
        let longitude_delta = latitude_delta / latitude.to_radians().cos().abs().max(f64::EPSILON);
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT s.id, {STOP_COLUMNS}
             FROM stop_spatial AS sp JOIN stops AS s ON s.id = sp.stop_id {STOP_JOIN}
             WHERE sp.min_latitude <= ?2 AND sp.max_latitude >= ?1
               AND sp.min_longitude <= ?4 AND sp.max_longitude >= ?3
               AND s.location_type = 0"
        ))?;
        let rows = statement.query_map(
            params![
                latitude - latitude_delta,
                latitude + latitude_delta,
                longitude - longitude_delta,
                longitude + longitude_delta,
            ],
            map_stop_with_id,
        )?;
        let mut candidates = Vec::new();
        for row in rows {
            let (id, stop) = row?;
            let (Some(stop_latitude), Some(stop_longitude)) = (stop.latitude, stop.longitude)
            else {
                continue;
            };
            let distance = haversine_metres(latitude, longitude, stop_latitude, stop_longitude);
            if distance <= radius_metres {
                candidates.push((distance, id, stop));
            }
        }
        candidates.sort_by(|left, right| left.0.total_cmp(&right.0));
        // Stops where nothing departs in the window are noise here, so look up
        // lines in batches until enough stops have some.
        let mut nearby = Vec::with_capacity(limit);
        for batch in candidates.chunks(limit.max(8)) {
            let ids: Vec<i64> = batch.iter().map(|(_, id, _)| *id).collect();
            let mut lines = self.lines_departing(&ids, window)?;
            for (distance_metres, id, stop) in batch {
                if let Some(lines) = lines.remove(id).filter(|lines| !lines.is_empty()) {
                    nearby.push(NearbyStop {
                        stop: StopWithLines {
                            stop: stop.clone(),
                            lines: Some(lines),
                        },
                        distance_metres: *distance_metres,
                    });
                }
            }
            if nearby.len() >= limit {
                break;
            }
        }
        nearby.truncate(limit);
        Ok(nearby)
    }

    pub fn stops_in_rect(
        &self,
        (min_latitude, min_longitude): (f64, f64),
        (max_latitude, max_longitude): (f64, f64),
        limit: usize,
        lines: Option<LinesWindow>,
    ) -> Result<StopsInRect, StorageError> {
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT s.id, {STOP_COLUMNS}
             FROM stop_spatial AS sp JOIN stops AS s ON s.id = sp.stop_id {STOP_JOIN}
             WHERE sp.min_latitude <= ?3 AND sp.max_latitude >= ?1
               AND sp.min_longitude <= ?4 AND sp.max_longitude >= ?2
             LIMIT ?5"
        ))?;
        let rows = statement.query_map(
            params![
                min_latitude,
                min_longitude,
                max_latitude,
                max_longitude,
                limit as i64 + 1
            ],
            map_stop_with_id,
        )?;
        let mut stops = rows.collect::<Result<Vec<_>, _>>()?;
        let truncated = stops.len() > limit;
        stops.truncate(limit);
        Ok(StopsInRect {
            stops: self.with_lines(stops, lines)?,
            truncated,
        })
    }

    pub fn departures(
        &self,
        stop_source_id: &str,
        filter: &DepartureFilter,
    ) -> Lookup<DeparturesPage> {
        let Some(stop_id) = self.stop_id(stop_source_id)? else {
            return Ok(Err(NotFound("stop")));
        };
        let stops = self.stop_set(stop_id)?;
        let to_stops = match &filter.to {
            None => None,
            Some(source_id) => match self.stop_id(source_id)? {
                Some(id) => Some(self.stop_set(id)?),
                None => return Ok(Err(NotFound("destination stop"))),
            },
        };
        let routes = match &filter.routes {
            None => None,
            Some(source_ids) => {
                let mut ids = Vec::with_capacity(source_ids.len());
                for source_id in source_ids {
                    match self.route_id(source_id)? {
                        Some(id) => ids.push(id),
                        None => return Ok(Err(NotFound("route"))),
                    }
                }
                Some(ids)
            }
        };

        let sql = format!(
            "SELECT st.trip_id, st.stop_sequence, st.arrival_seconds, st.departure_seconds,
                    st.stop_headsign, st.pickup_type, st.drop_off_type,
                    t.source_id, t.realtime_id, t.headsign, t.short_name, t.long_name,
                    t.direction_id, t.wheelchair_accessible, t.bikes_allowed, t.route_id,
                    t.first_sequence, t.last_sequence,
                    s.source_id, s.name, s.platform_code, s.town
             FROM stop_times AS st
             JOIN trips AS t ON t.id = st.trip_id
             JOIN service_dates AS sd ON sd.date = :date AND sd.service_id = t.service_id
             JOIN stops AS s ON s.id = st.stop_id
             WHERE st.stop_id IN rarray(:stops)
               AND st.departure_seconds >= :low AND st.departure_seconds < :high
               AND t.first_departure >= :first_min AND t.first_departure < :first_max
               AND (st.departure_seconds, t.source_id, st.stop_sequence)
                   > (:low, :after_trip, :after_sequence)
               AND (:terminating OR st.stop_sequence < t.last_sequence)
               AND (COALESCE(st.pickup_type, 0) != 1
                    OR (:terminating AND st.stop_sequence = t.last_sequence))
               AND (:direction IS NULL OR t.direction_id = :direction)
               {routes}
               {to}
             ORDER BY st.departure_seconds, t.source_id, st.stop_sequence
             LIMIT :limit",
            routes = if routes.is_some() {
                "AND t.route_id IN rarray(:routes)"
            } else {
                ""
            },
            to = if to_stops.is_some() {
                "AND EXISTS (
                    SELECT 1 FROM stop_times AS later
                    WHERE later.trip_id = st.trip_id
                      AND later.stop_sequence > st.stop_sequence
                      AND later.stop_id IN rarray(:to)
                      AND COALESCE(later.drop_off_type, 0) != 1)"
            } else {
                ""
            },
        );
        let mut statement = self.connection.prepare_cached(&sql)?;
        let stops_value = id_array(&stops);
        let routes_value = routes.as_deref().map(id_array);
        let to_value = to_stops.as_deref().map(id_array);

        let timezone = self.timezone()?;
        let mut rows = Vec::new();
        for branch in departure_branches(&filter.window, filter.after.as_ref(), &timezone) {
            let (after_trip, after_sequence) = match (&filter.after, branch.tie) {
                (Some((_, trip, sequence)), true) => (trip.as_str(), i64::from(*sequence)),
                _ => ("", -1),
            };
            let compact_date = service_day::compact(branch.date);
            let (first_min, first_max) = (branch.first.start, branch.first.end);
            let limit = filter.limit as i64 + 1;
            let mut parameters: Vec<(&str, &dyn rusqlite::ToSql)> = vec![
                (":date", &compact_date),
                (":stops", &stops_value),
                (":low", &branch.low),
                (":high", &branch.high),
                (":first_min", &first_min),
                (":first_max", &first_max),
                (":after_trip", &after_trip),
                (":after_sequence", &after_sequence),
                (":terminating", &filter.include_terminating),
                (":direction", &filter.direction),
                (":limit", &limit),
            ];
            if let Some(value) = &routes_value {
                parameters.push((":routes", value));
            }
            if let Some(value) = &to_value {
                parameters.push((":to", value));
            }
            let mut query = statement.query(parameters.as_slice())?;
            while let Some(row) = query.next()? {
                rows.push(DepartureRow::read(row, branch.date, branch.day_start)?);
            }
        }
        rows.sort_by(|left, right| {
            left.departure_at
                .cmp(&right.departure_at)
                .then_with(|| left.trip.id.cmp(&right.trip.id))
                .then_with(|| left.stop_sequence.cmp(&right.stop_sequence))
        });
        let next_cursor = (rows.len() > filter.limit).then(|| {
            let last = &rows[filter.limit - 1];
            encode_departure_cursor(last.departure_at, last.trip.id.as_str(), last.stop_sequence)
        });
        rows.truncate(filter.limit);

        let mut routes = RouteCache::default();
        let departures = rows
            .into_iter()
            .map(|row| {
                let to = match &to_stops {
                    Some(to_stops) => self.destination_call(&row, to_stops, &timezone)?,
                    None => None,
                };
                Ok(Departure {
                    service_date: row.service_date,
                    stop: row.stop,
                    stop_sequence: row.stop_sequence,
                    arrival: row.arrival_seconds.map(|seconds| {
                        service_day::timestamp(row.service_date, seconds, &timezone)
                    }),
                    departure: Some(row.departure_at),
                    headsign: row.stop_headsign.or_else(|| row.trip.headsign.clone()),
                    destination: self.stop_ref_at(row.trip_id, row.last_sequence)?,
                    pickup: row.pickup,
                    drop_off: row.drop_off,
                    first_stop: row.stop_sequence == row.first_sequence,
                    last_stop: row.stop_sequence == row.last_sequence,
                    to,
                    trip: row.trip,
                    route: routes.get(self, row.route_id)?,
                    realtime: None,
                })
            })
            .collect::<Result<Vec<_>, StorageError>>()?;
        Ok(Ok(DeparturesPage {
            departures,
            next_cursor,
            alerts: Vec::new(),
        }))
    }

    fn destination_call(
        &self,
        row: &DepartureRow,
        to_stops: &[i64],
        timezone: &TimeZone,
    ) -> Result<Option<DestinationCall>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT st.stop_sequence, st.arrival_seconds, st.departure_seconds,
                    s.source_id, s.name, s.platform_code, s.town
             FROM stop_times AS st JOIN stops AS s ON s.id = st.stop_id
             WHERE st.trip_id = ?1 AND st.stop_sequence > ?2
               AND st.stop_id IN rarray(?3)
               AND COALESCE(st.drop_off_type, 0) != 1
             ORDER BY st.stop_sequence LIMIT 1",
        )?;
        Ok(statement
            .query_row(
                params![row.trip_id, row.stop_sequence, id_array(to_stops)],
                |call| {
                    let arrival: Option<u32> = call.get(1)?;
                    let departure: Option<u32> = call.get(2)?;
                    Ok(DestinationCall {
                        stop_sequence: call.get(0)?,
                        arrival: arrival.or(departure).map(|seconds| {
                            service_day::timestamp(row.service_date, seconds, timezone)
                        }),
                        stop: map_stop_ref(call, 3)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn search_routes(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<RouteSummary>, StorageError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT {ROUTE_COLUMNS} FROM routes AS r {ROUTE_JOIN}
             WHERE r.source_id = ?1
                OR instr(lower(COALESCE(r.short_name, '')), lower(?1)) > 0
                OR instr(lower(COALESCE(r.long_name, '')), lower(?1)) > 0
             ORDER BY lower(r.short_name) = lower(?1) DESC,
                      length(r.short_name), r.short_name, r.long_name, r.source_id
             LIMIT ?2"
        ))?;
        let rows = statement.query_map(params![query, limit as i64], map_route_summary)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn route_details(&self, source_id: &str) -> Result<Option<RouteDetails>, StorageError> {
        let Some((id, route, agency)) = self
            .connection
            .prepare_cached(&format!(
                "SELECT r.id, {ROUTE_COLUMNS}, r.description, r.url,
                        a.source_id, a.name, a.url, a.timezone, a.phone
                 FROM routes AS r {ROUTE_JOIN} WHERE r.source_id = ?1"
            ))?
            .query_row([source_id], |row| {
                let route = Route {
                    summary: map_route_summary_at(row, 1)?,
                    description: row.get(8)?,
                    url: row.get(9)?,
                };
                let agency = match row.get::<_, Option<String>>(10)? {
                    Some(_) => Some(map_agency_at(row, 10)?),
                    None => None,
                };
                Ok((row.get::<_, i64>(0)?, route, agency))
            })
            .optional()?
        else {
            return Ok(None);
        };

        let mut statement = self.connection.prepare_cached(
            "SELECT id, direction_id, headsign, trip_count FROM patterns
             WHERE route_id = ?1 ORDER BY trip_count DESC, id",
        )?;
        let patterns = statement
            .query_map([id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<u8>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, u32>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut stop_statement = self.connection.prepare_cached(
            "SELECT s.source_id, s.name, s.platform_code, s.town
             FROM pattern_stops AS ps JOIN stops AS s ON s.id = ps.stop_id
             WHERE ps.pattern_id = ?1 ORDER BY ps.position",
        )?;
        let patterns = patterns
            .into_iter()
            .map(|(id, direction_id, headsign, trip_count)| {
                let stops = stop_statement
                    .query_map([id], |row| map_stop_ref(row, 0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Pattern {
                    id: id.to_string().into(),
                    direction_id,
                    headsign,
                    trip_count,
                    stops,
                })
            })
            .collect::<Result<Vec<_>, StorageError>>()?;
        Ok(Some(RouteDetails {
            route,
            agency,
            patterns,
        }))
    }

    pub fn route_trips(
        &self,
        source_id: &str,
        filter: &RouteTripsFilter,
    ) -> Result<Option<RouteTripsPage>, StorageError> {
        let Some(route_id) = self.route_id(source_id)? else {
            return Ok(None);
        };
        let timezone = self.timezone()?;
        let mut statement = self.connection.prepare_cached(
            "SELECT t.id, t.source_id, t.realtime_id, t.headsign, t.short_name, t.long_name,
                    t.direction_id, t.wheelchair_accessible, t.bikes_allowed, t.pattern_id,
                    t.first_sequence, t.last_sequence, t.first_departure, t.last_arrival
             FROM trips AS t
             JOIN service_dates AS sd ON sd.date = :date AND sd.service_id = t.service_id
             WHERE t.route_id = :route
               AND (:direction IS NULL OR t.direction_id = :direction)
               AND t.first_departure >= :first_min AND t.first_departure < :first_max
               AND (t.first_departure, t.source_id) > (:after_seconds, :after_trip)
             ORDER BY t.first_departure, t.source_id
             LIMIT :limit",
        )?;
        let mut rows = Vec::new();
        for (date, first) in service_day::operating_day(filter.date) {
            let day_start = service_day::day_start(date, &timezone);
            let (after_seconds, after_trip) = match &filter.after {
                Some((at, trip)) => (at.duration_since(day_start).as_secs(), trip.as_str()),
                None => (-1, ""),
            };
            let mut query = statement.query(named_params! {
                ":date": service_day::compact(date),
                ":route": route_id,
                ":direction": filter.direction,
                ":first_min": first.start,
                ":first_max": first.end,
                ":after_seconds": after_seconds,
                ":after_trip": after_trip,
                ":limit": filter.limit as i64 + 1,
            })?;
            while let Some(row) = query.next()? {
                let first_departure: Option<u32> = row.get(12)?;
                let at = |seconds: Option<u32>| {
                    seconds.map(|seconds| service_day::timestamp(date, seconds, &timezone))
                };
                rows.push((
                    row.get::<_, i64>(0)?,
                    map_trip_summary(row, 1)?,
                    row.get::<_, Option<i64>>(9)?,
                    row.get::<_, Option<u32>>(10)?,
                    row.get::<_, Option<u32>>(11)?,
                    at(first_departure),
                    at(row.get(13)?),
                    date,
                ));
            }
        }
        rows.sort_by(|left, right| {
            left.5
                .cmp(&right.5)
                .then_with(|| left.1.id.cmp(&right.1.id))
        });
        let next_cursor = (rows.len() > filter.limit).then(|| {
            let last = &rows[filter.limit - 1];
            let at = last.5.map_or(0, |at| at.as_second());
            format!("{at}_{}", last.1.id)
        });
        let trips = rows
            .into_iter()
            .take(filter.limit)
            .map(
                |(
                    id,
                    trip,
                    pattern,
                    first_sequence,
                    last_sequence,
                    first_departure,
                    last_arrival,
                    service_date,
                )| {
                    Ok(ScheduledTrip {
                        service_date,
                        trip,
                        pattern_id: pattern.map(|id| id.to_string().into()),
                        origin: first_sequence
                            .map(|sequence| self.stop_ref_at(id, sequence))
                            .transpose()?
                            .flatten(),
                        destination: last_sequence
                            .map(|sequence| self.stop_ref_at(id, sequence))
                            .transpose()?
                            .flatten(),
                        first_departure,
                        last_arrival,
                        realtime: None,
                    })
                },
            )
            .collect::<Result<Vec<_>, StorageError>>()?;
        Ok(Some(RouteTripsPage { trips, next_cursor }))
    }

    pub fn trip_details(
        &self,
        source_id: &str,
        date: Option<Date>,
    ) -> Result<Option<TripDetails>, StorageError> {
        let Some((id, trip, route_id, pattern_id, shape_id, block_id, service_id)) = self
            .connection
            .prepare_cached(
                "SELECT t.id, t.source_id, t.realtime_id, t.headsign, t.short_name, t.long_name,
                        t.direction_id, t.wheelchair_accessible, t.bikes_allowed,
                        t.route_id, t.pattern_id, sh.source_id, t.block_id, t.service_id
                 FROM trips AS t LEFT JOIN shapes AS sh ON sh.id = t.shape_id
                 WHERE t.source_id = ?1",
            )?
            .query_row([source_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    map_trip_summary(row, 1)?,
                    row.get::<_, i64>(9)?,
                    row.get::<_, Option<i64>>(10)?,
                    row.get::<_, Option<String>>(11)?,
                    row.get::<_, Option<String>>(12)?,
                    row.get::<_, i64>(13)?,
                ))
            })
            .optional()?
        else {
            return Ok(None);
        };
        let timezone = self.timezone()?;
        let service_dates = self
            .connection
            .prepare_cached("SELECT date FROM service_dates WHERE service_id = ?1 ORDER BY date")?
            .query_map([service_id], |row| row.get::<_, u32>(0))?
            .filter_map(|date| date.map(service_day::from_compact).transpose())
            .collect::<Result<Vec<_>, _>>()?;

        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT {STOP_COLUMNS}, st.stop_sequence, st.arrival_seconds, st.departure_seconds,
                    st.stop_headsign, st.pickup_type, st.drop_off_type, st.timepoint,
                    st.shape_dist_traveled
             FROM stop_times AS st JOIN stops AS s ON s.id = st.stop_id {STOP_JOIN}
             WHERE st.trip_id = ?1 ORDER BY st.stop_sequence"
        ))?;
        let at = |seconds: Option<u32>| {
            date.zip(seconds)
                .map(|(date, seconds)| service_day::timestamp(date, seconds, &timezone))
        };
        let calls = statement
            .query_map([id], |row| {
                let arrival_seconds: Option<u32> = row.get(12)?;
                let departure_seconds: Option<u32> = row.get(13)?;
                Ok(StopCall {
                    stop: map_stop(row)?,
                    stop_sequence: row.get(11)?,
                    arrival: at(arrival_seconds),
                    departure: at(departure_seconds),
                    arrival_seconds,
                    departure_seconds,
                    headsign: row.get(14)?,
                    pickup: BoardingRule::from_gtfs(row.get(15)?),
                    drop_off: BoardingRule::from_gtfs(row.get(16)?),
                    timepoint: row.get::<_, Option<u8>>(17)? != Some(0),
                    shape_distance: row.get(18)?,
                    realtime: None,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(TripDetails {
            trip,
            route: RouteCache::default().get(self, route_id)?,
            pattern_id: pattern_id.map(|id| id.to_string().into()),
            shape_id: shape_id.map(Into::into),
            block_id,
            service_date: date,
            service_dates,
            calls,
        }))
    }

    pub fn trip_shape(&self, source_id: &str) -> Lookup<TripShape> {
        let Some(shape) = self
            .connection
            .prepare_cached(
                "SELECT t.shape_id, sh.source_id FROM trips AS t
                 LEFT JOIN shapes AS sh ON sh.id = t.shape_id WHERE t.source_id = ?1",
            )?
            .query_row([source_id], |row| {
                Ok(row
                    .get::<_, Option<i64>>(0)?
                    .zip(row.get::<_, Option<String>>(1)?))
            })
            .optional()?
        else {
            return Ok(Err(NotFound("trip")));
        };
        let Some((shape_id, shape_source_id)) = shape else {
            return Ok(Err(NotFound("trip shape")));
        };
        let mut statement = self.connection.prepare_cached(
            "SELECT longitude, latitude, distance_traveled FROM shape_points
             WHERE shape_id = ?1 ORDER BY sequence",
        )?;
        let mut coordinates = Vec::new();
        let mut distances = Vec::new();
        let mut query = statement.query([shape_id])?;
        while let Some(row) = query.next()? {
            coordinates.push([row.get(0)?, row.get(1)?]);
            distances.push(row.get::<_, Option<f64>>(2)?);
        }
        let distances = distances.into_iter().collect::<Option<Vec<_>>>();
        Ok(Ok(TripShape {
            shape_id: shape_source_id.into(),
            coordinates,
            distances,
        }))
    }

    /// Scheduled trips for realtime trip runs, keyed by (realtime ID, service
    /// date): the trip, its route and its final stop. Runs not in the
    /// schedule are absent.
    pub fn trips_by_realtime_id(
        &self,
        runs: &[(String, Date)],
    ) -> Result<HashMap<(String, Date), ScheduledRun>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT t.id, t.source_id, t.realtime_id, t.headsign, t.short_name, t.long_name,
                    t.direction_id, t.wheelchair_accessible, t.bikes_allowed,
                    t.route_id, t.last_sequence
             FROM trips AS t
             JOIN service_dates AS sd ON sd.date = ?2 AND sd.service_id = t.service_id
             WHERE t.realtime_id = ?1
             LIMIT 1",
        )?;
        let mut routes = RouteCache::default();
        let mut found = HashMap::with_capacity(runs.len());
        for (realtime_id, date) in runs {
            let Some((id, trip, route_id, last_sequence)) = statement
                .query_row(params![realtime_id, service_day::compact(*date)], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        map_trip_summary(row, 1)?,
                        row.get::<_, i64>(9)?,
                        row.get::<_, Option<u32>>(10)?,
                    ))
                })
                .optional()?
            else {
                continue;
            };
            let destination = last_sequence
                .map(|sequence| self.stop_ref_at(id, sequence))
                .transpose()?
                .flatten();
            found.insert(
                (realtime_id.clone(), *date),
                (trip, routes.get(self, route_id)?, destination),
            );
        }
        Ok(found)
    }

    /// The trips in the same block as `trip` (its vehicle's planned work)
    /// that run on `date`, by first departure; just `trip` itself when its
    /// operator publishes no blocks.
    pub fn block_trips(&self, trip: &str, date: Date) -> Result<Vec<String>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT other.source_id
             FROM trips AS t
             JOIN trips AS other ON other.block_id = t.block_id
             JOIN service_dates AS sd ON sd.date = ?2 AND sd.service_id = other.service_id
             WHERE t.source_id = ?1 AND t.block_id IS NOT NULL
             ORDER BY other.first_departure, other.source_id",
        )?;
        let trips = statement
            .query_map(params![trip, service_day::compact(date)], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(trips)
    }

    /// Trips by ID on their service dates, with times and end stops. Unknown
    /// trips are left out.
    pub fn day_trips(&self, trips: &[(String, Date)]) -> Result<Vec<DayTrip>, StorageError> {
        let timezone = self.timezone()?;
        let mut statement = self.connection.prepare_cached(
            "SELECT t.id, t.source_id, t.realtime_id, t.headsign, t.short_name, t.long_name,
                    t.direction_id, t.wheelchair_accessible, t.bikes_allowed,
                    t.route_id, t.first_sequence, t.last_sequence,
                    t.first_departure, t.last_arrival
             FROM trips AS t WHERE t.source_id = ?1",
        )?;
        let mut routes = RouteCache::default();
        let mut found = Vec::with_capacity(trips.len());
        for (source_id, date) in trips {
            let Some((id, trip, route_id, first, last, departure, arrival)) = statement
                .query_row([source_id], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        map_trip_summary(row, 1)?,
                        row.get::<_, i64>(9)?,
                        row.get::<_, Option<u32>>(10)?,
                        row.get::<_, Option<u32>>(11)?,
                        row.get::<_, Option<u32>>(12)?,
                        row.get::<_, Option<u32>>(13)?,
                    ))
                })
                .optional()?
            else {
                continue;
            };
            let at = |seconds: Option<u32>| {
                seconds.map(|seconds| service_day::timestamp(*date, seconds, &timezone))
            };
            found.push(DayTrip {
                service_date: *date,
                trip,
                route: routes.get(self, route_id)?,
                origin: first
                    .map(|first| self.stop_ref_at(id, first))
                    .transpose()?
                    .flatten(),
                destination: last
                    .map(|last| self.stop_ref_at(id, last))
                    .transpose()?
                    .flatten(),
                departure: at(departure),
                arrival: at(arrival),
                departure_seconds: departure,
                arrival_seconds: arrival,
            });
        }
        Ok(found)
    }

    /// Operator stop codes `(data owner, user stop code)` of a stop, or of a
    /// station and its platforms. Empty for an unknown stop.
    pub fn stop_codes(&self, source_id: &str) -> Result<Vec<(String, String)>, StorageError> {
        let Some(id) = self.stop_id(source_id)? else {
            return Ok(Vec::new());
        };
        let mut statement = self.connection.prepare_cached(
            "SELECT DISTINCT data_owner, user_stop_code FROM stop_codes
             WHERE stop_id IN rarray(?1) ORDER BY 1, 2",
        )?;
        let rows = statement.query_map([id_array(&self.stop_set(id)?)], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The stops carrying each operator stop code.
    pub fn stops_for_codes(
        &self,
        codes: &[(String, String)],
    ) -> Result<HashMap<(String, String), Vec<String>>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT s.source_id FROM stop_codes AS sc JOIN stops AS s ON s.id = sc.stop_id
             WHERE sc.data_owner = ?1 AND sc.user_stop_code = ?2 ORDER BY s.source_id",
        )?;
        let mut found = HashMap::new();
        for code in codes {
            let stops = statement
                .query_map(params![code.0, code.1], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            if !stops.is_empty() {
                found.insert(code.clone(), stops);
            }
        }
        Ok(found)
    }

    /// For trains that change number on the way: `(train number, first stop
    /// sequence, last stop sequence)` per part. Empty for other trips.
    pub fn train_numbers(
        &self,
        trip_source_id: &str,
    ) -> Result<Vec<(u32, u32, u32)>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT n.train_number, n.first_sequence, n.last_sequence
             FROM train_numbers AS n JOIN trips AS t ON t.id = n.trip_id
             WHERE t.source_id = ?1 ORDER BY n.first_sequence",
        )?;
        let rows = statement.query_map([trip_source_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// A trip's calls with the stop codes one operator uses for them, in
    /// order: `(stop sequence, codes)`.
    pub fn trip_call_codes(
        &self,
        trip_source_id: &str,
        data_owner: &str,
    ) -> Result<Vec<(u32, Vec<String>)>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT st.stop_sequence, sc.user_stop_code
             FROM trips AS t
             JOIN stop_times AS st ON st.trip_id = t.id
             LEFT JOIN stop_codes AS sc ON sc.stop_id = st.stop_id AND sc.data_owner = ?2
             WHERE t.source_id = ?1
             ORDER BY st.stop_sequence",
        )?;
        let mut calls: Vec<(u32, Vec<String>)> = Vec::new();
        let mut rows = statement.query(params![trip_source_id, data_owner])?;
        while let Some(row) = rows.next()? {
            let sequence: u32 = row.get(0)?;
            let code: Option<String> = row.get(1)?;
            match calls.last_mut() {
                Some((last, codes)) if *last == sequence => codes.extend(code),
                _ => calls.push((sequence, code.into_iter().collect())),
            }
        }
        Ok(calls)
    }

    fn stop_id(&self, source_id: &str) -> Result<Option<i64>, StorageError> {
        Ok(self
            .connection
            .prepare_cached("SELECT id FROM stops WHERE source_id = ?1")?
            .query_row([source_id], |row| row.get(0))
            .optional()?)
    }

    fn route_id(&self, source_id: &str) -> Result<Option<i64>, StorageError> {
        Ok(self
            .connection
            .prepare_cached("SELECT id FROM routes WHERE source_id = ?1")?
            .query_row([source_id], |row| row.get(0))
            .optional()?)
    }

    fn stop_by_id(&self, id: i64) -> Result<Stop, StorageError> {
        Ok(self
            .connection
            .prepare_cached(&format!(
                "SELECT {STOP_COLUMNS} FROM stops AS s {STOP_JOIN} WHERE s.id = ?1"
            ))?
            .query_row([id], map_stop)?)
    }

    /// A stop plus its child platforms, for a station.
    fn stop_set(&self, id: i64) -> Result<Vec<i64>, StorageError> {
        let mut ids = vec![id];
        let mut statement = self
            .connection
            .prepare_cached("SELECT id FROM stops WHERE parent_id = ?1")?;
        for child in statement.query_map([id], |row| row.get(0))? {
            ids.push(child?);
        }
        Ok(ids)
    }

    fn stop_ref_at(
        &self,
        trip_id: i64,
        stop_sequence: u32,
    ) -> Result<Option<StopRef>, StorageError> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT s.source_id, s.name, s.platform_code, s.town
                 FROM stop_times AS st JOIN stops AS s ON s.id = st.stop_id
                 WHERE st.trip_id = ?1 AND st.stop_sequence = ?2",
            )?
            .query_row(params![trip_id, stop_sequence], |row| map_stop_ref(row, 0))
            .optional()?)
    }

    /// Lines departing within `window` from each target stop, or from any
    /// platform of a target station.
    fn lines_departing(
        &self,
        targets: &[i64],
        window: LinesWindow,
    ) -> Result<HashMap<i64, Vec<StopLine>>, StorageError> {
        type LineKey = (i64, Option<u8>, Option<String>);
        struct LineAccumulator {
            stop_ids: BTreeSet<String>,
            departures: u32,
            next_departure: Timestamp,
        }

        let mut members: HashMap<i64, Vec<(i64, String)>> = HashMap::new();
        let mut statement = self.connection.prepare_cached(
            "SELECT id, source_id, id FROM stops WHERE id IN rarray(?1)
             UNION ALL
             SELECT id, source_id, parent_id FROM stops WHERE parent_id IN rarray(?1)",
        )?;
        let mut rows = statement.query([id_array(targets)])?;
        while let Some(row) = rows.next()? {
            members
                .entry(row.get(0)?)
                .or_default()
                .push((row.get(2)?, row.get(1)?));
        }
        drop(rows);
        let member_ids: Vec<i64> = members.keys().copied().collect();

        let mut statement = self.connection.prepare_cached(
            "SELECT st.stop_id, t.route_id, t.direction_id,
                    COALESCE(st.stop_headsign, t.headsign),
                    count(*), min(st.departure_seconds)
             FROM stop_times AS st
             JOIN trips AS t ON t.id = st.trip_id
             JOIN service_dates AS sd ON sd.date = ?1 AND sd.service_id = t.service_id
             WHERE st.stop_id IN rarray(?2)
               AND st.departure_seconds >= ?3 AND st.departure_seconds < ?4
               AND st.stop_sequence < t.last_sequence
               AND COALESCE(st.pickup_type, 0) != 1
             GROUP BY 1, 2, 3, 4",
        )?;
        let timezone = self.timezone()?;
        let members_value = id_array(&member_ids);
        let mut grouped: HashMap<i64, HashMap<LineKey, LineAccumulator>> = HashMap::new();
        let window = DepartureWindow::Between(window.from, window.until);
        for branch in departure_branches(&window, None, &timezone) {
            let mut rows = statement.query(params![
                service_day::compact(branch.date),
                members_value,
                branch.low,
                branch.high
            ])?;
            while let Some(row) = rows.next()? {
                let member: i64 = row.get(0)?;
                let key: LineKey = (row.get(1)?, row.get(2)?, row.get(3)?);
                let departures: u32 = row.get(4)?;
                let next = branch.day_start + SignedDuration::from_secs(row.get::<_, i64>(5)?);
                for (target, member_source_id) in members.get(&member).into_iter().flatten() {
                    let line = grouped
                        .entry(*target)
                        .or_default()
                        .entry(key.clone())
                        .or_insert_with(|| LineAccumulator {
                            stop_ids: BTreeSet::new(),
                            departures: 0,
                            next_departure: next,
                        });
                    line.stop_ids.insert(member_source_id.clone());
                    line.departures += departures;
                    line.next_departure = line.next_departure.min(next);
                }
            }
        }

        let mut routes = RouteCache::default();
        let mut result = HashMap::with_capacity(grouped.len());
        for (target, lines) in grouped {
            let mut lines = lines
                .into_iter()
                .map(|((route_id, direction_id, headsign), line)| {
                    Ok(StopLine {
                        route: routes.get(self, route_id)?,
                        direction_id,
                        headsign,
                        stop_ids: line.stop_ids.into_iter().map(Into::into).collect(),
                        departures: line.departures,
                        next_departure: line.next_departure,
                    })
                })
                .collect::<Result<Vec<_>, StorageError>>()?;
            lines.sort_by(|left, right| {
                mode_rank(left.route.mode)
                    .cmp(&mode_rank(right.route.mode))
                    .then_with(|| {
                        natural_cmp(
                            left.route.short_name.as_deref().unwrap_or(""),
                            right.route.short_name.as_deref().unwrap_or(""),
                        )
                    })
                    .then_with(|| left.route.id.cmp(&right.route.id))
                    .then_with(|| left.direction_id.cmp(&right.direction_id))
                    .then_with(|| right.departures.cmp(&left.departures))
            });
            result.insert(target, lines);
        }
        Ok(result)
    }

    fn with_lines(
        &self,
        stops: Vec<(i64, Stop)>,
        window: Option<LinesWindow>,
    ) -> Result<Vec<StopWithLines>, StorageError> {
        let Some(window) = window else {
            return Ok(stops
                .into_iter()
                .map(|(_, stop)| StopWithLines { stop, lines: None })
                .collect());
        };
        let ids: Vec<i64> = stops.iter().map(|(id, _)| *id).collect();
        let mut lines = self.lines_departing(&ids, window)?;
        Ok(stops
            .into_iter()
            .map(|(id, stop)| StopWithLines {
                stop,
                lines: Some(lines.remove(&id).unwrap_or_default()),
            })
            .collect())
    }
}

struct DepartureRow {
    trip_id: i64,
    stop_sequence: u32,
    arrival_seconds: Option<u32>,
    departure_at: Timestamp,
    stop_headsign: Option<String>,
    pickup: BoardingRule,
    drop_off: BoardingRule,
    trip: TripSummary,
    route_id: i64,
    first_sequence: u32,
    last_sequence: u32,
    stop: StopRef,
    service_date: Date,
}

impl DepartureRow {
    fn read(row: &Row<'_>, service_date: Date, day_start: Timestamp) -> rusqlite::Result<Self> {
        let departure_seconds: u32 = row.get(3)?;
        Ok(Self {
            trip_id: row.get(0)?,
            stop_sequence: row.get(1)?,
            arrival_seconds: row.get(2)?,
            departure_at: day_start + SignedDuration::from_secs(i64::from(departure_seconds)),
            stop_headsign: row.get(4)?,
            pickup: BoardingRule::from_gtfs(row.get(5)?),
            drop_off: BoardingRule::from_gtfs(row.get(6)?),
            trip: map_trip_summary(row, 7)?,
            route_id: row.get(15)?,
            first_sequence: row.get(16)?,
            last_sequence: row.get(17)?,
            stop: map_stop_ref(row, 18)?,
            service_date,
        })
    }
}

#[derive(Default)]
struct RouteCache(HashMap<i64, RouteSummary>);

impl RouteCache {
    fn get(&mut self, store: &SqliteStore, id: i64) -> Result<RouteSummary, StorageError> {
        if let Some(route) = self.0.get(&id) {
            return Ok(route.clone());
        }
        let route = store
            .connection
            .prepare_cached(&format!(
                "SELECT {ROUTE_COLUMNS} FROM routes AS r {ROUTE_JOIN} WHERE r.id = ?1"
            ))?
            .query_row([id], map_route_summary)?;
        self.0.insert(id, route.clone());
        Ok(route)
    }
}

/// Cursor for the departure after (instant, trip, sequence).
pub fn encode_departure_cursor(at: Timestamp, trip: &str, sequence: u32) -> String {
    format!("{}_{sequence}_{trip}", at.as_second())
}

pub fn decode_departure_cursor(cursor: &str) -> Option<(Timestamp, String, u32)> {
    let (seconds, rest) = cursor.split_once('_')?;
    let (sequence, trip) = rest.split_once('_')?;
    Some((
        Timestamp::from_second(seconds.parse().ok()?).ok()?,
        trip.to_owned(),
        sequence.parse().ok()?,
    ))
}

pub fn decode_route_trips_cursor(cursor: &str) -> Option<(Timestamp, String)> {
    let (seconds, trip) = cursor.split_once('_')?;
    Some((
        Timestamp::from_second(seconds.parse().ok()?).ok()?,
        trip.to_owned(),
    ))
}

/// One service date's share of a departure query.
struct DepartureBranch {
    date: Date,
    day_start: Timestamp,
    /// Departure service-day seconds, `low` inclusive unless `tie` applies.
    low: i64,
    high: i64,
    /// Accepted trip first-departure seconds.
    first: std::ops::Range<u32>,
    /// Whether the cursor's (trip, sequence) breaks ties at `low`.
    tie: bool,
}

fn departure_branches(
    window: &DepartureWindow,
    after: Option<&DepartureCursor>,
    timezone: &TimeZone,
) -> Vec<DepartureBranch> {
    let branch = |date: Date, from: Option<Timestamp>, until: Option<Timestamp>, first| {
        let day_start = service_day::day_start(date, timezone);
        let seconds = |at: Timestamp| at.duration_since(day_start).as_secs();
        let low = from.map_or(0, seconds);
        let high = until.map_or(i64::MAX, seconds);
        (high > 0).then_some(DepartureBranch {
            date,
            day_start,
            low: low.max(0),
            high,
            first,
            tie: after.is_some() && low >= 0,
        })
    };
    let cursor = after.map(|(at, _, _)| *at);
    match *window {
        DepartureWindow::From(from) => {
            let from = cursor.unwrap_or(from);
            departure_branches(
                &DepartureWindow::Between(from, from + DEPARTURE_HORIZON),
                after,
                timezone,
            )
        }
        DepartureWindow::Between(from, until) => {
            let from = cursor.unwrap_or(from).max(from);
            let start = service_day::local_date(from, timezone);
            [start.yesterday(), Ok(start), start.tomorrow()]
                .into_iter()
                .flatten()
                .filter_map(|date| branch(date, Some(from), Some(until), 0..u32::MAX))
                .collect()
        }
        DepartureWindow::OperatingDay(day) => service_day::operating_day(day)
            .into_iter()
            .filter_map(|(date, first)| branch(date, cursor, None, first))
            .collect(),
    }
}

fn id_array(ids: &[i64]) -> Rc<Vec<Value>> {
    Rc::new(ids.iter().copied().map(Value::Integer).collect())
}

fn map_stop(row: &Row<'_>) -> rusqlite::Result<Stop> {
    map_stop_at(row, 0)
}

fn map_stop_with_id(row: &Row<'_>) -> rusqlite::Result<(i64, Stop)> {
    Ok((row.get(0)?, map_stop_at(row, 1)?))
}

fn map_stop_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<Stop> {
    let location_type: u8 = row.get(offset + 5)?;
    Ok(Stop {
        id: row.get::<_, String>(offset)?.into(),
        name: row.get(offset + 1)?,
        code: row.get(offset + 2)?,
        latitude: row.get(offset + 3)?,
        longitude: row.get(offset + 4)?,
        location_type: LocationType::from_gtfs(location_type).unwrap_or_default(),
        parent_id: row.get::<_, Option<String>>(offset + 6)?.map(Into::into),
        platform_code: row.get(offset + 7)?,
        wheelchair_boarding: gtfs_tristate(row.get(offset + 8)?),
        bearing: row.get(offset + 9)?,
        town: row.get(offset + 10)?,
    })
}

fn map_stop_ref(row: &Row<'_>, offset: usize) -> rusqlite::Result<StopRef> {
    Ok(StopRef {
        id: row.get::<_, String>(offset)?.into(),
        name: row.get(offset + 1)?,
        platform_code: row.get(offset + 2)?,
        town: row.get(offset + 3)?,
    })
}

fn map_route_summary(row: &Row<'_>) -> rusqlite::Result<RouteSummary> {
    map_route_summary_at(row, 0)
}

fn map_route_summary_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<RouteSummary> {
    let route_type: u16 = row.get(offset + 4)?;
    Ok(RouteSummary {
        id: row.get::<_, String>(offset)?.into(),
        agency_id: row.get::<_, Option<String>>(offset + 1)?.map(Into::into),
        short_name: row.get(offset + 2)?,
        long_name: row.get(offset + 3)?,
        mode: Mode::from_route_type(route_type),
        route_type,
        color: row.get(offset + 5)?,
        text_color: row.get(offset + 6)?,
    })
}

fn map_trip_summary(row: &Row<'_>, offset: usize) -> rusqlite::Result<TripSummary> {
    Ok(TripSummary {
        id: row.get::<_, String>(offset)?.into(),
        realtime_id: row.get(offset + 1)?,
        headsign: row.get(offset + 2)?,
        short_name: row.get(offset + 3)?,
        long_name: row.get(offset + 4)?,
        direction_id: row.get(offset + 5)?,
        wheelchair_accessible: gtfs_tristate(row.get(offset + 6)?),
        bikes_allowed: gtfs_tristate(row.get(offset + 7)?),
    })
}

fn map_agency(row: &Row<'_>) -> rusqlite::Result<Agency> {
    map_agency_at(row, 0)
}

fn map_agency_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<Agency> {
    Ok(Agency {
        id: row.get::<_, String>(offset)?.into(),
        name: row.get(offset + 1)?,
        url: row.get(offset + 2)?,
        timezone: row.get(offset + 3)?,
        phone: row.get(offset + 4)?,
    })
}

fn mode_rank(mode: Mode) -> u8 {
    match mode {
        Mode::Rail => 0,
        Mode::Metro => 1,
        Mode::Tram => 2,
        Mode::Bus | Mode::Trolleybus => 3,
        Mode::Ferry => 4,
        _ => 5,
    }
}

/// Orders "2" before "10" and "N12" after "N2".
fn natural_cmp(left: &str, right: &str) -> Ordering {
    fn split(value: &str) -> (&str, Option<u64>, &str) {
        let start = value
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(value.len());
        let digits_end = value[start..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(value.len(), |end| start + end);
        (
            &value[..start],
            value[start..digits_end].parse().ok(),
            &value[digits_end..],
        )
    }
    let (left_prefix, left_number, left_rest) = split(left);
    let (right_prefix, right_number, right_rest) = split(right);
    left_prefix
        .cmp(right_prefix)
        .then_with(|| left_number.cmp(&right_number))
        .then_with(|| left_rest.cmp(right_rest))
}

fn fts_prefix_query(query: &str) -> Option<String> {
    let terms: Vec<_> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{term}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

fn haversine_metres(from_lat: f64, from_lon: f64, to_lat: f64, to_lon: f64) -> f64 {
    let latitude_delta = (to_lat - from_lat).to_radians();
    let longitude_delta = (to_lon - from_lon).to_radians();
    let a = (latitude_delta / 2.0).sin().powi(2)
        + from_lat.to_radians().cos()
            * to_lat.to_radians().cos()
            * (longitude_delta / 2.0).sin().powi(2);
    2.0 * EARTH_RADIUS_METRES * a.sqrt().asin()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order_compares_embedded_numbers() {
        let mut names = vec!["10", "2", "N12", "N2", "1a", "1"];
        names.sort_by(|left, right| natural_cmp(left, right));
        assert_eq!(names, ["1", "1a", "2", "10", "N2", "N12"]);
    }

    #[test]
    fn search_terms_are_quoted_prefixes() {
        assert_eq!(
            fts_prefix_query("Utrecht, C\"S").as_deref(),
            Some(r#""Utrecht"* "C"* "S"*"#)
        );
        assert_eq!(fts_prefix_query(" -- "), None);
    }

    #[test]
    fn departure_cursors_round_trip_trip_ids_with_separators() {
        let at = Timestamp::from_second(1_791_025_661).unwrap();
        let cursor = encode_departure_cursor(at, "trip_1_x", 7);
        assert_eq!(
            decode_departure_cursor(&cursor),
            Some((at, "trip_1_x".to_owned(), 7))
        );
    }
}
