use std::{
    fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use jiff::civil::date;
use std::sync::Arc;

use rovapi::{
    AppState,
    geo::LatLon,
    gtfs::ImportLimits,
    realtime::{
        JourneyChange, JourneyKey, Kv6Event, Kv6Kind, Kv17Mutation,
        kv15::{Kv15Change, MessageKey, StopMessage},
        state::RealtimeState,
    },
    router,
    schedule::{DataDirectory, ScheduleVersion},
    storage::SqliteReader,
};
use rovapi_models::{
    Alert, BoardingRule, CallStatus, DeparturesPage, LocationType, Mode, NearbyStop, ReadyResponse,
    RouteDetails, RouteTripsPage, ScheduleMetadata, StopDetails, StopWithLines, StopsInRect,
    Timestamp, TripDetails, TripProgress, TripShape, Vehicle, VehicleActivity,
};
use serde::de::DeserializeOwned;
use tower::ServiceExt;
use zip::{ZipWriter, write::SimpleFileOptions};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

struct TemporaryDirectory(PathBuf);

impl TemporaryDirectory {
    fn new() -> Self {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        Self(std::env::temp_dir().join(format!(
            "rovapi-integration-{}-{sequence}",
            std::process::id()
        )))
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture_zip(directory: &Path) -> Cursor<Vec<u8>> {
    let mut files: Vec<_> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();

    let mut output = Cursor::new(Vec::new());
    {
        let mut writer = ZipWriter::new(&mut output);
        for path in files {
            let name = path.file_name().unwrap().to_str().unwrap();
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(&fs::read(path).unwrap()).unwrap();
        }
        writer.finish().unwrap();
    }
    output.set_position(0);
    output
}

async fn get(app: &axum::Router, uri: &str) -> (StatusCode, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn json<T: DeserializeOwned>(app: &axum::Router, uri: &str) -> T {
    let (status, body) = get(app, uri).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    serde_json::from_value(body).unwrap()
}

fn at(value: &str) -> Timestamp {
    value.parse().unwrap()
}

async fn fixture_app(temporary: &TemporaryDirectory) -> axum::Router {
    fixture_app_with(temporary, None).await
}

fn fixture_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/static_feed")
}

/// A copy of the fixture feed, to add rows to with [`append`].
fn copy_fixture(temporary: &TemporaryDirectory, name: &str) -> PathBuf {
    let directory = temporary.0.join(name);
    fs::create_dir_all(&directory).unwrap();
    for entry in fs::read_dir(fixture_directory()).unwrap() {
        let path = entry.unwrap().path();
        fs::copy(&path, directory.join(path.file_name().unwrap())).unwrap();
    }
    directory
}

fn append(directory: &Path, name: &str, rows: &str) {
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(directory.join(name))
        .unwrap();
    file.write_all(rows.as_bytes()).unwrap();
}

async fn fixture_app_with(
    temporary: &TemporaryDirectory,
    realtime: Option<Arc<RealtimeState>>,
) -> axum::Router {
    app_from(temporary, &fixture_directory(), realtime, |summary| {
        assert_eq!(summary.rows.stops, 10);
        assert_eq!(summary.rows.stop_times, 11);
        assert_eq!(summary.patterns, 3);
        assert_eq!(summary.rows.transfers, 1);
    })
    .await
}

/// The app over the GTFS feed in `fixture`, after `check`ing its import.
async fn app_from(
    temporary: &TemporaryDirectory,
    fixture: &Path,
    realtime: Option<Arc<RealtimeState>>,
    check: impl FnOnce(&rovapi::storage::ImportSummary),
) -> axum::Router {
    let data = DataDirectory::open(&temporary.0).unwrap();
    let version = ScheduleVersion::parse("fixture-v1").unwrap();
    let (active, summary) = data
        .import_and_activate(&version, fixture_zip(fixture), ImportLimits::default())
        .unwrap();
    check(&summary);
    assert_eq!(data.active().unwrap(), Some(active));
    let reader = SqliteReader::open(data.database_path(&version))
        .await
        .unwrap();
    let state = AppState::with_schedule(reader);
    router(match realtime {
        Some(realtime) => state.with_realtime(realtime),
        None => state,
    })
}

#[tokio::test]
async fn serves_schedule_metadata_and_readiness() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;

    let schedule: ScheduleMetadata = json(&app, "/schedule").await;
    assert_eq!(schedule.schedule_version.as_deref(), Some("fixture-v1"));
    assert_eq!(schedule.timezone, "Europe/Amsterdam");
    assert_eq!(schedule.first_service_date, Some(date(2026, 9, 1)));
    assert_eq!(schedule.last_service_date, Some(date(2026, 10, 30)));
    assert_eq!(
        schedule.feed.unwrap().source_version.as_deref(),
        Some("fixture-2026-09")
    );

    // The fixture ended long before the tests run.
    let (status, ready) = get(&app, "/health/ready").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let ready: ReadyResponse = serde_json::from_value(ready).unwrap();
    assert_eq!(ready.schedule_end_date, Some(date(2026, 10, 30)));
    assert!(!ready.problems.is_empty());
}

#[tokio::test]
async fn station_departures_include_platforms_and_board_details() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;

    let page: DeparturesPage = json(
        &app,
        "/stops/station-ut/departures?from=2026-09-29T07:00:00%2B02:00",
    )
    .await;
    let first = &page.departures[0];
    assert_eq!(first.trip.id, "trip-day");
    assert_eq!(first.stop.id, "platform-a");
    assert_eq!(first.stop.platform_code.as_deref(), Some("A"));
    assert_eq!(first.departure, Some(at("2026-09-29T06:00:00Z")));
    assert_eq!(first.service_date, date(2026, 9, 29));
    assert_eq!(first.headsign.as_deref(), Some("Noordlaan"));
    assert_eq!(first.destination.as_ref().unwrap().id, "bus-north");
    assert_eq!(first.trip.realtime_id.as_deref(), Some("EX:8:100"));
    assert_eq!(first.trip.short_name.as_deref(), Some("100"));
    assert_eq!(first.trip.wheelchair_accessible, Some(true));
    assert_eq!(first.trip.bikes_allowed, Some(false));
    assert_eq!(first.route.mode, Mode::Bus);
    assert_eq!(first.route.color.as_deref(), Some("005AA3"));
    assert!(first.first_stop && !first.last_stop);
    assert_eq!(first.pickup, BoardingRule::Regular);
    // The same trip calls at platform B ten minutes later.
    assert_eq!(page.departures[1].stop.id, "platform-b");
    assert_eq!(
        page.departures[1].departure,
        Some(at("2026-09-29T06:10:00Z"))
    );
}

#[tokio::test]
async fn departures_follow_the_calendar_and_cross_midnight() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;

    // Monday 28 September is removed by calendar_dates. The only departure in
    // the next 24 hours is the night bus that Tuesday's service runs at 01:30.
    let removed: DeparturesPage = json(
        &app,
        "/stops/platform-a/departures?from=2026-09-28T05:00:00Z",
    )
    .await;
    let trips: Vec<_> = removed
        .departures
        .iter()
        .map(|d| d.trip.id.as_str())
        .collect();
    assert_eq!(trips, ["trip-night"]);
    assert_eq!(removed.departures[0].service_date, date(2026, 9, 29));

    // Saturday 3 October is added. Its 25:11 trip leaves at 01:11 on Sunday
    // and must be found when asking from just after midnight.
    let late: DeparturesPage = json(
        &app,
        "/stops/platform-a/departures?from=2026-10-04T00:30:00%2B02:00",
    )
    .await;
    assert_eq!(late.departures[0].trip.id, "trip-late");
    assert_eq!(late.departures[0].service_date, date(2026, 10, 3));
    assert_eq!(
        late.departures[0].departure,
        Some(at("2026-10-03T23:11:00Z"))
    );
}

#[tokio::test]
async fn operating_days_include_night_services_and_exclude_early_mornings() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;

    // Tuesday's operating day: its 08:00 trip, its 25:11 trip, and the 01:30
    // night bus that the feed files under Wednesday's service date. Tuesday's
    // own 01:30 night bus belongs to Monday night.
    let expected = [
        ("trip-day", date(2026, 9, 29), at("2026-09-29T06:00:00Z")),
        ("trip-late", date(2026, 9, 29), at("2026-09-29T23:11:00Z")),
        ("trip-night", date(2026, 9, 30), at("2026-09-29T23:30:00Z")),
    ];
    let page: DeparturesPage = json(&app, "/stops/platform-a/departures?date=2026-09-29").await;
    let actual: Vec<_> = page
        .departures
        .iter()
        .map(|d| (d.trip.id.as_str(), d.service_date, d.departure.unwrap()))
        .collect();
    assert_eq!(actual, expected);

    let page: RouteTripsPage = json(&app, "/routes/route-8/trips?date=2026-09-29").await;
    let actual: Vec<_> = page
        .trips
        .iter()
        .map(|t| {
            (
                t.trip.id.as_str(),
                t.service_date,
                t.first_departure.unwrap(),
            )
        })
        .collect();
    assert_eq!(actual, expected);

    // Paging through the day with a cursor yields the same list.
    let mut seen = Vec::new();
    let mut uri = "/routes/route-8/trips?date=2026-09-29&limit=1".to_owned();
    loop {
        let page: RouteTripsPage = json(&app, &uri).await;
        seen.extend(page.trips.iter().map(|t| t.trip.id.to_string()));
        let Some(cursor) = page.next_cursor else {
            break;
        };
        uri = format!("/routes/route-8/trips?date=2026-09-29&limit=1&cursor={cursor}");
    }
    assert_eq!(seen, ["trip-day", "trip-late", "trip-night"]);

    let (status, _) = get(
        &app,
        "/stops/platform-a/departures?date=2026-09-29&from=2026-09-29T00:00:00Z",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn departures_filter_terminating_calls_routes_and_destinations() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;
    let from = "from=2026-10-03T07:00:00%2B02:00";

    // trip-late ends at platform B, so it is not a departure there.
    let page: DeparturesPage = json(&app, &format!("/stops/platform-b/departures?{from}")).await;
    let trips: Vec<_> = page.departures.iter().map(|d| d.trip.id.as_str()).collect();
    assert_eq!(trips, ["trip-day"]);
    let page: DeparturesPage = json(
        &app,
        &format!("/stops/platform-b/departures?{from}&include_terminating=true"),
    )
    .await;
    assert_eq!(page.departures.len(), 2);
    assert!(page.departures[1].last_stop);

    // Only trip-day continues to Noordlaan.
    let page: DeparturesPage = json(
        &app,
        &format!("/stops/station-ut/departures?{from}&to=bus-north&limit=5"),
    )
    .await;
    assert_eq!(page.departures.len(), 2);
    let to = page.departures[0].to.as_ref().unwrap();
    assert_eq!(to.stop.id, "bus-north");
    assert_eq!(to.arrival, Some(at("2026-10-03T06:20:00Z")));

    let (status, _) = get(
        &app,
        &format!("/stops/station-ut/departures?{from}&routes=nope"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let page: DeparturesPage = json(
        &app,
        &format!("/stops/platform-a/departures?{from}&routes=route-8&direction=1"),
    )
    .await;
    assert!(page.departures.is_empty());
    let (status, _) = get(&app, &format!("/stops/missing/departures?{from}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn departures_paginate_with_a_cursor() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;

    let mut seen = Vec::new();
    let mut uri =
        "/stops/station-ut/departures?from=2026-10-03T07:00:00%2B02:00&limit=1".to_owned();
    loop {
        let page: DeparturesPage = json(&app, &uri).await;
        seen.extend(
            page.departures
                .iter()
                .map(|d| (d.trip.id.to_string(), d.stop.id.to_string())),
        );
        let Some(cursor) = page.next_cursor else {
            break;
        };
        uri = format!("/stops/station-ut/departures?cursor={cursor}&limit=1");
    }
    assert_eq!(
        seen,
        [
            ("trip-day".to_owned(), "platform-a".to_owned()),
            ("trip-day".to_owned(), "platform-b".to_owned()),
            ("trip-late".to_owned(), "platform-a".to_owned()),
        ]
    );
}

#[tokio::test]
async fn stops_expose_hierarchy_lines_search_and_geography() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;
    // Saturday morning; lines are those departing in the next 24 hours.
    let window = "from=2026-10-03T07:00:00%2B02:00&hours=24";

    let station: StopDetails = json(&app, &format!("/stops/station-ut?{window}")).await;
    assert_eq!(station.stop.location_type, LocationType::Station);
    assert_eq!(station.stop.bearing, None);
    let children: Vec<_> = station.children.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(children, ["platform-a", "platform-b"]);
    assert_eq!(station.lines.len(), 2);
    let noordlaan = station
        .lines
        .iter()
        .find(|line| line.headsign.as_deref() == Some("Noordlaan"))
        .unwrap();
    assert_eq!(noordlaan.stop_ids, ["platform-a", "platform-b"]);
    assert_eq!(noordlaan.departures, 2);
    assert_eq!(noordlaan.next_departure, at("2026-10-03T06:00:00Z"));
    assert_eq!(noordlaan.route.short_name.as_deref(), Some("8"));
    let science_park = station
        .lines
        .iter()
        .find(|line| line.headsign.as_deref() == Some("Science Park"))
        .unwrap();
    assert_eq!(science_park.stop_ids, ["platform-a"]);
    assert_eq!(science_park.next_departure, at("2026-10-03T23:11:00Z"));

    // A short window only sees the morning trip.
    let station: StopDetails = json(
        &app,
        "/stops/station-ut?from=2026-10-03T07:00:00%2B02:00&hours=2",
    )
    .await;
    assert_eq!(station.lines.len(), 1);
    // Monday 28 September has no service at all.
    let quiet: StopDetails = json(
        &app,
        "/stops/station-ut?from=2026-09-28T05:00:00%2B02:00&hours=12",
    )
    .await;
    assert!(quiet.lines.is_empty());

    let platform: StopDetails = json(&app, &format!("/stops/platform-b?{window}")).await;
    assert_eq!(platform.parent.unwrap().id, "station-ut");
    assert_eq!(platform.stop.wheelchair_boarding, Some(false));
    assert_eq!(platform.lines.len(), 1);
    // Bearings follow the shape: the road runs north past both platforms,
    // including for trips that terminate at B, then bends north-east.
    let north = |bearing: f64| bearing.min(360.0 - bearing);
    assert!(north(platform.stop.bearing.unwrap()) < 1.0);
    let platform: StopDetails = json(&app, &format!("/stops/platform-a?{window}")).await;
    assert!(north(platform.stop.bearing.unwrap()) < 1.0);
    let noordlaan: StopDetails = json(&app, &format!("/stops/bus-north?{window}")).await;
    // The town is its own field, for clients to show as they like.
    assert_eq!(noordlaan.stop.name, "Noordlaan");
    assert_eq!(noordlaan.stop.town.as_deref(), Some("Utrecht"));
    let bearing = noordlaan.stop.bearing.unwrap();
    assert!((25.0..40.0).contains(&bearing), "{bearing}");
    // Platform A's official direction (180°) is overruled by its routes.
    // Nothing calls at the opposite stop, so the official direction is used;
    // an official 0° is treated as unset.
    let opposite: StopDetails = json(&app, &format!("/stops/bus-north-opposite?{window}")).await;
    assert_eq!(opposite.stop.bearing, Some(200.0));
    let placeholder: StopDetails = json(&app, &format!("/stops/unknown-position?{window}")).await;
    assert_eq!(placeholder.stop.bearing, None);

    // Platforms are reached through their station; parentless stops are listed.
    let results: Vec<StopWithLines> =
        json(&app, &format!("/stops/search?q=utrecht&{window}")).await;
    let ids: Vec<_> = results.iter().map(|s| s.stop.id.as_str()).collect();
    assert!(ids.contains(&"station-ut"));
    // Found by its town as well as its name.
    assert!(ids.contains(&"bus-north"));
    assert!(!ids.contains(&"platform-a"));
    // Stops without any service rank after those with service.
    assert_eq!(ids.last(), Some(&"bus-north-opposite"));
    let station = results.iter().find(|s| s.stop.id == "station-ut").unwrap();
    assert_eq!(station.lines.as_ref().unwrap().len(), 2);

    let nearby: Vec<NearbyStop> = json(
        &app,
        &format!("/stops/nearby?lat=52.0910&lon=5.1110&radius=500&{window}"),
    )
    .await;
    let ids: Vec<_> = nearby.iter().map(|s| s.stop.stop.id.as_str()).collect();
    // bus-north is only an arrival stop and bus-north-opposite is unused, so
    // neither is useful to board at.
    assert_eq!(ids, ["platform-b", "NL:S:ut:5", "platform-a"]);
    assert!(nearby[0].distance_metres < nearby[1].distance_metres);
    assert_eq!(nearby[2].stop.lines.as_ref().unwrap().len(), 2);

    let rect: StopsInRect = json(
        &app,
        "/stops/in-rect?min_lat=-1&min_lon=-1&max_lat=53&max_lon=6&limit=10",
    )
    .await;
    assert_eq!(
        rect.stops.len(),
        9,
        "the (0, 0) placeholder has no position"
    );
    assert!(!rect.truncated);
    assert!(rect.stops.iter().all(|s| s.lines.is_none()));
    let rect: StopsInRect = json(
        &app,
        &format!("/stops/in-rect?min_lat=52&min_lon=5&max_lat=53&max_lon=6&lines=true&{window}"),
    )
    .await;
    let station = rect
        .stops
        .iter()
        .find(|s| s.stop.id == "station-ut")
        .unwrap();
    assert_eq!(station.lines.as_ref().unwrap().len(), 2);
    let rect: StopsInRect = json(
        &app,
        "/stops/in-rect?min_lat=52&min_lon=5&max_lat=53&max_lon=6&limit=2",
    )
    .await;
    assert!(rect.truncated);
}

#[tokio::test]
async fn routes_expose_patterns_and_dated_trips() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;

    let route: RouteDetails = json(&app, "/routes/route-8").await;
    assert_eq!(route.agency.unwrap().name, "Example Transit");
    assert_eq!(route.patterns.len(), 2);
    let longest = route.patterns.iter().find(|p| p.stops.len() == 3).unwrap();
    assert_eq!(longest.headsign.as_deref(), Some("Noordlaan"));

    let page: RouteTripsPage = json(&app, "/routes/route-8/trips?date=2026-10-03&limit=1").await;
    assert_eq!(page.trips[0].trip.id, "trip-day");
    assert_eq!(page.trips[0].origin.as_ref().unwrap().id, "platform-a");
    assert_eq!(page.trips[0].destination.as_ref().unwrap().id, "bus-north");
    assert_eq!(
        page.trips[0].first_departure,
        Some(at("2026-10-03T06:00:00Z"))
    );
    let cursor = page.next_cursor.unwrap();
    let page: RouteTripsPage = json(
        &app,
        &format!("/routes/route-8/trips?date=2026-10-03&limit=1&cursor={cursor}"),
    )
    .await;
    assert_eq!(page.trips[0].trip.id, "trip-late");
    assert!(page.next_cursor.is_none());

    // Monday's own service is removed; only Monday night's bus remains.
    let page: RouteTripsPage = json(&app, "/routes/route-8/trips?date=2026-09-28").await;
    let trips: Vec<_> = page.trips.iter().map(|t| t.trip.id.as_str()).collect();
    assert_eq!(trips, ["trip-night"]);
}

#[tokio::test]
async fn trips_expose_calls_dates_and_shape() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;

    let trip: TripDetails = json(&app, "/trips/trip-late?date=2026-10-03").await;
    assert_eq!(trip.calls.len(), 2);
    assert_eq!(trip.calls[0].departure_seconds, Some(25 * 3600 + 11 * 60));
    assert_eq!(trip.calls[0].departure, Some(at("2026-10-03T23:11:00Z")));
    assert_eq!(trip.calls[1].shape_distance, Some(166.8));
    assert_eq!(trip.calls[1].stop.platform_code.as_deref(), Some("B"));
    assert!(trip.service_dates.contains(&date(2026, 10, 3)));
    assert!(!trip.service_dates.contains(&date(2026, 9, 28)));
    assert!(!trip.service_dates.contains(&date(2026, 10, 4)));

    let undated: TripDetails = json(&app, "/trips/trip-late").await;
    assert_eq!(undated.calls[0].departure, None);

    let shape: TripShape = json(&app, "/trips/trip-late/shape").await;
    assert_eq!(shape.coordinates[0], [5.1100, 52.0885]);
    assert_eq!(shape.distances.unwrap()[2], 287.7);
}

fn run(journey: u32, day: jiff::civil::Date) -> JourneyKey {
    JourneyKey {
        data_owner: "EX".to_owned(),
        line_planning_number: "8".to_owned(),
        operating_day: day,
        journey_number: journey,
    }
}

#[tokio::test]
async fn realtime_reports_merge_into_departures_trips_and_vehicles() {
    let temporary = TemporaryDirectory::new();
    let realtime = Arc::new(RealtimeState::new());
    let saturday = date(2026, 10, 3);
    // trip-day (EX:8:100) left platform A two minutes late; trip-late
    // (EX:8:901) is cancelled.
    realtime.apply_kv6([Kv6Event {
        kind: Kv6Kind::Departure,
        journey: run(100, saturday),
        reinforcement: 0,
        timestamp: at("2026-10-03T06:02:10Z"),
        user_stop_code: Some("A1".to_owned()),
        passage_sequence: Some(0),
        vehicle_number: Some(4321),
        punctuality: Some(120),
        position: Some(LatLon::new(52.0890, 5.1101)),
        distance_since_last_stop: None,
    }]);
    realtime.apply_kv17([Kv17Mutation {
        journey: run(901, saturday),
        reinforcement: 0,
        timestamp: at("2026-10-03T05:00:00Z"),
        change: JourneyChange::Cancel,
        user_stop_code: None,
        passage_sequence: 0,
    }]);
    let app = fixture_app_with(&temporary, Some(realtime)).await;

    let page: DeparturesPage = json(
        &app,
        "/stops/station-ut/departures?from=2026-10-03T07:00:00%2B02:00&limit=5",
    )
    .await;
    let at_b = page
        .departures
        .iter()
        .find(|d| d.trip.id == "trip-day" && d.stop.id == "platform-b")
        .unwrap();
    let live = at_b.realtime.as_ref().unwrap();
    assert_eq!(live.delay_seconds, Some(120));
    assert_eq!(live.expected_departure, Some(at("2026-10-03T06:12:00Z")));
    assert_eq!(live.progress, TripProgress::Underway);
    assert_eq!(live.vehicle_id.as_ref().unwrap(), "EX:4321");
    let late = page
        .departures
        .iter()
        .find(|d| d.trip.id == "trip-late")
        .unwrap();
    assert!(late.realtime.as_ref().unwrap().cancelled);

    // The same trip on another day has no realtime data.
    let other_day: DeparturesPage = json(
        &app,
        "/stops/platform-a/departures?from=2026-10-05T07:00:00%2B02:00&limit=1",
    )
    .await;
    assert!(other_day.departures[0].realtime.is_none());

    // A route's trips carry the run's state, not a call's.
    let page: RouteTripsPage = json(&app, "/routes/route-8/trips?date=2026-10-03").await;
    let runs: Vec<_> = page
        .trips
        .iter()
        .filter_map(|trip| {
            let live = trip.realtime.as_ref()?;
            Some((trip.trip.id.as_str(), live.delay_seconds, live.cancelled))
        })
        .collect();
    assert!(runs.contains(&("trip-day", Some(120), false)), "{runs:?}");

    let trip: TripDetails = json(&app, "/trips/trip-day?date=2026-10-03").await;
    let last = trip.calls.last().unwrap().realtime.as_ref().unwrap();
    assert_eq!(last.expected_arrival, Some(at("2026-10-03T06:22:00Z")));

    let vehicles: Vec<Vehicle> = json(
        &app,
        "/vehicles/in-rect?min_lat=52&min_lon=5&max_lat=53&max_lon=6",
    )
    .await;
    assert_eq!(vehicles.len(), 1);
    let vehicle = &vehicles[0];
    assert_eq!(vehicle.id, "EX:4321");
    assert_eq!(vehicle.activity, VehicleActivity::InTransit);
    let vehicle_trip = vehicle.trip.as_ref().unwrap();
    assert_eq!(vehicle_trip.trip.as_ref().unwrap().id, "trip-day");
    assert_eq!(vehicle_trip.destination.as_ref().unwrap().id, "bus-north");
    let single: Vehicle = json(&app, "/vehicles/EX:4321").await;

    // Its day: the trip it is on, and the rest of its block as planned.
    let day: rovapi_models::VehicleDay = json(&app, "/vehicles/EX:4321/trips").await;
    let trips: Vec<_> = day
        .trips
        .iter()
        .map(|trip| {
            (
                trip.trip.as_ref().map(|trip| trip.id.as_str()),
                trip.planned,
                trip.driven.is_some(),
                trip.current,
            )
        })
        .collect();
    assert_eq!(
        trips,
        // By departure: 01:30, 08:00, then 25:10 (after midnight).
        [
            (Some("trip-night"), true, false, false),
            (Some("trip-day"), true, true, true),
            (Some("trip-late"), true, false, false),
        ]
    );
    assert_eq!(day.trips[1].destination.as_ref().unwrap().name, "Noordlaan");
    let (status, _) = get(&app, "/vehicles/EX:9999/trips").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(single.trip.unwrap().realtime_id, "EX:8:100");
    assert_eq!(single.id, "EX:4321");
    let (status, _) = get(&app, "/vehicles/EX:9999").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn vehicles_are_unavailable_without_realtime() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app(&temporary).await;
    let (status, body) = get(
        &app,
        "/vehicles/in-rect?min_lat=52&min_lon=5&max_lat=53&max_lon=6",
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "realtime_unavailable");
    let page: DeparturesPage = json(
        &app,
        "/stops/platform-a/departures?from=2026-10-03T07:00:00%2B02:00",
    )
    .await;
    assert!(page.departures.iter().all(|d| d.realtime.is_none()));
}

#[tokio::test]
async fn calls_are_placed_skipped_and_alerted_from_stop_codes() {
    let temporary = TemporaryDirectory::new();
    let realtime = Arc::new(RealtimeState::new());
    let saturday = date(2026, 10, 3);
    let at_stop = |kind, code: &str, time: &str| Kv6Event {
        kind,
        journey: run(100, saturday),
        reinforcement: 0,
        timestamp: at(time),
        user_stop_code: Some(code.to_owned()),
        passage_sequence: Some(0),
        vehicle_number: Some(4321),
        punctuality: Some(60),
        position: None,
        distance_since_last_stop: None,
    };
    realtime.apply_kv6([at_stop(Kv6Kind::Departure, "A1", "2026-10-03T06:01:00Z")]);
    let stop_change = |change, code: &str| Kv17Mutation {
        journey: run(100, saturday),
        reinforcement: 0,
        timestamp: at("2026-10-03T05:30:00Z"),
        change,
        user_stop_code: Some(code.to_owned()),
        passage_sequence: 0,
    };
    realtime.apply_kv17([
        stop_change(JourneyChange::Cancel, "N1"),
        stop_change(
            JourneyChange::Message("Halte Noordlaan vervalt".to_owned()),
            "N1",
        ),
    ]);
    realtime.apply_kv15([Kv15Change::Publish(Box::new(StopMessage {
        key: MessageKey {
            data_owner: "EX".to_owned(),
            date: "2026-10-03".to_owned(),
            number: 7,
        },
        user_stop_codes: vec!["B1".to_owned()],
        lines: Vec::new(),
        priority: "PTPROCESS".to_owned(),
        kind: "GENERAL".to_owned(),
        starts_at: None,
        ends_at: None,
        text: "Perron B tijdelijk verplaatst".to_owned(),
        reason: None,
        effect: None,
        measure: None,
        advice: None,
        published_at: None,
    }))]);
    let app = fixture_app_with(&temporary, Some(realtime)).await;

    let trip: TripDetails = json(&app, "/trips/trip-day?date=2026-10-03").await;
    let statuses: Vec<_> = trip
        .calls
        .iter()
        .map(|call| call.realtime.as_ref().unwrap().status)
        .collect();
    assert_eq!(
        statuses,
        [
            Some(CallStatus::Departed),
            Some(CallStatus::Upcoming),
            Some(CallStatus::Skipped)
        ]
    );
    let skipped = trip.calls[2].realtime.as_ref().unwrap();
    assert_eq!(skipped.expected_arrival, None);
    assert_eq!(skipped.messages, ["Halte Noordlaan vervalt"]);
    assert!(trip.calls[1].realtime.as_ref().unwrap().messages.is_empty());

    let page: DeparturesPage = json(
        &app,
        "/stops/station-ut/departures?from=2026-10-03T07:00:00%2B02:00&limit=5",
    )
    .await;
    let at_b = page
        .departures
        .iter()
        .find(|d| d.trip.id == "trip-day" && d.stop.id == "platform-b")
        .unwrap();
    assert_eq!(
        at_b.realtime.as_ref().unwrap().status,
        Some(CallStatus::Upcoming)
    );
    assert_eq!(page.alerts.len(), 1);
    assert_eq!(page.alerts[0].stop_ids, ["platform-b"]);

    let platform: StopDetails = json(&app, "/stops/platform-b").await;
    assert_eq!(platform.alerts[0].text, "Perron B tijdelijk verplaatst");
    let platform: StopDetails = json(&app, "/stops/platform-a").await;
    assert!(platform.alerts.is_empty());
    let all: Vec<Alert> = json(&app, "/alerts").await;
    assert_eq!(all.len(), 1);
}

#[tokio::test]
async fn trains_get_platforms_delays_and_skipped_stops_from_infoplus() {
    use rovapi::realtime::infoplus::{TrainChange, TrainDeparture, TrainRun, TrainStop, TrainUnit};
    let temporary = TemporaryDirectory::new();
    let realtime = Arc::new(RealtimeState::new());
    let saturday = date(2026, 10, 3);
    realtime.apply_train_departures([TrainDeparture {
        train_number: 3052,
        run_id: 3052,
        date: saturday,
        station: "ut".to_owned(),
        planned_departure: Some(at("2026-10-03T14:09:00Z")),
        actual_departure: Some(at("2026-10-03T14:13:00Z")),
        delay_seconds: Some(240),
        planned_track: Some("5".to_owned()),
        actual_track: Some("7".to_owned()),
        planned_destination: Some("Amsterdam Centraal".to_owned()),
        actual_destination: Some("Amsterdam Centraal".to_owned()),
        train_type: Some("IC".to_owned()),
        operator: Some("NS".to_owned()),
        cancelled: false,
        do_not_board: false,
        changes: vec![TrainChange {
            code: 20,
            text: Some("Gewijzigd vertrekspoor".to_owned()),
        }],
        tips: Vec::new(),
        units: vec![TrainUnit {
            kind: "VIRM".to_owned(),
            designation: Some("6".to_owned()),
            length_m: Some(162),
            number: Some("8616".to_owned()),
            destination: Some("Amsterdam Centraal".to_owned()),
        }],
        timestamp: at("2026-10-03T14:05:00Z"),
    }]);
    let stop =
        |station: &str, departure: Option<&str>, arrival: Option<&str>, cancelled| TrainStop {
            station: station.to_owned(),
            planned_arrival: arrival.map(at),
            actual_arrival: arrival.map(at),
            planned_departure: departure.map(at),
            actual_departure: departure.map(at),
            planned_track: None,
            actual_track: None,
            cancelled,
            extra: false,
        };
    // The train continues as 3552 after Utrecht (see train_numbers.txt);
    // NS reports the Amsterdam stop under that number.
    realtime.apply_train_runs([
        TrainRun {
            train_number: 3052,
            date: saturday,
            cancelled: false,
            stops: vec![stop("ut", Some("2026-10-03T14:13:00Z"), None, false)],
            timestamp: at("2026-10-03T14:05:00Z"),
        },
        TrainRun {
            train_number: 3552,
            date: saturday,
            cancelled: false,
            stops: vec![stop("asd", None, Some("2026-10-03T14:36:00Z"), true)],
            timestamp: at("2026-10-03T14:05:00Z"),
        },
    ]);
    let app = fixture_app_with(&temporary, Some(realtime)).await;

    let page: DeparturesPage = json(
        &app,
        "/stops/NL:S:ut/departures?from=2026-10-03T16:00:00%2B02:00",
    )
    .await;
    let train = &page.departures[0];
    assert_eq!(train.trip.short_name.as_deref(), Some("3052"));
    // Both parts of the train leave together: one row, both destinations.
    assert_ne!(
        page.departures.get(1).map(|d| d.departure),
        Some(train.departure)
    );
    assert_eq!(
        train.headsign.as_deref(),
        Some("Amsterdam Centraal / Zaandam")
    );
    assert_eq!(train.stop.platform_code.as_deref(), Some("5"));
    let live = train.realtime.as_ref().unwrap();
    assert_eq!(live.delay_seconds, Some(240));
    assert_eq!(live.expected_departure, Some(at("2026-10-03T14:13:00Z")));
    assert_eq!(live.platform.as_deref(), Some("7"));
    assert!(live.platform_changed);
    assert_eq!(live.composition[0].kind, "VIRM");
    assert_eq!(live.messages, ["Gewijzigd vertrekspoor"]);

    let trip: TripDetails = json(&app, "/trips/train-3052?date=2026-10-03").await;
    let arrival = trip.calls[1].realtime.as_ref().unwrap();
    assert_eq!(arrival.status, Some(CallStatus::Skipped));
    assert_eq!(arrival.expected_arrival, None);

    // Another day of the same train has no realtime data.
    let page: DeparturesPage = json(
        &app,
        "/stops/NL:S:ut/departures?from=2026-10-05T16:00:00%2B02:00",
    )
    .await;
    assert!(page.departures[0].realtime.is_none());
}

#[tokio::test]
async fn live_positions_carry_their_route() {
    use futures_util::{SinkExt, StreamExt};
    use rovapi_models::{Bounds, LiveMessage, LiveRequest};
    use tokio_tungstenite::{connect_async, tungstenite::Message};

    let temporary = TemporaryDirectory::new();
    let realtime = Arc::new(RealtimeState::new());
    let saturday = date(2026, 10, 3);
    let report = |journey, vehicle, at: &str, position| Kv6Event {
        kind: Kv6Kind::OnRoute,
        journey: run(journey, saturday),
        reinforcement: 0,
        timestamp: at.parse().unwrap(),
        user_stop_code: None,
        passage_sequence: None,
        vehicle_number: Some(vehicle),
        punctuality: None,
        position: Some(position),
        distance_since_last_stop: None,
    };
    // Journey 100 is trip-day on route 8; journey 555 is not in the schedule.
    realtime.apply_kv6([
        report(
            100,
            4321,
            "2026-10-03T06:02:10Z",
            LatLon::new(52.0890, 5.1101),
        ),
        report(
            555,
            4322,
            "2026-10-03T06:02:10Z",
            LatLon::new(52.0891, 5.1102),
        ),
    ]);
    let app = fixture_app_with(&temporary, Some(Arc::clone(&realtime))).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (mut client, _) = connect_async(format!("ws://{address}/vehicles/live"))
        .await
        .unwrap();
    let bounds = Bounds {
        min_lat: 52.0,
        min_lon: 5.0,
        max_lat: 52.2,
        max_lon: 5.2,
    };
    let request = serde_json::to_string(&LiveRequest::Subscribe {
        bounds,
        trail_seconds: 0,
    })
    .unwrap();
    client.send(Message::text(request)).await.unwrap();
    let mut next = async || loop {
        let message = tokio::time::timeout(std::time::Duration::from_secs(5), client.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Text(text) = message {
            return serde_json::from_str::<LiveMessage>(&text).unwrap();
        }
    };

    let LiveMessage::Snapshot { mut vehicles } = next().await else {
        panic!("expected a snapshot");
    };
    vehicles.sort_by(|left, right| left.id.cmp(&right.id));
    let routes: Vec<_> = vehicles
        .iter()
        .map(|vehicle| {
            (
                vehicle.id.as_str(),
                vehicle.mode,
                vehicle.line.as_deref(),
                vehicle.color.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        routes,
        [
            ("EX:4321", Some(Mode::Bus), Some("8"), Some("005AA3")),
            ("EX:4322", None, None, None),
        ]
    );

    realtime.apply_kv6([report(
        100,
        4321,
        "2026-10-03T06:02:30Z",
        LatLon::new(52.0900, 5.1101),
    )]);
    let LiveMessage::Update { vehicles } = next().await else {
        panic!("expected an update");
    };
    assert_eq!(vehicles[0].line.as_deref(), Some("8"));
}

#[tokio::test]
async fn metrics_report_requests_queries_and_realtime_state() {
    let temporary = TemporaryDirectory::new();
    let app = fixture_app_with(&temporary, Some(Arc::new(RealtimeState::new()))).await;
    let _: DeparturesPage = json(
        &app,
        "/stops/station-ut/departures?from=2026-10-03T07:00:00%2B02:00",
    )
    .await;

    let response = app
        .clone()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(body.to_vec()).unwrap();
    for expected in [
        // Counters are process-wide; other tests in this binary add to them.
        "rovapi_http_requests_total{route=\"/stops/{id}/departures\",status=\"200\"} ",
        "# TYPE rovapi_schedule_query_seconds histogram\n",
        "rovapi_schedule_info{version=",
        "rovapi_realtime_journeys 0\n",
        "# TYPE rovapi_live_connections gauge\n",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in\n{text}");
    }
}

/// The fixture feed plus two trips without a block that one vehicle
/// runs in turn: EX:8:200 (09:00 to 09:10) and EX:8:202 (09:15 to 09:25).
fn fixture_without_blocks(temporary: &TemporaryDirectory) -> PathBuf {
    let directory = copy_fixture(temporary, "feed");
    let append = |name: &str, rows: &str| append(&directory, name, rows);
    append(
        "trips.txt",
        "route-8,weekday,trip-solo-out,EX:8:200,Noordlaan,200,,0,shape-8,1,,\n\
         route-8,weekday,trip-solo-back,EX:8:202,Science Park,202,,1,,1,,\n",
    );
    append(
        "stop_times.txt",
        "trip-solo-out,09:00:00,09:00:00,platform-a,1,1,\n\
         trip-solo-out,09:10:00,09:10:00,platform-b,2,1,\n\
         trip-solo-back,09:15:00,09:15:00,platform-b,1,1,\n\
         trip-solo-back,09:25:00,09:25:00,platform-a,2,1,\n",
    );
    directory
}

/// Line 9 passes bus-north without waiting, line 8 waits there, and line 7
/// starts there five times a day.
fn fixture_with_waits(temporary: &TemporaryDirectory) -> PathBuf {
    let directory = copy_fixture(temporary, "waits");
    let append = |name: &str, rows: &str| append(&directory, name, rows);
    append(
        "routes.txt",
        "route-7,example,7,,3,FF0000,\nroute-9,example,9,,3,,\n\
         route-10,example,10,,3,005AA3,\n",
    );
    append(
        "trips.txt",
        "route-8,weekday,waits,,,,,0,,,,\nroute-9,weekday,passes,,,,,0,,,,\n\
         route-10,weekday,passes-too,,,,,0,,,,\n",
    );
    let through = |trip: &str, waits: &str| {
        format!(
            "{trip},09:00:00,09:00:00,platform-a,1,,\n\
             {trip},09:10:00,09:10:00,bus-north,2,{waits},\n\
             {trip},09:20:00,09:20:00,bus-north-opposite,3,1,\n"
        )
    };
    append("stop_times.txt", &through("waits", "1"));
    append("stop_times.txt", &through("passes", "0"));
    append("stop_times.txt", &through("passes-too", "0"));
    for hour in 10..15 {
        append(
            "trips.txt",
            &format!("route-7,weekday,starts-{hour},,,,,0,,,,\n"),
        );
        append(
            "stop_times.txt",
            &format!(
                "starts-{hour},{hour}:00:00,{hour}:00:00,bus-north,1,,\n\
                 starts-{hour},{hour}:10:00,{hour}:10:00,platform-b,2,,\n"
            ),
        );
    }
    directory
}

#[tokio::test]
async fn stops_tell_what_calls_there_and_a_map_gets_those_for_its_detail() {
    let temporary = TemporaryDirectory::new();
    let fixture = fixture_with_waits(&temporary);
    let app = app_from(&temporary, &fixture, None, |_| {}).await;

    let stop = async |id: &str| {
        json::<rovapi_models::StopDetails>(&app, &format!("/stops/{id}"))
            .await
            .stop
    };
    let north = stop("bus-north").await;
    assert_eq!(north.modes, [Mode::Bus]);
    assert!(north.major, "8 waits and 7 starts there");
    let lines = |stop: &rovapi_models::Stop| -> Vec<_> {
        let line = |line: &rovapi_models::LineRef| (line.name.clone().unwrap(), line.color.clone());
        stop.all_lines.iter().map(line).collect()
    };
    let expected = |lines: &[(&str, Option<&str>)]| -> Vec<_> {
        let line = |(name, color): &(&str, Option<&str>)| (name.to_string(), color.map(Into::into));
        lines.iter().map(line).collect()
    };
    let passing = [
        ("7", Some("FF0000")),
        ("8", Some("005AA3")),
        ("9", None),
        ("10", Some("005AA3")),
    ];
    assert_eq!(lines(&north), expected(&passing));
    let opposite = stop("bus-north-opposite").await;
    assert!(!opposite.major, "trips only end there");
    assert_eq!(lines(&opposite), expected(&passing[1..]));
    // A station counts what calls at its platforms.
    let station = stop("station-ut").await;
    assert_eq!(lines(&station), expected(&passing));
    assert_eq!((station.modes, station.major), (vec![Mode::Bus], false));
    assert_eq!(stop("NL:S:ut").await.modes, [Mode::Rail]);

    let shown = async |detail: &str| {
        let uri = format!(
            "/stops/in-rect?min_lat=-1&min_lon=-1&max_lat=53&max_lon=6&limit=100&detail={detail}"
        );
        let mut ids: Vec<_> = json::<StopsInRect>(&app, &uri)
            .await
            .stops
            .into_iter()
            .map(|stop| stop.stop.id.to_string())
            .collect();
        ids.sort();
        ids
    };
    assert_eq!(shown("train").await, ["NL:S:asd", "NL:S:ut"]);
    assert_eq!(shown("metro").await, ["NL:S:asd", "NL:S:ut"]);
    assert_eq!(shown("major").await, ["NL:S:asd", "NL:S:ut", "bus-north"]);
    assert_eq!(
        shown("places").await,
        [
            "NL:S:asd",
            "NL:S:ut",
            "bus-north",
            "bus-north-opposite",
            "station-ut"
        ]
    );
    assert_eq!(
        shown("platforms").await,
        [
            "NL:S:asd:7",
            "NL:S:ut:5",
            "bus-north",
            "bus-north-opposite",
            "platform-a",
            "platform-b"
        ]
    );

    let trip: TripDetails = json(&app, "/trips/waits").await;
    let waits: Vec<_> = trip.calls.iter().map(|call| call.timepoint).collect();
    assert_eq!(waits, [None, Some(true), Some(true)]);
}

#[tokio::test]
async fn without_blocks_a_vehicle_is_planned_what_vehicles_ran_before() {
    let temporary = TemporaryDirectory::new();
    let realtime = Arc::new(RealtimeState::new());
    let report = |vehicle, journey, at_time: &str| Kv6Event {
        kind: Kv6Kind::OnRoute,
        journey,
        reinforcement: 0,
        timestamp: at(at_time),
        user_stop_code: None,
        passage_sequence: None,
        vehicle_number: Some(vehicle),
        punctuality: None,
        position: Some(LatLon::new(52.0890, 5.1101)),
        distance_since_last_stop: None,
    };
    // Friday 2 October: vehicle 11 runs 200, then 202.
    let friday = date(2026, 10, 2);
    realtime.apply_kv6([
        report(11, run(200, friday), "2026-10-02T07:05:00Z"),
        report(11, run(202, friday), "2026-10-02T07:16:00Z"),
    ]);
    // A week later vehicle 12 is on 200.
    let next_friday = date(2026, 10, 9);
    realtime.apply_kv6([report(12, run(200, next_friday), "2026-10-09T07:05:00Z")]);

    let fixture = fixture_without_blocks(&temporary);
    let app = app_from(&temporary, &fixture, Some(realtime), |_| {}).await;
    let day: rovapi_models::VehicleDay = json(&app, "/vehicles/EX:12/trips").await;
    let trips: Vec<_> = day
        .trips
        .iter()
        .map(|trip| {
            (
                trip.trip.as_ref().map(|trip| trip.id.as_str()),
                trip.planned,
                trip.learned,
                trip.current,
            )
        })
        .collect();
    assert_eq!(
        trips,
        [
            (Some("trip-solo-out"), false, false, true),
            (Some("trip-solo-back"), true, true, false),
        ]
    );
    assert_eq!(day.trips[1].service_date, next_friday);
}
