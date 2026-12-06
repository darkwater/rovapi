//! The lines departing from a stop within a time window.

use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
};

use jiff::Timestamp;
use rovapi_models::{Mode, Stop, StopLine, StopWithLines};
use rusqlite::params;

use super::{
    departures::{DepartureWindow, departure_branches},
    id_array,
    routes::RouteCache,
};
use crate::gtfs::service_day;
use crate::storage::{SqliteStore, StorageError};

/// The look-ahead for lines listed with stops.
#[derive(Clone, Copy, Debug)]
pub struct LinesWindow {
    pub from: Timestamp,
    pub until: Timestamp,
}

impl SqliteStore {
    /// Lines departing within `window` from each target stop, or from any
    /// platform of a target station.
    pub(super) fn lines_departing(
        &self,
        targets: &[i64],
        window: LinesWindow,
    ) -> Result<HashMap<i64, Vec<StopLine>>, StorageError> {
        type LineKey = (i64, Option<u8>, Option<String>);
        struct LineAccumulator {
            stop_ids: BTreeSet<String>,
            departures: u32,
            next_departure: Timestamp,
        }

        let mut members: HashMap<i64, Vec<(i64, String)>> = HashMap::new();
        let mut statement = self.connection.prepare_cached(
            "SELECT id, source_id, id FROM stops WHERE id IN rarray(?1)
             UNION ALL
             SELECT id, source_id, parent_id FROM stops WHERE parent_id IN rarray(?1)",
        )?;
        let mut rows = statement.query([id_array(targets)])?;
        while let Some(row) = rows.next()? {
            members
                .entry(row.get(0)?)
                .or_default()
                .push((row.get(2)?, row.get(1)?));
        }
        drop(rows);
        let member_ids: Vec<i64> = members.keys().copied().collect();

        let mut statement = self.connection.prepare_cached(
            "SELECT st.stop_id, t.route_id, t.direction_id,
                    COALESCE(st.stop_headsign, t.headsign),
                    count(*), min(st.departure_seconds)
             FROM stop_times AS st
             JOIN trips AS t ON t.id = st.trip_id
             JOIN service_dates AS sd ON sd.date = ?1 AND sd.service_id = t.service_id
             WHERE st.stop_id IN rarray(?2)
               AND st.departure_seconds >= ?3 AND st.departure_seconds < ?4
               AND st.stop_sequence < t.last_sequence
               AND COALESCE(st.pickup_type, 0) != 1
             GROUP BY 1, 2, 3, 4",
        )?;
        let timezone = self.timezone()?;
        let members_value = id_array(&member_ids);
        let mut grouped: HashMap<i64, HashMap<LineKey, LineAccumulator>> = HashMap::new();
        let window = DepartureWindow::Between(window.from, window.until);
        for branch in departure_branches(&window, None, &timezone) {
            let mut rows = statement.query(params![
                service_day::compact(branch.day.date()),
                members_value,
                branch.low,
                branch.high
            ])?;
            while let Some(row) = rows.next()? {
                let member: i64 = row.get(0)?;
                let key: LineKey = (row.get(1)?, row.get(2)?, row.get(3)?);
                let departures: u32 = row.get(4)?;
                let next = branch.day.at(row.get(5)?);
                for (target, member_source_id) in members.get(&member).into_iter().flatten() {
                    let line = grouped
                        .entry(*target)
                        .or_default()
                        .entry(key.clone())
                        .or_insert_with(|| LineAccumulator {
                            stop_ids: BTreeSet::new(),
                            departures: 0,
                            next_departure: next,
                        });
                    line.stop_ids.insert(member_source_id.clone());
                    line.departures += departures;
                    line.next_departure = line.next_departure.min(next);
                }
            }
        }

        let mut routes = RouteCache::default();
        let mut result = HashMap::with_capacity(grouped.len());
        for (target, lines) in grouped {
            let mut lines = lines
                .into_iter()
                .map(|((route_id, direction_id, headsign), line)| {
                    Ok(StopLine {
                        route: routes.get(self, route_id)?,
                        direction_id,
                        headsign,
                        stop_ids: line.stop_ids.into_iter().map(Into::into).collect(),
                        departures: line.departures,
                        next_departure: line.next_departure,
                    })
                })
                .collect::<Result<Vec<_>, StorageError>>()?;
            lines.sort_by(|left, right| {
                mode_rank(left.route.mode)
                    .cmp(&mode_rank(right.route.mode))
                    .then_with(|| {
                        natural_cmp(
                            left.route.short_name.as_deref().unwrap_or(""),
                            right.route.short_name.as_deref().unwrap_or(""),
                        )
                    })
                    .then_with(|| left.route.id.cmp(&right.route.id))
                    .then_with(|| left.direction_id.cmp(&right.direction_id))
                    .then_with(|| right.departures.cmp(&left.departures))
            });
            result.insert(target, lines);
        }
        Ok(result)
    }

    pub(super) fn with_lines(
        &self,
        stops: Vec<(i64, Stop)>,
        window: Option<LinesWindow>,
    ) -> Result<Vec<StopWithLines>, StorageError> {
        let Some(window) = window else {
            return Ok(stops
                .into_iter()
                .map(|(_, stop)| StopWithLines { stop, lines: None })
                .collect());
        };
        let ids: Vec<i64> = stops.iter().map(|(id, _)| *id).collect();
        let mut lines = self.lines_departing(&ids, window)?;
        Ok(stops
            .into_iter()
            .map(|(id, stop)| StopWithLines {
                stop,
                lines: Some(lines.remove(&id).unwrap_or_default()),
            })
            .collect())
    }
}

fn mode_rank(mode: Mode) -> u8 {
    match mode {
        Mode::Rail => 0,
        Mode::Metro => 1,
        Mode::Tram => 2,
        Mode::Bus | Mode::Trolleybus => 3,
        Mode::Ferry => 4,
        _ => 5,
    }
}

/// Orders "2" before "10" and "N12" after "N2".
fn natural_cmp(left: &str, right: &str) -> Ordering {
    fn split(value: &str) -> (&str, Option<u64>, &str) {
        let start = value
            .find(|c: char| c.is_ascii_digit())
            .unwrap_or(value.len());
        let digits_end = value[start..]
            .find(|c: char| !c.is_ascii_digit())
            .map_or(value.len(), |end| start + end);
        (
            &value[..start],
            value[start..digits_end].parse().ok(),
            &value[digits_end..],
        )
    }
    let (left_prefix, left_number, left_rest) = split(left);
    let (right_prefix, right_number, right_rest) = split(right);
    left_prefix
        .cmp(right_prefix)
        .then_with(|| left_number.cmp(&right_number))
        .then_with(|| left_rest.cmp(right_rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn natural_order_compares_embedded_numbers() {
        let mut names = vec!["10", "2", "N12", "N2", "1a", "1"];
        names.sort_by(|left, right| natural_cmp(left, right));
        assert_eq!(names, ["1", "1a", "2", "10", "N2", "N12"]);
    }
}
