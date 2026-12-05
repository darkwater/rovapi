//! KV8 pass times from GOVI, via OpenOV's KV78Turbo stream: per stop of each
//! journey, the expected (predicted) arrival and departure, and once passed
//! the recorded ones.
//!
//! Messages are in the CTX text format: `\G` a header, `\T` a table, `\L`
//! its column names, then `|`-separated rows where `\0` means empty. Times
//! are local clock times on the operation date, past 24:00 after midnight.

use std::collections::HashMap;

use jiff::{SignedDuration, Timestamp, civil::Date, tz::TimeZone};
use serde::{Deserialize, Serialize};

use super::{JourneyKey, ParseError};

/// Where a journey is relative to one stop, as GOVI sees it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum PassStatus {
    Planned,
    /// On its way to this stop.
    Driving,
    Arrived,
    Passed,
    Cancelled,
    Unknown,
}

/// One stop of one journey.
#[derive(Clone, Debug, PartialEq)]
pub struct Kv8Pass {
    pub journey: JourneyKey,
    /// `FortifyOrderNumber`, as KV6's reinforcement number.
    pub reinforcement: u32,
    /// The stop's place in the journey (`UserStopOrderNumber`).
    pub order: u32,
    pub user_stop_code: String,
    pub status: PassStatus,
    pub expected_arrival: Option<Timestamp>,
    pub expected_departure: Option<Timestamp>,
    pub recorded_arrival: Option<Timestamp>,
    pub recorded_departure: Option<Timestamp>,
    /// The scheduled times, as GOVI has them.
    pub target_arrival: Option<Timestamp>,
    pub target_departure: Option<Timestamp>,
    pub updated_at: Timestamp,
}

pub fn parse(body: &[u8]) -> Result<Vec<Kv8Pass>, ParseError> {
    let text = std::str::from_utf8(body).map_err(|error| ParseError(error.to_string()))?;
    let zone = TimeZone::get("Europe/Amsterdam")
        .map_err(|error| ParseError(format!("time zone: {error}")))?;
    let mut passes = Vec::new();
    let mut table = "";
    let mut columns: HashMap<&str, usize> = HashMap::new();
    for line in text.lines() {
        let line = line.trim_start_matches('\u{feff}').trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("\\T") {
            table = rest.split('|').next().unwrap_or("");
            columns.clear();
        } else if let Some(rest) = line.strip_prefix("\\L") {
            // OperatorCode appears twice; the first is kept.
            columns.clear();
            for (index, name) in rest.split('|').enumerate() {
                columns.entry(name).or_insert(index);
            }
        } else if !line.starts_with('\\') && table == "DATEDPASSTIME" && !line.is_empty() {
            let values: Vec<&str> = line.split('|').collect();
            if let Some(pass) = row(&values, &columns, &zone) {
                passes.push(pass);
            }
        }
    }
    Ok(passes)
}

fn row(values: &[&str], columns: &HashMap<&str, usize>, zone: &TimeZone) -> Option<Kv8Pass> {
    let field = |name: &str| {
        let value = *values.get(*columns.get(name)?)?;
        (value != "\\0" && !value.is_empty()).then_some(value)
    };
    let operating_day: Date = field("OperationDate")?.parse().ok()?;
    let time = |name: &str| clock(field(name)?, operating_day, zone);
    // The first stop has no arrival and the last no departure; KV8 writes
    // them as midnight.
    let stop_type = field("JourneyStopType").unwrap_or("");
    let arrival = |name: &str| time(name).filter(|_| stop_type != "FIRST");
    let departure = |name: &str| time(name).filter(|_| stop_type != "LAST");
    Some(Kv8Pass {
        journey: JourneyKey {
            data_owner: field("DataOwnerCode")?.to_owned(),
            line_planning_number: field("LinePlanningNumber")?.to_owned(),
            operating_day,
            journey_number: field("JourneyNumber")?.parse().ok()?,
        },
        reinforcement: field("FortifyOrderNumber")
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
        order: field("UserStopOrderNumber")?.parse().ok()?,
        user_stop_code: field("UserStopCode")?.to_owned(),
        status: match field("TripStopStatus") {
            Some("PLANNED") => PassStatus::Planned,
            Some("DRIVING") => PassStatus::Driving,
            Some("ARRIVED") => PassStatus::Arrived,
            Some("PASSED") => PassStatus::Passed,
            Some("CANCEL") => PassStatus::Cancelled,
            _ => PassStatus::Unknown,
        },
        expected_arrival: arrival("ExpectedArrivalTime"),
        expected_departure: departure("ExpectedDepartureTime"),
        recorded_arrival: arrival("RecordedArrivalTime"),
        recorded_departure: departure("RecordedDepartureTime"),
        target_arrival: arrival("TargetArrivalTime"),
        target_departure: departure("TargetDepartureTime"),
        updated_at: field("LastUpdateTimeStamp")?.parse().ok()?,
    })
}

/// `HH:MM:SS` on `day` in Dutch local time, hours past 24 being the next day.
fn clock(text: &str, day: Date, zone: &TimeZone) -> Option<Timestamp> {
    let mut parts = text.split(':').map(|part| part.parse::<i64>());
    let (hours, minutes, seconds) = (
        parts.next()?.ok()?,
        parts.next()?.ok()?,
        parts.next()?.ok()?,
    );
    let midnight = day.to_zoned(zone.clone()).ok()?;
    let offset = SignedDuration::from_secs(hours * 3600 + minutes * 60 + seconds);
    // Wall-clock time, so a DST change during the night shifts it with it.
    let local = midnight.datetime().checked_add(offset).ok()?;
    Some(local.to_zoned(zone.clone()).ok()?.timestamp())
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    const SAMPLE: &[u8] = include_bytes!("../../tests/fixtures/ndov/kv8_passtimes.ctx");

    #[test]
    fn parses_pass_times_per_stop() {
        let passes = parse(SAMPLE).unwrap();
        assert_eq!(passes.len(), 3);
        let journey = JourneyKey {
            data_owner: "EBS".to_owned(),
            line_planning_number: "4207".to_owned(),
            operating_day: date(2026, 12, 5),
            journey_number: 6025,
        };
        let at = |value: &str| -> Option<Timestamp> { Some(value.parse().unwrap()) };

        let driving = &passes[0];
        assert_eq!(driving.journey, journey);
        assert_eq!(
            (driving.order, driving.user_stop_code.as_str()),
            (16, "49003320")
        );
        assert_eq!(driving.status, PassStatus::Driving);
        // Running early: expected 20:11:35 for a scheduled 20:17:11.
        assert_eq!(driving.expected_arrival, at("2026-12-05T19:11:35Z"));
        assert_eq!(driving.recorded_departure, None);
        assert_eq!(driving.target_arrival, at("2026-12-05T19:17:11Z"));
        assert_eq!(driving.updated_at, "2026-12-05T19:11:26Z".parse().unwrap());

        // The last stop has no departure, though KV8 writes 00:00:00.
        let last = &passes[1];
        assert_eq!(last.expected_arrival, at("2026-12-05T19:12:29Z"));
        assert_eq!(last.expected_departure, None);

        let passed = &passes[2];
        assert_eq!(passed.status, PassStatus::Passed);
        assert_eq!(passed.expected_departure, at("2026-12-05T19:11:26Z"));
    }

    #[test]
    fn times_past_midnight_are_the_next_day() {
        let zone = TimeZone::get("Europe/Amsterdam").unwrap();
        assert_eq!(
            clock("24:30:00", date(2026, 12, 5), &zone),
            Some("2026-12-05T23:30:00Z".parse().unwrap())
        );
    }
}
