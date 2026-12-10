use std::{
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    io::{BufReader, Read, Seek},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};

use crate::{
    download::DownloadValidators,
    fs_util::{sync_directory, write_json_atomic},
    gtfs::{GtfsArchive, ImportLimits},
    storage::{ImportSummary, SqliteReader, SqliteStore, StorageError},
};

const ACTIVE_FILE: &str = "active.json";
const LOCK_FILE: &str = ".rovapi.lock";
/// Lock file name used by older releases; stale copies are removed by `prune`.
const LEGACY_LOCK_FILE: &str = ".ovapi.lock";
const MAX_ACTIVE_FILE_BYTES: u64 = 4 * 1024;
const DOWNLOAD_STATE_FILE: &str = "static-feed.json";
const MAX_DOWNLOAD_STATE_BYTES: u64 = 16 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct DownloadState {
    url: String,
    validators: DownloadValidators,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    content_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schedule_version: Option<ScheduleVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    import_format: Option<String>,
    /// Content hash whose import failed; it is not retried until upstream
    /// publishes different content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failed_sha256: Option<String>,
}

impl DownloadState {
    fn has_import_format(&self, import_format: &str) -> bool {
        self.import_format.as_deref() == Some(import_format)
    }
}

/// How [`DataDirectory::install_with`] came by a schedule version.
#[derive(Debug)]
pub enum Installation {
    /// It was installed already; nothing was imported.
    Reused,
    Imported(ImportSummary),
    /// The import had nothing new to install (the feed did not change, or
    /// the build was skipped), so the version is not installed.
    Skipped,
}

/// What `DataDirectory::prune` removed.
#[derive(Debug, Default, Eq, PartialEq)]
pub struct PruneReport {
    pub removed: Vec<PathBuf>,
    pub bytes_freed: u64,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ScheduleVersion(String);

impl ScheduleVersion {
    pub fn parse(value: impl Into<String>) -> Result<Self, ScheduleError> {
        let value = value.into();
        let valid = !value.is_empty()
            && value.len() <= 128
            && value != "."
            && value != ".."
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'));
        if !valid {
            return Err(ScheduleError::InvalidVersion(value));
        }
        Ok(Self(value))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn database_filename(&self) -> String {
        format!("{}.sqlite", self.0)
    }
}

impl<'de> Deserialize<'de> for ScheduleVersion {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::parse(value).map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ActiveSchedule {
    pub version: ScheduleVersion,
    pub database: String,
}

pub struct DataDirectory {
    root: PathBuf,
    schedules: PathBuf,
    _lock: Option<File>,
}

#[derive(Debug)]
pub enum ScheduleError {
    AlreadyRunning,
    InvalidActiveFile(&'static str),
    InvalidDownloadState(&'static str),
    InvalidVersion(String),
    Io(std::io::Error),
    Metadata(serde_json::Error),
    MissingDatabase(PathBuf),
    Storage(StorageError),
    VersionExists(ScheduleVersion),
}

impl DataDirectory {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, ScheduleError> {
        let root = root.as_ref().to_path_buf();
        let schedules = root.join("schedules");
        fs::create_dir_all(&schedules)?;
        fs::create_dir_all(root.join("snapshots"))?;
        fs::create_dir_all(root.join("state"))?;

        let lock = lock_file(root.join(LOCK_FILE))?;

        Ok(Self {
            root,
            schedules,
            _lock: Some(lock),
        })
    }

    /// Opens an existing data directory without taking the exclusive lock or
    /// creating anything, so read-only commands work while the server runs.
    /// Callers must not use it to write.
    pub fn open_read_only(root: impl AsRef<Path>) -> Result<Self, ScheduleError> {
        let root = root.as_ref().to_path_buf();
        let schedules = root.join("schedules");
        Ok(Self {
            root,
            schedules,
            _lock: None,
        })
    }

    /// Opens a data directory for writing whose lock is held by the process
    /// that started this one: the server, for its build worker. The server
    /// runs one worker at a time and waits for it, so their writes do not
    /// overlap.
    pub fn open_for_worker(root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        let schedules = root.join("schedules");
        Self {
            root,
            schedules,
            _lock: None,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn staging_path(&self, version: &ScheduleVersion) -> PathBuf {
        self.schedules
            .join(format!(".{}.sqlite.building", version.as_str()))
    }

    pub fn database_path(&self, version: &ScheduleVersion) -> PathBuf {
        self.schedules.join(version.database_filename())
    }

    pub fn snapshot_path(&self, version: &ScheduleVersion) -> PathBuf {
        self.root
            .join("snapshots")
            .join(format!("{}.gtfs.zip", version.as_str()))
    }

    pub fn download_candidate_path(&self) -> PathBuf {
        self.root
            .join("snapshots")
            .join(".static-feed.candidate.zip")
    }

    pub fn install_snapshot(
        &self,
        candidate: &Path,
        version: &ScheduleVersion,
    ) -> Result<PathBuf, ScheduleError> {
        let destination = self.snapshot_path(version);
        if destination.is_file() {
            fs::remove_file(candidate)?;
            return Ok(destination);
        }
        fs::rename(candidate, &destination)?;
        sync_directory(&self.root.join("snapshots"))?;
        Ok(destination)
    }

    pub fn download_validators(&self, url: &str) -> Result<DownloadValidators, ScheduleError> {
        let Some(state) = self.download_state_for(url)? else {
            return Ok(DownloadValidators::default());
        };
        Ok(self.usable_validators(state))
    }

    /// Returns validators only when they are tied to locally usable content.
    pub fn verified_download_validators(
        &self,
        url: &str,
        import_format: &str,
    ) -> Result<DownloadValidators, ScheduleError> {
        let Some(state) = self.download_state_for(url)? else {
            return Ok(DownloadValidators::default());
        };
        if state.content_sha256.is_none()
            || state.schedule_version.is_none()
            || !state.has_import_format(import_format)
        {
            return Ok(DownloadValidators::default());
        }
        Ok(self.usable_validators(state))
    }

    /// A validator is only useful while the representation it refers to
    /// remains available locally. Otherwise force a full response.
    fn usable_validators(&self, state: DownloadState) -> DownloadValidators {
        let available = state
            .schedule_version
            .as_ref()
            .is_some_and(|version| self.is_available_locally(version));
        if state.content_sha256.is_some() && !available {
            return DownloadValidators::default();
        }
        state.validators
    }

    pub fn cached_download(
        &self,
        url: &str,
        import_format: &str,
    ) -> Result<Option<(ScheduleVersion, PathBuf)>, ScheduleError> {
        let Some(state) = self.download_state_for(url)? else {
            return Ok(None);
        };
        if !state.has_import_format(import_format) {
            return Ok(None);
        }
        let Some(version) = state.schedule_version else {
            return Ok(None);
        };
        let snapshot = self.snapshot_path(&version);
        Ok(self
            .is_available_locally(&version)
            .then_some((version, snapshot)))
    }

    /// Whether `version` can be served without downloading it again: its
    /// snapshot or its database is still here.
    fn is_available_locally(&self, version: &ScheduleVersion) -> bool {
        self.snapshot_path(version).is_file() || self.database_path(version).is_file()
    }

    /// After an import-format change, renames the last downloaded snapshot to
    /// the version label of the new format and keeps its HTTP validators, so
    /// the schedule can be rebuilt without downloading the feed again.
    pub fn relabel_snapshot(
        &self,
        url: &str,
        import_format: &str,
        version_for: impl FnOnce(&str) -> Result<ScheduleVersion, ScheduleError>,
    ) -> Result<Option<ScheduleVersion>, ScheduleError> {
        let Some(state) = self.download_state_for(url)? else {
            return Ok(None);
        };
        if state.has_import_format(import_format) {
            return Ok(None);
        }
        let (Some(sha256), Some(old_version)) = (state.content_sha256, state.schedule_version)
        else {
            return Ok(None);
        };
        let old_snapshot = self.snapshot_path(&old_version);
        if !old_snapshot.is_file() {
            return Ok(None);
        }
        let version = version_for(&sha256)?;
        if version != old_version {
            self.install_snapshot(&old_snapshot, &version)?;
        }
        self.save_download_state(url, state.validators, &sha256, &version, import_format)?;
        Ok(Some(version))
    }

    fn read_download_state(&self) -> Result<Option<DownloadState>, ScheduleError> {
        read_json_bounded(
            &self.root.join("state").join(DOWNLOAD_STATE_FILE),
            MAX_DOWNLOAD_STATE_BYTES,
            ScheduleError::InvalidDownloadState("feed download state is too large"),
        )
    }

    /// The download state, if it is about the feed at `url`.
    fn download_state_for(&self, url: &str) -> Result<Option<DownloadState>, ScheduleError> {
        Ok(self.read_download_state()?.filter(|state| state.url == url))
    }

    pub fn save_download_validators(
        &self,
        url: &str,
        validators: DownloadValidators,
    ) -> Result<(), ScheduleError> {
        self.write_download_state(DownloadState {
            url: url.to_owned(),
            validators,
            content_sha256: None,
            schedule_version: None,
            import_format: None,
            failed_sha256: None,
        })
    }

    pub fn save_download_state(
        &self,
        url: &str,
        validators: DownloadValidators,
        content_sha256: &str,
        schedule_version: &ScheduleVersion,
        import_format: &str,
    ) -> Result<(), ScheduleError> {
        // Keep the failure marker when the very same content is downloaded again.
        let failed_sha256 = self
            .read_download_state()
            .ok()
            .flatten()
            .and_then(|state| state.failed_sha256)
            .filter(|failed| failed == content_sha256);
        self.write_download_state(DownloadState {
            url: url.to_owned(),
            validators,
            content_sha256: Some(content_sha256.to_owned()),
            schedule_version: Some(schedule_version.clone()),
            import_format: Some(import_format.to_owned()),
            failed_sha256,
        })
    }

    /// Records that importing the content currently referenced by the download
    /// state failed, so identical content is not re-imported on every poll.
    pub fn mark_import_failed(&self, url: &str) -> Result<(), ScheduleError> {
        let Some(mut state) = self.download_state_for(url)? else {
            return Ok(());
        };
        state.failed_sha256 = state.content_sha256.clone();
        self.write_download_state(state)
    }

    /// True when the content the download state refers to already failed to
    /// import.
    pub fn import_failed(&self, url: &str) -> Result<bool, ScheduleError> {
        Ok(self.download_state_for(url)?.is_some_and(|state| {
            state.content_sha256.is_some() && state.failed_sha256 == state.content_sha256
        }))
    }

    fn write_download_state(&self, state: DownloadState) -> Result<(), ScheduleError> {
        write_json_atomic(&self.root.join("state").join(DOWNLOAD_STATE_FILE), &state)?;
        Ok(())
    }

    pub fn is_installed(&self, version: &ScheduleVersion) -> bool {
        self.database_path(version).is_file()
    }

    /// Installs `version` unless it already is, by running `import`, which
    /// obtains the feed (from a snapshot, a download or a build) and imports
    /// it, or returns `None` when there is nothing to import. Activating the
    /// version is left to the caller, which may want to open it first.
    pub async fn install_with<E>(
        &self,
        version: &ScheduleVersion,
        import: impl AsyncFnOnce() -> Result<Option<ImportSummary>, E>,
    ) -> Result<Installation, E> {
        if self.is_installed(version) {
            return Ok(Installation::Reused);
        }
        Ok(match import().await? {
            Some(summary) => Installation::Imported(summary),
            None => Installation::Skipped,
        })
    }

    /// Imports a GTFS ZIP into a new immutable schedule version and activates it.
    ///
    /// Failed imports remove their private staging database and SQLite sidecars,
    /// so the same version can be retried after correcting the feed.
    pub fn import_and_activate<R: Read + Seek>(
        &self,
        version: &ScheduleVersion,
        reader: R,
        limits: ImportLimits,
    ) -> Result<(ActiveSchedule, ImportSummary), ScheduleError> {
        let summary = self.import_and_install(version, reader, limits)?;
        let active = self.activate(version)?;
        Ok((active, summary))
    }

    /// Imports a GTFS ZIP and installs it without changing the active schedule.
    pub fn import_and_install<R: Read + Seek>(
        &self,
        version: &ScheduleVersion,
        reader: R,
        limits: ImportLimits,
    ) -> Result<ImportSummary, ScheduleError> {
        if self.database_path(version).exists() {
            return Err(ScheduleError::VersionExists(version.clone()));
        }

        let staging = self.staging_path(version);
        remove_staging_files(&staging)?;
        let mut staging_guard = StagingGuard::new(staging.clone());
        let mut archive = GtfsArchive::open(reader, limits).map_err(StorageError::from)?;
        let mut store = SqliteStore::create(&staging)?;
        let summary = store.import_gtfs(&mut archive)?;
        store.set_metadata("schedule_version", version.as_str())?;
        let imported_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .to_string();
        store.set_metadata("imported_at_unix", &imported_at_unix)?;
        store.prepare_for_activation()?;
        self.install(version)?;
        staging_guard.disarm();
        Ok(summary)
    }

    /// Moves a finalized staging database into place and activates it.
    pub fn install_and_activate(
        &self,
        version: &ScheduleVersion,
    ) -> Result<ActiveSchedule, ScheduleError> {
        self.install(version)?;
        self.activate(version)
    }

    /// Moves a finalized staging database into its immutable installed path.
    pub fn install(&self, version: &ScheduleVersion) -> Result<(), ScheduleError> {
        let staging = self.staging_path(version);
        if !staging.is_file() {
            return Err(ScheduleError::MissingDatabase(staging));
        }
        let database = self.database_path(version);
        if database.exists() {
            return Err(ScheduleError::VersionExists(version.clone()));
        }
        fs::rename(&staging, &database)?;
        sync_directory(&self.schedules)?;
        Ok(())
    }

    pub fn activate(&self, version: &ScheduleVersion) -> Result<ActiveSchedule, ScheduleError> {
        let database_path = self.database_path(version);
        if !database_path.is_file() {
            return Err(ScheduleError::MissingDatabase(database_path));
        }
        // Opening verifies that the schema is supported before publishing it.
        drop(SqliteStore::open_read_only(&database_path)?);

        let active = ActiveSchedule {
            version: version.clone(),
            database: version.database_filename(),
        };
        write_json_atomic(&self.root.join(ACTIVE_FILE), &active)?;
        Ok(active)
    }

    pub fn active(&self) -> Result<Option<ActiveSchedule>, ScheduleError> {
        let Some(active) = read_json_bounded::<ActiveSchedule>(
            &self.root.join(ACTIVE_FILE),
            MAX_ACTIVE_FILE_BYTES,
            ScheduleError::InvalidActiveFile("active metadata is too large"),
        )?
        else {
            return Ok(None);
        };
        let expected = active.version.database_filename();
        if active.database != expected {
            return Err(ScheduleError::InvalidActiveFile(
                "database filename does not match version",
            ));
        }
        if !self.schedules.join(&active.database).is_file() {
            return Err(ScheduleError::MissingDatabase(
                self.schedules.join(&active.database),
            ));
        }
        Ok(Some(active))
    }

    /// Opens the installed database of `version` for serving.
    pub async fn open_reader(
        &self,
        version: &ScheduleVersion,
    ) -> Result<SqliteReader, StorageError> {
        SqliteReader::open(self.database_path(version)).await
    }

    /// Opens the active schedule for serving, if there is one.
    pub async fn open_active(
        &self,
    ) -> Result<Option<(ActiveSchedule, SqliteReader)>, ScheduleError> {
        let Some(active) = self.active()? else {
            return Ok(None);
        };
        let reader = self.open_reader(&active.version).await?;
        Ok(Some((active, reader)))
    }

    pub fn installed_versions(&self) -> Result<Vec<ScheduleVersion>, ScheduleError> {
        let mut versions: Vec<_> = self
            .scan_schedules()?
            .databases
            .into_iter()
            .map(|(version, _)| version)
            .collect();
        versions.sort_by(|left, right| left.as_str().cmp(right.as_str()));
        Ok(versions)
    }

    fn scan_schedules(&self) -> Result<ScheduleFiles, ScheduleError> {
        let mut files = ScheduleFiles::default();
        let entries = match fs::read_dir(&self.schedules) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(files),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') && name.contains(".sqlite.building") {
                files.staging.push(entry.path());
            } else if let Some(value) = name.strip_suffix(".sqlite")
                && let Ok(version) = ScheduleVersion::parse(value)
            {
                files.databases.push((version, entry.path()));
            }
        }
        Ok(files)
    }
}

/// What the schedules directory holds.
#[derive(Default)]
struct ScheduleFiles {
    /// Installed databases, by version.
    databases: Vec<(ScheduleVersion, PathBuf)>,
    /// Staging databases and their sidecars, left by interrupted imports.
    staging: Vec<PathBuf>,
}

impl DataDirectory {
    /// Applies the retention policy: keeps the active database plus the newest
    /// `keep_schedules - 1` other installed databases (by mtime), the snapshot
    /// of the active version and the one referenced by the download state, and
    /// removes everything else that is regenerable (stale staging files, the
    /// download candidate and its `.part`, and the legacy lock file).
    ///
    /// Must only run while no import or download is in flight.
    pub fn prune(&self, keep_schedules: usize) -> Result<PruneReport, ScheduleError> {
        let keep_schedules = keep_schedules.max(1);
        let active = self.active()?.map(|active| active.version);
        let referenced = self
            .read_download_state()
            .ok()
            .flatten()
            .and_then(|state| state.schedule_version);
        let mut report = PruneReport::default();

        // Schedule databases.
        let schedules = self.scan_schedules()?;
        let mut others = Vec::new();
        for (version, path) in schedules.databases {
            if active.as_ref() != Some(&version) {
                let modified = fs::metadata(path)?
                    .modified()
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                others.push((modified, version));
            }
        }
        others.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| right.1.as_str().cmp(left.1.as_str()))
        });
        let spare = if active.is_some() {
            keep_schedules - 1
        } else {
            keep_schedules
        };
        for (_, version) in others.into_iter().skip(spare) {
            for path in sqlite_files(&self.database_path(&version)) {
                remove_counted(&path, &mut report)?;
            }
        }
        for path in schedules.staging {
            remove_counted(&path, &mut report)?;
        }

        // Snapshots.
        let snapshots = self.root.join("snapshots");
        let keep_snapshots: Vec<PathBuf> = active
            .iter()
            .chain(referenced.iter())
            .map(|version| self.snapshot_path(version))
            .collect();
        for entry in fs::read_dir(&snapshots)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let path = entry.path();
            let orphan = name == ".static-feed.candidate.zip"
                || name == ".static-feed.candidate.zip.part"
                || name.ends_with(".gtfs.zip.part");
            let stale_snapshot = name.ends_with(".gtfs.zip") && !keep_snapshots.contains(&path);
            if orphan || stale_snapshot {
                remove_counted(&path, &mut report)?;
            }
        }

        remove_counted(&self.root.join(LEGACY_LOCK_FILE), &mut report)?;

        if !report.removed.is_empty() {
            tracing::info!(
                files = report.removed.len(),
                bytes_freed = report.bytes_freed,
                "pruned old schedule data"
            );
            for path in &report.removed {
                tracing::info!(path = %path.display(), "removed");
            }
        }
        Ok(report)
    }

    /// [`prune`](Self::prune) for after an activation, which already
    /// succeeded: a failure is logged, not returned.
    pub fn prune_logged(&self, keep_schedules: usize) {
        if let Err(error) = self.prune(keep_schedules) {
            tracing::warn!(%error, "pruning old schedule data failed");
        }
    }
}

fn remove_counted(path: &Path, report: &mut PruneReport) -> Result<(), std::io::Error> {
    let size = match fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    match fs::remove_file(path) {
        Ok(()) => {
            report.bytes_freed += size;
            report.removed.push(path.to_owned());
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

struct StagingGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let _ = remove_staging_files(&self.path);
    }
}

fn remove_staging_files(path: &Path) -> Result<(), std::io::Error> {
    for candidate in sqlite_files(path) {
        match fs::remove_file(candidate) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// A SQLite database and the sidecar files it may leave next to it.
fn sqlite_files(database: &Path) -> [PathBuf; 3] {
    ["", "-wal", "-shm"].map(|suffix| {
        let mut path = database.as_os_str().to_os_string();
        path.push(suffix);
        PathBuf::from(path)
    })
}

/// Reads a small JSON state file, or `None` when there is none. A file over
/// `max_bytes` is refused with `too_large` before it is parsed.
fn read_json_bounded<T: DeserializeOwned>(
    path: &Path,
    max_bytes: u64,
    too_large: ScheduleError,
) -> Result<Option<T>, ScheduleError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if file.metadata()?.len() > max_bytes {
        return Err(too_large);
    }
    Ok(Some(serde_json::from_reader(BufReader::new(file))?))
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyRunning => {
                write!(formatter, "the ROVAPI data directory is already in use")
            }
            Self::InvalidActiveFile(message) => {
                write!(formatter, "invalid active schedule metadata: {message}")
            }
            Self::InvalidDownloadState(message) => {
                write!(formatter, "invalid feed download state: {message}")
            }
            Self::InvalidVersion(version) => {
                write!(formatter, "invalid schedule version {version:?}")
            }
            Self::Io(error) => write!(formatter, "schedule data I/O error: {error}"),
            Self::Metadata(error) => write!(formatter, "invalid schedule metadata: {error}"),
            Self::MissingDatabase(path) => {
                write!(
                    formatter,
                    "schedule database does not exist: {}",
                    path.display()
                )
            }
            Self::Storage(error) => write!(formatter, "invalid schedule database: {error}"),
            Self::VersionExists(version) => write!(
                formatter,
                "schedule version {:?} is already installed",
                version.as_str()
            ),
        }
    }
}

fn lock_file(path: PathBuf) -> Result<File, ScheduleError> {
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => Err(ScheduleError::AlreadyRunning),
        Err(TryLockError::Error(error)) => Err(ScheduleError::Io(error)),
    }
}

impl std::error::Error for ScheduleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Metadata(error) => Some(error),
            Self::Storage(error) => Some(error),
            _ => None,
        }
    }
}

impl From<std::io::Error> for ScheduleError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for ScheduleError {
    fn from(error: serde_json::Error) -> Self {
        Self::Metadata(error)
    }
}

impl From<StorageError> for ScheduleError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Cursor, Write},
        sync::atomic::{AtomicU64, Ordering},
    };

    use zip::{ZipWriter, write::SimpleFileOptions};

    use super::*;

    static SEQUENCE: AtomicU64 = AtomicU64::new(0);

    fn gtfs(stop_time_stop_id: &str) -> Cursor<Vec<u8>> {
        let stop_times = format!(
            "trip_id,arrival_time,departure_time,stop_id,stop_sequence\ntrip-1,10:00:00,10:01:00,{stop_time_stop_id},1\n"
        );
        let files = [
            (
                "agency.txt",
                "agency_id,agency_name,agency_url,agency_timezone\nNL,Example,https://example.nl,Europe/Amsterdam\n",
            ),
            (
                "stops.txt",
                "stop_id,stop_name,stop_lat,stop_lon\nstop-1,Centraal,52.0907,5.1214\n",
            ),
            (
                "routes.txt",
                "route_id,agency_id,route_short_name,route_type\nroute-1,NL,8,3\n",
            ),
            (
                "trips.txt",
                "route_id,service_id,trip_id\nroute-1,weekday,trip-1\n",
            ),
            (
                "calendar.txt",
                "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nweekday,1,1,1,1,1,0,0,20260901,20260930\n",
            ),
        ];
        let mut output = Cursor::new(Vec::new());
        {
            let mut writer = ZipWriter::new(&mut output);
            for (name, contents) in files {
                writer
                    .start_file(name, SimpleFileOptions::default())
                    .unwrap();
                writer.write_all(contents.as_bytes()).unwrap();
            }
            writer
                .start_file("stop_times.txt", SimpleFileOptions::default())
                .unwrap();
            writer.write_all(stop_times.as_bytes()).unwrap();
            writer.finish().unwrap();
        }
        output.set_position(0);
        output
    }

    struct TempDirectory(PathBuf);

    impl TempDirectory {
        fn new() -> Self {
            let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
            Self(
                std::env::temp_dir().join(format!("rovapi-data-{}-{sequence}", std::process::id())),
            )
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn installs_and_recovers_an_active_schedule() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        let version = ScheduleVersion::parse("2026-09-28T120000Z").unwrap();
        SqliteStore::create(data.staging_path(&version))
            .unwrap()
            .prepare_for_activation()
            .unwrap();

        let installed = data.install_and_activate(&version).unwrap();
        assert_eq!(installed.version, version);
        assert_eq!(data.active().unwrap(), Some(installed));
        assert!(data.database_path(&version).is_file());
        assert!(!data.staging_path(&version).exists());
    }

    #[test]
    fn imports_and_activates_gtfs_without_leaving_staging_files() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        let version = ScheduleVersion::parse("2026-09-28").unwrap();

        let (active, summary) = data
            .import_and_activate(&version, gtfs("stop-1"), ImportLimits::default())
            .unwrap();

        assert_eq!(active.version, version);
        assert_eq!(summary.rows.stop_times, 1);
        assert!(data.database_path(&version).is_file());
        assert!(!data.staging_path(&version).exists());
        assert_eq!(data.installed_versions().unwrap(), vec![version.clone()]);
        assert_eq!(data.active().unwrap(), Some(active));
        let store = SqliteStore::open_read_only(data.database_path(&version)).unwrap();
        let metadata = store.schedule_metadata().unwrap();
        assert_eq!(metadata.schedule_version.as_deref(), Some("2026-09-28"));
        assert!(metadata.imported_at.is_some());
    }

    #[test]
    fn refuses_to_import_an_installed_version_again() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        let version = ScheduleVersion::parse("2026-09-28").unwrap();
        data.import_and_install(&version, gtfs("stop-1"), ImportLimits::default())
            .unwrap();

        let again = data.import_and_install(&version, gtfs("stop-1"), ImportLimits::default());

        assert!(
            matches!(again, Err(ScheduleError::VersionExists(existing)) if existing == version)
        );
    }

    #[test]
    fn failed_import_removes_staging_database() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        let version = ScheduleVersion::parse("invalid-feed").unwrap();

        let result =
            data.import_and_activate(&version, gtfs("missing-stop"), ImportLimits::default());

        assert!(matches!(
            result,
            Err(ScheduleError::Storage(StorageError::Validation(_)))
        ));
        assert!(!data.staging_path(&version).exists());
        assert!(!data.database_path(&version).exists());
    }

    #[test]
    fn persists_download_validators_per_feed_url() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        let validators = DownloadValidators {
            etag: Some("\"version-1\"".to_owned()),
            last_modified: Some("Mon, 28 Sep 2026 10:00:00 GMT".to_owned()),
        };

        data.save_download_validators("https://example.nl/gtfs.zip", validators.clone())
            .unwrap();

        assert_eq!(
            data.download_validators("https://example.nl/gtfs.zip")
                .unwrap(),
            validators
        );
        assert_eq!(
            data.download_validators("https://other.example/gtfs.zip")
                .unwrap(),
            DownloadValidators::default()
        );
    }

    #[test]
    fn relabels_the_downloaded_snapshot_for_a_new_import_format() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        let url = "https://example.nl/gtfs.zip";
        let validators = DownloadValidators {
            etag: Some("\"abc\"".to_owned()),
            last_modified: None,
        };
        let old = ScheduleVersion::parse("nl-v6-abc").unwrap();
        fs::write(data.snapshot_path(&old), b"zip").unwrap();
        data.save_download_state(url, validators.clone(), "abc", &old, "v6")
            .unwrap();

        let relabel = |format: &'static str| {
            data.relabel_snapshot(url, format, |sha| {
                ScheduleVersion::parse(format!("nl-{format}-{sha}"))
            })
            .unwrap()
        };
        let new = relabel("v7").unwrap();
        assert_eq!(new.as_str(), "nl-v7-abc");
        assert!(!data.snapshot_path(&old).exists());
        assert_eq!(fs::read(data.snapshot_path(&new)).unwrap(), b"zip");
        assert_eq!(
            data.verified_download_validators(url, "v7").unwrap(),
            validators
        );
        assert_eq!(
            data.cached_download(url, "v7").unwrap(),
            Some((new.clone(), data.snapshot_path(&new)))
        );
        // Already current: nothing to do.
        assert_eq!(relabel("v7"), None);
    }

    fn touch_database(data: &DataDirectory, name: &str, age_secs: u64) -> ScheduleVersion {
        let version = ScheduleVersion::parse(name).unwrap();
        let path = data.database_path(&version);
        let file = File::create(&path).unwrap();
        file.set_modified(SystemTime::now() - std::time::Duration::from_secs(age_secs))
            .unwrap();
        version
    }

    #[test]
    fn prune_keeps_active_newest_and_referenced_snapshots() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        // The active schedule is the oldest by mtime but must survive.
        let active = ScheduleVersion::parse("active").unwrap();
        SqliteStore::create(data.staging_path(&active))
            .unwrap()
            .prepare_for_activation()
            .unwrap();
        data.install_and_activate(&active).unwrap();
        File::options()
            .write(true)
            .open(data.database_path(&active))
            .unwrap()
            .set_modified(SystemTime::now() - std::time::Duration::from_secs(1000))
            .unwrap();
        let newer = touch_database(&data, "newer", 10);
        let older = touch_database(&data, "older", 500);

        let referenced = ScheduleVersion::parse("referenced").unwrap();
        for version in [&active, &referenced, &newer] {
            fs::write(data.snapshot_path(version), b"zip").unwrap();
        }
        data.save_download_state(
            "https://example.nl/gtfs.zip",
            DownloadValidators::default(),
            "abc",
            &referenced,
            "v1",
        )
        .unwrap();
        fs::write(data.download_candidate_path(), b"candidate").unwrap();
        let mut part = data.download_candidate_path().into_os_string();
        part.push(".part");
        fs::write(&part, b"part").unwrap();
        fs::write(data.staging_path(&older), b"staging").unwrap();
        fs::write(temporary.0.join(LEGACY_LOCK_FILE), b"").unwrap();

        let report = data.prune(2).unwrap();

        assert!(data.database_path(&active).is_file());
        assert!(data.database_path(&newer).is_file());
        assert!(!data.database_path(&older).exists());
        assert!(!data.staging_path(&older).exists());
        assert!(data.snapshot_path(&active).is_file());
        assert!(data.snapshot_path(&referenced).is_file());
        assert!(!data.snapshot_path(&newer).exists());
        assert!(!data.download_candidate_path().exists());
        assert!(!PathBuf::from(&part).exists());
        assert!(!temporary.0.join(LEGACY_LOCK_FILE).exists());
        assert_eq!(report.removed.len(), 6);
        assert!(report.bytes_freed > 0);
        assert_eq!(data.active().unwrap().unwrap().version, active);
        // Idempotent.
        assert_eq!(data.prune(2).unwrap(), PruneReport::default());
    }

    #[test]
    fn prune_with_keep_one_retains_only_the_active_database() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        let active = ScheduleVersion::parse("active").unwrap();
        SqliteStore::create(data.staging_path(&active))
            .unwrap()
            .prepare_for_activation()
            .unwrap();
        data.install_and_activate(&active).unwrap();
        let other = touch_database(&data, "other", 1);

        data.prune(0).unwrap();

        assert!(data.database_path(&active).is_file());
        assert!(!data.database_path(&other).exists());
    }

    #[test]
    fn failed_import_marker_survives_redownload_of_same_content_only() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        let url = "https://example.nl/gtfs.zip";
        let version = ScheduleVersion::parse("nl-v1-abc").unwrap();
        data.save_download_state(url, DownloadValidators::default(), "abc", &version, "v1")
            .unwrap();
        assert!(!data.import_failed(url).unwrap());
        data.mark_import_failed(url).unwrap();
        assert!(data.import_failed(url).unwrap());
        data.save_download_state(url, DownloadValidators::default(), "abc", &version, "v1")
            .unwrap();
        assert!(data.import_failed(url).unwrap());
        let next = ScheduleVersion::parse("nl-v1-def").unwrap();
        data.save_download_state(url, DownloadValidators::default(), "def", &next, "v1")
            .unwrap();
        assert!(!data.import_failed(url).unwrap());
    }

    #[test]
    fn read_only_open_works_while_the_directory_is_locked() {
        let temporary = TempDirectory::new();
        let _writer = DataDirectory::open(&temporary.0).unwrap();
        let reader = DataDirectory::open_read_only(&temporary.0).unwrap();
        assert!(reader.installed_versions().unwrap().is_empty());
        assert!(reader.active().unwrap().is_none());
    }

    #[test]
    fn prevents_two_writers_for_one_data_directory() {
        let temporary = TempDirectory::new();
        let _first = DataDirectory::open(&temporary.0).unwrap();
        assert!(matches!(
            DataDirectory::open(&temporary.0),
            Err(ScheduleError::AlreadyRunning)
        ));
    }

    #[test]
    fn rejects_versions_that_could_escape_the_schedule_directory() {
        for version in ["", ".", "..", "../escape", "with/slash", "white space"] {
            assert!(ScheduleVersion::parse(version).is_err(), "{version:?}");
        }
    }

    #[test]
    fn rejects_unsafe_versions_in_active_metadata() {
        let temporary = TempDirectory::new();
        let data = DataDirectory::open(&temporary.0).unwrap();
        fs::write(
            temporary.0.join(ACTIVE_FILE),
            r#"{"version":"../escape","database":"../escape.sqlite"}"#,
        )
        .unwrap();

        assert!(matches!(data.active(), Err(ScheduleError::Metadata(_))));
    }
}
