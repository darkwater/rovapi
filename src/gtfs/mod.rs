mod archive;
mod date;
mod records;
pub mod service_day;
mod time;
mod validation;

pub use archive::{GtfsArchive, GtfsError, GtfsFile, ImportLimits};
pub use date::{GtfsDate, ParseGtfsDateError};
pub use records::{
    Agency, Calendar, CalendarDate, FeedInfo, Route, ShapePoint, Stop, StopCode, StopTime,
    TrainNumber, Transfer, Trip,
};
pub use time::{GtfsTime, ParseGtfsTimeError};
pub use validation::{FeedCounts, ValidationIssue, ValidationReport, validate};

/// Deserializes an optional GTFS field, where an empty value means absent.
pub(crate) fn deserialize_optional<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    let value = <String as serde::Deserialize>::deserialize(deserializer)?;
    if value.is_empty() {
        Ok(None)
    } else {
        value.parse().map(Some).map_err(serde::de::Error::custom)
    }
}
