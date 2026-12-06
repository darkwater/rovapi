//! Paging through lists gathered from several service dates, and the
//! cursors clients hold between pages.
//!
//! A list on a day spans two or three service dates, queried separately.
//! Each query fetches one item more than the page holds, so after merging
//! there is a next page exactly when more than `limit` items came back.

use jiff::Timestamp;

/// The first `limit` of `items` in cursor order, and the cursor of the last
/// of them when more items follow.
pub(super) fn page<T, C: Ord>(
    mut items: Vec<T>,
    limit: usize,
    cursor: impl Fn(&T) -> C,
) -> (Vec<T>, Option<C>) {
    items.sort_by_cached_key(&cursor);
    let next = (items.len() > limit).then(|| cursor(&items[limit - 1]));
    items.truncate(limit);
    (items, next)
}

/// A position in a departure list: after this (instant, trip, stop
/// sequence). Fields are in list order, so the derived order is too.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DepartureCursor {
    pub at: Timestamp,
    pub trip: String,
    pub sequence: u32,
}

impl DepartureCursor {
    /// `{unix seconds}_{sequence}_{trip}`: the trip ID goes last because it
    /// may itself contain underscores.
    pub fn encode(&self) -> String {
        format!("{}_{}_{}", self.at.as_second(), self.sequence, self.trip)
    }

    pub fn decode(cursor: &str) -> Option<Self> {
        let (seconds, rest) = cursor.split_once('_')?;
        let (sequence, trip) = rest.split_once('_')?;
        Some(Self {
            at: Timestamp::from_second(seconds.parse().ok()?).ok()?,
            trip: trip.to_owned(),
            sequence: sequence.parse().ok()?,
        })
    }
}

pub fn decode_departure_cursor(cursor: &str) -> Option<DepartureCursor> {
    DepartureCursor::decode(cursor)
}

/// A position in a route's trip list: after this (first departure instant,
/// trip). Fields are in list order, so the derived order is too.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RouteTripsCursor {
    pub at: Timestamp,
    pub trip: String,
}

impl RouteTripsCursor {
    /// `{unix seconds}_{trip}`.
    pub fn encode(&self) -> String {
        format!("{}_{}", self.at.as_second(), self.trip)
    }

    pub fn decode(cursor: &str) -> Option<Self> {
        let (seconds, trip) = cursor.split_once('_')?;
        Some(Self {
            at: Timestamp::from_second(seconds.parse().ok()?).ok()?,
            trip: trip.to_owned(),
        })
    }
}

pub fn decode_route_trips_cursor(cursor: &str) -> Option<RouteTripsCursor> {
    RouteTripsCursor::decode(cursor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn departure_cursors_round_trip_trip_ids_with_separators() {
        let cursor = DepartureCursor {
            at: Timestamp::from_second(1_791_025_661).unwrap(),
            trip: "trip_1_x".to_owned(),
            sequence: 7,
        };
        assert_eq!(cursor.encode(), "1791025661_7_trip_1_x");
        assert_eq!(DepartureCursor::decode(&cursor.encode()), Some(cursor));
    }

    #[test]
    fn route_trip_cursors_round_trip_trip_ids_with_separators() {
        let cursor = RouteTripsCursor {
            at: Timestamp::from_second(1_791_025_661).unwrap(),
            trip: "trip_1_x".to_owned(),
        };
        assert_eq!(cursor.encode(), "1791025661_trip_1_x");
        assert_eq!(RouteTripsCursor::decode(&cursor.encode()), Some(cursor));
    }

    #[test]
    fn pages_merge_in_cursor_order_and_point_past_the_last_item() {
        let (items, next) = page(vec![5, 1, 4, 2, 3], 3, |item| *item);
        assert_eq!(items, [1, 2, 3]);
        assert_eq!(next, Some(3));
        let (items, next) = page(vec![2, 1], 3, |item| *item);
        assert_eq!(items, [1, 2]);
        assert_eq!(next, None);
    }
}
