-- Schedule databases are immutable: each import builds a fresh file from this
-- schema, so there is no migration chain. Bump SCHEMA_VERSION in mod.rs on any
-- change; installed databases with another version are rebuilt from snapshots.

CREATE TABLE metadata (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
) STRICT, WITHOUT ROWID;

CREATE TABLE feed_info (
    singleton       INTEGER PRIMARY KEY CHECK (singleton = 1),
    publisher_name  TEXT NOT NULL,
    publisher_url   TEXT NOT NULL,
    feed_lang       TEXT NOT NULL,
    default_lang    TEXT,
    start_date      INTEGER,
    end_date        INTEGER,
    source_version  TEXT,
    contact_email   TEXT,
    contact_url     TEXT
) STRICT;

CREATE TABLE agencies (
    id         INTEGER PRIMARY KEY,
    source_id  TEXT NOT NULL UNIQUE,
    name       TEXT NOT NULL,
    url        TEXT NOT NULL,
    timezone   TEXT NOT NULL,
    phone      TEXT
) STRICT;

CREATE TABLE stops (
    id                   INTEGER PRIMARY KEY,
    source_id            TEXT NOT NULL UNIQUE,
    code                 TEXT,
    name                 TEXT NOT NULL,
    -- The town, for stops whose name does not already say where they are.
    town                 TEXT,
    -- NULL when the feed gives no position or a (0, 0) placeholder.
    latitude             REAL,
    longitude            REAL,
    location_type        INTEGER NOT NULL CHECK (location_type BETWEEN 0 AND 4),
    parent_id            INTEGER REFERENCES stops(id),
    platform_code        TEXT,
    wheelchair_boarding  INTEGER,
    -- Derived: compass heading (degrees clockwise from north) of vehicles
    -- leaving this stop, or NULL when they leave in several directions.
    bearing              REAL,
    -- The stop register's compass direction; fills in `bearing` where the
    -- route shapes give none.
    official_bearing     REAL,
    -- Derived: scheduled departures over the feed period, including those
    -- of a station's platforms. Ranks search results.
    departure_count      INTEGER NOT NULL DEFAULT 0,
    -- Derived, a station counting what calls at its platforms: the modes
    -- calling here as a JSON array, whether at least two lines start or wait
    -- here (stations and stops without one), and the colour of its lines,
    -- if those with one all have the same.
    modes                TEXT NOT NULL DEFAULT '[]',
    major                INTEGER NOT NULL DEFAULT 0,
    line_color           TEXT,
    CHECK ((latitude IS NULL) = (longitude IS NULL))
) STRICT;

CREATE INDEX stops_by_parent ON stops(parent_id) WHERE parent_id IS NOT NULL;

-- Searchable places: stations and stops without a parent station. Platforms of
-- a station are reached through the station. rowid = stops.id.
CREATE VIRTUAL TABLE place_search USING fts5(
    name,
    town,
    code,
    content = '',
    contentless_delete = 1,
    tokenize = 'unicode61 remove_diacritics 2'
);

CREATE VIRTUAL TABLE stop_spatial USING rtree(
    stop_id,
    min_latitude,
    max_latitude,
    min_longitude,
    max_longitude
);

-- Codes operators use for a stop in realtime messages (KV6/KV15/KV17).
CREATE TABLE stop_codes (
    data_owner      TEXT NOT NULL,
    user_stop_code  TEXT NOT NULL,
    stop_id         INTEGER NOT NULL REFERENCES stops(id),
    PRIMARY KEY (data_owner, user_stop_code, stop_id)
) STRICT, WITHOUT ROWID;
CREATE INDEX stop_codes_by_stop ON stop_codes(stop_id, data_owner);

CREATE TABLE routes (
    id          INTEGER PRIMARY KEY,
    source_id   TEXT NOT NULL UNIQUE,
    agency_id   INTEGER REFERENCES agencies(id),
    short_name  TEXT,
    long_name   TEXT,
    description TEXT,
    route_type  INTEGER NOT NULL,
    url         TEXT,
    color       TEXT,
    text_color  TEXT,
    -- Whether it only runs when booked.
    on_demand   INTEGER NOT NULL,
    -- Whether its vehicles are supposed to report live data, if known.
    monitored   INTEGER
) STRICT;

CREATE TABLE services (
    id         INTEGER PRIMARY KEY,
    source_id  TEXT NOT NULL UNIQUE
) STRICT;

-- Every (service, date) on which a service runs, materialized from
-- calendar.txt and calendar_dates.txt at import.
CREATE TABLE service_dates (
    date        INTEGER NOT NULL,
    service_id  INTEGER NOT NULL REFERENCES services(id),
    PRIMARY KEY (date, service_id)
) STRICT, WITHOUT ROWID;

CREATE TABLE shapes (
    id         INTEGER PRIMARY KEY,
    source_id  TEXT NOT NULL UNIQUE
) STRICT;

CREATE TABLE shape_points (
    shape_id           INTEGER NOT NULL REFERENCES shapes(id),
    sequence           INTEGER NOT NULL,
    latitude           REAL NOT NULL,
    longitude          REAL NOT NULL,
    distance_traveled  REAL,
    PRIMARY KEY (shape_id, sequence)
) STRICT, WITHOUT ROWID;

-- A pattern is a distinct ordered stop list of one route and direction. Trips
-- sharing one are interchangeable for "which line serves which stops".
CREATE TABLE patterns (
    id            INTEGER PRIMARY KEY,
    route_id      INTEGER NOT NULL REFERENCES routes(id),
    direction_id  INTEGER,
    headsign      TEXT,
    stop_count    INTEGER NOT NULL,
    trip_count    INTEGER NOT NULL
) STRICT;

CREATE INDEX patterns_by_route ON patterns(route_id);

CREATE TABLE pattern_stops (
    pattern_id  INTEGER NOT NULL REFERENCES patterns(id),
    position    INTEGER NOT NULL,
    stop_id     INTEGER NOT NULL REFERENCES stops(id),
    PRIMARY KEY (pattern_id, position)
) STRICT, WITHOUT ROWID;

CREATE INDEX pattern_stops_by_stop ON pattern_stops(stop_id, pattern_id);

CREATE TABLE trips (
    id                     INTEGER PRIMARY KEY,
    source_id              TEXT NOT NULL UNIQUE,
    route_id               INTEGER NOT NULL REFERENCES routes(id),
    service_id             INTEGER NOT NULL REFERENCES services(id),
    realtime_id            TEXT,
    headsign               TEXT,
    short_name             TEXT,
    long_name              TEXT,
    direction_id           INTEGER,
    block_id               TEXT,
    shape_id               INTEGER REFERENCES shapes(id),
    wheelchair_accessible  INTEGER,
    bikes_allowed          INTEGER,
    -- Derived from stop_times after import.
    pattern_id             INTEGER REFERENCES patterns(id),
    first_sequence         INTEGER,
    last_sequence          INTEGER,
    first_departure        INTEGER,
    last_arrival           INTEGER
) STRICT;

CREATE INDEX trips_by_service ON trips(service_id);
-- A block is one vehicle's planned work: the trips it runs one after another.
CREATE INDEX trips_by_block ON trips(block_id) WHERE block_id IS NOT NULL;
CREATE INDEX trips_by_realtime_id ON trips(realtime_id) WHERE realtime_id IS NOT NULL;

CREATE TABLE stop_times (
    trip_id             INTEGER NOT NULL REFERENCES trips(id),
    stop_sequence       INTEGER NOT NULL,
    stop_id             INTEGER NOT NULL REFERENCES stops(id),
    arrival_seconds     INTEGER,
    departure_seconds   INTEGER,
    stop_headsign       TEXT,
    pickup_type         INTEGER,
    drop_off_type       INTEGER,
    -- 1 where a vehicle that is early waits, 0 where not, NULL if unknown.
    timepoint           INTEGER,
    shape_dist_traveled REAL,
    PRIMARY KEY (trip_id, stop_sequence)
) STRICT, WITHOUT ROWID;

-- Trains that change number on the way: the number per range of stops.
CREATE TABLE train_numbers (
    trip_id         INTEGER NOT NULL REFERENCES trips(id),
    train_number    INTEGER NOT NULL,
    first_sequence  INTEGER NOT NULL,
    last_sequence   INTEGER NOT NULL
) STRICT;

CREATE INDEX train_numbers_by_trip ON train_numbers(trip_id);

CREATE TABLE transfers (
    from_stop_id      INTEGER REFERENCES stops(id),
    to_stop_id        INTEGER REFERENCES stops(id),
    from_route_id     INTEGER REFERENCES routes(id),
    to_route_id       INTEGER REFERENCES routes(id),
    from_trip_id      INTEGER REFERENCES trips(id),
    to_trip_id        INTEGER REFERENCES trips(id),
    transfer_type     INTEGER NOT NULL CHECK (transfer_type BETWEEN 0 AND 5),
    min_transfer_time INTEGER
) STRICT;
