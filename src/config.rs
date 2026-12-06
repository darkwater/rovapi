use std::{env, env::VarError, fmt, net::SocketAddr, path::PathBuf, time::Duration};

use crate::realtime::Feed;

const DEFAULT_BIND_ADDRESS: &str = "127.0.0.1:3000";
const DEFAULT_DATA_DIRECTORY: &str = "data";
const DEFAULT_REFRESH_INTERVAL_MINUTES: u64 = 120;
const DEFAULT_KEEP_SCHEDULES: u64 = 2;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub bind_address: SocketAddr,
    pub data_directory: PathBuf,
    /// How often the static feed is polled (`ROVAPI_REFRESH_INTERVAL_MINUTES`).
    pub refresh_interval: Duration,
    /// Installed schedule databases to retain, including the active one
    /// (`ROVAPI_KEEP_SCHEDULES`).
    pub keep_schedules: usize,
    /// The realtime streams to subscribe to, with their ZeroMQ endpoints.
    /// Each feed's variable (`ROVAPI_BISON_ENDPOINT`, `ROVAPI_KV78_ENDPOINT`,
    /// `ROVAPI_INFOPLUS_ENDPOINT`) sets its endpoint, the free best-effort
    /// stream by default; `off` leaves the feed out.
    pub realtime_feeds: Vec<(Feed, String)>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ConfigError {
    variable: &'static str,
    expected: &'static str,
    value: String,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let value = string_from_env("ROVAPI_BIND_ADDRESS", "a socket address")?
            .unwrap_or_else(|| DEFAULT_BIND_ADDRESS.to_owned());
        let bind_address = value.parse().map_err(|_| ConfigError {
            variable: "ROVAPI_BIND_ADDRESS",
            expected: "a socket address",
            value,
        })?;

        let data_directory = Self::data_directory_from_env();
        let minutes = positive_from_env(
            "ROVAPI_REFRESH_INTERVAL_MINUTES",
            DEFAULT_REFRESH_INTERVAL_MINUTES,
        )?;

        Ok(Self {
            bind_address,
            data_directory,
            refresh_interval: Duration::from_secs(minutes * 60),
            keep_schedules: Self::keep_schedules_from_env()?,
            realtime_feeds: Self::realtime_feeds_from_env()?,
        })
    }

    /// Every realtime feed not turned `off`, with its endpoint.
    fn realtime_feeds_from_env() -> Result<Vec<(Feed, String)>, ConfigError> {
        let mut feeds = Vec::new();
        for feed in Feed::ALL {
            let endpoint = string_from_env(feed.env_var(), "a ZeroMQ endpoint or off")?
                .unwrap_or_else(|| feed.default_endpoint().to_owned());
            if endpoint != "off" {
                feeds.push((feed, endpoint));
            }
        }
        Ok(feeds)
    }

    pub fn data_directory_from_env() -> PathBuf {
        env::var_os("ROVAPI_DATA_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIRECTORY))
    }

    /// Number of installed schedule databases to retain, including the active
    /// one (`ROVAPI_KEEP_SCHEDULES`, default 2, minimum 1).
    pub fn keep_schedules_from_env() -> Result<usize, ConfigError> {
        positive_from_env("ROVAPI_KEEP_SCHEDULES", DEFAULT_KEEP_SCHEDULES)
            .map(|value| value as usize)
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_address: DEFAULT_BIND_ADDRESS
                .parse()
                .expect("the default bind address must be valid"),
            data_directory: PathBuf::from(DEFAULT_DATA_DIRECTORY),
            refresh_interval: Duration::from_secs(DEFAULT_REFRESH_INTERVAL_MINUTES * 60),
            keep_schedules: DEFAULT_KEEP_SCHEDULES as usize,
            realtime_feeds: Vec::new(),
        }
    }
}

/// The variable's value, `None` when it is not set. A value that is not
/// UTF-8 is an error, not ignored, so a mistyped setting is noticed.
fn string_from_env(
    variable: &'static str,
    expected: &'static str,
) -> Result<Option<String>, ConfigError> {
    match env::var(variable) {
        Ok(value) => Ok(Some(value)),
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(value)) => Err(ConfigError {
            variable,
            expected,
            value: value.to_string_lossy().into_owned(),
        }),
    }
}

fn positive_from_env(variable: &'static str, default: u64) -> Result<u64, ConfigError> {
    let Some(value) = string_from_env(variable, "a positive integer")? else {
        return Ok(default);
    };
    match value.trim().parse::<u64>() {
        Ok(parsed) if (1..=u64::from(u32::MAX)).contains(&parsed) => Ok(parsed),
        _ => Err(ConfigError {
            variable,
            expected: "a positive integer",
            value,
        }),
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{} must be {}, got {:?}",
            self.variable, self.expected, self.value
        )
    }
}

impl std::error::Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_binds_to_localhost() {
        assert_eq!(Config::default().bind_address.to_string(), "127.0.0.1:3000");
        assert_eq!(Config::default().data_directory, PathBuf::from("data"));
        assert_eq!(Config::default().keep_schedules, 2);
        assert_eq!(
            Config::default().refresh_interval,
            Duration::from_secs(7200)
        );
    }
}
