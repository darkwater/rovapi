//! Departures from a stop, paged through a time window or an operating day.

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use rovapi_models::{BoardingRule, Departure, DeparturesPage, DestinationCall, StopRef};
use rusqlite::{Row, ToSql};

use super::{
    Lookup, NotFound, id_array,
    paging::{DepartureCursor, page},
    rows::{Cols, Columns},
    trips::TripRun,
};
use crate::gtfs::service_day::{self, OperatingDay, ServiceDay};
use crate::storage::{SqliteStore, StorageError};

/// Departures are looked up this far ahead of the requested start.
const DEPARTURE_HORIZON: SignedDuration = SignedDuration::from_hours(24);

/// A call `st` of trip `t` that passengers can board: not the trip's last
/// stop, and pickup not ruled out. Departures and the lines at a stop share
/// it, so a stop never lists a line that has no departures there.
pub(super) const BOARDABLE_CALL: &str =
    "(st.stop_sequence < t.last_sequence AND COALESCE(st.pickup_type, 0) != 1)";

/// The departure's first later call at one of the `:to` stops where
/// passengers may get off, as `to_call` at `to_stop`. An inner join, so it
/// also leaves out departures that never get there.
const DESTINATION_CALL_JOIN: &str = "JOIN stop_times AS to_call
         ON to_call.trip_id = st.trip_id
        AND to_call.stop_sequence = (
            SELECT min(later.stop_sequence) FROM stop_times AS later
            WHERE later.trip_id = st.trip_id
              AND later.stop_sequence > st.stop_sequence
              AND later.stop_id IN rarray(:to)
              AND COALESCE(later.drop_off_type, 0) != 1)
     JOIN stops AS to_stop ON to_stop.id = to_call.stop_id";

#[derive(Clone, Debug)]
pub enum DepartureWindow {
    /// Departures in the 24 hours from an instant.
    From(Timestamp),
    /// Departures in `[from, until)`.
    Between(Timestamp, Timestamp),
    /// Every departure of trips belonging to an operating day.
    OperatingDay(OperatingDay),
}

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

/// The stops and routes a departure filter names, as internal IDs; a
/// station stands for itself and its platforms.
struct DepartureIds {
    stops: Vec<i64>,
    to: Option<Vec<i64>>,
    routes: Option<Vec<i64>>,
}

impl SqliteStore {
    pub fn departures(
        &self,
        stop_source_id: &str,
        filter: &DepartureFilter,
    ) -> Lookup<DeparturesPage> {
        let ids = match self.departure_ids(stop_source_id, filter)? {
            Ok(ids) => ids,
            Err(not_found) => return Ok(Err(not_found)),
        };
        let rows = self.departure_rows(&ids, filter)?;
        let (rows, next) = page(rows, filter.limit, DepartureRow::cursor);
        Ok(Ok(DeparturesPage {
            departures: rows.into_iter().map(DepartureRow::into_departure).collect(),
            next_cursor: next.map(|cursor| cursor.encode()),
            alerts: Vec::new(),
        }))
    }

    fn departure_ids(
        &self,
        stop_source_id: &str,
        filter: &DepartureFilter,
    ) -> Lookup<DepartureIds> {
        let Some(stop_id) = self.stop_id(stop_source_id)? else {
            return Ok(Err(NotFound("stop")));
        };
        let stops = self.stop_set(stop_id)?;
        let to = match &filter.to {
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
        Ok(Ok(DepartureIds { stops, to, routes }))
    }

    /// Up to a page and one more of departures from each service date the
    /// window touches, unsorted across dates.
    fn departure_rows(
        &self,
        ids: &DepartureIds,
        filter: &DepartureFilter,
    ) -> Result<Vec<DepartureRow>, StorageError> {
        let mut statement = self.connection.prepare_cached(&departure_sql(ids))?;
        let stops = id_array(&ids.stops);
        let routes = ids.routes.as_deref().map(id_array);
        let to = ids.to.as_deref().map(id_array);
        let limit = filter.limit as i64 + 1;

        let timezone = self.timezone()?;
        let mut rows = Vec::new();
        for branch in departure_branches(&filter.window, filter.after.as_ref(), &timezone) {
            let (after_trip, after_sequence) = match (&filter.after, branch.tie) {
                (Some(after), true) => (after.trip.as_str(), i64::from(after.sequence)),
                _ => ("", -1),
            };
            let date = service_day::compact(branch.day.date());
            let mut parameters: Vec<(&str, &dyn ToSql)> = vec![
                (":date", &date),
                (":stops", &stops),
                (":low", &branch.low),
                (":high", &branch.high),
                (":first_min", &branch.first.start),
                (":first_max", &branch.first.end),
                (":after_trip", &after_trip),
                (":after_sequence", &after_sequence),
                (":terminating", &filter.include_terminating),
                (":direction", &filter.direction),
                (":limit", &limit),
            ];
            if let Some(routes) = &routes {
                parameters.push((":routes", routes));
            }
            if let Some(to) = &to {
                parameters.push((":to", to));
            }
            let mut query = statement.query(parameters.as_slice())?;
            while let Some(row) = query.next()? {
                rows.push(DepartureRow::read(row, branch.day, to.is_some())?);
            }
        }
        Ok(rows)
    }
}

/// The departure query for one service date, in list order. It continues
/// after the cursor, and filters by route and destination only when asked.
fn departure_sql(ids: &DepartureIds) -> String {
    let (to_columns, to_join) = match ids.to {
        Some(_) => (
            format!(
                ", to_call.stop_sequence, to_call.arrival_seconds, to_call.departure_seconds, {}",
                StopRef::columns("to_stop")
            ),
            DESTINATION_CALL_JOIN,
        ),
        None => (String::new(), ""),
    };
    format!(
        "SELECT st.stop_sequence, st.arrival_seconds, st.departure_seconds,
                st.stop_headsign, st.pickup_type, st.drop_off_type, {stop}, {run} {to_columns}
         FROM stop_times AS st
         JOIN trips AS t ON t.id = st.trip_id {run_joins}
         JOIN service_dates AS sd ON sd.date = :date AND sd.service_id = t.service_id
         JOIN stops AS s ON s.id = st.stop_id
         {to_join}
         WHERE st.stop_id IN rarray(:stops)
           AND st.departure_seconds >= :low AND st.departure_seconds < :high
           AND t.first_departure >= :first_min AND t.first_departure < :first_max
           AND (st.departure_seconds, t.source_id, st.stop_sequence)
               > (:low, :after_trip, :after_sequence)
           AND ({BOARDABLE_CALL}
                OR (:terminating AND st.stop_sequence = t.last_sequence))
           AND (:direction IS NULL OR t.direction_id = :direction)
           {routes}
         ORDER BY st.departure_seconds, t.source_id, st.stop_sequence
         LIMIT :limit",
        stop = StopRef::columns("s"),
        run = TripRun::columns("t"),
        run_joins = TripRun::joins("t"),
        routes = match ids.routes {
            Some(_) => "AND t.route_id IN rarray(:routes)",
            None => "",
        },
    )
}

struct DepartureRow {
    stop_sequence: u32,
    arrival_seconds: Option<u32>,
    departure_seconds: u32,
    departure_at: Timestamp,
    stop_headsign: Option<String>,
    pickup: BoardingRule,
    drop_off: BoardingRule,
    stop: StopRef,
    run: TripRun,
    to: Option<DestinationCall>,
    service_day: ServiceDay,
}

impl DepartureRow {
    /// Reads a row of [`departure_sql`], with the destination call when the
    /// query has one.
    fn read(row: &Row<'_>, service_day: ServiceDay, with_to: bool) -> rusqlite::Result<Self> {
        let mut cols = Cols::new(row);
        let stop_sequence = cols.get()?;
        let arrival_seconds = cols.get()?;
        let departure_seconds = cols.get()?;
        Ok(Self {
            stop_sequence,
            arrival_seconds,
            departure_seconds,
            departure_at: service_day.at(departure_seconds),
            stop_headsign: cols.get()?,
            pickup: BoardingRule::from_gtfs(cols.get()?),
            drop_off: BoardingRule::from_gtfs(cols.get()?),
            stop: cols.take()?,
            run: cols.take()?,
            to: match with_to {
                true => Some(read_destination_call(&mut cols, service_day)?),
                false => None,
            },
            service_day,
        })
    }

    /// Where the departure list continues after this row.
    fn cursor(&self) -> DepartureCursor {
        DepartureCursor {
            at: self.departure_at,
            trip: self.run.trip.id.to_string(),
            sequence: self.stop_sequence,
        }
    }

    fn into_departure(self) -> Departure {
        let day = self.service_day;
        Departure {
            service_date: day.date(),
            stop: self.stop,
            stop_sequence: self.stop_sequence,
            arrival: self.arrival_seconds.map(|seconds| day.at(seconds)),
            departure: Some(self.departure_at),
            arrival_seconds: self.arrival_seconds,
            departure_seconds: Some(self.departure_seconds),
            headsign: self
                .stop_headsign
                .or_else(|| self.run.trip.headsign.clone()),
            destination: self.run.destination,
            pickup: self.pickup,
            drop_off: self.drop_off,
            first_stop: Some(self.stop_sequence) == self.run.first_sequence,
            last_stop: Some(self.stop_sequence) == self.run.last_sequence,
            to: self.to,
            trip: self.run.trip,
            route: self.run.route,
            realtime: None,
        }
    }
}

/// The destination call, arriving at its arrival time or else its
/// departure time.
fn read_destination_call(
    cols: &mut Cols<'_>,
    day: ServiceDay,
) -> rusqlite::Result<DestinationCall> {
    let stop_sequence = cols.get()?;
    let arrival: Option<u32> = cols.get()?;
    let departure: Option<u32> = cols.get()?;
    Ok(DestinationCall {
        stop_sequence,
        arrival: arrival.or(departure).map(|seconds| day.at(seconds)),
        stop: cols.take()?,
    })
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
    let cursor = after.map(|after| after.at);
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
