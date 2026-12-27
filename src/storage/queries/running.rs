//! The trips running at a time, for estimating where their vehicles are.

use jiff::civil::Date;
use rovapi_models::{AgencyId, Mode};
use rusqlite::params;

use crate::{
    geo::LatLon,
    gtfs::service_day,
    storage::{SqliteStore, StorageError},
};

/// A trip that may be running.
#[derive(Clone, Debug, PartialEq)]
pub struct RunningTrip {
    /// Its row, for [`running_calls`](SqliteStore::running_calls).
    pub row: i64,
    pub id: String,
    pub realtime_id: Option<String>,
    /// The train numbers it runs under besides that of its realtime ID.
    pub train_numbers: Vec<u32>,
    pub shape: Option<i64>,
    pub mode: Mode,
    pub line: Option<String>,
    pub color: Option<String>,
    pub agency: Option<AgencyId>,
    /// Whether its vehicles are supposed to report live data, if known.
    pub monitored: Option<bool>,
    /// Where the first and last stop are.
    pub ends: Option<[LatLon; 2]>,
    /// Seconds into the service day.
    pub first_departure: u32,
    pub last_arrival: u32,
}

/// A call of a [`RunningTrip`].
#[derive(Clone, Debug, PartialEq)]
pub struct RunningCall {
    pub sequence: u32,
    pub stop_id: String,
    pub stop_name: String,
    pub position: Option<LatLon>,
    /// Seconds into the service day.
    pub arrival: Option<u32>,
    pub departure: Option<u32>,
    /// Metres along the trip's shape.
    pub distance: Option<f64>,
}

impl SqliteStore {
    /// The trips on service date `date` that leave before `until` and arrive
    /// after `from`, in seconds into the service day, except those that only
    /// run when booked.
    pub fn running_trips(
        &self,
        date: Date,
        from: u32,
        until: u32,
    ) -> Result<Vec<RunningTrip>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT t.id, t.source_id, t.realtime_id, t.shape_id, r.route_type, r.short_name,
                    r.color, r.monitored,
                    a.latitude, a.longitude, b.latitude, b.longitude, agency.source_id,
                    t.first_departure, t.last_arrival,
                    (SELECT group_concat(n.train_number) FROM train_numbers AS n
                     WHERE n.trip_id = t.id)
             FROM service_dates AS sd
             JOIN trips AS t ON t.service_id = sd.service_id
             JOIN routes AS r ON r.id = t.route_id
             LEFT JOIN agencies AS agency ON agency.id = r.agency_id
             JOIN stop_times AS first
                 ON first.trip_id = t.id AND first.stop_sequence = t.first_sequence
             JOIN stop_times AS last
                 ON last.trip_id = t.id AND last.stop_sequence = t.last_sequence
             JOIN stops AS a ON a.id = first.stop_id
             JOIN stops AS b ON b.id = last.stop_id
             WHERE sd.date = ?1 AND t.first_departure < ?3 AND t.last_arrival > ?2
                   AND NOT r.on_demand",
        )?;
        let trips = statement
            .query_map(params![service_day::compact(date), from, until], |row| {
                let numbers: Option<String> = row.get(15)?;
                let position = |column: usize| -> rusqlite::Result<Option<LatLon>> {
                    let latitude: Option<f64> = row.get(column)?;
                    let longitude: Option<f64> = row.get(column + 1)?;
                    Ok(latitude
                        .zip(longitude)
                        .map(|(lat, lon)| LatLon::new(lat, lon)))
                };
                Ok(RunningTrip {
                    row: row.get(0)?,
                    id: row.get(1)?,
                    realtime_id: row.get(2)?,
                    shape: row.get(3)?,
                    mode: Mode::from_route_type(row.get(4)?),
                    line: row.get(5)?,
                    color: row.get(6)?,
                    agency: row.get::<_, Option<String>>(12)?.map(AgencyId::new),
                    monitored: row.get(7)?,
                    ends: position(8)?.zip(position(10)?).map(<[LatLon; 2]>::from),
                    first_departure: row.get(13)?,
                    last_arrival: row.get(14)?,
                    train_numbers: numbers
                        .iter()
                        .flat_map(|numbers| numbers.split(','))
                        .filter_map(|number| number.parse().ok())
                        .collect(),
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(trips)
    }

    /// The calls of a trip found by [`running_trips`](Self::running_trips).
    pub fn running_calls(&self, trip: i64) -> Result<Vec<RunningCall>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT st.stop_sequence, s.source_id, s.name, s.latitude, s.longitude,
                    st.arrival_seconds, st.departure_seconds, st.shape_dist_traveled
             FROM stop_times AS st JOIN stops AS s ON s.id = st.stop_id
             WHERE st.trip_id = ?1 ORDER BY st.stop_sequence",
        )?;
        let calls = statement
            .query_map([trip], |row| {
                let position: Option<f64> = row.get(3)?;
                Ok(RunningCall {
                    sequence: row.get(0)?,
                    stop_id: row.get(1)?,
                    stop_name: row.get(2)?,
                    position: position
                        .zip(row.get(4)?)
                        .map(|(latitude, longitude)| LatLon::new(latitude, longitude)),
                    arrival: row.get(5)?,
                    departure: row.get(6)?,
                    distance: row.get(7)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(calls)
    }

    /// The points of a shape with their distances along it; `None` when it
    /// has none or they are not all known.
    pub fn measured_shape(&self, shape: i64) -> Result<Option<Vec<(LatLon, f64)>>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT latitude, longitude, distance_traveled FROM shape_points
             WHERE shape_id = ?1 ORDER BY sequence",
        )?;
        let points = statement
            .query_map([shape], |row| {
                let distance: Option<f64> = row.get(2)?;
                Ok(distance.map(|at| Ok((LatLon::new(row.get(0)?, row.get(1)?), at))))
            })?
            .map(|point| point.and_then(Option::transpose))
            .collect::<Result<Option<Vec<_>>, _>>()?;
        Ok(points.filter(|points| !points.is_empty()))
    }
}
