//! Conversion between GTFS service-day times and absolute timestamps.
//!
//! GTFS measures stop times from "noon minus 12 hours" on the service date in
//! the agency timezone. That is midnight except on DST transition days, and
//! times may exceed 24:00 for trips running past midnight.

use std::ops::Range;

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};

/// Service-day time at which an operating day starts.
///
/// GTFS service dates are the operator's notion of a day, but feeds differ in
/// how they encode night services: most write a 01:30 night train as 25:30
/// on the previous date, while some (GVB, RET) write 01:30 on the new date.
/// Trips that start before this time on their service date are therefore
/// counted as part of the previous operating day.
pub const OPERATING_DAY_START: u32 = 4 * 3600;

/// The day riders think in: from [`OPERATING_DAY_START`] on its date until
/// that time the next day.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OperatingDay(Date);

impl OperatingDay {
    pub const fn new(date: Date) -> Self {
        Self(date)
    }

    pub const fn date(self) -> Date {
        self.0
    }

    /// The operating day under way at `instant`.
    pub fn containing(instant: Timestamp, timezone: &TimeZone) -> Self {
        let date = local_date(instant, timezone);
        let seconds = ServiceDay::new(date, timezone).seconds_until(instant);
        if seconds < i64::from(OPERATING_DAY_START) {
            Self(date.yesterday().unwrap_or(date))
        } else {
            Self(date)
        }
    }

    /// The (service date, first-departure range) pairs whose trips make up
    /// the day.
    pub fn parts(self) -> [(Date, Range<u32>); 2] {
        [
            (self.0, OPERATING_DAY_START..u32::MAX),
            (self.0.tomorrow().unwrap_or(self.0), 0..OPERATING_DAY_START),
        ]
    }
}

/// The service dates whose trips may be running at `instant`: today's, and
/// yesterday's past midnight.
pub fn dates_running_at(instant: Timestamp, timezone: &TimeZone) -> [Date; 2] {
    let today = local_date(instant, timezone);
    [today, today.yesterday().unwrap_or(today)]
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

/// A service date and the instant its stop times are counted from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ServiceDay {
    date: Date,
    start: Timestamp,
}

impl ServiceDay {
    pub fn new(date: Date, timezone: &TimeZone) -> Self {
        let noon = date
            .at(12, 0, 0, 0)
            .to_zoned(timezone.clone())
            .expect("noon exists in every timezone");
        Self {
            date,
            start: noon.timestamp() - SignedDuration::from_hours(12),
        }
    }

    pub const fn date(self) -> Date {
        self.date
    }

    /// The instant stop times count from: noon minus twelve hours.
    pub const fn start(self) -> Timestamp {
        self.start
    }

    /// The instant `seconds` into the service day.
    pub fn at(self, seconds: u32) -> Timestamp {
        self.start + SignedDuration::from_secs(i64::from(seconds))
    }

    /// Seconds from the start of the service day to `instant`; negative
    /// before it.
    pub fn seconds_until(self, instant: Timestamp) -> i64 {
        instant.duration_since(self.start).as_secs()
    }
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
        crate::dutch_time::zone()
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
        let instant = ServiceDay::new(date(2026, 10, 5), &amsterdam()).at(24 * 3600 + 24 * 60);
        assert_eq!(instant, "2026-10-05T22:24:00Z".parse().unwrap());
    }

    #[test]
    fn uses_noon_minus_twelve_hours_on_dst_days() {
        // Clocks go back at 03:00 on 2026-10-25; noon is UTC+1, so the
        // service day starts at 23:00 UTC the previous evening (01:00 CEST).
        let day = ServiceDay::new(date(2026, 10, 25), &amsterdam());
        assert_eq!(day.start(), "2026-10-24T23:00:00Z".parse().unwrap());
        let eight_am = day.at(8 * 3600);
        assert_eq!(eight_am, "2026-10-25T07:00:00Z".parse().unwrap());
    }

    #[test]
    fn operating_days_run_from_four_to_four() {
        let at = |text: &str| text.parse::<Timestamp>().unwrap();
        let day = |instant| OperatingDay::containing(at(instant), &amsterdam()).date();
        assert_eq!(day("2026-12-05T00:30:00Z"), date(2026, 12, 4));
        assert_eq!(day("2026-12-05T02:59:00Z"), date(2026, 12, 4));
        assert_eq!(day("2026-12-05T03:00:00Z"), date(2026, 12, 5));
    }
}
