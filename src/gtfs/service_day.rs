//! Conversion between GTFS service-day times and absolute timestamps.
//!
//! GTFS measures stop times from "noon minus 12 hours" on the service date in
//! the agency timezone. That is midnight except on DST transition days, and
//! times may exceed 24:00 for trips running past midnight.

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};

/// Service-day time at which an operating day starts.
///
/// GTFS service dates are the operator's notion of a day, but feeds differ in
/// how they encode night services: most write a 01:30 night train as 25:30
/// on the previous date, while some (GVB, RET) write 01:30 on the new date.
/// Trips that start before this time on their service date are therefore
/// counted as part of the previous operating day.
pub const OPERATING_DAY_START: u32 = 4 * 3600;

/// The (service date, first-departure range) pairs whose trips make up an
/// operating day.
pub fn operating_day(date: Date) -> [(Date, std::ops::Range<u32>); 2] {
    [
        (date, OPERATING_DAY_START..u32::MAX),
        (date.tomorrow().unwrap_or(date), 0..OPERATING_DAY_START),
    ]
}

/// `YYYYMMDD` as stored in the schedule database.
pub fn compact(date: Date) -> u32 {
    date.year() as u32 * 10_000 + date.month() as u32 * 100 + date.day() as u32
}

pub fn from_compact(value: u32) -> Option<Date> {
    Date::new(
        i16::try_from(value / 10_000).ok()?,
        (value / 100 % 100) as i8,
        (value % 100) as i8,
    )
    .ok()
}

/// The instant from which the service date's stop times are counted.
pub fn day_start(date: Date, timezone: &TimeZone) -> Timestamp {
    let noon = date
        .at(12, 0, 0, 0)
        .to_zoned(timezone.clone())
        .expect("noon exists in every timezone");
    noon.timestamp() - SignedDuration::from_hours(12)
}

pub fn timestamp(date: Date, seconds: u32, timezone: &TimeZone) -> Timestamp {
    day_start(date, timezone) + SignedDuration::from_secs(i64::from(seconds))
}

/// The civil date of an instant in the schedule timezone.
pub fn local_date(instant: Timestamp, timezone: &TimeZone) -> Date {
    instant.to_zoned(timezone.clone()).date()
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn amsterdam() -> TimeZone {
        TimeZone::get("Europe/Amsterdam").unwrap()
    }

    #[test]
    fn round_trips_compact_dates() {
        let value = date(2026, 10, 6);
        assert_eq!(compact(value), 20261006);
        assert_eq!(from_compact(20261006), Some(value));
        assert_eq!(from_compact(20261340), None);
    }

    #[test]
    fn counts_after_midnight_times_from_the_service_date() {
        let instant = timestamp(date(2026, 10, 5), 24 * 3600 + 24 * 60, &amsterdam());
        assert_eq!(instant, "2026-10-05T22:24:00Z".parse().unwrap());
    }

    #[test]
    fn uses_noon_minus_twelve_hours_on_dst_days() {
        // Clocks go back at 03:00 on 2026-10-25; noon is UTC+1, so the
        // service day starts at 23:00 UTC the previous evening (01:00 CEST).
        let start = day_start(date(2026, 10, 25), &amsterdam());
        assert_eq!(start, "2026-10-24T23:00:00Z".parse().unwrap());
        let eight_am = timestamp(date(2026, 10, 25), 8 * 3600, &amsterdam());
        assert_eq!(eight_am, "2026-10-25T07:00:00Z".parse().unwrap());
    }
}
