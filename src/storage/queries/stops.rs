//! Stops: by ID, by name, by place, and their operator stop codes.

use std::collections::HashMap;

use rovapi_models::{
    Bounds, NearbyStop, Stop, StopDetail, StopDetails, StopWithLines, StopsInRect,
};
use rusqlite::{OptionalExtension, Row, params};

use super::{
    id_array,
    lines::LinesWindow,
    rows::{Cols, Columns, read},
};
use crate::geo::{EARTH_RADIUS_METRES, LatLon};
use crate::storage::{SqliteStore, StorageError};

impl SqliteStore {
    pub fn stop(&self, source_id: &str) -> Result<Option<Stop>, StorageError> {
        Ok(self
            .connection
            .prepare_cached(&format!(
                "SELECT {columns} FROM stops AS s {joins} WHERE s.source_id = ?1",
                columns = Stop::columns("s"),
                joins = Stop::joins("s"),
            ))?
            .query_row([source_id], read::<Stop>)
            .optional()?)
    }

    pub fn stop_details(
        &self,
        source_id: &str,
        window: LinesWindow,
    ) -> Result<Option<StopDetails>, StorageError> {
        let Some((id, parent_id)) = self
            .connection
            .prepare_cached("SELECT id, parent_id FROM stops WHERE source_id = ?1")?
            .query_row([source_id], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
            })
            .optional()?
        else {
            return Ok(None);
        };
        let stop = self.stop_by_id(id)?;
        let parent = parent_id.map(|id| self.stop_by_id(id)).transpose()?;
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT {columns} FROM stops AS s {joins}
             WHERE s.parent_id = ?1
             ORDER BY s.platform_code IS NULL, length(s.platform_code), s.platform_code, s.source_id",
            columns = Stop::columns("s"),
            joins = Stop::joins("s"),
        ))?;
        let children = statement
            .query_map([id], read::<Stop>)?
            .collect::<Result<Vec<_>, _>>()?;
        let lines = self
            .lines_departing(&[id], window)?
            .remove(&id)
            .unwrap_or_default();
        Ok(Some(StopDetails {
            stop,
            parent,
            children,
            lines,
            alerts: Vec::new(),
        }))
    }

    pub fn search_places(
        &self,
        query: &str,
        limit: usize,
        window: LinesWindow,
    ) -> Result<Vec<StopWithLines>, StorageError> {
        let Some(query) = fts_prefix_query(query) else {
            return Ok(Vec::new());
        };
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT s.id, {columns}
             FROM place_search JOIN stops AS s ON s.id = place_search.rowid {joins}
             WHERE place_search MATCH ?1
             ORDER BY s.departure_count = 0, bm25(place_search), s.departure_count DESC,
                      length(s.name), s.source_id
             LIMIT ?2",
            columns = Stop::columns("s"),
            joins = Stop::joins("s"),
        ))?;
        let stops = statement
            .query_map(params![query, limit as i64], stop_with_id)?
            .collect::<Result<Vec<_>, _>>()?;
        self.with_lines(stops, Some(window))
    }

    /// Stops (not stations) with departing lines within `radius_metres`, nearest first.
    pub fn nearby_stops(
        &self,
        centre: LatLon,
        radius_metres: f64,
        limit: usize,
        window: LinesWindow,
    ) -> Result<Vec<NearbyStop>, StorageError> {
        let latitude_delta = (radius_metres / EARTH_RADIUS_METRES).to_degrees();
        let longitude_delta =
            latitude_delta / centre.lat.to_radians().cos().abs().max(f64::EPSILON);
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT s.id, {columns}
             FROM stop_spatial AS sp JOIN stops AS s ON s.id = sp.stop_id {joins}
             WHERE sp.min_latitude <= ?2 AND sp.max_latitude >= ?1
               AND sp.min_longitude <= ?4 AND sp.max_longitude >= ?3
               AND s.location_type = 0",
            columns = Stop::columns("s"),
            joins = Stop::joins("s"),
        ))?;
        let rows = statement.query_map(
            params![
                centre.lat - latitude_delta,
                centre.lat + latitude_delta,
                centre.lon - longitude_delta,
                centre.lon + longitude_delta,
            ],
            stop_with_id,
        )?;
        let mut candidates = Vec::new();
        for row in rows {
            let (id, stop) = row?;
            let (Some(stop_latitude), Some(stop_longitude)) = (stop.latitude, stop.longitude)
            else {
                continue;
            };
            let distance = centre.distance(LatLon::new(stop_latitude, stop_longitude));
            if distance <= radius_metres {
                candidates.push((distance, id, stop));
            }
        }
        candidates.sort_by(|left, right| left.0.total_cmp(&right.0));
        // Stops where nothing departs in the window are noise here, so look up
        // lines in batches until enough stops have some.
        let mut nearby = Vec::with_capacity(limit);
        for batch in candidates.chunks(limit.max(8)) {
            let ids: Vec<i64> = batch.iter().map(|(_, id, _)| *id).collect();
            let mut lines = self.lines_departing(&ids, window)?;
            for (distance_metres, id, stop) in batch {
                if let Some(lines) = lines.remove(id).filter(|lines| !lines.is_empty()) {
                    nearby.push(NearbyStop {
                        stop: StopWithLines {
                            stop: stop.clone(),
                            lines: Some(lines),
                        },
                        distance_metres: *distance_metres,
                    });
                }
            }
            if nearby.len() >= limit {
                break;
            }
        }
        nearby.truncate(limit);
        Ok(nearby)
    }

    pub fn stops_in_rect(
        &self,
        bounds: &Bounds,
        limit: usize,
        lines: Option<LinesWindow>,
        detail: Option<StopDetail>,
    ) -> Result<StopsInRect, StorageError> {
        let mut statement = self.connection.prepare_cached(&format!(
            "SELECT s.id, {columns}
             FROM stop_spatial AS sp JOIN stops AS s ON s.id = sp.stop_id {joins}
             WHERE sp.min_latitude <= ?3 AND sp.max_latitude >= ?1
               AND sp.min_longitude <= ?4 AND sp.max_longitude >= ?2
               AND {shown}
             LIMIT ?5",
            columns = Stop::columns("s"),
            joins = Stop::joins("s"),
            shown = shown_at(detail),
        ))?;
        let rows = statement.query_map(
            params![
                bounds.min_lat,
                bounds.min_lon,
                bounds.max_lat,
                bounds.max_lon,
                limit as i64 + 1
            ],
            stop_with_id,
        )?;
        let mut stops = rows.collect::<Result<Vec<_>, _>>()?;
        let truncated = stops.len() > limit;
        stops.truncate(limit);
        Ok(StopsInRect {
            stops: self.with_lines(stops, lines)?,
            truncated,
        })
    }

    /// Operator stop codes `(data owner, user stop code)` of a stop, or of a
    /// station and its platforms. Empty for an unknown stop.
    pub fn stop_codes(&self, source_id: &str) -> Result<Vec<(String, String)>, StorageError> {
        let Some(id) = self.stop_id(source_id)? else {
            return Ok(Vec::new());
        };
        let mut statement = self.connection.prepare_cached(
            "SELECT DISTINCT data_owner, user_stop_code FROM stop_codes
             WHERE stop_id IN rarray(?1) ORDER BY 1, 2",
        )?;
        let rows = statement.query_map([id_array(&self.stop_set(id)?)], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The stops carrying each operator stop code.
    pub fn stops_for_codes(
        &self,
        codes: &[(String, String)],
    ) -> Result<HashMap<(String, String), Vec<String>>, StorageError> {
        let mut statement = self.connection.prepare_cached(
            "SELECT s.source_id FROM stop_codes AS sc JOIN stops AS s ON s.id = sc.stop_id
             WHERE sc.data_owner = ?1 AND sc.user_stop_code = ?2 ORDER BY s.source_id",
        )?;
        let mut found = HashMap::new();
        for code in codes {
            let stops = statement
                .query_map(params![code.0, code.1], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            if !stops.is_empty() {
                found.insert(code.clone(), stops);
            }
        }
        Ok(found)
    }

    pub(super) fn stop_id(&self, source_id: &str) -> Result<Option<i64>, StorageError> {
        Ok(self
            .connection
            .prepare_cached("SELECT id FROM stops WHERE source_id = ?1")?
            .query_row([source_id], |row| row.get(0))
            .optional()?)
    }

    fn stop_by_id(&self, id: i64) -> Result<Stop, StorageError> {
        Ok(self
            .connection
            .prepare_cached(&format!(
                "SELECT {columns} FROM stops AS s {joins} WHERE s.id = ?1",
                columns = Stop::columns("s"),
                joins = Stop::joins("s"),
            ))?
            .query_row([id], read::<Stop>)?)
    }

    /// A stop plus its child platforms, for a station.
    pub(super) fn stop_set(&self, id: i64) -> Result<Vec<i64>, StorageError> {
        let mut ids = vec![id];
        let mut statement = self
            .connection
            .prepare_cached("SELECT id FROM stops WHERE parent_id = ?1")?;
        for child in statement.query_map([id], |row| row.get(0))? {
            ids.push(child?);
        }
        Ok(ids)
    }
}

/// A stop with its internal ID, from `s.id` followed by its columns.
/// Which stops, `s` in the query, a map with this much detail shows.
fn shown_at(detail: Option<StopDetail>) -> &'static str {
    match detail {
        None => "TRUE",
        Some(StopDetail::Train) => r#"s.parent_id IS NULL AND s.modes LIKE '%"rail"%'"#,
        Some(StopDetail::Metro) => {
            r#"s.parent_id IS NULL AND (s.modes LIKE '%"rail"%' OR s.modes LIKE '%"metro"%')"#
        }
        Some(StopDetail::Major) => {
            r#"s.parent_id IS NULL
               AND (s.major OR s.modes LIKE '%"rail"%' OR s.modes LIKE '%"metro"%')"#
        }
        Some(StopDetail::Places) => "s.parent_id IS NULL AND s.modes != '[]'",
        Some(StopDetail::Platforms) => {
            "EXISTS (SELECT 1 FROM pattern_stops AS ps WHERE ps.stop_id = s.id)"
        }
    }
}

fn stop_with_id(row: &Row<'_>) -> rusqlite::Result<(i64, Stop)> {
    let mut cols = Cols::new(row);
    Ok((cols.get()?, cols.take()?))
}

fn fts_prefix_query(query: &str) -> Option<String> {
    let terms: Vec<_> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{term}\"*"))
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_terms_are_quoted_prefixes() {
        assert_eq!(
            fts_prefix_query("Utrecht, C\"S").as_deref(),
            Some(r#""Utrecht"* "C"* "S"*"#)
        );
        assert_eq!(fts_prefix_query(" -- "), None);
    }
}
