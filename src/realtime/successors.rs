//! Which journey a vehicle ran next, learned from its reports.
//!
//! Not every operator publishes blocks (the trips one vehicle runs in
//! turn); Qbuzz, for one, does not. Their vehicles run the same trips in
//! the same order on most days of the same kind, so the journey a vehicle
//! started after another one on an earlier day is a good guess of what
//! follows that journey today.

use std::collections::HashMap;

use jiff::{
    Timestamp,
    civil::{Date, Weekday},
};
use serde::{Deserialize, Serialize};

use super::JourneyKey;

/// Days of observations remembered per journey: one per weekday.
const MAX_PER_JOURNEY: usize = 7;
/// Observations older than this are forgotten; timetables change.
const FORGET_AFTER_DAYS: i32 = 35;

/// One observation: on `date` (the earlier journey's operating day), a
/// vehicle started `next` after the journey.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Seen {
    next: String,
    date: Date,
}

/// Learned successors by the earlier journey's `realtime_trip_id`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Successors {
    by_journey: HashMap<String, Vec<Seen>>,
}

impl Successors {
    /// Notes that a vehicle started `next` after `previous`. The newest
    /// observation for a weekday replaces the one before it.
    pub fn record(&mut self, previous: &JourneyKey, next: &JourneyKey) {
        let date = previous.operating_day;
        let seen = self
            .by_journey
            .entry(previous.realtime_id().to_string())
            .or_default();
        seen.retain(|old| old.date.weekday() != date.weekday() || old.date > date);
        if seen
            .iter()
            .any(|old| old.date > date && old.date.weekday() == date.weekday())
        {
            return;
        }
        seen.push(Seen {
            next: next.realtime_id().to_string(),
            date,
        });
        if seen.len() > MAX_PER_JOURNEY {
            seen.sort_by_key(|old| old.date);
            seen.remove(0);
        }
    }

    /// The journey (`realtime_trip_id`) most likely to follow `realtime_id`
    /// on `date`: the latest seen on the same weekday, else on a day of
    /// the same kind (Monday to Friday, Saturday or Sunday).
    pub fn next(&self, realtime_id: &str, date: Date) -> Option<&str> {
        let seen = self.by_journey.get(realtime_id)?;
        let latest = |matches: &dyn Fn(Weekday) -> bool| {
            seen.iter()
                .filter(|old| matches(old.date.weekday()))
                .max_by_key(|old| old.date)
        };
        latest(&|weekday| weekday == date.weekday())
            .or_else(|| latest(&|weekday| day_kind(weekday) == day_kind(date.weekday())))
            .map(|old| old.next.as_str())
    }

    /// Every journey a vehicle ran as far as remembered, with its day.
    pub fn seen(&self) -> impl Iterator<Item = (&str, Date)> {
        self.by_journey.iter().flat_map(|(journey, seen)| {
            seen.iter()
                .flat_map(move |old| [(journey.as_str(), old.date), (old.next.as_str(), old.date)])
        })
    }

    /// Forgets observations from more than five weeks before `now`.
    pub fn prune(&mut self, now: Timestamp) {
        let Ok(oldest) = now
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date()
            .checked_sub(jiff::Span::new().days(FORGET_AFTER_DAYS))
        else {
            return;
        };
        self.by_journey.retain(|_, seen| {
            seen.retain(|old| old.date >= oldest);
            !seen.is_empty()
        });
    }

    pub fn len(&self) -> usize {
        self.by_journey.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_journey.is_empty()
    }
}

fn day_kind(weekday: Weekday) -> u8 {
    match weekday {
        Weekday::Saturday => 1,
        Weekday::Sunday => 2,
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn journey(line: &str, number: u32, day: Date) -> JourneyKey {
        JourneyKey {
            data_owner: "EX".to_owned(),
            line_planning_number: line.to_owned(),
            operating_day: day,
            journey_number: number,
        }
    }

    #[test]
    fn prefers_the_same_weekday_then_the_same_kind_of_day() {
        let mut successors = Successors::default();
        // Monday and Tuesday, 2 and 3 November 2026.
        let monday = date(2026, 11, 2);
        let tuesday = date(2026, 11, 3);
        successors.record(&journey("a", 101, monday), &journey("b", 201, monday));
        successors.record(&journey("a", 101, tuesday), &journey("b", 203, tuesday));

        assert_eq!(
            successors.next("EX:a:101", date(2026, 11, 9)),
            Some("EX:b:201")
        );
        assert_eq!(
            successors.next("EX:a:101", date(2026, 11, 10)),
            Some("EX:b:203")
        );
        // A Wednesday was never seen: the latest weekday wins.
        assert_eq!(
            successors.next("EX:a:101", date(2026, 11, 4)),
            Some("EX:b:203")
        );
        // Weekday journeys say nothing about Saturdays.
        assert_eq!(successors.next("EX:a:101", date(2026, 11, 7)), None);
        assert_eq!(successors.next("EX:a:103", tuesday), None);
    }

    #[test]
    fn a_newer_observation_replaces_one_from_the_same_weekday() {
        let mut successors = Successors::default();
        let week_one = date(2026, 11, 2);
        let week_two = date(2026, 11, 9);
        successors.record(&journey("a", 101, week_two), &journey("b", 205, week_two));
        // Delivered late: does not replace the newer one.
        successors.record(&journey("a", 101, week_one), &journey("b", 201, week_one));
        assert_eq!(successors.next("EX:a:101", week_two), Some("EX:b:205"));
        successors.record(
            &journey("a", 101, date(2026, 11, 16)),
            &journey("b", 207, week_two),
        );
        assert_eq!(successors.next("EX:a:101", week_two), Some("EX:b:207"));
        assert_eq!(successors.by_journey["EX:a:101"].len(), 1);
    }

    #[test]
    fn forgets_old_observations() {
        let mut successors = Successors::default();
        let day = date(2026, 11, 2);
        successors.record(&journey("a", 101, day), &journey("b", 201, day));
        successors.prune("2026-11-29T12:00:00Z".parse().unwrap());
        assert_eq!(successors.len(), 1);
        successors.prune("2026-12-10T12:00:00Z".parse().unwrap());
        assert!(successors.is_empty());
    }
}
