//! Days: validity periods, and the sets of days services run on.

use std::{collections::HashMap, ops::Index};

use jiff::{ToSpan, civil::Date};

/// An inclusive range of days, such as a timetable's validity period.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateRange {
    pub first: Date,
    pub last: Date,
}

impl DateRange {
    pub const fn new(first: Date, last: Date) -> Self {
        Self { first, last }
    }

    /// Every day from `first` on.
    pub const fn starting(first: Date) -> Self {
        Self::new(first, Date::MAX)
    }

    pub fn contains(self, date: Date) -> bool {
        self.first <= date && date <= self.last
    }

    /// The days in both ranges; empty (`first > last`) when they do not
    /// overlap.
    pub fn intersection(self, other: Self) -> Self {
        Self::new(self.first.max(other.first), self.last.min(other.last))
    }

    /// The days in order.
    pub fn days(self) -> impl Iterator<Item = Date> {
        self.first
            .series(1.day())
            .take_while(move |date| *date <= self.last)
    }
}

/// A set of days, kept sorted so that equal sets compare and hash equal.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct DaySet(Vec<Date>);

impl DaySet {
    /// The days marked `1` in a string of `0`s and `1`s whose first
    /// character stands for `first`: NeTEx `ValidDayBits` and IFF footnotes.
    pub fn from_bits(first: Date, bits: &[u8]) -> Self {
        Self(
            first
                .series(1.day())
                .zip(bits)
                .filter(|(_, bit)| **bit == b'1')
                .map(|(date, _)| date)
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn contains(&self, date: Date) -> bool {
        self.0.binary_search(&date).is_ok()
    }

    /// The days in order.
    pub fn iter(&self) -> impl Iterator<Item = Date> + '_ {
        self.0.iter().copied()
    }

    pub fn first(&self) -> Option<Date> {
        self.0.first().copied()
    }

    pub fn last(&self) -> Option<Date> {
        self.0.last().copied()
    }

    pub fn intersection(&self, other: &Self) -> Self {
        self.iter().filter(|date| other.contains(*date)).collect()
    }

    pub fn difference(&self, other: &Self) -> Self {
        self.iter().filter(|date| !other.contains(*date)).collect()
    }

    /// The days that fall in `range`.
    pub fn within(&self, range: DateRange) -> Self {
        self.iter().filter(|date| range.contains(*date)).collect()
    }

    /// Keeps the days on the weekdays of `mask`, where bit 0 is Monday.
    pub fn retain_weekdays(&mut self, mask: u8) {
        self.0
            .retain(|date| mask & (1 << date.weekday().to_monday_zero_offset()) != 0);
    }
}

impl FromIterator<Date> for DaySet {
    fn from_iter<I: IntoIterator<Item = Date>>(dates: I) -> Self {
        let mut dates: Vec<Date> = dates.into_iter().collect();
        dates.sort_unstable();
        dates.dedup();
        Self(dates)
    }
}

/// Refers to one of a timetable's [`DaySets`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DaySetId(usize);

impl DaySetId {
    pub fn index(self) -> usize {
        self.0
    }
}

/// The distinct day sets of a timetable, each stored once.
///
/// Thousands of journeys share a handful of day sets, so journeys refer to
/// them by id: the feed builder then turns each set into a GTFS service once,
/// not once per journey.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DaySets {
    sets: Vec<DaySet>,
    ids: HashMap<DaySet, DaySetId>,
}

impl DaySets {
    /// The id of `set`, adding it if it is new.
    pub fn intern(&mut self, set: DaySet) -> DaySetId {
        if let Some(&id) = self.ids.get(&set) {
            return id;
        }
        let id = DaySetId(self.sets.len());
        self.sets.push(set.clone());
        self.ids.insert(set, id);
        id
    }

    pub fn len(&self) -> usize {
        self.sets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sets.is_empty()
    }
}

impl Index<DaySetId> for DaySets {
    type Output = DaySet;

    fn index(&self, id: DaySetId) -> &DaySet {
        &self.sets[id.0]
    }
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    #[test]
    fn ranges_list_and_clip_their_days() {
        let range = DateRange::new(date(2026, 12, 30), date(2027, 1, 2));
        assert_eq!(range.days().count(), 4);
        assert!(range.contains(date(2027, 1, 1)));
        assert!(!range.contains(date(2027, 1, 3)));
        let clipped = range.intersection(DateRange::starting(date(2027, 1, 1)));
        assert_eq!(
            clipped.days().collect::<Vec<_>>(),
            [date(2027, 1, 1), date(2027, 1, 2)]
        );
        assert_eq!(
            range
                .intersection(DateRange::starting(date(2027, 2, 1)))
                .days()
                .count(),
            0
        );
        assert_eq!(DateRange::starting(Date::MAX).days().count(), 1);
    }

    #[test]
    fn sets_come_from_bits_and_combine() {
        let set = DaySet::from_bits(date(2026, 12, 7), b"1101");
        assert_eq!(
            set.iter().collect::<Vec<_>>(),
            [date(2026, 12, 7), date(2026, 12, 8), date(2026, 12, 10)]
        );
        let other: DaySet = [date(2026, 12, 10), date(2026, 12, 8), date(2026, 12, 8)]
            .into_iter()
            .collect();
        assert_eq!(other.len(), 2);
        assert_eq!(set.intersection(&other), other);
        assert_eq!(
            set.difference(&other).iter().collect::<Vec<_>>(),
            [date(2026, 12, 7)]
        );
        let mut weekdays = set.clone();
        // Monday and Thursday.
        weekdays.retain_weekdays(0b000_1001);
        assert_eq!(
            weekdays.iter().collect::<Vec<_>>(),
            [date(2026, 12, 7), date(2026, 12, 10)]
        );
    }

    #[test]
    fn equal_sets_are_stored_once() {
        let mut sets = DaySets::default();
        let first = sets.intern(DaySet::from_bits(date(2026, 12, 7), b"01"));
        let second = sets.intern(DaySet::from_bits(date(2026, 12, 8), b"1"));
        assert_eq!(first, second);
        assert_eq!(sets.len(), 1);
        assert_eq!(sets[first].first(), Some(date(2026, 12, 8)));
    }
}
