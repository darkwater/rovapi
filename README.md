# ROVAPI

An API for Dutch public-transport schedules, departures, disruptions, and live
vehicle positions.

ROVAPI is designed as a standalone Rust service. Its schedule database is an
embedded, bundled SQLite build; no PostgreSQL, Redis, JVM, or other service is
required. FTS5 powers stop search and an R-tree narrows spatial queries before
exact distance filtering.

It is meant to power an OVinfo-style app: departure boards for the stops you
care about, the lines serving them, trips and their routes on a map, and
(planned) live vehicle positions and delays from NDOV.

ROVAPI reads its data directly from the NDOV loket (data.ndovloket.nl), the
Dutch national access point, rather than through a GTFS conversion.

The static GTFS importer and schedule API are implemented; realtime ingestion
and live views are planned. See [PLAN.md](PLAN.md) for the broader architecture
and milestones, [DATABASE_MODELS.md](DATABASE_MODELS.md) for the stored schedule
models.

## Run locally

### Schedule sources

At startup and then every `ROVAPI_REFRESH_INTERVAL_MINUTES` (default 120,
+-10% jitter) the server mirrors its sources from the NDOV loket into
`data/sources/`, downloading only files whose listing changed:

| Source | Contents |
| --- | --- |
| `haltes/` (CHB) | The national stop register: stop places and quays with national IDs (`NL:S:…`, `NL:Q:…`), positions, accessibility, and which operator stop codes belong to which quay |
| `netex/{operator}/` | Bus, tram, metro and ferry timetables per operator and concession (NeTEx): ARR, CXX, EBS, GVB, HTM, Keolis, Qbuzz, RET, the ferries and a few small operators |
| `ns/` (IFF) | The rail timetable of NS and the regional train operators, with platforms |
| OpenStreetMap | Railway tracks and platforms (via Overpass, refreshed weekly) to draw train route lines and place platforms |

When anything changed, it builds one GTFS feed from them, imports it into a new
schedule database and activates it; a full build and import takes about three
minutes. Operators publish several overlapping NeTEx files per concession; for
each day the newest publication covering it is used. Train route lines are
routed over the OpenStreetMap railway network (© OpenStreetMap contributors,
ODbL): from planned platform to planned platform, past each train's passing
points, and without turning back at switches. Which of two parallel tracks a
train takes between stations is a guess. Readiness returns HTTP 503
until the first schedule is active.

Cross-border services (De Lijn, TEC, foreign trains beyond the border) and
demand-responsive services are not included yet.

Any GTFS feed can still be imported by hand with the commands below.

The manual fetch command is also available for other feeds. Its version is an
operator-chosen ASCII label and becomes the immutable schedule filename:

```sh
ROVAPI_DATA_DIR=./data cargo run -- fetch \
  https://example.nl/gtfs.zip 2026-09-28
```

The fetch command streams into a snapshot with a 1 GiB downloaded ZIP limit,
then validates and activates it. Successful response validators are persisted;
subsequent fetches for the same URL send `If-None-Match` and
`If-Modified-Since`, avoiding another import after HTTP 304. Use a new version
label when checking for a new immutable feed publication. If a fetch was
interrupted during import, rerunning it with the same version resumes from the
completed local snapshot rather than downloading it again.

For a GTFS ZIP already on disk:

```sh
ROVAPI_DATA_DIR=./data cargo run -- import ./gtfs.zip 2026-09-28
```

The import validates the archive, builds SQLite transactionally, checks the
finished database, and atomically updates `active.json`. Run imports while the
server is stopped; the data-directory lock prevents simultaneous writers.

To roll back to an installed version, or finish activation after a metadata
write failure:

```sh
ROVAPI_DATA_DIR=./data cargo run -- activate 2026-09-28
```

Old data is pruned after every successful activation: the active schedule plus
the newest `ROVAPI_KEEP_SCHEDULES - 1` others (default 2, minimum 1) are kept,
along with the snapshot of the active version, and stale staging/download files
are removed. Run it manually with:

```sh
ROVAPI_DATA_DIR=./data cargo run -- prune
```

Inspect the installed versions (these two commands do not take the data-directory
lock, so they work while the server runs) or print the active schedule and feed metadata:

```sh
ROVAPI_DATA_DIR=./data cargo run -- versions
ROVAPI_DATA_DIR=./data cargo run -- status
```

Then start the server:

```sh
cargo run
```

The service binds to `127.0.0.1:4941` by default. Set `ROVAPI_BIND_ADDRESS` to
change it, `ROVAPI_DATA_DIR` to select the standalone data directory, and
`RUST_LOG` to configure tracing.

```sh
ROVAPI_BIND_ADDRESS=0.0.0.0:8080 ROVAPI_DATA_DIR=./data \
  RUST_LOG=rovapi=debug,tower_http=debug cargo run
```

## Deploy

`contrib/systemd/rovapi.service` runs ROVAPI as a systemd user service
straight from the checkout (`target/release/rovapi`, data in `data/`);
installation steps are in the file.
Expect about 0.5 GB of memory in use (plus ~2 GB the OS caches the schedule
database in), and 4–11 GB of disk including a rebuild's temporary files. A
schedule rebuild runs in a separate process, `rovapi build-worker`, at lower
priority; it uses up to ~1 GB more and returns all of it when it exits. Logs
go to the journal.

`GET /metrics` serves Prometheus metrics; `contrib/grafana/rovapi.json` is a
dashboard for them (schedule database waits and timeouts, memory including
swap, realtime state and feeds, HTTP). Import it in Grafana, or provision it
with `contrib/grafana/provisioning.yaml`. Keep `/metrics` off the public proxy.

## API

The API is unversioned while in development and changes freely. All bodies are
JSON; errors are `{"error": {"code", "message"}}`. Responses are gzip-compressed
when the client accepts it, and CORS allows any origin.

IDs in paths are written readably: letters, digits and `-._:@*` as they are,
`#` as `~`, `|` as `!` and spaces as `+`, and anything else percent-encoded
(so a literal `~` is `%7E`). `rovapi_models::encode_path_segment` does this;
plain percent-encoding is accepted too. A trip `…:6037#LN:P11557` is
`/trips/…:6037~LN:P11557`.

Stops and stations use their national IDs from the stop register (`NL:Q:…`,
`NL:S:…`; train platforms are `NL:S:ut:5`), which are stable. Lines and trips
use the operators' NeTEx IDs and IFF service numbers, which change between
publications; to remember a trip run, use its `realtime_id` and service date.

| Endpoint | Purpose |
| --- | --- |
| `GET /health/live`, `GET /health/ready` | Liveness; readiness also fails once the schedule has ended |
| `GET /schedule`, `GET /agencies` | Loaded schedule version, timezone, date range; operators |
| `GET /stops/search?q=utrecht cs` | Stations and stops without a station, by name or code, with their lines |
| `GET /stops/nearby?lat=&lon=&radius=` | Stops (not stations) within 5 km, nearest first, with their lines |
| `GET /stops/in-rect?min_lat=&min_lon=&max_lat=&max_lon=&limit=&lines=&detail=` | All locations in a map viewport, or those for a level of `detail` (see below), with a `truncated` flag; lines on request |
| `GET /stops/{id}` | A stop or station with its parent, platforms, and the lines departing there |
| `GET /stops/{id}/departures` | Departure board; see below |
| `GET /routes/search?q=12` | Routes by number, name or ID |
| `GET /routes/{id}` | Route, operator, and its stop patterns per direction |
| `GET /routes/{id}/trips?date=&direction=&cursor=` | The route's trips on an operating day, by first departure |
| `GET /trips/{id}?date=` | A trip's calls; absolute times when `date` is given |
| `GET /trips/{id}/shape` | GeoJSON-ordered `[lon, lat]` coordinates and shape distances |
| `GET /vehicles/in-rect?min_lat=&min_lon=&max_lat=&max_lon=` | Live vehicles in a map viewport, with their trip and route |
| `GET /vehicles/live` (WebSocket) | Vehicle positions pushed as they are received; see below |
| `GET /vehicles/{id}` | One live vehicle: `{operator}:{number}`, or `trip:{trip id}` for an estimated one only known by its trip |
| `GET /vehicles/{operator}:{number}/trips` | The vehicle's day: trips it ran (from its reports, six hours) and those its operator's block plans for it; for operators without blocks (such as Qbuzz), those vehicles ran next on earlier days (`learned`) |
| `GET /realtime` | Realtime feed status per operator |
| `GET /metrics` | Prometheus metrics: requests, schedule query times and timeouts, realtime state sizes, live connections, process memory |
| `GET /alerts` | Operator messages to travellers in effect, with the stops they apply to |

### Stops, stations and lines

A *stop* is where a vehicle calls: one side of a road, or one train platform.
A *station* (GTFS `location_type` 1, e.g. `stoparea:17843`) groups stops. Train
platforms are always grouped this way, so ask a station for departures when the
platform does not matter.

Every stop endpoint lists the *lines* departing there: a route, direction and
headsign, with the platforms used, the number of departures and the next one.
Lines are those departing in the next `hours` hours (default 6, max 48) from
`from` (default now), so they reflect what actually runs rather than every
route in the feed period. A line is the unit for "my bus": filter a board with
`routes=` and `direction=`. Search and nearby always include lines; the map
query does with `lines=true`, which caps it at 2,000 stops.

Stops have a `bearing`: the compass heading (degrees clockwise from north) of
vehicles at the stop, measured along the route lines passing it. The two stops
on either side of a road differ by roughly 180°. Where no route line gives one,
the stop register's official direction is used instead (an official 0° is
treated as unset). The two agree within 20° for 92.5% of quays; where they
conflict, the route-derived one was judged more reliable, as the register
often has the directions of a stop's two quays swapped. Stations, and stops
served in opposite directions, have none.

Stops also tell what calls there: `modes`, `line_color` (the colour of the only
line with one, absent when there are none or several), and `major`: whether at
least two lines start there or wait there when they are early. Stations count
what calls at their platforms. For maps, `/stops/in-rect` takes a `detail`:
`train` (train stations), `metro` (and metro stations), `major` (and major
stops), `places` (every station, and every stop without one) or `platforms`
(every stop and platform instead of stations).

A trip's calls have a `timepoint`: whether a vehicle that is early waits there
for its departure time. It is absent for operators that do not say, and for
trains.

### Departures

`GET /stops/{id}/departures` accepts a stop or a station and returns either the
next 24 hours of departures from `from` (RFC 3339, default now; encode `+` as
`%2B`), or with `date=YYYY-MM-DD` every departure of that operating day.

An *operating day* follows the transit notion of a day rather than the clock:
it includes night services after midnight and excludes early-morning trips that
belong to the night before. Concretely it is the trips of that GTFS service date
starting at 04:00 or later (including `25:30:00`-style times), plus trips filed
under the next service date that start before 04:00. Most Dutch operators
already file night services under the previous date; GVB and RET file them
under the new date, which the cut-off corrects. `GET /routes/{id}/trips?date=`
uses the same definition. Each item still reports its GTFS `service_date`,
which identifies the trip run (`GET /trips/{id}?date=`).

- `routes=a,b` and `direction=0|1` keep only those lines.
- `to={stop or station}` keeps trips that later call there, and adds that call's
  arrival to each departure. This is the building block for planning a journey
  by hand.
- `include_terminating=true` also returns calls where the trip ends.
- `limit` (default 20, max 200) and `cursor` paginate; pass `next_cursor` back
  together with the same `date` or filters.

Each departure carries absolute `departure` and `arrival` timestamps, the GTFS
`service_date`, the platform, headsign, final destination, the trip (number,
product such as "Intercity", realtime ID, accessibility), and the route (mode,
colours, operator).

Times are computed per GTFS: relative to noon minus 12 hours in the agency
timezone on the service date. A trip at `25:11:00` on Saturday leaves at 01:11 on
Sunday and is returned when asking from Sunday 00:30.

### Realtime

The server subscribes to the NDOV loket's BISON stream over ZeroMQ: by default
the free best-effort feed at `tcp://pubsub.besteffort.ndovloket.nl:7658`
(CC0, fair use: one connection, which the server keeps). Set
`ROVAPI_BISON_ENDPOINT` to another endpoint, or to `off` to disable realtime.
It reconnects after five minutes without data, as the loket asks.

KV6 reports vehicle positions and punctuality; KV17 cancels and restores trip
runs, skips stops and explains why; KV15 carries messages for travellers at
stops. Operators refer to stops by their own codes, which the stop register
maps to our stops. A BISON journey (`operator:line:journey` on an operating day) is the GTFS
trip with that `realtime_id` on the same service date, which matches over 98%
of reporting vehicles with a current schedule. Bus, tram and metro operators
are covered this way.

Trains come from a second stream, NS InfoPlus
(`tcp://pubsub.besteffort.ndovloket.nl:7664`, `ROVAPI_INFOPLUS_ENDPOINT`,
`off` to disable): departures per station (DVS), whole runs (RIT) and train
positions. A train is matched by train number and date. For trains the
`realtime` object adds the actual `platform` (and `platform_changed`), the
train's `composition` (rolling-stock units with their number of carriages),
NS's change notices and travel tips, and marks stations the train no longer
calls at as skipped. Train positions appear among the vehicles as
`train:{train number}`.

Predictions per stop come from a third stream, KV78Turbo
(`tcp://pubsub.besteffort.ndovloket.nl:7817`, `ROVAPI_KV78_ENDPOINT`, `off` to
disable): GOVI's KV8 pass times, which have late vehicles make up time along
the way, as passenger displays and apps such as OVinfo show. They are matched
to journeys like KV6 and to stops by operator stop code and visit.

Departures, route trips and dated trip calls carry a `realtime` object when the
run has been reported: delay, expected arrival and departure, cancellation,
progress, vehicle, the operator's explanations, and the call's `status`
(upcoming, at stop, departed, or skipped) once the vehicle has reported a stop
of the trip. Stop details and departure boards list the `alerts` in effect. Stops already passed carry the times and delay
reported there (bus, tram and metro arrival and departure reports, else
GOVI's recorded times), or nothing when none came in; stops ahead take
GOVI's prediction, or else assume the current delay persists, except that a
vehicle running early is expected to wait at stops rather than depart
early. Passages of journeys without KV17 changes are not in the
checkpoint, so they start over after a restart. No
`realtime` means no report, not "on time". Vehicle state is kept in memory and
rebuilt within seconds after a restart; KV15 messages and KV17 changes, which
are only sent when they change, are saved to `data/state/realtime.json` every
minute and restored at startup. Which journey each vehicle started after
another one is remembered for five weeks, one observation per weekday, in
`data/state/successors.json` (saved every fifteen minutes); it plans the rest
of a vehicle's day where the operator publishes no blocks.

### Live positions

`/vehicles/live` is a WebSocket for maps. Every message is a JSON text frame
(`LiveRequest` and `LiveMessage` in `rovapi-models`). The client sends the area
it shows, and again whenever the viewport changes:

```json
{"type": "subscribe", "bounds": {"min_lat": 52.0, "min_lon": 5.0, "max_lat": 52.2, "max_lon": 5.3}}
```

The server answers each subscribe with a `snapshot` of all vehicles inside,
then pushes an `update` for vehicles that move inside or into the bounds the
moment their report is processed, and a `remove` for vehicles that leave or are
no longer tracked. With trails (see below), vehicles count as inside for as
long as their trail comes through the bounds, wherever they are themselves. A client that falls behind gets a fresh `snapshot`. A
position is `{id, latitude, longitude, bearing, observed_at, mode, line,
operator, color}`, with the same `id` as `/vehicles/{id}`; `mode`, `line` (the route's
short name, such as `RS7` or `IC27` for trains), `operator` and `color` come from the
vehicle's scheduled run and are absent when it is not in the schedule (trains
are always `rail`). Positions with `estimated` were not reported; see
[Estimated positions](#estimated-positions). Invalid requests get an `error` message and the
connection stays open; the server pings every 30 seconds.

A subscribe can ask for `"trail_seconds": n` (up to 1800): snapshot positions
then carry where the vehicle was in the last `n` seconds before its position as
`trail`, `[lat, lon, observed_at]` triples ending with the current one, so a
map can draw paths straight away. Where a vehicle follows its trip's shape, the
trail does too: positions are moved onto the shape and its corners between them
are added, with times in proportion to the distance. That takes two positions
in a row on the same trip, both near the shape (20 m, or 75 m for trains), that
it can have driven along it between; one that seems to go back a little (up to
50 m, or 200 m for trains) stays where it was. Elsewhere, as on a detour, trails connect
the positions as reported. Detail too small to see on a map of the bounds is
left out of snapshots, so subscribe again after zooming in: at the latest when
showing a quarter of the width and height subscribed to.

Updates to such a subscription carry what to extend the trail with as `via`, in
the same form, or no `via` when that is just the position itself. `latitude`
and `longitude` are moved onto the shape in the same way, with or without a
trail; `/vehicles/{id}` has them as reported.

The server remembers this for the last thousand or so positions per vehicle,
and the runs it was on, across trips and for up to six hours, also after the
vehicle stops reporting; it lives in memory and starts over on a restart.

### Estimated positions

Some vehicles do not report where they are, such as Arriva's trains and
Rotterdam's metros. The server estimates it, and sends it along with the
reported positions, trails included. Such a position has `estimated`:

- `basis`: `live` when the vehicle is known to run and only its position is
  not, `timetable` when nothing was reported about the trip. The latter may
  not be running at all, above all when `monitored` is true.
- `monitored`: whether the operator says the line reports live data.
- `delay_seconds` and `reported_at`: the last known delay, and when anything
  was last reported about the trip; absent without reports.
- `previous` and `next`: the stops it is between, each `{stop_id, name, at}`.

A vehicle is placed on its trip's shape by its expected times at the stops
around it: at an even speed, except that trains speed up and brake. When those
times change it goes on from where it was, faster or slower, and never back.
A position the vehicle reports itself always replaces the estimate; when it
stops reporting for three minutes, the estimate goes on from there. For NS's
trains, whose real positions are known, the estimates by live times were about
400 m off (the median).

Not estimated are buses, trams and metros that reported before but not in the
last fifteen minutes, trips that only run when booked, copies of a trip that
another operator has in its timetable too, and trips without reports on lines
that should report but have not for two weeks. When each line last reported is
kept in `data/state/lines.json`.

### Example map

A small example client, an egui map that draws the recent path of every
vehicle in view, coloured by line, and the stops lives in
`examples/live-map`. Zooming in shows more stops: train stations, then metro
stations, major stops, all stops, and finally separate platforms. A tap on a
vehicle or stop shows its details. Estimated vehicles are rings instead of dots, unless they
are drawn too small to tell; selecting one tells what its place is based on. Run it natively with `cargo run -p rovapi-live-map`
(`ROVAPI_LIVE_URL=ws://127.0.0.1:4941/vehicles/live` for a local server), or
in the browser with `trunk serve` in that directory (`?api=` to override the
URL). Its background is CARTO's Dark Matter, using the key in
`examples/live-map/src/basemap.rs` (`CARTO_API_KEY` at build time overrides
it). Holding Ctrl+Shift+Alt, or touching with five fingers, opens a debug
window with drawing and stream statistics and settings for trails and stops. The `Live map`
workflow publishes it on GitHub Pages.

## Rust API models

The workspace contains the transport-independent `rovapi-models` crate. It is
the source of truth for the server's JSON response bodies and query parameters,
and provides both `Serialize` and `Deserialize` implementations without
depending on Axum, Tokio, or a particular HTTP client.
Times are `jiff::Timestamp`s and service dates `jiff::civil::Date`s. Geographic
models expose `geo-types` points and shape `LineString` conversion; longitude
is `x` and latitude is `y`. Agency, stop, route, trip, pattern and shape
identifiers are distinct string-backed newtypes.

```toml
[dependencies]
rovapi-models = { path = "../rovapi/crates/rovapi-models" }
```

```rust
let page: rovapi_models::DeparturesPage = serde_json::from_slice(response_body)?;
```

The server crate also re-exports it as `rovapi::models` for applications which
already depend on the full service package.

Schedule databases are validated and imported transactionally, then installed
and activated as immutable versioned files. The API therefore never exposes a
partially imported timetable.

The current importer intentionally supports the conventional fixed-stop GTFS
profile used for scheduled Dutch transit. It requires `agency.txt`, `stops.txt`,
`routes.txt`, `trips.txt`, `stop_times.txt`, and at least one calendar file.
Demand-responsive `location_group_id` and GeoJSON `location_id` stop times are
not supported yet and must not be silently treated as ordinary stops.
Optional `shapes.txt` and `transfers.txt` files are validated and imported,
including trip-specific and linked-trip transfer rules.

Run the checks with:

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
```
