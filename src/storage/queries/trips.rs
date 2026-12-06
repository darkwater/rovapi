//! Trips: details, shapes, realtime matching, blocks and train numbers.

use std::collections::HashMap;

use jiff::{Timestamp, civil::Date};
use rovapi_models::{
    BoardingRule, RouteSummary, Stop, StopCall, StopRef, TripDetails, TripShape, TripSummary,
};
use rusqlite::{OptionalExtension, params};

use super::{
    Lookup, NotFound,
    routes::RouteCache,
    rows::{Cols, Columns, read},
};
use crate::gtfs::service_day::{self, ServiceDay};
use crate::storage::{SqliteStore, StorageError};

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

impl SqliteStore {
    pub fn trip_details(
        &self,
        source_id: &str,
        date: Option<Date>,
    ) -> Result<Option<TripDetails>, StorageError> {
        let Some((id, trip, route_id, pattern_id, shape_id, block_id, service_id)) = self
            .connection
            .prepare_cached(&format!(
                "SELECT t.id, {}, t.route_id, t.pattern_id, sh.source_id, t.block_id,
                        t.service_id
                 FROM trips AS t LEFT JOIN shapes AS sh ON sh.id = t.shape_id
                 WHERE t.source_id = ?1",
                TripSummary::columns("t"),
            ))?
            .query_row([source_id], |row| {
                let mut cols = Cols::new(row);
                Ok((
                    cols.get::<i64>()?,
                    cols.take::<TripSummary>()?,
                    cols.get::<i64>()?,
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
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT t.id, {}, t.route_id, t.last_sequence
             FROM trips AS t
             JOIN service_dates AS sd ON sd.date = ?2 AND sd.service_id = t.service_id
             WHERE t.realtime_id = ?1
             LIMIT 1",
            TripSummary::columns("t"),
        ))?;
        let mut routes = RouteCache::default();
        let mut found = HashMap::with_capacity(runs.len());
        for (realtime_id, date) in runs {
            let Some((id, trip, route_id, last_sequence)) = statement
                .query_row(params![realtime_id, service_day::compact(*date)], |row| {
                    let mut cols = Cols::new(row);
                    Ok((
                        cols.get::<i64>()?,
                        cols.take::<TripSummary>()?,
                        cols.get::<i64>()?,
                        cols.get::<Option<u32>>()?,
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
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT t.id, {}, t.route_id, t.first_sequence, t.last_sequence,
                    t.first_departure, t.last_arrival
             FROM trips AS t WHERE t.source_id = ?1",
            TripSummary::columns("t"),
        ))?;
        let mut routes = RouteCache::default();
        let mut found = Vec::with_capacity(trips.len());
        for (source_id, date) in trips {
            let Some((id, trip, route_id, first, last, departure, arrival)) = statement
                .query_row([source_id], |row| {
                    let mut cols = Cols::new(row);
                    Ok((
                        cols.get::<i64>()?,
                        cols.take::<TripSummary>()?,
                        cols.get::<i64>()?,
                        cols.get::<Option<u32>>()?,
                        cols.get::<Option<u32>>()?,
                        cols.get::<Option<u32>>()?,
                        cols.get::<Option<u32>>()?,
                    ))
                })
                .optional()?
            else {
                continue;
            };
            let day = ServiceDay::new(*date, &timezone);
            let at = |seconds: Option<u32>| seconds.map(|seconds| day.at(seconds));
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

    pub(super) fn stop_ref_at(
        &self,
        trip_id: i64,
        stop_sequence: u32,
    ) -> Result<Option<StopRef>, StorageError> {
        Ok(self
            .connection
            .prepare_cached(&format!(
                "SELECT {} FROM stop_times AS st JOIN stops AS s ON s.id = st.stop_id
                 WHERE st.trip_id = ?1 AND st.stop_sequence = ?2",
                StopRef::columns("s"),
            ))?
            .query_row(params![trip_id, stop_sequence], read::<StopRef>)
            .optional()?)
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
