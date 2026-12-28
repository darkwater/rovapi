//! Mapping result rows to API models.
//!
//! A model that several queries select implements [`Columns`]: it names the
//! columns it reads, and reads them from a [`Cols`] cursor. The cursor
//! advances as it reads, so each read follows the SELECT order instead of
//! hand-counted offsets that break silently when a column is added.

use rovapi_models::{
    Agency, LocationType, Mode, RouteSummary, Stop, StopRef, TripSummary, gtfs_tristate,
};
use rusqlite::{Row, types::FromSql};

/// A model read from consecutive columns of a result row.
pub(super) trait Columns: Sized {
    /// How many columns [`Columns::read`] takes.
    const WIDTH: usize;

    /// The select list [`Columns::read`] expects, from the table aliased
    /// `alias`.
    fn columns(alias: &str) -> String;

    /// The joins [`Columns::columns`] needs besides the table itself. Joined
    /// tables are aliased after `alias`, so one query can select a model
    /// twice.
    fn joins(_alias: &str) -> String {
        String::new()
    }

    fn read(cols: &mut Cols<'_>) -> rusqlite::Result<Self>;
}

/// A position in a result row that advances as columns are read.
pub(super) struct Cols<'r> {
    row: &'r Row<'r>,
    at: usize,
}

impl<'r> Cols<'r> {
    pub(super) fn new(row: &'r Row<'r>) -> Self {
        Self { row, at: 0 }
    }

    /// The next column.
    pub(super) fn get<T: FromSql>(&mut self) -> rusqlite::Result<T> {
        let value = self.row.get(self.at)?;
        self.at += 1;
        Ok(value)
    }

    /// The model in the next columns.
    pub(super) fn take<T: Columns>(&mut self) -> rusqlite::Result<T> {
        T::read(self)
    }
}

/// A whole row as one model, for `query_map` and `query_row`.
pub(super) fn read<T: Columns>(row: &Row<'_>) -> rusqlite::Result<T> {
    Cols::new(row).take()
}

/// A model from an outer join: absent when its first column, a key that is
/// never NULL in the table itself, is NULL.
impl<T: Columns> Columns for Option<T> {
    const WIDTH: usize = T::WIDTH;

    fn columns(alias: &str) -> String {
        T::columns(alias)
    }

    fn joins(alias: &str) -> String {
        T::joins(alias)
    }

    fn read(cols: &mut Cols<'_>) -> rusqlite::Result<Self> {
        if cols.row.get_ref(cols.at)?.data_type() == rusqlite::types::Type::Null {
            cols.at += T::WIDTH;
            return Ok(None);
        }
        cols.take().map(Some)
    }
}

impl Columns for Stop {
    const WIDTH: usize = 14;

    fn columns(s: &str) -> String {
        format!(
            "{s}.source_id, {s}.name, {s}.code, {s}.latitude, {s}.longitude,
             {s}.location_type, {s}_parent.source_id, {s}.platform_code,
             {s}.wheelchair_boarding, {s}.bearing, {s}.town,
             {s}.modes, {s}.major, {s}.lines"
        )
    }

    fn joins(s: &str) -> String {
        format!("LEFT JOIN stops AS {s}_parent ON {s}_parent.id = {s}.parent_id")
    }

    fn read(cols: &mut Cols<'_>) -> rusqlite::Result<Self> {
        Ok(Stop {
            id: cols.get::<String>()?.into(),
            name: cols.get()?,
            code: cols.get()?,
            latitude: cols.get()?,
            longitude: cols.get()?,
            location_type: LocationType::from_gtfs(cols.get()?).unwrap_or_default(),
            parent_id: cols.get::<Option<String>>()?.map(Into::into),
            platform_code: cols.get()?,
            wheelchair_boarding: gtfs_tristate(cols.get()?),
            bearing: cols.get()?,
            town: cols.get()?,
            modes: serde_json::from_str(&cols.get::<String>()?).unwrap_or_default(),
            major: cols.get()?,
            all_lines: serde_json::from_str(&cols.get::<String>()?).unwrap_or_default(),
        })
    }
}

impl Columns for StopRef {
    const WIDTH: usize = 4;

    fn columns(s: &str) -> String {
        format!("{s}.source_id, {s}.name, {s}.platform_code, {s}.town")
    }

    fn read(cols: &mut Cols<'_>) -> rusqlite::Result<Self> {
        Ok(StopRef {
            id: cols.get::<String>()?.into(),
            name: cols.get()?,
            platform_code: cols.get()?,
            town: cols.get()?,
        })
    }
}

impl Columns for RouteSummary {
    const WIDTH: usize = 7;

    fn columns(r: &str) -> String {
        format!(
            "{r}.source_id, {r}_agency.source_id, {r}.short_name, {r}.long_name,
             {r}.route_type, {r}.color, {r}.text_color"
        )
    }

    fn joins(r: &str) -> String {
        format!("LEFT JOIN agencies AS {r}_agency ON {r}_agency.id = {r}.agency_id")
    }

    fn read(cols: &mut Cols<'_>) -> rusqlite::Result<Self> {
        let id = cols.get::<String>()?.into();
        let agency_id = cols.get::<Option<String>>()?.map(Into::into);
        let short_name = cols.get()?;
        let long_name = cols.get()?;
        let route_type: u16 = cols.get()?;
        Ok(RouteSummary {
            id,
            agency_id,
            short_name,
            long_name,
            mode: Mode::from_route_type(route_type),
            route_type,
            color: cols.get()?,
            text_color: cols.get()?,
        })
    }
}

impl Columns for TripSummary {
    const WIDTH: usize = 8;

    fn columns(t: &str) -> String {
        format!(
            "{t}.source_id, {t}.realtime_id, {t}.headsign, {t}.short_name, {t}.long_name,
             {t}.direction_id, {t}.wheelchair_accessible, {t}.bikes_allowed"
        )
    }

    fn read(cols: &mut Cols<'_>) -> rusqlite::Result<Self> {
        Ok(TripSummary {
            id: cols.get::<String>()?.into(),
            realtime_id: cols.get()?,
            headsign: cols.get()?,
            short_name: cols.get()?,
            long_name: cols.get()?,
            direction_id: cols.get()?,
            wheelchair_accessible: gtfs_tristate(cols.get()?),
            bikes_allowed: gtfs_tristate(cols.get()?),
        })
    }
}

impl Columns for Agency {
    const WIDTH: usize = 5;

    fn columns(a: &str) -> String {
        format!("{a}.source_id, {a}.name, {a}.url, {a}.timezone, {a}.phone")
    }

    fn read(cols: &mut Cols<'_>) -> rusqlite::Result<Self> {
        Ok(Agency {
            id: cols.get::<String>()?.into(),
            name: cols.get()?,
            url: cols.get()?,
            timezone: cols.get()?,
            phone: cols.get()?,
        })
    }
}

/// Rows ordered by a key, grouped into runs of equal keys.
pub(super) fn group_consecutive<K: PartialEq, V>(
    rows: impl IntoIterator<Item = (K, V)>,
) -> Vec<(K, Vec<V>)> {
    let mut groups: Vec<(K, Vec<V>)> = Vec::new();
    for (key, value) in rows {
        match groups.last_mut() {
            Some((last, values)) if *last == key => values.push(value),
            _ => groups.push((key, vec![value])),
        }
    }
    groups
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::storage::SqliteStore;

    /// Asserts that `T` selects as many columns as it reads, from `table`.
    pub(in crate::storage::queries) fn assert_width<T: Columns>(table: &str) {
        let store = SqliteStore::create_in_memory().unwrap();
        let sql = format!(
            "SELECT {} FROM {table} AS x {}",
            T::columns("x"),
            T::joins("x")
        );
        let statement = store.connection.prepare(&sql).unwrap();
        assert_eq!(statement.column_count(), T::WIDTH, "{sql}");
    }

    #[test]
    fn models_select_as_many_columns_as_they_read() {
        assert_width::<Stop>("stops");
        assert_width::<StopRef>("stops");
        assert_width::<RouteSummary>("routes");
        assert_width::<TripSummary>("trips");
        assert_width::<Agency>("agencies");
    }

    #[test]
    fn consecutive_rows_group_by_key() {
        let groups = group_consecutive([(1, 'a'), (1, 'b'), (2, 'c'), (1, 'd')]);
        assert_eq!(
            groups,
            [(1, vec!['a', 'b']), (2, vec!['c']), (1, vec!['d'])]
        );
    }
}
