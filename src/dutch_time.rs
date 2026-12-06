//! Dutch local time, in which the NDOV sources write zone-less times.

use std::sync::LazyLock;

use jiff::{Timestamp, civil::DateTime, tz::TimeZone};

/// The IANA name of the Dutch time zone.
pub const ZONE_NAME: &str = "Europe/Amsterdam";

static ZONE: LazyLock<TimeZone> =
    LazyLock::new(|| TimeZone::get(ZONE_NAME).expect("the time zone database is bundled"));

/// The Dutch time zone.
pub fn zone() -> TimeZone {
    ZONE.clone()
}

/// Parses an RFC 3339 timestamp, or a zone-less date and time (with `T` or
/// a space between them) as Dutch local time.
pub fn parse_timestamp(text: &str) -> Option<Timestamp> {
    let text = text.trim();
    if let Ok(timestamp) = text.parse::<Timestamp>() {
        return Some(timestamp);
    }
    let local: DateTime = text.replacen(' ', "T", 1).parse().ok()?;
    ZONE.to_ambiguous_zoned(local)
        .compatible()
        .ok()
        .map(|zoned| zoned.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_zoned_and_local_times() {
        let expected: Timestamp = "2026-12-04T09:30:00Z".parse().unwrap();
        assert_eq!(parse_timestamp("2026-12-04T09:30:00Z"), Some(expected));
        assert_eq!(parse_timestamp("2026-12-04T10:30:00"), Some(expected));
        assert_eq!(parse_timestamp(" 2026-12-04 10:30:00 "), Some(expected));
        assert_eq!(parse_timestamp("yesterday"), None);
    }
}
