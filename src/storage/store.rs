use std::{path::Path, time::Duration};

use jiff::tz::TimeZone;
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use super::{SCHEMA_VERSION, StorageError};

const SCHEMA: &str = include_str!("schema.sql");

/// One connection to a schedule database.
pub struct SqliteStore {
    pub(super) connection: Connection,
}

impl SqliteStore {
    /// Creates an empty schedule database for an import.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        )?;
        let store = Self { connection };
        store.configure()?;
        store.connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;",
        )?;
        store.create_schema()?;
        Ok(store)
    }

    pub fn create_in_memory() -> Result<Self, StorageError> {
        let store = Self {
            connection: Connection::open_in_memory()?,
        };
        store.configure()?;
        store.create_schema()?;
        Ok(store)
    }

    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        let store = Self {
            connection: Connection::open_with_flags(
                path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?,
        };
        store.configure()?;
        store.connection.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA cache_size = -65536;
             PRAGMA mmap_size = 1073741824;",
        )?;
        store.ensure_schema_version()?;
        Ok(store)
    }

    fn configure(&self) -> Result<(), StorageError> {
        rusqlite::vtab::array::load_module(&self.connection)?;
        self.connection.pragma_update(None, "foreign_keys", true)?;
        self.connection.busy_timeout(Duration::from_secs(5))?;
        Ok(())
    }

    fn create_schema(&self) -> Result<(), StorageError> {
        let transaction = self.connection.unchecked_transaction()?;
        transaction.execute_batch(SCHEMA)?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn schema_version(&self) -> Result<u32, StorageError> {
        Ok(self
            .connection
            .pragma_query_value(None, "user_version", |row| row.get(0))?)
    }

    fn ensure_schema_version(&self) -> Result<(), StorageError> {
        let actual = self.schema_version()?;
        if actual != SCHEMA_VERSION {
            return Err(StorageError::UnsupportedSchema {
                actual,
                expected: SCHEMA_VERSION,
            });
        }
        Ok(())
    }

    pub fn set_metadata(&self, key: &str, value: &str) -> Result<(), StorageError> {
        self.connection.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn metadata(&self, key: &str) -> Result<Option<String>, StorageError> {
        Ok(self
            .connection
            .query_row("SELECT value FROM metadata WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    /// The timezone service-day times are expressed in.
    pub fn timezone(&self) -> Result<TimeZone, StorageError> {
        let name = self
            .metadata("timezone")?
            .ok_or_else(|| StorageError::Integrity("schedule has no timezone".to_owned()))?;
        TimeZone::get(&name)
            .map_err(|error| StorageError::Integrity(format!("unknown timezone {name:?}: {error}")))
    }

    /// Verifies and closes a completed schedule database for atomic activation.
    ///
    /// This checkpoints WAL contents and switches back to a single-file journal
    /// before closing the final writer connection.
    pub fn prepare_for_activation(self) -> Result<(), StorageError> {
        self.ensure_schema_version()?;
        let integrity: String = self
            .connection
            .pragma_query_value(None, "quick_check", |row| row.get(0))?;
        if integrity != "ok" {
            return Err(StorageError::Integrity(integrity));
        }
        self.connection.execute_batch(
            "PRAGMA optimize;
             PRAGMA wal_checkpoint(TRUNCATE);
             PRAGMA journal_mode = DELETE;",
        )?;
        self.connection
            .close()
            .map_err(|(_, error)| StorageError::Sqlite(error))
    }
}
