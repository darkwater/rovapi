//! The schedule database: import (write once) and queries (read many).
//!
//! Each GTFS publication is imported into a fresh SQLite file that is never
//! modified afterwards. [`SqliteStore`] owns one connection and implements both
//! the import and the read queries; [`SqliteReader`] is the async pool the HTTP
//! handlers use.

mod bearing;
mod import;
mod pool;
mod queries;
mod store;

use std::fmt;

pub use import::ImportSummary;
pub use pool::SqliteReader;
pub use queries::{
    DayTrip, DepartureCursor, DepartureFilter, DepartureWindow, LinesWindow, NotFound,
    RouteTripsCursor, RouteTripsFilter, RunningCall, RunningTrip, ScheduledRun, TrainPart,
    TrainParts, decode_departure_cursor, decode_route_trips_cursor,
};
pub use store::SqliteStore;

use crate::gtfs::{GtfsError, ValidationReport};

/// Version of `schema.sql`. Bump it whenever the schema or the meaning of the
/// imported data changes; databases with another version are rebuilt.
pub const SCHEMA_VERSION: u32 = 20;

#[derive(Debug)]
pub enum StorageError {
    Gtfs(GtfsError),
    Integrity(String),
    InvalidReference {
        entity: &'static str,
        source_id: String,
    },
    Sqlite(rusqlite::Error),
    QueryTimedOut,
    UnsupportedSchema {
        actual: u32,
        expected: u32,
    },
    Validation(ValidationReport),
    WorkerStopped,
}

impl fmt::Display for StorageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Gtfs(error) => write!(formatter, "GTFS import error: {error}"),
            Self::QueryTimedOut => write!(formatter, "schedule query timed out"),
            Self::Integrity(message) => {
                write!(formatter, "SQLite integrity check failed: {message}")
            }
            Self::InvalidReference { entity, source_id } => {
                write!(formatter, "unknown {entity} reference {source_id:?}")
            }
            Self::Sqlite(error) => write!(formatter, "SQLite error: {error}"),
            Self::UnsupportedSchema { actual, expected } => write!(
                formatter,
                "unsupported SQLite schema version {actual}; expected {expected}"
            ),
            Self::Validation(report) => {
                write!(
                    formatter,
                    "GTFS validation failed with {} reported and {} omitted issues",
                    report.issues.len(),
                    report.omitted_issue_count
                )?;
                for issue in report.issues.iter().take(5) {
                    write!(
                        formatter,
                        "; {} ({}): {}",
                        issue.code, issue.record, issue.message
                    )?;
                }
                Ok(())
            }
            Self::WorkerStopped => write!(formatter, "schedule query worker stopped"),
        }
    }
}

impl std::error::Error for StorageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Gtfs(error) => Some(error),
            Self::Sqlite(error) => Some(error),
            _ => None,
        }
    }
}

impl From<GtfsError> for StorageError {
    fn from(error: GtfsError) -> Self {
        Self::Gtfs(error)
    }
}

impl From<rusqlite::Error> for StorageError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}
