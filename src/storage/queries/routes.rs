//! Routes: search, details with their patterns, and their trips on a day.

use std::collections::HashMap;

use jiff::Timestamp;
use rovapi_models::{
    Agency, Pattern, Route, RouteDetails, RouteSummary, RouteTripsPage, ScheduledTrip, StopRef,
};
use rusqlite::{OptionalExtension, named_params, params};

use super::{
    paging::{RouteTripsCursor, page},
    rows::{Cols, Columns, group_consecutive, read},
    trips::TripRun,
};
use crate::gtfs::service_day::{self, OperatingDay, ServiceDay};
use crate::storage::{SqliteStore, StorageError};

#[derive(Clone, Debug)]
pub struct RouteTripsFilter {
    pub day: OperatingDay,
    pub direction: Option<u8>,
    pub after: Option<RouteTripsCursor>,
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
            "SELECT {columns} FROM routes AS r {joins}
             WHERE r.source_id = ?1
                OR instr(lower(COALESCE(r.short_name, '')), lower(?1)) > 0
                OR instr(lower(COALESCE(r.long_name, '')), lower(?1)) > 0
             ORDER BY lower(r.short_name) = lower(?1) DESC,
                      length(r.short_name), r.short_name, r.long_name, r.source_id
             LIMIT ?2",
            columns = RouteSummary::columns("r"),
            joins = RouteSummary::joins("r"),
        ))?;
        let rows = statement.query_map(params![query, limit as i64], read::<RouteSummary>)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn route_details(&self, source_id: &str) -> Result<Option<RouteDetails>, StorageError> {
        let Some((id, route, agency)) = self.route_with_agency(source_id)? else {
            return Ok(None);
        };
        Ok(Some(RouteDetails {
            route,
            agency,
            patterns: self.route_patterns(id)?,
        }))
    }

    /// A route by source ID, with its internal ID and its operator.
    fn route_with_agency(
        &self,
        source_id: &str,
    ) -> Result<Option<(i64, Route, Option<Agency>)>, StorageError> {
        Ok(self
            .connection
            .prepare_cached(&format!(
                "SELECT r.id, {route}, r.description, r.url, {agency}
                 FROM routes AS r {joins} WHERE r.source_id = ?1",
                route = RouteSummary::columns("r"),
                // The agency the route summary joins for its agency ID.
                agency = Agency::columns("r_agency"),
                joins = RouteSummary::joins("r"),
            ))?
            .query_row([source_id], |row| {
                let mut cols = Cols::new(row);
                let id: i64 = cols.get()?;
                let route = Route {
                    summary: cols.take()?,
                    description: cols.get()?,
                    url: cols.get()?,
                };
                Ok((id, route, cols.take::<Option<Agency>>()?))
            })
            .optional()?)
    }

    /// A route's patterns, most trips first, with their stops.
    fn route_patterns(&self, route_id: i64) -> Result<Vec<Pattern>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT id, direction_id, headsign, trip_count FROM patterns
             WHERE route_id = ?1 ORDER BY trip_count DESC, id",
        )?;
        let patterns = statement
            .query_map([route_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<u8>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, u32>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut stops = self.route_pattern_stops(route_id)?;
        Ok(patterns
            .into_iter()
            .map(|(id, direction_id, headsign, trip_count)| Pattern {
                id: id.to_string().into(),
                direction_id,
                headsign,
                trip_count,
                stops: stops.remove(&id).unwrap_or_default(),
            })
            .collect())
    }

    /// The stops of each of a route's patterns, in order, in one query.
    fn route_pattern_stops(
        &self,
        route_id: i64,
    ) -> Result<HashMap<i64, Vec<StopRef>>, StorageError> {
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT ps.pattern_id, {}
             FROM patterns AS p
             JOIN pattern_stops AS ps ON ps.pattern_id = p.id
             JOIN stops AS s ON s.id = ps.stop_id
             WHERE p.route_id = ?1 ORDER BY ps.pattern_id, ps.position",
            StopRef::columns("s"),
        ))?;
        let rows = statement
            .query_map([route_id], |row| {
                let mut cols = Cols::new(row);
                Ok((cols.get::<i64>()?, cols.take::<StopRef>()?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(group_consecutive(rows).into_iter().collect())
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
        let mut statement = self.connection.prepare_cached(&TripRun::query(
            "JOIN service_dates AS sd ON sd.date = :date AND sd.service_id = t.service_id
             WHERE t.route_id = :route
               AND (:direction IS NULL OR t.direction_id = :direction)
               AND t.first_departure >= :first_min AND t.first_departure < :first_max
               AND (t.first_departure, t.source_id) > (:after_seconds, :after_trip)
             ORDER BY t.first_departure, t.source_id
             LIMIT :limit",
        ))?;
        let mut rows = Vec::new();
        for (date, first) in filter.day.parts() {
            let day = ServiceDay::new(date, &timezone);
            let (after_seconds, after_trip) = match &filter.after {
                Some(after) => (day.seconds_until(after.at), after.trip.as_str()),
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
                rows.push((day, read::<TripRun>(row)?));
            }
        }
        // The query only lists trips with a first departure.
        let (rows, next) = page(rows, filter.limit, |(day, run)| RouteTripsCursor {
            at: run.departure(*day).unwrap_or(Timestamp::UNIX_EPOCH),
            trip: run.trip.id.to_string(),
        });
        let next_cursor = next.map(|cursor| cursor.encode());
        let trips = rows
            .into_iter()
            .map(|(day, run)| ScheduledTrip {
                service_date: day.date(),
                first_departure: run.departure(day),
                last_arrival: run.arrival(day),
                trip: run.trip,
                pattern_id: run.pattern_id.map(|id| id.to_string().into()),
                origin: run.origin,
                destination: run.destination,
                realtime: None,
            })
            .collect();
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
                "SELECT {} FROM routes AS r {} WHERE r.id = ?1",
                RouteSummary::columns("r"),
                RouteSummary::joins("r"),
            ))?
            .query_row([id], read::<RouteSummary>)?;
        self.0.insert(id, route.clone());
        Ok(route)
    }
}
