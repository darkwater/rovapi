//! Mirrors the parts of data.ndovloket.nl we use into the data directory.
//!
//! The site is a plain directory listing. A file is downloaded again only when
//! its listed size or modification time changed, so a refresh that finds
//! nothing new costs a few small listing requests.

use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use jiff::civil::DateTime;
use reqwest::Client;
use serde::{Deserialize, Serialize};

pub const BASE_URL: &str = "https://data.ndovloket.nl";
/// The shared login the loket publishes for its static data.
pub const DEFAULT_LOGIN: (&str, &str) = ("voorwaarden", "geaccepteerd");

/// One file in a directory listing.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RemoteFile {
    /// Path below [`BASE_URL`], e.g. `netex/gvb/NeTEx_GVB_....xml.gz`.
    pub path: String,
    /// The listing's modification time and size, as printed.
    pub modified: String,
    pub size: String,
}

impl RemoteFile {
    /// The listed modification time, such as `01-Dec-2026 13:53`.
    pub fn modified_time(&self) -> Option<DateTime> {
        DateTime::strptime("%d-%b-%Y %H:%M", &self.modified).ok()
    }
}

/// The most recently modified of `files`; by name among equal times.
pub fn newest<'a>(files: impl Iterator<Item = &'a RemoteFile>) -> Option<&'a RemoteFile> {
    files.max_by_key(|file| (file.modified_time(), &file.path))
}

#[derive(Debug)]
pub enum FetchError {
    Http(reqwest::Error),
    Status(String, reqwest::StatusCode),
    Io(std::io::Error),
    Listing(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(error) => write!(formatter, "NDOV request failed: {error}"),
            Self::Status(url, status) => write!(formatter, "{url} returned {status}"),
            Self::Io(error) => write!(formatter, "NDOV mirror I/O error: {error}"),
            Self::Listing(url) => write!(formatter, "could not read the listing of {url}"),
        }
    }
}

impl std::error::Error for FetchError {}

impl From<reqwest::Error> for FetchError {
    fn from(error: reqwest::Error) -> Self {
        Self::Http(error)
    }
}

impl From<std::io::Error> for FetchError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

/// A local mirror of selected NDOV directories.
pub struct Mirror {
    client: Client,
    login: (String, String),
    root: PathBuf,
}

/// What the mirror holds, keyed by remote path.
#[derive(Default, Serialize, Deserialize)]
struct Index {
    files: BTreeMap<String, RemoteFile>,
}

impl Mirror {
    pub fn new(root: impl Into<PathBuf>, login: (String, String)) -> Result<Self, FetchError> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .read_timeout(Duration::from_secs(60))
            .user_agent("rovapi")
            .build()?;
        Ok(Self {
            client,
            login,
            root: root.into(),
        })
    }

    /// The local path of a remote file.
    pub fn local_path(&self, path: &str) -> PathBuf {
        self.root.join(path)
    }

    /// Lists the files (not subdirectories) in a remote directory.
    pub async fn list(&self, directory: &str) -> Result<Vec<RemoteFile>, FetchError> {
        let url = format!("{BASE_URL}/{}/", directory.trim_matches('/'));
        let html = self.get(&url).await?.text().await?;
        listed_files(directory, &html).ok_or(FetchError::Listing(url))
    }

    /// An authenticated GET that succeeded.
    async fn get(&self, url: &str) -> Result<reqwest::Response, FetchError> {
        let response = self
            .client
            .get(url)
            .basic_auth(&self.login.0, Some(&self.login.1))
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(FetchError::Status(url.to_owned(), response.status()));
        }
        Ok(response)
    }

    /// Makes sure the local copy of `file` is current, downloading it when
    /// the listing changed. Returns whether it was downloaded.
    pub async fn sync(&self, file: &RemoteFile) -> Result<bool, FetchError> {
        let mut index = self.read_index()?;
        let local = self.local_path(&file.path);
        if index.files.get(&file.path) == Some(file) && local.is_file() {
            return Ok(false);
        }
        let url = format!("{BASE_URL}/{}", percent_encode(&file.path, true));
        let mut response = self.get(&url).await?;
        if let Some(parent) = local.parent() {
            fs::create_dir_all(parent)?;
        }
        let partial = partial_path(&local);
        let mut output = fs::File::create(&partial)?;
        while let Some(chunk) = response.chunk().await? {
            output.write_all(&chunk)?;
        }
        output.sync_all()?;
        fs::rename(&partial, &local)?;
        index.files.insert(file.path.clone(), file.clone());
        self.write_index(&index)?;
        tracing::info!(path = file.path, "downloaded NDOV file");
        Ok(true)
    }

    /// Deletes local files under `directory` that are no longer listed.
    pub fn forget_missing(&self, directory: &str, listed: &[RemoteFile]) -> Result<(), FetchError> {
        let mut index = self.read_index()?;
        let prefix = format!("{}/", directory.trim_matches('/'));
        let stale: Vec<String> = index
            .files
            .keys()
            .filter(|path| {
                path.starts_with(&prefix) && !listed.iter().any(|file| &file.path == *path)
            })
            .cloned()
            .collect();
        for path in stale {
            let _ = fs::remove_file(self.local_path(&path));
            index.files.remove(&path);
        }
        self.write_index(&index)
    }

    fn index_path(&self) -> PathBuf {
        self.root.join("index.json")
    }

    fn read_index(&self) -> Result<Index, FetchError> {
        match fs::read(self.index_path()) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).unwrap_or_default()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Index::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn write_index(&self, index: &Index) -> Result<(), FetchError> {
        fs::create_dir_all(&self.root)?;
        let bytes = serde_json::to_vec_pretty(index).map_err(std::io::Error::other)?;
        write_replacing(&self.index_path(), &bytes)?;
        Ok(())
    }
}

/// `(name, modified, size)` rows of the loket's (Cherokee) directory listing.
fn parse_listing(html: &str) -> Vec<(String, String, String)> {
    let mut rows = Vec::new();
    for row in html.split("<tr").skip(1) {
        let cells: Vec<&str> = row
            .split("<td")
            .skip(1)
            .map(|cell| cell.split_once('>').map_or("", |(_, rest)| rest))
            .map(|cell| cell.split("</td>").next().unwrap_or(""))
            .collect();
        // The link may be preceded by an icon cell; date and size follow it.
        let Some((link, href)) = cells.iter().enumerate().find_map(|(index, cell)| {
            let href = cell.split("href=\"").nth(1)?.split('"').next()?;
            Some((index, href))
        }) else {
            continue;
        };
        if href.starts_with('?') || href.starts_with("..") || href.contains("://") {
            continue;
        }
        let text = |cell: Option<&&str>| strip_tags(cell.copied().unwrap_or("")).trim().to_owned();
        rows.push((
            decode_path(href),
            text(cells.get(link + 1)),
            text(cells.get(link + 2)),
        ));
    }
    rows
}

fn strip_tags(html: &str) -> String {
    let mut text = String::with_capacity(html.len());
    let mut inside = false;
    for character in html.chars() {
        match character {
            '<' => inside = true,
            '>' => inside = false,
            _ if !inside => text.push(character),
            _ => {}
        }
    }
    text.replace("&nbsp;", " ").replace("&amp;", "&")
}

fn decode_path(href: &str) -> String {
    let mut bytes = Vec::with_capacity(href.len());
    let mut rest = href.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        if byte == b'%'
            && let Some(hex) = tail.get(..2)
            && let Ok(value) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or(""), 16)
        {
            bytes.push(value);
            rest = &tail[2..];
            continue;
        }
        bytes.push(byte);
        rest = tail;
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Percent-encodes everything but unreserved characters (and `/` when
/// `keep_slashes`), for URL paths and form values.
pub(super) fn percent_encode(value: &str, keep_slashes: bool) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (byte as char).to_string()
            }
            b'/' if keep_slashes => "/".to_owned(),
            _ => format!("%{byte:02X}"),
        })
        .collect()
}

/// Whether a path stays inside the mirror root: only plain names, no `..`,
/// no root or prefix.
fn is_safe(path: &Path) -> bool {
    path.components()
        .all(|component| matches!(component, std::path::Component::Normal(_)))
}

/// Where a download to `path` is written until it is complete: next to it,
/// with `.part` appended (so that `x.gz` and `x.zip` do not share one).
pub(super) fn partial_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".part");
    PathBuf::from(name)
}

/// Replaces the file at `path` with `bytes` in one step, so that readers
/// never see half a file.
pub(super) fn write_replacing(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let partial = partial_path(path);
    fs::write(&partial, bytes)?;
    fs::rename(partial, path)
}

/// The files of a directory listing, or `None` when `html` is not one.
/// Names are checked after percent-decoding, so that an encoded `..` cannot
/// lead outside the mirror.
fn listed_files(directory: &str, html: &str) -> Option<Vec<RemoteFile>> {
    let directory = directory.trim_matches('/');
    let files: Vec<_> = parse_listing(html)
        .into_iter()
        .filter(|(name, _, _)| !name.ends_with('/'))
        .map(|(name, modified, size)| RemoteFile {
            path: format!("{directory}/{name}"),
            modified,
            size,
        })
        .filter(|file| {
            let safe = is_safe(Path::new(&file.path));
            if !safe {
                tracing::warn!(path = file.path, "skipping listed file outside the mirror");
            }
            safe
        })
        .collect();
    (!files.is_empty() || html.contains("Parent Directory")).then_some(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from the real data.ndovloket.nl listing (Cherokee).
    const LISTING: &str = r#"<table>
<tr>
	<td style="width: 1px;">&nbsp;</td>
	<td>
	<a href="?order=N">Name</a>
	</td>
</tr>
<tr>
	<td style="width: 1px;">
	<img class="icon" src="/cherokee_icons/back.png" alt="[DIR]" />
	</td>
	<td>
	<a class="link" href="../">Parent Directory</a>
	</td>
	<td>
	<span class="date"></span>
	</td>
</tr>
<tr>
	<td style="width: 1px;">
	<img class="icon" src="/cherokee_icons/package.png" alt="[   ]" />
	</td>
	<td>
	<a class="link" href="NeTEx_GVB_GVB_20261202.xml.gz">NeTEx_GVB_GVB_20261202.xml.gz</a>
	</td>
	<td>
	<span class="date">03-Dec-2026 17:15</span>
	</td>
	<td class="size">
	<span class="size"></span><span class="unit"> 4.2M</span>
	</td>
</tr>
<tr>
	<td style="width: 1px;">
	<img class="icon" src="/cherokee_icons/package.png" alt="[   ]" />
	</td>
	<td>
	<a class="link" href="Stations%20in-%20en%20uit.xlsx">Stations in- en uit.xlsx</a>
	</td>
	<td>
	<span class="date">28-Sep-2018 17:54</span>
	</td>
	<td class="size">
	<span class="size"></span><span class="unit"> 28K</span>
	</td>
</tr>
<tr>
	<td style="width: 1px;">
	<img class="icon" src="/cherokee_icons/folder.png" alt="[DIR]" />
	</td>
	<td>
	<a class="link" href="gvb/">gvb/</a>
	</td>
	<td>
	<span class="date">01-Dec-2026 10:00</span>
	</td>
	<td class="size">
	<span class="size"></span><span class="unit"> -</span>
	</td>
</tr>
</table>"#;

    #[test]
    fn parses_cherokee_listings() {
        let rows = parse_listing(LISTING);
        assert_eq!(
            rows,
            [
                (
                    "NeTEx_GVB_GVB_20261202.xml.gz".to_owned(),
                    "03-Dec-2026 17:15".to_owned(),
                    "4.2M".to_owned()
                ),
                (
                    "Stations in- en uit.xlsx".to_owned(),
                    "28-Sep-2018 17:54".to_owned(),
                    "28K".to_owned()
                ),
                (
                    "gvb/".to_owned(),
                    "01-Dec-2026 10:00".to_owned(),
                    "-".to_owned()
                ),
            ]
        );
        assert_eq!(percent_encode("ns/a b.zip", true), "ns/a%20b.zip");
        assert_eq!(percent_encode("a/b=c", false), "a%2Fb%3Dc");
        assert!(is_safe(Path::new("netex/gvb/x.xml.gz")));
        assert!(!is_safe(Path::new("../etc/passwd")));
    }

    #[test]
    fn encoded_parent_directories_stay_out_of_the_mirror() {
        // The `..` check on the raw link misses a percent-encoded one; the
        // decoded name would have been joined onto the mirror root.
        let listing = LISTING.replace(
            "href=\"Stations%20in-%20en%20uit.xlsx\"",
            "href=\"%2e%2e/%2e%2e/escaped\"",
        );
        let files = listed_files("ns", &listing).unwrap();
        let paths: Vec<_> = files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(paths, ["ns/NeTEx_GVB_GVB_20261202.xml.gz"]);
    }

    #[test]
    fn listing_times_order_files_chronologically() {
        let file = |path: &str, modified: &str| RemoteFile {
            path: path.to_owned(),
            modified: modified.to_owned(),
            size: "1M".to_owned(),
        };
        let files = [
            file("ns/b.zip", "28-Sep-2026 17:54"),
            file("ns/a.zip", "01-Dec-2026 13:53"),
            file("ns/c.zip", "30-Nov-2026 23:59"),
        ];
        assert_eq!(
            newest(files.iter()).map(|file| file.path.as_str()),
            Some("ns/a.zip")
        );
        assert_eq!(
            files[1].modified_time(),
            Some(jiff::civil::date(2026, 12, 1).at(13, 53, 0, 0))
        );
    }

    #[test]
    fn partial_downloads_keep_their_extension() {
        assert_eq!(
            partial_path(Path::new("ns/x.gz")),
            PathBuf::from("ns/x.gz.part")
        );
        assert_ne!(
            partial_path(Path::new("ns/x.gz")),
            partial_path(Path::new("ns/x.zip"))
        );
    }
}
