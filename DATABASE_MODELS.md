# Schedule database models

The schedule database is a SQLite import of a subset of
[GTFS Schedule](https://gtfs.org/documentation/schedule/reference/) plus a few
tables derived at import time. It is a static timetable: no vehicle positions,
delays or cancellations. The authoritative definition is
[`src/storage/schema.sql`](src/storage/schema.sql) (versioned by
`SCHEMA_VERSION` in `src/storage/mod.rs`); the importer is
`src/storage/import.rs` and the read queries are in `src/storage/queries/`.

Each import builds a fresh, immutable file under `data/schedules/`;
`data/active.json` names the active one. There is no migration chain: a
database whose `user_version` differs from `SCHEMA_VERSION` is rebuilt.

## Keys and conventions

- Every entity table has an integer surrogate key `id` and a unique GTFS
  `source_id` (`TEXT`). Relations use the integer ids; the API exposes
  `source_id` (and `id` for patterns, which have no GTFS id). Integer ids
  are only stable within one database file, never across imports.
- Dates are `YYYYMMDD` integers. Tables are `STRICT`; coordinates are WGS84.
- Time-of-day columns are **service-day seconds**: seconds since the start of the
  service day, which is noon minus 12 hours in the schedule timezone (stored in
  `metadata.timezone`). Values may exceed 86,400 for after-midnight calls. An
  absolute timestamp is `service_day_start(date) + seconds`, computed at query
  time with the timezone; it is correct across DST changes and is not stored.

## Tables

```mermaid
flowchart LR
    agencies --> routes --> trips
    services --> trips
    services --> service_dates
    shapes --> shape_points
    shapes --> trips
    trips --> stop_times
    stops --> stop_times
    stops -. parent_id .-> stops
    routes --> patterns --> pattern_stops --> stops
    patterns --> trips
    transfers --> stops
```

**Imported from GTFS**

| Table | Notes |
| --- | --- |
| `metadata` | Key/value: `timezone`, `schedule_version`, import info. |
| `feed_info` | Optional singleton (`singleton = 1`): publisher, language, coverage dates, source version. |
| `agencies` | Operators. Names are not unique; use `source_id`. |
| `stops` | Stops, platforms, stations (`location_type` 0-4). `parent_id` links a platform to its station. `latitude`/`longitude` are both NULL when the feed has none or a `(0, 0)` placeholder. |
| `routes` | Lines: names, `route_type`, colors, `agency_id`. A route groups trips; it is not one geometry. |
| `trips` | One scheduled journey: `route_id`, `service_id`, optional `shape_id`, `realtime_id` (id used by realtime feeds, not unique alone), `headsign`, `short_name` (trip number), `long_name` (product, e.g. "Intercity"), `direction_id` (meaningful only within a route), `block_id`, accessibility flags. |
| `stop_times` | `(trip_id, stop_sequence)` key; `stop_id`, `arrival_seconds`, `departure_seconds` (nullable), `stop_headsign`, `pickup_type`, `drop_off_type`, `timepoint`, `shape_dist_traveled`. A stop may repeat within a trip; always order by `stop_sequence`. |
| `shapes` / `shape_points` | Polyline header and ordered points `(shape_id, sequence)` with optional `distance_traveled`. Sequences need not start at 1. Many trips share a shape; some trips have none. |
| `transfers` | Stop/route/trip-qualified transfer rules with `transfer_type` 0-5; all qualifiers are optional integer references. |

**Materialized at import**

| Table | Why |
| --- | --- |
| `services`, `service_dates` | `calendar.txt` and `calendar_dates.txt` are expanded into one row per `(date, service_id)` on which the service runs (weekly rules, then added/removed dates applied). Queries ask "which services run on date D" with a primary-key lookup and never reimplement calendar semantics. Feeds with only explicit dates and no weekly calendar work unchanged. |
| `patterns`, `pattern_stops` | A pattern is a distinct ordered stop list of one route and direction, with `headsign`, `stop_count` and `trip_count`. Gives a route's variants without scanning `stop_times`. (Lines at a stop are computed per request from `stop_times`, because they depend on the time window.) |
| `stops.bearing` | Compass heading of vehicles at the stop, measured along route shapes: each pattern's stop is placed on its shape (by `shape_dist_traveled` when consistent with the stop's position, else by forward geometric projection so loops match the right pass), and the shape's direction over 15 m either side is taken. Headings are averaged per stop weighted by trips; when they disagree (mean resultant length below 0.8) or no calling pattern has a shape, the stop register's `official_bearing` (extension column `compass_direction` in `stops.txt`) is used unless it is exactly 0. See `src/storage/bearing.rs`. |
| `trips.pattern_id`, `first_sequence`, `last_sequence`, `first_departure`, `last_arrival` | Derived from `stop_times` after loading: the trip's pattern and the bounds of its calls, so route trip lists and origin/destination need no aggregate over `stop_times`. |
| `place_search` (FTS5) | Name/code text search over "places": stations and stops without a parent. Platforms are reached through their station. `rowid = stops.id`. |
| `stop_spatial` (R-tree) | Bounding-box index over stops with coordinates, for nearby/rectangle queries. Apply an exact distance check afterwards; R-tree bounds are single-precision. |
| Indexes built after the bulk load | `stop_times_by_stop(stop_id, departure_seconds)`, `trips_by_route(route_id, first_departure)`, `service_dates_by_service`, and the transfer indexes. Building them once after loading is cheaper than maintaining them per row. |

There are no stop groups: stations (`parent_id`) and patterns replace the old
derived grouping. SQLite-generated shadow tables (`place_search_*`,
`stop_spatial_*`) and `sqlite_stat*` are internal.

## Not modelled

Fares, pathways, levels, frequencies, translations and most optional GTFS
fields are not stored. That is a coverage limit of this schema, not a statement
about the data. Realtime data is outside the database.
