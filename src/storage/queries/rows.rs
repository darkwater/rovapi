//! Mapping result rows to API models.

use rovapi_models::{
    Agency, LocationType, Mode, RouteSummary, Stop, StopRef, TripSummary, gtfs_tristate,
};
use rusqlite::Row;

pub(super) const STOP_COLUMNS: &str = "s.source_id, s.name, s.code, s.latitude, s.longitude,
    s.location_type, parent.source_id, s.platform_code, s.wheelchair_boarding, s.bearing,
    s.town";
pub(super) const STOP_JOIN: &str = "LEFT JOIN stops AS parent ON parent.id = s.parent_id";
pub(super) const ROUTE_COLUMNS: &str = "r.source_id, a.source_id, r.short_name, r.long_name,
    r.route_type, r.color, r.text_color";
pub(super) const ROUTE_JOIN: &str = "LEFT JOIN agencies AS a ON a.id = r.agency_id";

pub(super) fn map_stop(row: &Row<'_>) -> rusqlite::Result<Stop> {
    map_stop_at(row, 0)
}

pub(super) fn map_stop_with_id(row: &Row<'_>) -> rusqlite::Result<(i64, Stop)> {
    Ok((row.get(0)?, map_stop_at(row, 1)?))
}

fn map_stop_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<Stop> {
    let location_type: u8 = row.get(offset + 5)?;
    Ok(Stop {
        id: row.get::<_, String>(offset)?.into(),
        name: row.get(offset + 1)?,
        code: row.get(offset + 2)?,
        latitude: row.get(offset + 3)?,
        longitude: row.get(offset + 4)?,
        location_type: LocationType::from_gtfs(location_type).unwrap_or_default(),
        parent_id: row.get::<_, Option<String>>(offset + 6)?.map(Into::into),
        platform_code: row.get(offset + 7)?,
        wheelchair_boarding: gtfs_tristate(row.get(offset + 8)?),
        bearing: row.get(offset + 9)?,
        town: row.get(offset + 10)?,
    })
}

pub(super) fn map_stop_ref(row: &Row<'_>, offset: usize) -> rusqlite::Result<StopRef> {
    Ok(StopRef {
        id: row.get::<_, String>(offset)?.into(),
        name: row.get(offset + 1)?,
        platform_code: row.get(offset + 2)?,
        town: row.get(offset + 3)?,
    })
}

pub(super) fn map_route_summary(row: &Row<'_>) -> rusqlite::Result<RouteSummary> {
    map_route_summary_at(row, 0)
}

pub(super) fn map_route_summary_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<RouteSummary> {
    let route_type: u16 = row.get(offset + 4)?;
    Ok(RouteSummary {
        id: row.get::<_, String>(offset)?.into(),
        agency_id: row.get::<_, Option<String>>(offset + 1)?.map(Into::into),
        short_name: row.get(offset + 2)?,
        long_name: row.get(offset + 3)?,
        mode: Mode::from_route_type(route_type),
        route_type,
        color: row.get(offset + 5)?,
        text_color: row.get(offset + 6)?,
    })
}

pub(super) fn map_trip_summary(row: &Row<'_>, offset: usize) -> rusqlite::Result<TripSummary> {
    Ok(TripSummary {
        id: row.get::<_, String>(offset)?.into(),
        realtime_id: row.get(offset + 1)?,
        headsign: row.get(offset + 2)?,
        short_name: row.get(offset + 3)?,
        long_name: row.get(offset + 4)?,
        direction_id: row.get(offset + 5)?,
        wheelchair_accessible: gtfs_tristate(row.get(offset + 6)?),
        bikes_allowed: gtfs_tristate(row.get(offset + 7)?),
    })
}

pub(super) fn map_agency(row: &Row<'_>) -> rusqlite::Result<Agency> {
    map_agency_at(row, 0)
}

pub(super) fn map_agency_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<Agency> {
    Ok(Agency {
        id: row.get::<_, String>(offset)?.into(),
        name: row.get(offset + 1)?,
        url: row.get(offset + 2)?,
        timezone: row.get(offset + 3)?,
        phone: row.get(offset + 4)?,
    })
}
