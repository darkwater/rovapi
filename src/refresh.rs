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
    gtfs::ImportLimits,
    schedule::{DataDirectory, Installation, ScheduleError, ScheduleVersion},
    sources::{
        fetch::{DEFAULT_LOGIN, Mirror},
        pipeline,
    },
    storage::{ImportSummary, SCHEMA_VERSION, StorageError},
};
const INITIAL_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// Import format label, derived from the storage schema so a schema bump can
/// never reuse an incompatible installed database.
fn import_format() -> String {
    format!("v{SCHEMA_VERSION}")
}

#[derive(Debug)]
pub enum RefreshError {
    Sources(String),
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
        let result = iteration.await;
        // A build allocates over a gigabyte on a blocking thread; glibc keeps
        // what it frees in that thread's arena, so without this the process
        // grows by about that much with every rebuild.
        if let Err(error) = tokio::task::spawn_blocking(return_freed_memory).await {
            warn!(%error, "returning freed memory panicked");
        }
        let delay = match result {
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

/// Asks the allocator to give the memory it holds freed back to the system,
/// logging how much that was.
fn return_freed_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        unsafe extern "C" {
            fn malloc_trim(pad: usize) -> std::ffi::c_int;
        }
        let before = held_memory_kilobytes();
        // SAFETY: malloc_trim only releases free pages; it takes no pointers
        // and is safe to call from any thread at any time.
        unsafe { malloc_trim(0) };
        if let (Some(before), Some(after)) = (before, held_memory_kilobytes())
            && before > after
        {
            info!(
                before_mb = before / 1024,
                after_mb = after / 1024,
                "returned freed memory to the system"
            );
        }
    }
}

/// The process's heap, in memory and swapped out, from `/proc`.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn held_memory_kilobytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let field = |key: &str| -> Option<u64> {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))?
            .trim()
            .trim_end_matches(" kB")
            .parse()
            .ok()
    };
    Some(field("RssAnon:")? + field("VmSwap:")?)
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
    let sources = data.root().join("sources");
    let mirror = Mirror::new(
        sources.join("ndov"),
        (DEFAULT_LOGIN.0.to_owned(), DEFAULT_LOGIN.1.to_owned()),
    )
    .map_err(|error| RefreshError::Sources(error.to_string()))?;
    info!("checking NDOV sources");
    let inputs = pipeline::update_mirror(&mirror, &sources)
        .await
        .map_err(|error| RefreshError::Sources(error.to_string()))?;
    let version =
        ScheduleVersion::parse(format!("ndov-{}-{}", import_format(), inputs.fingerprint))?;

    if data
        .active()?
        .is_some_and(|active| active.version == version)
        && state.has_schedule()
    {
        info!(version = version.as_str(), "schedule is up to date");
        return Ok(());
    }

    let installation = data
        .install_with(&version, async || {
            build_schedule(&data, inputs, &version).await
        })
        .await?;
    match installation {
        Installation::Skipped => return Ok(()),
        Installation::Reused => info!(
            version = version.as_str(),
            "schedule is already installed; reusing it"
        ),
        Installation::Imported(_) => {}
    }

    // Opened before activating, so a database that cannot be served never
    // becomes the active one.
    let reader = data.open_reader(&version).await?;
    data.activate(&version)?;
    drop(state.replace_schedule(reader));
    info!(version = version.as_str(), "schedule activated");

    let prune_data = Arc::clone(&data);
    if let Err(error) =
        tokio::task::spawn_blocking(move || prune_data.prune_logged(keep_schedules)).await
    {
        warn!(%error, "pruning old schedule data panicked");
    }
    Ok(())
}

/// Builds the feed for `version` from the mirrored sources and imports it,
/// unless these very sources failed to build before.
async fn build_schedule(
    data: &Arc<DataDirectory>,
    inputs: pipeline::Inputs,
    version: &ScheduleVersion,
) -> Result<Option<ImportSummary>, RefreshError> {
    if failed_build(data)?.as_deref() == Some(version.as_str()) {
        warn!(
            version = version.as_str(),
            "skipping build: these sources failed before; waiting for new ones"
        );
        return Ok(None);
    }
    let build_data = Arc::clone(data);
    let build_version = version.clone();
    let built = tokio::task::spawn_blocking(move || {
        build_and_install(&build_data, &inputs, &build_version)
    })
    .await?;
    // Only invalid data fails the same way every time; a full disk or a
    // lost connection deserves another attempt.
    if let Err(error) = &built
        && error.is_invalid_data()
    {
        remember_failed_build(data, version);
    }
    built.map(Some)
}

/// Builds a GTFS feed from the mirrored sources and imports it.
fn build_and_install(
    data: &DataDirectory,
    inputs: &pipeline::Inputs,
    version: &ScheduleVersion,
) -> Result<ImportSummary, RefreshError> {
    let work = data
        .root()
        .join("schedules")
        .join(format!(".{}.feed.building", version.as_str()));
    let feed = data
        .root()
        .join("schedules")
        .join(format!(".{}.gtfs.building", version.as_str()));
    // Removed however the build ends, including by a panic.
    let _cleanup = RemoveOnDrop(vec![work.clone(), feed.clone()]);
    let _ = std::fs::remove_dir_all(&work);
    let today = jiff::Zoned::now()
        .with_time_zone(crate::dutch_time::zone())
        .date();
    pipeline::build_feed(inputs, &work, &feed, version.as_str(), today)
        .map_err(|error| RefreshError::Sources(error.to_string()))
        .and_then(|summary| {
            info!(?summary, "built GTFS feed from NDOV sources");
            let file = File::open(&feed).map_err(ScheduleError::from)?;
            let summary = data.import_and_install(version, file, ImportLimits::large())?;
            info!(
                version = version.as_str(),
                %summary,
                "schedule imported"
            );
            Ok(summary)
        })
}

/// Deletes files or directories when dropped.
struct RemoveOnDrop(Vec<std::path::PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = std::fs::remove_dir_all(path);
            let _ = std::fs::remove_file(path);
        }
    }
}

impl RefreshError {
    /// Whether the sources themselves are unusable, so that retrying the
    /// same sources would fail again.
    fn is_invalid_data(&self) -> bool {
        let invalid = |error: &StorageError| {
            matches!(
                error,
                StorageError::Validation(_)
                    | StorageError::Gtfs(crate::gtfs::GtfsError::Csv { .. })
                    | StorageError::InvalidReference { .. }
            )
        };
        match self {
            Self::Schedule(ScheduleError::Storage(error)) | Self::Storage(error) => invalid(error),
            _ => false,
        }
    }
}

fn failed_build_path(data: &DataDirectory) -> std::path::PathBuf {
    data.root().join("state").join("failed-build")
}

fn failed_build(data: &DataDirectory) -> Result<Option<String>, ScheduleError> {
    match std::fs::read_to_string(failed_build_path(data)) {
        Ok(version) => Ok(Some(version.trim().to_owned())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn remember_failed_build(data: &DataDirectory, version: &ScheduleVersion) {
    let path = failed_build_path(data);
    let written = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, version.as_str()));
    if let Err(error) = written {
        warn!(%error, "could not record the failed build");
    }
}

impl fmt::Display for RefreshError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sources(error) => write!(formatter, "{error}"),
            Self::Schedule(error) => write!(formatter, "{error}"),
            Self::Storage(error) => write!(formatter, "{error}"),
            Self::Worker(error) => write!(formatter, "GTFS import worker failed: {error}"),
        }
    }
}

impl std::error::Error for RefreshError {}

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
