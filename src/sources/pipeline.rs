//! Mirrors the NDOV sources and builds a GTFS feed from them when they change.

use std::{
    fs::File,
    io::BufReader,
    path::{Path, PathBuf},
};

use flate2::read::GzDecoder;
use jiff::{Timestamp, civil::Date};
use sha2::{Digest, Sha256};

use super::{
    build::{BuildSummary, FeedBuilder, select_netex},
    chb,
    days::DateRange,
    fetch::{Mirror, RemoteFile},
    iff, netex,
    rail_shapes::{OVERPASS_QUERY, RailNetwork},
};

/// Operators whose NeTEx timetables are imported: the regular Dutch bus,
/// tram and metro operators, plus ferries and small operators. Cross-border
/// and demand-responsive services are left out for now.
pub const NETEX_OPERATORS: &[&str] = &[
    "arr", "cxx", "ebs", "gvb", "htm", "keolis", "qbuzz", "ret", "doeksen", "teso", "wpd", "wsf",
    "mln", "ovcn", "regego", "ztm",
];

const OVERPASS_URL: &str = "https://overpass-api.de/api/interpreter";
/// How long a downloaded railway network is reused before refreshing it.
const RAIL_NETWORK_MAX_AGE: jiff::SignedDuration = jiff::SignedDuration::from_hours(24 * 7);

#[derive(Debug)]
pub struct PipelineError(pub String);

impl std::fmt::Display for PipelineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "NDOV sources: {}", self.0)
    }
}

impl std::error::Error for PipelineError {}

macro_rules! from_error {
    ($($type:ty),*) => {$(
        impl From<$type> for PipelineError {
            fn from(error: $type) -> Self {
                Self(error.to_string())
            }
        }
    )*};
}
from_error!(
    std::io::Error,
    super::fetch::FetchError,
    super::build::BuildError,
    chb::ParseError,
    iff::ParseError,
    netex::ParseError,
    super::rail_shapes::NetworkError,
    reqwest::Error
);

/// The source files of one build.
#[derive(Clone, Debug)]
pub struct Inputs {
    pub stop_register: PathBuf,
    pub stop_assignments: PathBuf,
    pub rail: Option<PathBuf>,
    pub netex: Vec<PathBuf>,
    pub rail_network: Option<PathBuf>,
    /// Hash of the remote listings and network, naming the build.
    pub fingerprint: String,
}

/// Brings the mirror up to date and returns the inputs for a build.
pub async fn update_mirror(mirror: &Mirror, root: &Path) -> Result<Inputs, PipelineError> {
    let mut fingerprint = Sha256::new();
    fingerprint.update(super::build::CONVERTER_VERSION.to_le_bytes());
    let mut note = |file: &RemoteFile| {
        fingerprint.update(file.path.as_bytes());
        fingerprint.update(file.modified.as_bytes());
        fingerprint.update(file.size.as_bytes());
    };

    let stops = mirror.list("haltes").await?;
    let newest = |prefix: &str| {
        stops
            .iter()
            .filter(|file| {
                file.path
                    .rsplit('/')
                    .next()
                    .is_some_and(|name| name.starts_with(prefix))
            })
            .max_by(|left, right| left.path.cmp(&right.path))
            .cloned()
    };
    let register = newest("ExportCHB_")
        .ok_or_else(|| PipelineError("no stop register export listed".to_owned()))?;
    let assignments = newest("PassengerStopAssignmentExportCHB_")
        .ok_or_else(|| PipelineError("no stop assignment export listed".to_owned()))?;
    for file in [&register, &assignments] {
        mirror.sync(file).await?;
        note(file);
    }

    // `ns-latest.zip` is a link; take the newest dated delivery instead.
    let rail = mirror
        .list("ns")
        .await?
        .into_iter()
        .filter(|file| file.path.ends_with(".zip") && file.path.contains("/NDOV_"))
        .max_by(|left, right| left.modified_order().cmp(&right.modified_order()));
    if let Some(file) = &rail {
        mirror.sync(file).await?;
        note(file);
    }

    let mut netex = Vec::new();
    for operator in NETEX_OPERATORS {
        let directory = format!("netex/{operator}");
        let files = match mirror.list(&directory).await {
            Ok(files) => files,
            Err(error) => {
                tracing::warn!(%error, operator, "skipping NeTEx operator");
                continue;
            }
        };
        let timetables: Vec<RemoteFile> = files
            .into_iter()
            .filter(|file| file.path.ends_with(".xml.gz") && !file.path.contains("_vehicles_"))
            .collect();
        for file in &timetables {
            mirror.sync(file).await?;
            note(file);
            netex.push(mirror.local_path(&file.path));
        }
        mirror.forget_missing(&directory, &timetables)?;
    }

    let rail_network = match update_rail_network(root).await {
        Ok(path) => {
            fingerprint.update(std::fs::metadata(&path)?.len().to_le_bytes());
            Some(path)
        }
        Err(error) => {
            tracing::warn!(%error, "railway network unavailable; trains get no route lines");
            None
        }
    };

    Ok(Inputs {
        stop_register: mirror.local_path(&register.path),
        stop_assignments: mirror.local_path(&assignments.path),
        rail: rail.map(|file| mirror.local_path(&file.path)),
        netex,
        rail_network,
        fingerprint: hex(&fingerprint.finalize()[..12]),
    })
}

/// Downloads the OpenStreetMap railway network when the cached copy is old.
async fn update_rail_network(root: &Path) -> Result<PathBuf, PipelineError> {
    let path = root.join("osm-rail.json");
    let fresh = std::fs::metadata(&path)
        .and_then(|metadata| metadata.modified())
        .ok()
        .and_then(|modified| Timestamp::try_from(modified).ok())
        .is_some_and(|modified| Timestamp::now().duration_since(modified) < RAIL_NETWORK_MAX_AGE);
    if fresh {
        return Ok(path);
    }
    tracing::info!("downloading the railway network from OpenStreetMap");
    let client = reqwest::Client::builder()
        .user_agent("rovapi")
        .timeout(std::time::Duration::from_secs(900))
        .build()?;
    let response = client
        .post(OVERPASS_URL)
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!("data={}", form_encode(OVERPASS_QUERY)))
        .send()
        .await?
        .error_for_status()?;
    let bytes = response.bytes().await?;
    // Validate before replacing a working copy.
    RailNetwork::from_overpass_json(&bytes[..])?;
    let temporary = path.with_extension("json.part");
    std::fs::write(&temporary, &bytes)?;
    std::fs::rename(&temporary, &path)?;
    Ok(path)
}

/// Builds a GTFS feed from `inputs` into `output`. Blocking; run it on a
/// blocking thread.
pub fn build_feed(
    inputs: &Inputs,
    work_directory: &Path,
    output: &Path,
    version: &str,
    today: Date,
) -> Result<BuildSummary, PipelineError> {
    let started = std::time::Instant::now();
    let register = chb::parse_export(BufReader::new(GzDecoder::new(File::open(
        &inputs.stop_register,
    )?)))?;
    let assignments = chb::parse_assignments(BufReader::new(GzDecoder::new(File::open(
        &inputs.stop_assignments,
    )?)))?;
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis(),
        "parsed the stop register"
    );
    // Keep yesterday, for trips running past midnight.
    let window = DateRange::starting(today.yesterday().unwrap_or(today));
    let mut builder = FeedBuilder::new(work_directory, window, register, assignments)?;

    let mut headers = Vec::new();
    for path in &inputs.netex {
        match netex::read_header(BufReader::new(GzDecoder::new(File::open(path)?))) {
            Ok(header) => headers.push((path.clone(), header)),
            Err(error) => tracing::warn!(%error, path = %path.display(), "skipping NeTEx file"),
        }
    }
    for (index, selected) in select_netex(headers, window).into_iter().enumerate() {
        let timetable =
            match netex::parse(BufReader::new(GzDecoder::new(File::open(&selected.path)?))) {
                Ok(timetable) => timetable,
                Err(error) => {
                    tracing::warn!(%error, path = %selected.path.display(), "skipping NeTEx file");
                    continue;
                }
            };
        builder.add_netex(index, &timetable, &selected.days)?;
        tracing::info!(
            path = %selected.path.display(),
            days = selected.days.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "added NeTEx timetable"
        );
    }

    if let Some(rail) = &inputs.rail {
        let network = inputs
            .rail_network
            .as_ref()
            .map(|path| {
                RailNetwork::from_overpass_json(File::open(path)?).map_err(PipelineError::from)
            })
            .transpose()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "railway network unusable; trains get no route lines");
                None
            });
        let timetable = iff::parse(File::open(rail)?)?;
        builder.add_iff(&timetable, network.as_ref())?;
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            "added the rail timetable"
        );
    }
    let summary = builder.finish(output, version)?;
    tracing::info!(
        elapsed_ms = started.elapsed().as_millis(),
        ?summary,
        "built GTFS feed"
    );
    Ok(summary)
}

fn form_encode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

impl RemoteFile {
    /// Listing times look like `01-Dec-2026 13:53`; order them chronologically.
    fn modified_order(&self) -> (i32, u32, u32, String) {
        let mut parts = self.modified.split([' ', '-']);
        let day: u32 = parts.next().and_then(|day| day.parse().ok()).unwrap_or(0);
        let month = parts.next().map_or(0, |month| {
            [
                "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
            ]
            .iter()
            .position(|name| *name == month)
            .map_or(0, |index| index as u32 + 1)
        });
        let year: i32 = parts.next().and_then(|year| year.parse().ok()).unwrap_or(0);
        (year, month, day, parts.next().unwrap_or("").to_owned())
    }
}
