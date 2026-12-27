//! Trips: details, shapes, realtime matching, blocks and train numbers.

use std::collections::HashMap;

use jiff::{Timestamp, civil::Date};
use rovapi_models::{
    BoardingRule, RouteSummary, Stop, StopCall, StopRef, TripDetails, TripShape, TripSummary,
};
use rusqlite::{OptionalExtension, params};

use super::{
    Lookup, NotFound,
    rows::{Cols, Columns, group_consecutive, read},
};
use crate::geo::LatLon;
use crate::gtfs::service_day::{self, ServiceDay};
use crate::storage::{SqliteStore, StorageError};

/// A scheduled trip run: the trip, its route and its final stop.
#[derive(Clone, Debug, PartialEq)]
pub struct ScheduledRun {
    pub trip: TripSummary,
    pub route: RouteSummary,
    pub destination: Option<StopRef>,
}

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

/// A trip as most trip reads need it: with its route, pattern, end stops
/// and service-day times. Its columns join the route and the first and last
/// calls, so listing trips costs one query rather than three per trip.
pub(super) struct TripRun {
    pub(super) trip: TripSummary,
    pub(super) route: RouteSummary,
    pub(super) pattern_id: Option<i64>,
    pub(super) first_sequence: Option<u32>,
    pub(super) last_sequence: Option<u32>,
    pub(super) origin: Option<StopRef>,
    pub(super) destination: Option<StopRef>,
    pub(super) first_departure: Option<u32>,
    pub(super) last_arrival: Option<u32>,
}

impl TripRun {
    /// `SELECT`s trip runs from `trips AS t`; `rest` adds the caller's own
    /// joins, `WHERE`, order and limit.
    pub(super) fn query(rest: &str) -> String {
        format!(
            "SELECT {} FROM trips AS t {} {rest}",
            Self::columns("t"),
            Self::joins("t")
        )
    }

    /// When the trip leaves its first stop, on service day `day`.
    pub(super) fn departure(&self, day: ServiceDay) -> Option<Timestamp> {
        self.first_departure.map(|seconds| day.at(seconds))
    }

    /// When the trip reaches its last stop, on service day `day`.
    pub(super) fn arrival(&self, day: ServiceDay) -> Option<Timestamp> {
        self.last_arrival.map(|seconds| day.at(seconds))
    }
}

impl Columns for TripRun {
    const WIDTH: usize = TripSummary::WIDTH + RouteSummary::WIDTH + 5 + 2 * StopRef::WIDTH;

    fn columns(t: &str) -> String {
        format!(
            "{trip}, {route}, {t}.pattern_id, {t}.first_sequence, {t}.last_sequence,
             {origin}, {destination}, {t}.first_departure, {t}.last_arrival",
            trip = TripSummary::columns(t),
            route = RouteSummary::columns(&format!("{t}_route")),
            origin = StopRef::columns(&format!("{t}_origin")),
            destination = StopRef::columns(&format!("{t}_destination")),
        )
    }

    /// The route, and the stops of the calls at the trip's first and last
    /// stop sequence: the trip's own stops, not their stations.
    fn joins(t: &str) -> String {
        format!(
            "JOIN routes AS {t}_route ON {t}_route.id = {t}.route_id {route_joins}
             LEFT JOIN stop_times AS {t}_first
                 ON {t}_first.trip_id = {t}.id AND {t}_first.stop_sequence = {t}.first_sequence
             LEFT JOIN stops AS {t}_origin ON {t}_origin.id = {t}_first.stop_id
             LEFT JOIN stop_times AS {t}_last
                 ON {t}_last.trip_id = {t}.id AND {t}_last.stop_sequence = {t}.last_sequence
             LEFT JOIN stops AS {t}_destination ON {t}_destination.id = {t}_last.stop_id",
            route_joins = RouteSummary::joins(&format!("{t}_route")),
        )
    }

    fn read(cols: &mut Cols<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            trip: cols.take()?,
            route: cols.take()?,
            pattern_id: cols.get()?,
            first_sequence: cols.get()?,
            last_sequence: cols.get()?,
            origin: cols.take()?,
            destination: cols.take()?,
            first_departure: cols.get()?,
            last_arrival: cols.get()?,
        })
    }
}

impl SqliteStore {
    pub fn trip_details(
        &self,
        source_id: &str,
        date: Option<Date>,
    ) -> Result<Option<TripDetails>, StorageError> {
        let Some((id, trip, route, pattern_id, shape_id, block_id, service_id)) = self
            .connection
            .prepare_cached(&format!(
                "SELECT t.id, {trip}, {route}, t.pattern_id, sh.source_id, t.block_id,
                        t.service_id
                 FROM trips AS t
                 JOIN routes AS r ON r.id = t.route_id {route_joins}
                 LEFT JOIN shapes AS sh ON sh.id = t.shape_id
                 WHERE t.source_id = ?1",
                trip = TripSummary::columns("t"),
                route = RouteSummary::columns("r"),
                route_joins = RouteSummary::joins("r"),
            ))?
            .query_row([source_id], |row| {
                let mut cols = Cols::new(row);
                Ok((
                    cols.get::<i64>()?,
                    cols.take::<TripSummary>()?,
                    cols.take::<RouteSummary>()?,
                    cols.get::<Option<i64>>()?,
                    cols.get::<Option<String>>()?,
                    cols.get::<Option<String>>()?,
                    cols.get::<i64>()?,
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
            "SELECT {columns}, st.stop_sequence, st.arrival_seconds, st.departure_seconds,
                    st.stop_headsign, st.pickup_type, st.drop_off_type, st.timepoint,
                    st.shape_dist_traveled
             FROM stop_times AS st JOIN stops AS s ON s.id = st.stop_id {joins}
             WHERE st.trip_id = ?1 ORDER BY st.stop_sequence",
            columns = Stop::columns("s"),
            joins = Stop::joins("s"),
        ))?;
        let day = date.map(|date| ServiceDay::new(date, &timezone));
        let at = |seconds: Option<u32>| day.zip(seconds).map(|(day, seconds)| day.at(seconds));
        let calls = statement
            .query_map([id], |row| {
                let mut cols = Cols::new(row);
                let stop = cols.take()?;
                let stop_sequence = cols.get()?;
                let arrival_seconds: Option<u32> = cols.get()?;
                let departure_seconds: Option<u32> = cols.get()?;
                Ok(StopCall {
                    stop,
                    stop_sequence,
                    arrival: at(arrival_seconds),
                    departure: at(departure_seconds),
                    arrival_seconds,
                    departure_seconds,
                    headsign: cols.get()?,
                    pickup: BoardingRule::from_gtfs(cols.get()?),
                    drop_off: BoardingRule::from_gtfs(cols.get()?),
                    timepoint: cols.get::<Option<u8>>()? != Some(0),
                    shape_distance: cols.get()?,
                    realtime: None,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(TripDetails {
            trip,
            route,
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
        let mut statement = self.connection.prepare_cached(&TripRun::query(
            "JOIN service_dates AS sd ON sd.date = ?2 AND sd.service_id = t.service_id
             WHERE t.realtime_id = ?1
             ORDER BY t.first_departure, t.source_id
             LIMIT 1",
        ))?;
        let mut found = HashMap::with_capacity(runs.len());
        for (realtime_id, date) in runs {
            let Some(run) = statement
                .query_row(
                    params![realtime_id, service_day::compact(*date)],
                    read::<TripRun>,
                )
                .optional()?
            else {
                continue;
            };
            found.insert(
                (realtime_id.clone(), *date),
                ScheduledRun {
                    trip: run.trip,
                    route: run.route,
                    destination: run.destination,
                },
            );
        }
        Ok(found)
    }

    /// The routes of realtime trip runs, keyed by (realtime ID, service
    /// date); runs not in the schedule are absent. Lighter than
    /// [`trips_by_realtime_id`](Self::trips_by_realtime_id), for the live map,
    /// which resolves every vehicle in view.
    pub fn routes_by_realtime_id(
        &self,
        runs: &[(String, Date)],
    ) -> Result<HashMap<(String, Date), RouteSummary>, StorageError> {
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT {} FROM trips AS t
             JOIN service_dates AS sd ON sd.date = ?2 AND sd.service_id = t.service_id
             JOIN routes AS r ON r.id = t.route_id {}
             WHERE t.realtime_id = ?1
             ORDER BY t.first_departure, t.source_id
             LIMIT 1",
            RouteSummary::columns("r"),
            RouteSummary::joins("r"),
        ))?;
        let mut found = HashMap::with_capacity(runs.len());
        for (realtime_id, date) in runs {
            if let Some(route) = statement
                .query_row(
                    params![realtime_id, service_day::compact(*date)],
                    read::<RouteSummary>,
                )
                .optional()?
            {
                found.insert((realtime_id.clone(), *date), route);
            }
        }
        Ok(found)
    }

    /// The shapes of realtime trip runs, keyed by (realtime ID, service
    /// date); runs not in the schedule or without a shape are absent.
    pub fn shapes_by_realtime_id(
        &self,
        runs: &[(String, Date)],
    ) -> Result<HashMap<(String, Date), i64>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT t.shape_id FROM trips AS t
             JOIN service_dates AS sd ON sd.date = ?2 AND sd.service_id = t.service_id
             WHERE t.realtime_id = ?1
             ORDER BY t.first_departure, t.source_id
             LIMIT 1",
        )?;
        let mut found = HashMap::with_capacity(runs.len());
        for (realtime_id, date) in runs {
            let shape: Option<Option<i64>> = statement
                .query_row(params![realtime_id, service_day::compact(*date)], |row| {
                    row.get(0)
                })
                .optional()?;
            if let Some(shape) = shape.flatten() {
                found.insert((realtime_id.clone(), *date), shape);
            }
        }
        Ok(found)
    }

    /// The points of a shape found by
    /// [`shapes_by_realtime_id`](Self::shapes_by_realtime_id), in order.
    pub fn shape_line(&self, shape: i64) -> Result<Vec<LatLon>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT latitude, longitude FROM shape_points
             WHERE shape_id = ?1 ORDER BY sequence",
        )?;
        let points = statement
            .query_map([shape], |row| Ok(LatLon::new(row.get(0)?, row.get(1)?)))?
            .collect::<Result<_, _>>()?;
        Ok(points)
    }

    /// The trips in the same block as `trip` (its vehicle's planned work)
    /// on the service date `date`, by first departure; empty when the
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
        let mut statement = self
            .connection
            .prepare_cached(&TripRun::query("WHERE t.source_id = ?1"))?;
        let mut found = Vec::with_capacity(trips.len());
        for (source_id, date) in trips {
            let Some(run) = statement
                .query_row([source_id], read::<TripRun>)
                .optional()?
            else {
                continue;
            };
            let day = ServiceDay::new(*date, &timezone);
            found.push(DayTrip {
                service_date: *date,
                departure: run.departure(day),
                arrival: run.arrival(day),
                departure_seconds: run.first_departure,
                arrival_seconds: run.last_arrival,
                trip: run.trip,
                route: run.route,
                origin: run.origin,
                destination: run.destination,
            });
        }
        Ok(found)
    }

    /// The numbers of a train that changes number on the way, per stretch;
    /// empty for other trips.
    pub fn train_parts(&self, trip_source_id: &str) -> Result<TrainParts, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT n.train_number, n.first_sequence, n.last_sequence
             FROM train_numbers AS n JOIN trips AS t ON t.id = n.trip_id
             WHERE t.source_id = ?1 ORDER BY n.first_sequence",
        )?;
        let rows = statement.query_map([trip_source_id], |row| {
            Ok(TrainPart {
                number: row.get(0)?,
                first_sequence: row.get(1)?,
                last_sequence: row.get(2)?,
            })
        })?;
        Ok(TrainParts::new(rows.collect::<Result<_, _>>()?))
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
        let rows = statement
            .query_map(params![trip_source_id, data_owner], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        // A call at a stop without codes has one row, with no code.
        Ok(group_consecutive(rows)
            .into_iter()
            .map(|(sequence, codes)| (sequence, codes.into_iter().flatten().collect()))
            .collect())
    }
}

/// The train numbers of a train that changes number on the way, per
/// stretch of stop sequences.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrainParts(Vec<TrainPart>);

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrainPart {
    pub number: u32,
    pub first_sequence: u32,
    pub last_sequence: u32,
}

impl TrainParts {
    pub fn new(parts: Vec<TrainPart>) -> Self {
        Self(parts)
    }

    /// The train's number at `sequence`, `own` where no part says otherwise.
    /// The last part wins where parts overlap at the change station: that is
    /// the number departing from there.
    pub fn number_at(&self, own: u32, sequence: u32) -> u32 {
        self.0
            .iter()
            .rfind(|part| (part.first_sequence..=part.last_sequence).contains(&sequence))
            .map_or(own, |part| part.number)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::queries::rows::tests::assert_width;

    #[test]
    fn trip_runs_select_as_many_columns_as_they_read() {
        assert_width::<TripRun>("trips");
    }
}
