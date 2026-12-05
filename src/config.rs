use std::{env, env::VarError, fmt, net::SocketAddr, path::PathBuf, time::Duration};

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
    /// BISON ZeroMQ endpoint for realtime data (`ROVAPI_BISON_ENDPOINT`),
    /// the free best-effort stream by default; `off` disables realtime.
    pub bison_endpoint: Option<String>,
    /// NS InfoPlus ZeroMQ endpoint for train realtime data
    /// (`ROVAPI_INFOPLUS_ENDPOINT`), the best-effort stream by default; `off`
    /// disables it.
    pub infoplus_endpoint: Option<String>,
    /// KV78Turbo ZeroMQ endpoint for GOVI's per-stop predictions
    /// (`ROVAPI_KV78_ENDPOINT`), the best-effort stream by default; `off`
    /// disables it.
    pub kv78_endpoint: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub struct ConfigError {
    variable: &'static str,
    expected: &'static str,
    value: String,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        let value = match env::var("ROVAPI_BIND_ADDRESS") {
            Ok(value) => value,
            Err(VarError::NotPresent) => DEFAULT_BIND_ADDRESS.to_owned(),
            Err(VarError::NotUnicode(value)) => {
                return Err(ConfigError {
                    variable: "ROVAPI_BIND_ADDRESS",
                    expected: "a socket address",
                    value: value.to_string_lossy().into_owned(),
                });
            }
        };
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
            bison_endpoint: match env::var("ROVAPI_BISON_ENDPOINT") {
                Ok(value) if value == "off" => None,
                Ok(value) => Some(value),
                Err(_) => Some(crate::realtime::bison::BEST_EFFORT_ENDPOINT.to_owned()),
            },
            infoplus_endpoint: match env::var("ROVAPI_INFOPLUS_ENDPOINT") {
                Ok(value) if value == "off" => None,
                Ok(value) => Some(value),
                Err(_) => Some(crate::realtime::bison::INFOPLUS_BEST_EFFORT_ENDPOINT.to_owned()),
            },
            kv78_endpoint: match env::var("ROVAPI_KV78_ENDPOINT") {
                Ok(value) if value == "off" => None,
                Ok(value) => Some(value),
                Err(_) => Some(crate::realtime::bison::KV78_BEST_EFFORT_ENDPOINT.to_owned()),
            },
        })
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
            bison_endpoint: None,
            infoplus_endpoint: None,
            kv78_endpoint: None,
        }
    }
}

fn positive_from_env(variable: &'static str, default: u64) -> Result<u64, ConfigError> {
    let value = match env::var(variable) {
        Ok(value) => value,
        Err(VarError::NotPresent) => return Ok(default),
        Err(VarError::NotUnicode(value)) => {
            return Err(ConfigError {
                variable,
                expected: "a positive integer",
                value: value.to_string_lossy().into_owned(),
            });
        }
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
