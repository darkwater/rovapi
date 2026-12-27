//! When each line's vehicles last reported live data.
//!
//! Some lines are said to report but never do: they do not run at all (an
//! event's shuttle, in the timetable all year), or their operator does not
//! pass their data on. Remembering reports for a while tells them apart from
//! a line with one trip that is not reported.

use std::collections::HashMap;

use jiff::{Span, civil::Date};
use serde::{Deserialize, Serialize};

use super::{JourneyKey, RealtimeTripId, successors::Successors};

/// A line without reports for this long is silent.
const SILENT_AFTER_DAYS: i32 = 14;
/// Reports older than this are forgotten.
const FORGET_AFTER_DAYS: i32 = 60;

/// The last operating day with a report per data owner and line.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LineReports {
    /// The first day with reports at all.
    since: Option<Date>,
    last: HashMap<String, HashMap<String, Date>>,
}

impl LineReports {
    /// What the journeys vehicles ran in turn tell about their lines.
    pub fn from_successors(successors: &Successors) -> Self {
        let mut lines = Self::default();
        for (journey, date) in successors.seen() {
            if let Ok(id) = journey.parse::<RealtimeTripId>()
                && let Some(journey) = id.on(date)
            {
                lines.record(&journey);
            }
        }
        lines
    }

    pub fn record(&mut self, journey: &JourneyKey) {
        let day = journey.operating_day;
        if self.since.is_none_or(|since| day < since) {
            self.since = Some(day);
        }
        // Called for every report: look before copying the names.
        let known = self
            .last
            .get_mut(&journey.data_owner)
            .and_then(|lines| lines.get_mut(&journey.line_planning_number));
        match known {
            Some(last) => *last = day.max(*last),
            None => {
                self.last
                    .entry(journey.data_owner.clone())
                    .or_default()
                    .insert(journey.line_planning_number.clone(), day);
            }
        }
    }

    /// Whether the line of `journey` has not reported for so long that it
    /// is not expected to; false while that is not known yet.
    pub fn silent(&self, journey: &JourneyKey) -> bool {
        let day = journey.operating_day;
        let Ok(oldest) = day.checked_sub(Span::new().days(SILENT_AFTER_DAYS)) else {
            return false;
        };
        let last = self
            .last
            .get(&journey.data_owner)
            .and_then(|lines| lines.get(&journey.line_planning_number));
        self.since.is_some_and(|since| since <= oldest) && last.is_none_or(|&last| last < oldest)
    }

    /// Forgets old reports, and that there were reports before them.
    pub fn prune(&mut self, today: Date) {
        let Ok(oldest) = today.checked_sub(Span::new().days(FORGET_AFTER_DAYS)) else {
            return;
        };
        self.since = self.since.map(|since| since.max(oldest));
        self.last.retain(|_, lines| {
            lines.retain(|_, last| *last >= oldest);
            !lines.is_empty()
        });
    }

    pub fn is_empty(&self) -> bool {
        self.last.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn journey(line: &str, operating_day: Date) -> JourneyKey {
        JourneyKey {
            data_owner: "HTM".to_owned(),
            line_planning_number: line.to_owned(),
            operating_day,
            journey_number: 1,
        }
    }

    #[test]
    fn lines_are_silent_after_two_weeks_without_reports() {
        let mut lines = LineReports::default();
        let today = date(2026, 12, 28);
        assert!(!lines.silent(&journey("90", today)), "nothing known yet");
        lines.record(&journey("1", date(2026, 12, 20)));
        assert!(!lines.silent(&journey("90", today)), "known too briefly");
        lines.record(&journey("2", date(2026, 12, 14)));
        assert!(lines.silent(&journey("90", today)));
        assert!(!lines.silent(&journey("1", today)));
        assert!(!lines.silent(&journey("2", today)));
        assert!(lines.silent(&journey("2", date(2026, 12, 29))));
    }

    #[test]
    fn old_reports_are_forgotten() {
        let mut lines = LineReports::default();
        lines.record(&journey("1", date(2026, 10, 1)));
        lines.record(&journey("2", date(2026, 12, 1)));
        lines.prune(date(2026, 12, 28));
        assert_eq!(lines.last["HTM"].len(), 1);
        assert_eq!(lines.since, Some(date(2026, 10, 29)));
    }

    #[test]
    fn learned_successors_tell_which_lines_reported() {
        let mut successors = Successors::default();
        let day = date(2026, 12, 14);
        successors.record(&journey("1", day), &journey("2", day));
        let lines = LineReports::from_successors(&successors);
        assert_eq!(lines.last["HTM"].len(), 2);
        assert_eq!(lines.since, Some(day));
    }
}
