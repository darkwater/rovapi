//! Routes: search, details with their patterns, and their trips on a day.

use std::collections::HashMap;

use jiff::Timestamp;
use rovapi_models::{Pattern, Route, RouteDetails, RouteSummary, RouteTripsPage, ScheduledTrip};
use rusqlite::{OptionalExtension, named_params, params};

use super::rows::{
    ROUTE_COLUMNS, ROUTE_JOIN, map_agency_at, map_route_summary, map_route_summary_at,
    map_stop_ref, map_trip_summary,
};
use crate::gtfs::service_day::{self, OperatingDay, ServiceDay};
use crate::storage::{SqliteStore, StorageError};

#[derive(Clone, Debug)]
pub struct RouteTripsFilter {
    pub day: OperatingDay,
    pub direction: Option<u8>,
    /// Continue after this (first departure instant, trip ID).
    pub after: Option<(Timestamp, String)>,
    pub limit: usize,
}

impl SqliteStore {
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
        for (date, first) in filter.day.parts() {
            let day = ServiceDay::new(date, &timezone);
            let (after_seconds, after_trip) = match &filter.after {
                Some((at, trip)) => (day.seconds_until(*at), trip.as_str()),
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
                let at = |seconds: Option<u32>| seconds.map(|seconds| day.at(seconds));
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

    pub(super) fn route_id(&self, source_id: &str) -> Result<Option<i64>, StorageError> {
        Ok(self
            .connection
            .prepare_cached("SELECT id FROM routes WHERE source_id = ?1")?
            .query_row([source_id], |row| row.get(0))
            .optional()?)
    }
}

pub fn decode_route_trips_cursor(cursor: &str) -> Option<(Timestamp, String)> {
    let (seconds, trip) = cursor.split_once('_')?;
    Some((
        Timestamp::from_second(seconds.parse().ok()?).ok()?,
        trip.to_owned(),
    ))
}

/// Route summaries by internal ID, each read once per query.
#[derive(Default)]
pub(super) struct RouteCache(HashMap<i64, RouteSummary>);

impl RouteCache {
    pub(super) fn get(
        &mut self,
        store: &SqliteStore,
        id: i64,
    ) -> Result<RouteSummary, StorageError> {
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
