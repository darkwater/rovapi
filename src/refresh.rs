use std::{
    fmt,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    process::{ExitCode, ExitStatus, Stdio},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use tokio::{io::AsyncWriteExt, time::sleep};
use tracing::{error, info, warn};

use crate::{
    AppState,
    gtfs::ImportLimits,
    schedule::{DataDirectory, ScheduleError, ScheduleVersion},
    sources::{
        fetch::{DEFAULT_LOGIN, Mirror},
        pipeline,
    },
    storage::{ImportSummary, SCHEMA_VERSION, StorageError},
};
const INITIAL_BACKOFF: Duration = Duration::from_secs(5 * 60);

/// The subcommand the server starts its build worker with.
pub const BUILD_WORKER_COMMAND: &str = "build-worker";
/// Exit status of a build worker whose sources are invalid, so that the
/// server does not retry them.
const INVALID_DATA_EXIT: u8 = 3;
/// How much lower the build worker's priority is than the server's, so the
/// API stays responsive during a build.
const WORKER_NICENESS: std::ffi::c_int = 10;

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
    /// The build worker could not be started or given its inputs.
    Worker(std::io::Error),
    /// The build worker failed; it logged why.
    Build {
        status: ExitStatus,
        invalid_data: bool,
    },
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

    if data.is_installed(&version) {
        info!(
            version = version.as_str(),
            "schedule is already installed; reusing it"
        );
    } else if !build_schedule(&data, &inputs, &version).await? {
        return Ok(());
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

/// Builds the feed for `version` from the mirrored sources and installs it,
/// unless these very sources failed to build before; false when skipped.
async fn build_schedule(
    data: &DataDirectory,
    inputs: &pipeline::Inputs,
    version: &ScheduleVersion,
) -> Result<bool, RefreshError> {
    if failed_build(data)?.as_deref() == Some(version.as_str()) {
        warn!(
            version = version.as_str(),
            "skipping build: these sources failed before; waiting for new ones"
        );
        return Ok(false);
    }
    let built = build_in_worker(data, inputs, version).await;
    // Only invalid data fails the same way every time; a full disk or a
    // lost connection deserves another attempt.
    if let Err(error) = &built
        && error.is_invalid_data()
    {
        remember_failed_build(data, version);
    }
    built.map(|()| true)
}

/// Runs [`build_and_install`] in a child process, `rovapi build-worker`. A
/// build allocates around two gigabytes; in a process of its own all of it
/// goes back to the system when the build ends, instead of staying behind,
/// fragmented, in the server's heap.
async fn build_in_worker(
    data: &DataDirectory,
    inputs: &pipeline::Inputs,
    version: &ScheduleVersion,
) -> Result<(), RefreshError> {
    let input = serde_json::to_vec(inputs).map_err(|error| RefreshError::Worker(error.into()))?;
    let mut command = tokio::process::Command::new(own_executable().map_err(RefreshError::Worker)?);
    // Named like the server in ps and top, not `/proc/self/exe`.
    #[cfg(unix)]
    if let Some(name) = std::env::args_os().next() {
        command.arg0(name);
    }
    let mut child = command
        .arg(BUILD_WORKER_COMMAND)
        .arg(data.root())
        .arg(version.as_str())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        // Its log goes where the server's goes.
        .stderr(Stdio::inherit())
        // Stops the build when the server stops waiting for it, on shutdown.
        .kill_on_drop(true)
        .spawn()
        .map_err(RefreshError::Worker)?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let written = stdin.write_all(&input).await;
    drop(stdin);
    // A worker that failed before reading its input explains itself better
    // through its exit status and log than through the broken pipe.
    let status = child.wait().await.map_err(RefreshError::Worker)?;
    if !status.success() {
        return Err(RefreshError::Build {
            status,
            invalid_data: status.code() == Some(i32::from(INVALID_DATA_EXIT)),
        });
    }
    written.map_err(RefreshError::Worker)
}

/// The running executable, even when a newer build has replaced the file
/// since, so the worker always matches the server.
fn own_executable() -> std::io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    return Ok(PathBuf::from("/proc/self/exe"));
    #[cfg(not(target_os = "linux"))]
    return std::env::current_exe();
}

/// `rovapi build-worker <data directory> <version>`: builds and installs
/// `version` from the [`pipeline::Inputs`] on stdin, as JSON. The server
/// starts it while holding the data directory's lock; it is not for use by
/// hand.
pub fn build_worker(root: &Path, version: &str) -> ExitCode {
    lower_priority();
    let result = (|| -> Result<ImportSummary, RefreshError> {
        let version = ScheduleVersion::parse(version.to_owned())?;
        let mut input = Vec::new();
        std::io::stdin()
            .read_to_end(&mut input)
            .map_err(RefreshError::Worker)?;
        let inputs: pipeline::Inputs =
            serde_json::from_slice(&input).map_err(|error| RefreshError::Worker(error.into()))?;
        build_and_install(&DataDirectory::open_for_worker(root), &inputs, &version)
    })();
    match result {
        Ok(_) => ExitCode::SUCCESS,
        Err(error) => {
            error!(%error, "schedule build failed");
            if error.is_invalid_data() {
                ExitCode::from(INVALID_DATA_EXIT)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// Lowers this process's CPU (and so, by default, I/O) priority.
fn lower_priority() {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn nice(increment: std::ffi::c_int) -> std::ffi::c_int;
        }
        // SAFETY: nice takes no pointers and only changes this process's
        // priority. Failure leaves the worker at the server's priority, which
        // is merely less polite, so it is not checked.
        unsafe { nice(WORKER_NICENESS) };
    }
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
            Self::Build { invalid_data, .. } => *invalid_data,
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
            Self::Worker(error) => write!(formatter, "schedule build worker: {error}"),
            Self::Build { status, .. } => {
                write!(formatter, "schedule build worker failed ({status})")
            }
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
