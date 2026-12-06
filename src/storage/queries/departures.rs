//! Departures from a stop, paged through a time window or an operating day.

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use rovapi_models::{
    BoardingRule, Departure, DeparturesPage, DestinationCall, StopRef, TripSummary,
};
use rusqlite::{OptionalExtension, Row, params};

use super::{
    Lookup, NotFound, id_array,
    routes::RouteCache,
    rows::{map_stop_ref, map_trip_summary},
};
use crate::gtfs::service_day::{self, OperatingDay, ServiceDay};
use crate::storage::{SqliteStore, StorageError};

/// Departures are looked up this far ahead of the requested start.
const DEPARTURE_HORIZON: SignedDuration = SignedDuration::from_hours(24);

#[derive(Clone, Debug)]
pub enum DepartureWindow {
    /// Departures in the 24 hours from an instant.
    From(Timestamp),
    /// Departures in `[from, until)`.
    Between(Timestamp, Timestamp),
    /// Every departure of trips belonging to an operating day.
    OperatingDay(OperatingDay),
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

impl SqliteStore {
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
            let compact_date = service_day::compact(branch.day.date());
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
                rows.push(DepartureRow::read(row, branch.day)?);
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
                    Some(to_stops) => self.destination_call(&row, to_stops)?,
                    None => None,
                };
                Ok(Departure {
                    service_date: row.service_day.date(),
                    stop: row.stop,
                    stop_sequence: row.stop_sequence,
                    arrival: row
                        .arrival_seconds
                        .map(|seconds| row.service_day.at(seconds)),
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
                        arrival: arrival
                            .or(departure)
                            .map(|seconds| row.service_day.at(seconds)),
                        stop: map_stop_ref(call, 3)?,
                    })
                },
            )
            .optional()?)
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
    service_day: ServiceDay,
}

impl DepartureRow {
    fn read(row: &Row<'_>, service_day: ServiceDay) -> rusqlite::Result<Self> {
        Ok(Self {
            trip_id: row.get(0)?,
            stop_sequence: row.get(1)?,
            arrival_seconds: row.get(2)?,
            departure_at: service_day.at(row.get(3)?),
            stop_headsign: row.get(4)?,
            pickup: BoardingRule::from_gtfs(row.get(5)?),
            drop_off: BoardingRule::from_gtfs(row.get(6)?),
            trip: map_trip_summary(row, 7)?,
            route_id: row.get(15)?,
            first_sequence: row.get(16)?,
            last_sequence: row.get(17)?,
            stop: map_stop_ref(row, 18)?,
            service_day,
        })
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

/// One service date's share of a departure query.
pub(super) struct DepartureBranch {
    pub(super) day: ServiceDay,
    /// Departure service-day seconds, `low` inclusive unless `tie` applies.
    pub(super) low: i64,
    pub(super) high: i64,
    /// Accepted trip first-departure seconds.
    first: std::ops::Range<u32>,
    /// Whether the cursor's (trip, sequence) breaks ties at `low`.
    tie: bool,
}

pub(super) fn departure_branches(
    window: &DepartureWindow,
    after: Option<&DepartureCursor>,
    timezone: &TimeZone,
) -> Vec<DepartureBranch> {
    let branch = |date: Date, from: Option<Timestamp>, until: Option<Timestamp>, first| {
        let day = ServiceDay::new(date, timezone);
        let low = from.map_or(0, |at| day.seconds_until(at));
        let high = until.map_or(i64::MAX, |at| day.seconds_until(at));
        (high > 0).then_some(DepartureBranch {
            day,
            low: low.max(0),
            high,
            first,
            tie: after.is_some() && low >= 0,
        })
    };
    let cursor = after.map(|(at, _, _)| *at);
    match *window {
        // Each page looks a horizon ahead of where it starts.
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
        DepartureWindow::OperatingDay(day) => day
            .parts()
            .into_iter()
            .filter_map(|(date, first)| branch(date, cursor, None, first))
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
