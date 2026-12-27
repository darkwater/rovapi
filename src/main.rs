use std::{
    env,
    error::Error,
    ffi::OsStr,
    fs::File,
    io,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};

use rovapi::{
    AppState, Config,
    download::{DownloadOutcome, DownloadValidators, FeedDownloader},
    gtfs::ImportLimits,
    refresh::{BUILD_WORKER_COMMAND, build_worker, run_static_refresh},
    router,
    schedule::{DataDirectory, Installation, ScheduleError, ScheduleVersion},
    storage::{ImportSummary, StorageError},
};
use tokio::net::TcpListener;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Maximum time in-flight HTTP connections get to drain after a shutdown signal.
const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time to wait for runtime tasks (including blocking imports, which
/// cannot be cancelled) once the server has stopped.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest feed `fetch` downloads.
const MAX_FEED_BYTES: u64 = 1024 * 1024 * 1024;

/// glibc's allocator fragments under the realtime feeds' churn across many
/// threads and keeps what it fragments; jemalloc returns freed pages to the
/// system within seconds.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

fn main() -> Result<ExitCode, Box<dyn Error>> {
    init_tracing();
    let command = command_from_args()?;
    // The build worker is synchronous and needs no runtime.
    if let Command::BuildWorker {
        data_directory,
        version,
    } = command
    {
        return Ok(build_worker(&data_directory, &version));
    }
    // `#[tokio::main]` would wait for running spawn_blocking imports (minutes)
    // on shutdown, so the runtime is built by hand and given a deadline.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(run(command));
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    result.map(|()| ExitCode::SUCCESS)
}

async fn run(command: Command) -> Result<(), Box<dyn Error>> {
    match command {
        Command::BuildWorker { .. } => unreachable!("handled before the runtime starts"),
        Command::Serve => serve().await,
        Command::Import { gtfs_zip, version } => import(&gtfs_zip, version),
        Command::Fetch { url, version } => fetch(&url, version).await,
        Command::Activate { version } => activate(version),
        Command::Prune => prune(),
        Command::Versions => print_versions(),
        Command::Status => print_status().await,
        Command::Help => {
            print_usage();
            Ok(())
        }
    }
}

/// Opens the data directory for writing, which fails while the server runs.
fn open_data_directory() -> Result<DataDirectory, ScheduleError> {
    DataDirectory::open(Config::data_directory_from_env())
}

/// Opens the data directory for reading; this works while the server holds
/// the lock.
fn open_data_directory_read_only() -> Result<DataDirectory, ScheduleError> {
    DataDirectory::open_read_only(Config::data_directory_from_env())
}

/// Applies the retention policy after a successful activation. Failures are
/// logged only: the activation itself already succeeded.
fn prune_after_activation(data_directory: &DataDirectory) {
    match Config::keep_schedules_from_env() {
        Ok(keep) => data_directory.prune_logged(keep),
        Err(error) => warn!(%error, "skipping prune"),
    }
}

/// `rovapi import`: imports a GTFS ZIP as a new version and activates it.
fn import(gtfs_zip: &Path, version: String) -> Result<(), Box<dyn Error>> {
    let version = ScheduleVersion::parse(version)?;
    let data_directory = open_data_directory()?;
    let file = File::open(gtfs_zip)?;
    info!(path = %gtfs_zip.display(), version = version.as_str(), "importing GTFS schedule");
    let (active, summary) =
        data_directory.import_and_activate(&version, file, ImportLimits::default())?;
    info!(
        version = active.version.as_str(),
        %summary,
        "GTFS schedule imported and activated"
    );
    prune_after_activation(&data_directory);
    Ok(())
}

/// `rovapi fetch`: activates `version`, downloading and importing the feed
/// at `url` unless the version or its snapshot is already here.
async fn fetch(url: &str, version: String) -> Result<(), Box<dyn Error>> {
    let version = ScheduleVersion::parse(version)?;
    let data_directory = open_data_directory()?;
    let snapshot = data_directory.snapshot_path(&version);

    let mut validators = None;
    let installation = data_directory
        .install_with(&version, async || {
            if snapshot.is_file() {
                info!(
                    %url,
                    version = version.as_str(),
                    path = %snapshot.display(),
                    "resuming GTFS import from existing snapshot"
                );
            } else {
                let previous = data_directory.download_validators(url)?;
                let Some(downloaded) = download_feed(url, &snapshot, &previous).await? else {
                    return Ok(None);
                };
                validators = Some(downloaded);
            }
            import_snapshot(&data_directory, &version, &snapshot).map(Some)
        })
        .await?;

    let summary = match installation {
        Installation::Skipped => return Ok(()),
        Installation::Reused => None,
        Installation::Imported(summary) => Some(summary),
    };
    let active = data_directory.activate(&version)?;
    if let Some(validators) = validators {
        data_directory.save_download_validators(url, validators)?;
    }
    match summary {
        Some(summary) => info!(
            version = active.version.as_str(),
            %summary,
            "GTFS schedule imported and activated"
        ),
        None => info!(
            version = active.version.as_str(),
            path = %data_directory.database_path(&version).display(),
            "existing GTFS schedule activated"
        ),
    }
    prune_after_activation(&data_directory);
    Ok(())
}

/// Downloads the feed at `url` to `destination`, unless it has not changed
/// since `previous`; returns the new validators.
async fn download_feed(
    url: &str,
    destination: &Path,
    previous: &DownloadValidators,
) -> Result<Option<DownloadValidators>, Box<dyn Error>> {
    info!(%url, "checking GTFS feed");
    let downloader = FeedDownloader::new(MAX_FEED_BYTES)?;
    match downloader.download(url, destination, previous).await? {
        DownloadOutcome::NotModified => {
            info!(%url, "GTFS feed has not changed");
            Ok(None)
        }
        DownloadOutcome::Downloaded(downloaded) => {
            info!(%url, bytes = downloaded.bytes, path = %destination.display(), "GTFS feed downloaded");
            Ok(Some(downloaded.validators))
        }
    }
}

fn import_snapshot(
    data_directory: &DataDirectory,
    version: &ScheduleVersion,
    snapshot: &Path,
) -> Result<ImportSummary, Box<dyn Error>> {
    let file = File::open(snapshot)?;
    Ok(data_directory.import_and_install(version, file, ImportLimits::default())?)
}

/// `rovapi activate`: switches to an installed version.
fn activate(version: String) -> Result<(), Box<dyn Error>> {
    let version = ScheduleVersion::parse(version)?;
    let data_directory = open_data_directory()?;
    let active = data_directory.activate(&version)?;
    info!(
        version = active.version.as_str(),
        path = %data_directory.database_path(&version).display(),
        "GTFS schedule activated"
    );
    prune_after_activation(&data_directory);
    Ok(())
}

/// `rovapi prune`: applies the retention policy now.
fn prune() -> Result<(), Box<dyn Error>> {
    let data_directory = open_data_directory()?;
    let report = data_directory.prune(Config::keep_schedules_from_env()?)?;
    println!(
        "removed {} files, freed {} bytes",
        report.removed.len(),
        report.bytes_freed
    );
    Ok(())
}

/// `rovapi versions`: lists the installed versions.
fn print_versions() -> Result<(), Box<dyn Error>> {
    let data_directory = open_data_directory_read_only()?;
    let active = data_directory.active()?.map(|active| active.version);
    for version in data_directory.installed_versions()? {
        let marker = if active.as_ref() == Some(&version) {
            "active"
        } else {
            "installed"
        };
        println!("{}\t{marker}", version.as_str());
    }
    Ok(())
}

/// `rovapi status`: prints the active schedule and its metadata as JSON.
async fn print_status() -> Result<(), Box<dyn Error>> {
    let data_directory = open_data_directory_read_only()?;
    let Some((active, reader)) = data_directory.open_active().await? else {
        println!("null");
        return Ok(());
    };
    let metadata = reader.run(|store| store.schedule_metadata()).await?;
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "active": active,
            "metadata": metadata,
        }))?
    );
    Ok(())
}

/// Opens the active schedule to start serving with. A missing or outdated
/// database is not fatal: the refresh loop rebuilds it in the background.
async fn initial_state(data_directory: &DataDirectory) -> Result<AppState, ScheduleError> {
    match data_directory.open_active().await {
        Ok(Some((active, reader))) => {
            info!(
                version = active.version.as_str(),
                path = %data_directory.database_path(&active.version).display(),
                "loaded schedule"
            );
            Ok(AppState::with_schedule(reader))
        }
        Ok(None) => {
            info!(path = %data_directory.root().display(), "no active schedule found");
            Ok(AppState::new())
        }
        Err(ScheduleError::MissingDatabase(path)) => {
            warn!(path = %path.display(), "active schedule database is missing; waiting for a refresh");
            Ok(AppState::new())
        }
        Err(ScheduleError::Storage(StorageError::UnsupportedSchema { actual, expected })) => {
            warn!(
                actual_schema = actual,
                expected_schema = expected,
                "active schedule uses an unsupported schema; rebuilding in background"
            );
            // The refresh loop sees the same unsupported schema and
            // rebuilds from the snapshot (or downloads it again).
            Ok(AppState::new())
        }
        Err(error) => Err(error),
    }
}

/// `rovapi` without a command: serves the API until a shutdown signal.
async fn serve() -> Result<(), Box<dyn Error>> {
    let config = Config::from_env()?;
    let data_directory = Arc::new(DataDirectory::open(&config.data_directory)?);
    // Cleans up staging files and downloads orphaned by a killed process.
    data_directory.prune_logged(config.keep_schedules);
    let mut state = initial_state(&data_directory).await?;
    let mut realtime_tasks = Vec::new();
    if !config.realtime_feeds.is_empty() {
        let realtime = Arc::new(rovapi::realtime::state::RealtimeState::new());
        state = state.with_realtime(Arc::clone(&realtime));
        let checkpoint = config.data_directory.join("state").join("realtime.json");
        if let Some(parent) = checkpoint.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let successors = config.data_directory.join("state").join("successors.json");
        let lines = config.data_directory.join("state").join("lines.json");
        realtime_tasks.push(tokio::spawn(rovapi::realtime::maintain(
            Arc::clone(&realtime),
            checkpoint,
            successors,
            lines,
        )));
        realtime_tasks.push(tokio::spawn(rovapi::realtime::shapes::provide(
            state.clone(),
            Arc::clone(&realtime),
        )));
        realtime_tasks.push(tokio::spawn(rovapi::estimation::run(
            state.clone(),
            Arc::clone(&realtime),
        )));
        for (feed, endpoint) in &config.realtime_feeds {
            realtime_tasks.push(feed.spawn(endpoint.clone(), Arc::clone(&realtime)));
        }
    }
    let listener = TcpListener::bind(config.bind_address).await?;
    info!(address = %config.bind_address, "listening");

    let refresh_task = tokio::spawn(run_static_refresh(
        Arc::clone(&data_directory),
        state.clone(),
        config.refresh_interval,
        config.keep_schedules,
    ));

    let (stop_sender, stop_receiver) = tokio::sync::oneshot::channel::<()>();
    let server = axum::serve(listener, router(state)).with_graceful_shutdown(async {
        let _ = stop_receiver.await;
    });
    let server = std::future::IntoFuture::into_future(server);
    tokio::pin!(server);
    let result = tokio::select! {
        result = &mut server => result,
        () = async {
            shutdown_signal().await;
            let _ = stop_sender.send(());
            tokio::time::sleep(GRACEFUL_SHUTDOWN_TIMEOUT).await;
        } => {
            warn!("connections did not drain in time; shutting down anyway");
            Ok(())
        }
    };
    refresh_task.abort();
    for task in realtime_tasks {
        task.abort();
    }
    result?;

    Ok(())
}

enum Command {
    Serve,
    Import {
        gtfs_zip: PathBuf,
        version: String,
    },
    Fetch {
        url: String,
        version: String,
    },
    Activate {
        version: String,
    },
    Prune,
    Versions,
    Status,
    Help,
    /// Started by the server to build a schedule; see [`build_worker`].
    BuildWorker {
        data_directory: PathBuf,
        version: String,
    },
}

fn command_from_args() -> Result<Command, io::Error> {
    let arguments: Vec<_> = env::args_os().skip(1).collect();
    match arguments.as_slice() {
        [] => Ok(Command::Serve),
        [flag] if flag == "--help" || flag == "-h" => Ok(Command::Help),
        [command, gtfs_zip, version] if command == "import" => Ok(Command::Import {
            gtfs_zip: PathBuf::from(gtfs_zip),
            version: utf8_argument(version, "version")?,
        }),
        [command, url, version] if command == "fetch" => Ok(Command::Fetch {
            url: utf8_argument(url, "URL")?,
            version: utf8_argument(version, "version")?,
        }),
        [command, version] if command == "activate" => Ok(Command::Activate {
            version: utf8_argument(version, "version")?,
        }),
        [command] if command == "prune" => Ok(Command::Prune),
        [command] if command == "versions" => Ok(Command::Versions),
        [command] if command == "status" => Ok(Command::Status),
        [command, data_directory, version] if command == BUILD_WORKER_COMMAND => {
            Ok(Command::BuildWorker {
                data_directory: PathBuf::from(data_directory),
                version: utf8_argument(version, "version")?,
            })
        }
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: rovapi [import <gtfs.zip> <version> | fetch <url> <version> | activate <version> | prune | versions | status]",
        )),
    }
}

/// A command-line argument that must be text; `name` is for the error.
fn utf8_argument(argument: &OsStr, name: &str) -> Result<String, io::Error> {
    argument.to_str().map(str::to_owned).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{name} must be valid UTF-8"),
        )
    })
}

fn print_usage() {
    println!(
        "rovapi\n\nUSAGE:\n    rovapi\n    rovapi import <gtfs.zip> <version>\n    rovapi fetch <url> <version>\n    rovapi activate <version>\n    rovapi prune\n    rovapi versions\n    rovapi status\n\nENVIRONMENT:\n    ROVAPI_DATA_DIR       Data directory (default: data)\n    ROVAPI_BIND_ADDRESS   Listen address (default: 127.0.0.1:4941)\n    ROVAPI_REFRESH_INTERVAL_MINUTES\n                          Feed poll interval, +-10% jitter (default: 120)\n    ROVAPI_KEEP_SCHEDULES Installed schedule databases to keep, including the\n                          active one (default: 2, minimum 1)\n    ROVAPI_BISON_ENDPOINT ZeroMQ endpoint of the BISON stream (KV6, KV15, KV17),\n                          or off (default: the NDOV best-effort stream)\n    ROVAPI_KV78_ENDPOINT  ZeroMQ endpoint of the KV78Turbo stream (KV8), or off\n                          (default: the NDOV best-effort stream)\n    ROVAPI_INFOPLUS_ENDPOINT\n                          ZeroMQ endpoint of the NS InfoPlus stream, or off\n                          (default: the NDOV best-effort stream)\n    RUST_LOG              Tracing filter"
    );
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("rovapi=info,tower_http=info"));

    // Colours only on a terminal, not in the journal or a log file.
    let ansi = std::io::IsTerminal::is_terminal(&std::io::stderr());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(ansi)
        .init();
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install SIGTERM handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {},
        () = terminate => {},
    }

    info!("shutdown signal received");
}
