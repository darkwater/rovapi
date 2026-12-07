use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use jiff::tz::TimeZone;
use rusqlite::InterruptHandle;
use tokio::sync::Semaphore;

use super::{SqliteStore, StorageError};
use crate::metrics;

const DEFAULT_CONCURRENCY: usize = 4;
/// How long a request may wait for a free connection.
const QUEUE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long one query may run before it is interrupted.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Async handle to a pool of read-only connections to one schedule database.
///
/// Queries run on Tokio's blocking threads. A query that exceeds its deadline,
/// or whose caller goes away, is interrupted inside SQLite.
#[derive(Clone)]
pub struct SqliteReader {
    pool: Arc<Pool>,
}

struct Pool {
    path: PathBuf,
    timezone: TimeZone,
    idle: Mutex<Vec<SqliteStore>>,
    permits: Arc<Semaphore>,
}

impl std::fmt::Debug for SqliteReader {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteReader")
            .field("path", &self.pool.path)
            .finish_non_exhaustive()
    }
}

impl SqliteReader {
    pub async fn open(path: impl AsRef<Path>) -> Result<Self, StorageError> {
        Self::open_with_concurrency(path, DEFAULT_CONCURRENCY).await
    }

    pub async fn open_with_concurrency(
        path: impl AsRef<Path>,
        concurrency: usize,
    ) -> Result<Self, StorageError> {
        let path = path.as_ref().to_owned();
        let opened_path = path.clone();
        let (store, timezone) = tokio::task::spawn_blocking(move || {
            let store = SqliteStore::open_read_only(&opened_path)?;
            let timezone = store.timezone()?;
            Ok::<_, StorageError>((store, timezone))
        })
        .await
        .map_err(|_| StorageError::WorkerStopped)??;
        Ok(Self {
            pool: Arc::new(Pool {
                path,
                timezone,
                idle: Mutex::new(vec![store]),
                permits: Arc::new(Semaphore::new(concurrency.max(1))),
            }),
        })
    }

    /// The schedule database file.
    pub fn path(&self) -> &Path {
        &self.pool.path
    }

    /// The timezone of the schedule's service-day times.
    pub fn timezone(&self) -> &TimeZone {
        &self.pool.timezone
    }

    /// Runs `query` on a pooled connection.
    pub async fn run<T, F>(&self, query: F) -> Result<T, StorageError>
    where
        T: Send + 'static,
        F: FnOnce(&SqliteStore) -> Result<T, StorageError> + Send + 'static,
    {
        let queued = Instant::now();
        let permit = tokio::time::timeout(QUEUE_TIMEOUT, self.pool.permits.clone().acquire_owned())
            .await
            .map_err(|_| {
                metrics::SCHEDULE_QUERIES.get("queue_timeout").increment();
                StorageError::QueryTimedOut
            })?
            .map_err(|_| StorageError::WorkerStopped)?;
        metrics::SCHEDULE_QUEUE.observe(queued.elapsed());

        let store = match self.pool.take() {
            Some(store) => store,
            None => {
                let path = self.pool.path.clone();
                tokio::task::spawn_blocking(move || SqliteStore::open_read_only(path))
                    .await
                    .map_err(|_| StorageError::WorkerStopped)??
            }
        };
        let interrupt = InterruptOnDrop(Some(store.connection.get_interrupt_handle()));
        let pool = Arc::clone(&self.pool);
        let task = tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            let result = query(&store);
            metrics::SCHEDULE_QUERY.observe(started.elapsed());
            // A panicking query drops its connection instead of returning it.
            pool.put(store);
            drop(permit);
            result
        });
        let result = tokio::time::timeout(QUERY_TIMEOUT, task).await;
        let outcome = match &result {
            Ok(Ok(Ok(_))) => "ok",
            Ok(_) => "error",
            Err(_) => "timeout",
        };
        metrics::SCHEDULE_QUERIES.get(outcome).increment();
        match result {
            Ok(Ok(result)) => {
                interrupt.disarm();
                result
            }
            Ok(Err(_panic)) => {
                interrupt.disarm();
                Err(StorageError::WorkerStopped)
            }
            Err(_elapsed) => Err(StorageError::QueryTimedOut),
        }
    }
}

impl Pool {
    fn take(&self) -> Option<SqliteStore> {
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop()
    }

    fn put(&self, store: SqliteStore) {
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(store);
    }
}

/// Interrupts the running statement unless the query completed normally,
/// covering both timeouts and callers that stop waiting.
struct InterruptOnDrop(Option<InterruptHandle>);

impl InterruptOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for InterruptOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.interrupt();
        }
    }
}
