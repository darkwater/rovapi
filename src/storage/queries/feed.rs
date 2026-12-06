//! The feed itself: its metadata and operators.

use jiff::{Timestamp, civil::Date};
use rovapi_models::{Agency, FeedInfo, ScheduleMetadata};
use rusqlite::OptionalExtension;

use super::rows::{Columns, read};
use crate::gtfs::service_day;
use crate::storage::{SqliteStore, StorageError};

impl SqliteStore {
    pub fn schedule_metadata(&self) -> Result<ScheduleMetadata, StorageError> {
        let date = |key| -> Result<Option<Date>, StorageError> {
            Ok(self
                .metadata(key)?
                .and_then(|value| value.parse().ok())
                .and_then(service_day::from_compact))
        };
        let feed = self
            .connection
            .query_row(
                "SELECT publisher_name, publisher_url, feed_lang, default_lang, start_date,
                        end_date, source_version, contact_email, contact_url
                 FROM feed_info",
                [],
                |row| {
                    Ok(FeedInfo {
                        publisher_name: row.get(0)?,
                        publisher_url: row.get(1)?,
                        feed_lang: row.get(2)?,
                        default_lang: row.get(3)?,
                        start_date: row
                            .get::<_, Option<u32>>(4)?
                            .and_then(service_day::from_compact),
                        end_date: row
                            .get::<_, Option<u32>>(5)?
                            .and_then(service_day::from_compact),
                        source_version: row.get(6)?,
                        contact_email: row.get(7)?,
                        contact_url: row.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(ScheduleMetadata {
            schedule_version: self.metadata("schedule_version")?,
            imported_at: self
                .metadata("imported_at_unix")?
                .and_then(|value| value.parse().ok())
                .and_then(|seconds| Timestamp::from_second(seconds).ok()),
            timezone: self.metadata("timezone")?.unwrap_or_default(),
            first_service_date: date("first_service_date")?,
            last_service_date: date("last_service_date")?,
            feed,
        })
    }

    pub fn agencies(&self) -> Result<Vec<Agency>, StorageError> {
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT {} FROM agencies AS a ORDER BY a.name",
            Agency::columns("a")
        ))?;
        let rows = statement.query_map([], read::<Agency>)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }
}
