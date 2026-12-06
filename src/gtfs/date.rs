use std::{fmt, str::FromStr};

use jiff::civil::Date;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A calendar date as GTFS writes it (`YYYYMMDD`).
///
/// A thin wrapper so the GTFS spelling is parsed in one place; the date
/// arithmetic is jiff's.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct GtfsDate(Date);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParseGtfsDateError {
    value: String,
}

impl GtfsDate {
    pub const fn to_civil(self) -> Date {
        self.0
    }
}

impl From<GtfsDate> for Date {
    fn from(date: GtfsDate) -> Self {
        date.0
    }
}

impl FromStr for GtfsDate {
    type Err = ParseGtfsDateError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let invalid = || ParseGtfsDateError {
            value: value.to_owned(),
        };
        if value.len() != 8 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
        let year: i16 = value[0..4].parse().map_err(|_| invalid())?;
        let month: i8 = value[4..6].parse().map_err(|_| invalid())?;
        let day: i8 = value[6..8].parse().map_err(|_| invalid())?;
        if year < 1000 {
            return Err(invalid());
        }
        Date::new(year, month, day).map(Self).map_err(|_| invalid())
    }
}

/// ISO 8601 (`YYYY-MM-DD`), as the API and logs show dates.
impl fmt::Display for GtfsDate {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, formatter)
    }
}

impl fmt::Display for ParseGtfsDateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid GTFS date {:?}", self.value)
    }
}

impl std::error::Error for ParseGtfsDateError {}

impl<'de> Deserialize<'de> for GtfsDate {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        value.parse().map_err(serde::de::Error::custom)
    }
}

impl Serialize for GtfsDate {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.collect_str(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_leap_days_and_formats_iso() {
        let date: GtfsDate = "20240229".parse().unwrap();
        assert_eq!(date.to_string(), "2024-02-29");
        assert_eq!(date.to_civil(), jiff::civil::date(2024, 2, 29));
        assert!("20230229".parse::<GtfsDate>().is_err());
    }

    #[test]
    fn rejects_malformed_dates_without_panicking() {
        for value in [
            "2024-02-29",
            "2024022",
            "ééééé",
            "+2024022",
            "09990101",
            "20241301",
        ] {
            assert!(value.parse::<GtfsDate>().is_err(), "{value:?}");
        }
    }
}
