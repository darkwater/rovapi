//! Read queries. Each returns API models directly; `Ok(None)` means the
//! requested entity does not exist.
//!
//! Split by what is asked about: the feed itself, stops, the lines at a
//! stop, departures, routes and trips. `rows` maps result rows to models.

mod departures;
mod feed;
mod lines;
mod routes;
mod rows;
mod stops;
mod trips;

use std::rc::Rc;

use rusqlite::types::Value;

use super::StorageError;

pub use departures::{
    DepartureCursor, DepartureFilter, DepartureWindow, decode_departure_cursor,
    encode_departure_cursor,
};
pub use lines::LinesWindow;
pub use routes::{RouteTripsFilter, decode_route_trips_cursor};
pub use trips::{DayTrip, ScheduledRun, TrainPart, TrainParts};

/// A referenced entity that does not exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotFound(pub &'static str);

pub type Lookup<T> = Result<Result<T, NotFound>, StorageError>;

/// Integer IDs as a value for the `rarray()` table-valued function.
fn id_array(ids: &[i64]) -> Rc<Vec<Value>> {
    Rc::new(ids.iter().copied().map(Value::Integer).collect())
}
