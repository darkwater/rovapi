use std::{
    fmt,
    fs::File,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::time::sleep;
use tracing::{error, info, warn};

use crate::{
    AppState,
    download::{DownloadError, DownloadOutcome, FeedDownloader},
    gtfs::ImportLimits,
    schedule::{DataDirectory, ScheduleError, ScheduleVersion},
    storage::{SCHEMA_VERSION, SqliteReader, StorageError},
};

pub const STATIC_FEED_URL: &str = "https://gtfs.ovapi.nl/nl/gtfs-nl.zip";
const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024 * 1024;
const INITIAL_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// Import format label, derived from the storage schema so a schema bump can
/// never reuse an incompatible installed database.
fn import_format() -> String {
    format!("v{SCHEMA_VERSION}")
}

#[derive(Debug)]
pub enum RefreshError {
    Download(DownloadError),
    Schedule(ScheduleError),
    Storage(StorageError),
    Worker(tokio::task::JoinError),
}

/// Polls the Dutch static feed forever (every `interval` with +-10% jitter,
/// exponential backoff after failures) while leaving the current schedule in
/// service whenever a refresh fails. Each iteration runs in its own task so a
/// panic is logged and the loop continues.
pub async fn run_static_refresh(
    data: Arc<DataDirectory>,
    state: AppState,
    interval: Duration,
    keep_schedules: usize,
) {
    let mut failures = 0_u32;
    loop {
        let iteration = tokio::spawn({
            let data = Arc::clone(&data);
            let state = state.clone();
            async move { refresh_once(data, &state, keep_schedules).await }
        });
        let delay = match iteration.await {
            Ok(Ok(())) => {
                failures = 0;
                jittered(interval, SystemTime::now())
            }
            Ok(Err(error)) => {
                failures = failures.saturating_add(1);
                let delay = backoff(failures, interval);
                error!(%error, retry_in_secs = delay.as_secs(), "static GTFS refresh failed; keeping current schedule");
                delay
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                let delay = backoff(failures, interval);
                error!(%error, retry_in_secs = delay.as_secs(), "static GTFS refresh task panicked; keeping current schedule");
                delay
            }
        };
        sleep(delay).await;
    }
}

/// `interval` +-10%, using the clock's sub-second nanoseconds as a cheap
/// source of randomness.
fn jittered(interval: Duration, now: SystemTime) -> Duration {
    let nanos = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    let unit = f64::from(nanos % 1_000_000) / 1_000_000.0; // [0, 1)
    interval.mul_f64(0.9 + 0.2 * unit)
}

/// 5 minutes, doubling per consecutive failure, capped at the poll interval.
fn backoff(failures: u32, interval: Duration) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    INITIAL_BACKOFF.saturating_mul(1 << doublings).min(interval)
}

pub async fn refresh_once(
    data: Arc<DataDirectory>,
    state: &AppState,
    keep_schedules: usize,
) -> Result<(), RefreshError> {
    let import_format = import_format();
    let import_format = import_format.as_str();
    let candidate = data.download_candidate_path();
    if candidate.exists() {
        std::fs::remove_file(&candidate).map_err(ScheduleError::from)?;
    }

    if let Some(version) = data.relabel_snapshot(STATIC_FEED_URL, import_format, |sha256| {
        ScheduleVersion::parse(format!("nl-{import_format}-{sha256}"))
    })? {
        info!(
            version = version.as_str(),
            "import format changed; reusing the downloaded snapshot"
        );
    }

    let validators = data.verified_download_validators(STATIC_FEED_URL, import_format)?;
    info!(url = STATIC_FEED_URL, "checking static GTFS feed");
    let downloader = FeedDownloader::new(MAX_SNAPSHOT_BYTES)?;
    let outcome = match downloader
        .download(STATIC_FEED_URL, &candidate, &validators)
        .await
    {
        Ok(DownloadOutcome::NotModified) => {
            info!(url = STATIC_FEED_URL, "static GTFS feed has not changed");
            DownloadOutcome::NotModified
        }
        Ok(outcome) => outcome,
        // With nothing to serve, a local snapshot beats waiting for upstream.
        Err(error) if !state.has_schedule() => {
            match data.cached_download(STATIC_FEED_URL, import_format)? {
                Some(_) => {
                    warn!(%error, "static GTFS feed unreachable; building from the local snapshot");
                    DownloadOutcome::NotModified
                }
                None => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    };
    let (version, snapshot) = match outcome {
        DownloadOutcome::NotModified => {
            let Some(cached) = data.cached_download(STATIC_FEED_URL, import_format)? else {
                // This should only be possible for legacy validator state. The
                // next check will be unconditional because no digest is bound
                // to those validators.
                return Ok(());
            };
            cached
        }
        DownloadOutcome::Downloaded(downloaded) => {
            let version =
                ScheduleVersion::parse(format!("nl-{import_format}-{}", downloaded.sha256))?;
            let snapshot = data.install_snapshot(&candidate, &version)?;
            data.save_download_state(
                STATIC_FEED_URL,
                downloaded.validators,
                &downloaded.sha256,
                &version,
                import_format,
            )?;
            info!(
                version = version.as_str(),
                bytes = downloaded.bytes,
                path = %snapshot.display(),
                "static GTFS snapshot stored"
            );
            (version, snapshot)
        }
    };

    if data
        .active()?
        .is_some_and(|active| active.version == version)
        && state.has_schedule()
    {
        info!(
            version = version.as_str(),
            "static GTFS schedule is already active"
        );
        return Ok(());
    }

    let mut reader = None;
    if data.database_path(&version).is_file() {
        match SqliteReader::open(data.database_path(&version)).await {
            Ok(existing) => {
                warn!(
                    version = version.as_str(),
                    "schedule is already installed; reusing it"
                );
                reader = Some(existing);
            }
            Err(StorageError::UnsupportedSchema { actual, expected }) => {
                warn!(
                    version = version.as_str(),
                    actual_schema = actual,
                    expected_schema = expected,
                    "installed schedule uses an unsupported schema; rebuilding from snapshot"
                );
                remove_database(&data.database_path(&version))?;
                if !snapshot.is_file() {
                    return Err(ScheduleError::Io(std::io::Error::other(format!(
                        "snapshot for {} is missing; the next check will download it again",
                        version.as_str()
                    )))
                    .into());
                }
            }
            Err(error) => return Err(error.into()),
        }
    }

    let reader = match reader {
        Some(reader) => reader,
        None => {
            if data.import_failed(STATIC_FEED_URL)? {
                warn!(
                    version = version.as_str(),
                    "skipping static GTFS import: this exact content failed to import before; \
                     waiting for a new upstream file"
                );
                return Ok(());
            }
            let import_data = Arc::clone(&data);
            let import_version = version.clone();
            let import_snapshot = snapshot.clone();
            let imported = tokio::task::spawn_blocking(move || {
                let file = File::open(import_snapshot).map_err(ScheduleError::from)?;
                import_data.import_and_install(&import_version, file, ImportLimits::default())
            })
            .await;
            let summary = match imported {
                Ok(Ok(summary)) => summary,
                Ok(Err(error)) => {
                    remember_failure(&data);
                    return Err(error.into());
                }
                Err(error) => {
                    remember_failure(&data);
                    return Err(error.into());
                }
            };
            info!(
                version = version.as_str(),
                stops = summary.stops,
                patterns = summary.patterns,
                routes = summary.routes,
                trips = summary.trips,
                stop_times = summary.stop_times,
                "static GTFS schedule imported"
            );
            SqliteReader::open(data.database_path(&version)).await?
        }
    };

    data.activate(&version)?;
    drop(state.replace_schedule(reader));
    info!(version = version.as_str(), "static GTFS schedule activated");

    let prune_data = Arc::clone(&data);
    match tokio::task::spawn_blocking(move || prune_data.prune(keep_schedules)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => warn!(%error, "pruning old schedule data failed"),
        Err(error) => warn!(%error, "pruning old schedule data panicked"),
    }
    Ok(())
}

fn remember_failure(data: &DataDirectory) {
    if let Err(error) = data.mark_import_failed(STATIC_FEED_URL) {
        warn!(%error, "could not record the failed import");
    }
}

fn remove_database(path: &std::path::Path) -> Result<(), ScheduleError> {
    for suffix in ["", "-wal", "-shm"] {
        let mut candidate = path.as_os_str().to_os_string();
        candidate.push(suffix);
        match std::fs::remove_file(std::path::PathBuf::from(candidate)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

impl fmt::Display for RefreshError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Download(error) => write!(formatter, "{error}"),
            Self::Schedule(error) => write!(formatter, "{error}"),
            Self::Storage(error) => write!(formatter, "{error}"),
            Self::Worker(error) => write!(formatter, "GTFS import worker failed: {error}"),
        }
    }
}

impl std::error::Error for RefreshError {}

impl From<DownloadError> for RefreshError {
    fn from(value: DownloadError) -> Self {
        Self::Download(value)
    }
}
impl From<ScheduleError> for RefreshError {
    fn from(value: ScheduleError) -> Self {
        Self::Schedule(value)
    }
}
impl From<StorageError> for RefreshError {
    fn from(value: StorageError) -> Self {
        Self::Storage(value)
    }
}
impl From<tokio::task::JoinError> for RefreshError {
    fn from(value: tokio::task::JoinError) -> Self {
        Self::Worker(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_stays_within_ten_percent() {
        let interval = Duration::from_secs(7200);
        for nanos in [0, 1, 499_999, 500_000, 999_999, 123_456_789] {
            let delay = jittered(interval, UNIX_EPOCH + Duration::new(1, nanos));
            assert!(delay >= interval.mul_f64(0.9), "{delay:?}");
            assert!(delay <= interval.mul_f64(1.1), "{delay:?}");
        }
    }

    #[test]
    fn backoff_doubles_and_caps_at_the_interval() {
        let interval = Duration::from_secs(120 * 60);
        assert_eq!(backoff(1, interval), Duration::from_secs(300));
        assert_eq!(backoff(2, interval), Duration::from_secs(600));
        assert_eq!(backoff(3, interval), Duration::from_secs(1200));
        assert_eq!(backoff(10, interval), interval);
        assert_eq!(backoff(u32::MAX, interval), interval);
        assert_eq!(backoff(1, Duration::from_secs(60)), Duration::from_secs(60));
    }

    #[test]
    fn import_format_tracks_the_schema_version() {
        assert!(import_format().starts_with(&format!("v{SCHEMA_VERSION}")));
    }
}
