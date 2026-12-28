use std::{
    fs,
    io::{Cursor, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use jiff::civil::date;
use zip::{ZipWriter, write::SimpleFileOptions};

use super::*;
use crate::{
    gtfs::ImportLimits,
    realtime::{JourneyChange, JourneyKey, Kv6Event, Kv6Kind, Kv17Mutation},
    schedule::{DataDirectory, ScheduleVersion},
};

static SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Saturday, when trip-day (EX:8:100) runs from platform A at 06:00Z by
/// platform B at 06:10Z to bus-north at 06:20Z.
const DAY: Date = date(2026, 10, 3);

/// No vehicles.
const NONE: [&str; 0] = [];

struct World {
    directory: PathBuf,
    schedule: SqliteReader,
    realtime: Arc<RealtimeState>,
    estimator: Estimator,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.directory);
    }
}

impl World {
    /// Over the fixture feed, with some of its files edited.
    async fn new(edit: impl Fn(&str, String) -> String) -> Self {
        let directory = std::env::temp_dir().join(format!(
            "rovapi-estimation-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/static_feed");
        let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
        for entry in fs::read_dir(fixture).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            archive
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            let text = edit(name, fs::read_to_string(&path).unwrap());
            archive.write_all(text.as_bytes()).unwrap();
        }
        let data = DataDirectory::open(&directory).unwrap();
        let version = ScheduleVersion::parse("estimation").unwrap();
        data.import_and_activate(&version, archive.finish().unwrap(), ImportLimits::default())
            .unwrap();
        Self {
            schedule: SqliteReader::open(data.database_path(&version))
                .await
                .unwrap(),
            directory,
            realtime: Arc::new(RealtimeState::new()),
            estimator: Estimator::default(),
        }
    }

    /// The estimates at a time, by vehicle.
    async fn at(&mut self, now: &str) -> Vec<Estimate> {
        let now = time(now);
        self.estimator
            .update(&self.schedule, &self.realtime, now)
            .await
            .unwrap();
        self.estimator.advance(&self.realtime, now);
        let everywhere = rovapi_models::Bounds {
            min_lat: 50.0,
            min_lon: 3.0,
            max_lat: 54.0,
            max_lon: 8.0,
        };
        let mut estimates = self.realtime.estimates_in(&everywhere);
        estimates.sort_by(|left, right| left.live.id.cmp(&right.live.id));
        estimates
    }

    async fn ids_at(&mut self, now: &str) -> Vec<String> {
        let estimates = self.at(now).await;
        estimates
            .iter()
            .map(|estimate| estimate.live.id.to_string())
            .collect()
    }
}

fn time(clock: &str) -> Timestamp {
    format!("2026-10-03T{clock}Z").parse().unwrap()
}

fn journey(line: &str, number: u32, operating_day: Date) -> JourneyKey {
    JourneyKey {
        data_owner: "EX".to_owned(),
        line_planning_number: line.to_owned(),
        operating_day,
        journey_number: number,
    }
}

fn departed(clock: &str, position: Option<LatLon>) -> Kv6Event {
    Kv6Event {
        kind: Kv6Kind::Departure,
        journey: journey("8", 100, DAY),
        reinforcement: 0,
        timestamp: time(clock),
        user_stop_code: Some("A1".to_owned()),
        passage_sequence: Some(0),
        vehicle_number: Some(4321),
        punctuality: Some(120),
        position,
        distance_since_last_stop: None,
    }
}

/// The feed with columns `extra` for route 8, whether it is on demand and
/// whether it is monitored.
fn with_route(extra: &'static str) -> impl Fn(&str, String) -> String {
    move |name, text| {
        if name != "routes.txt" {
            return text;
        }
        text.lines()
            .map(|line| match line.split(',').next().unwrap() {
                "route_id" => format!("{line},on_demand,monitored\n"),
                "route-8" => format!("{line},{extra}\n"),
                _ => format!("{line},0,\n"),
            })
            .collect()
    }
}

fn unchanged(_: &str, text: String) -> String {
    text
}

#[tokio::test]
async fn silent_trips_run_by_the_timetable() {
    let mut world = World::new(unchanged).await;
    assert_eq!(world.ids_at("05:50:00").await, NONE);
    // Waiting to leave, then halfway to the next stop on its shape.
    let waiting = world.at("05:59:30").await;
    assert_eq!(waiting[0].live.id, "trip:trip-day");
    let halfway = world.at("06:05:00").await.remove(0);
    assert_eq!(
        (halfway.trip_id.as_str(), halfway.service_date),
        ("trip-day", DAY)
    );
    let line = world.estimator.trips[&("trip-day".to_owned(), DAY)]
        .line
        .clone()
        .unwrap();
    let along = line
        .nearest(
            LatLon::new(halfway.live.latitude, halfway.live.longitude),
            5.0,
        )
        .unwrap();
    assert!((along - 111.2).abs() < 0.5, "{along}");
    let about = halfway.live.estimated.unwrap();
    assert_eq!(about.basis, EstimateBasis::Timetable);
    assert_eq!((about.reported_at, about.delay_seconds), (None, None));
    let next = about.next.unwrap();
    assert_eq!(next.stop_id, "platform-b");
    assert_eq!(next.at, time("06:10:00"));
    assert_eq!(halfway.live.line.as_deref(), Some("8"));

    // It stays at its last stop for a little while, and is gone.
    let there = world.at("06:20:30").await.remove(0);
    assert!(there.live.estimated.unwrap().next.is_none());
    assert_eq!(world.ids_at("06:21:30").await, NONE);
    assert_eq!(world.realtime.estimate(&"trip:trip-day".into()), None);
}

#[tokio::test]
async fn vehicles_without_positions_run_by_their_live_times() {
    let mut world = World::new(unchanged).await;
    world.realtime.apply_kv6([departed("06:02:00", None)]);
    let estimate = world.at("06:03:00").await.remove(0);
    assert_eq!(estimate.live.id, "EX:4321");
    let about = estimate.live.estimated.unwrap();
    assert_eq!(about.basis, EstimateBasis::Live);
    assert_eq!(about.delay_seconds, Some(120));
    assert_eq!(about.reported_at, Some(time("06:02:00")));
    assert_eq!(about.next.unwrap().at, time("06:12:00"));

    // Cancelled after all.
    world.realtime.apply_kv17([Kv17Mutation {
        journey: journey("8", 100, DAY),
        reinforcement: 0,
        timestamp: time("06:04:00"),
        change: JourneyChange::Cancel,
        user_stop_code: None,
        passage_sequence: 0,
    }]);
    assert_eq!(world.ids_at("06:04:30").await, NONE);
}

#[tokio::test]
async fn reported_positions_replace_estimates_until_they_stop() {
    let mut world = World::new(unchanged).await;
    world.realtime.apply_kv6([departed("06:02:00", None)]);
    assert_eq!(world.ids_at("06:03:00").await, ["EX:4321"]);
    // At once, not when the estimator next looks.
    let position = LatLon::new(52.0892, 5.1100);
    world
        .realtime
        .apply_kv6([departed("06:03:10", Some(position))]);
    assert_eq!(world.realtime.estimate(&"EX:4321".into()), None);
    assert_eq!(world.ids_at("06:03:15").await, NONE);
    assert_eq!(world.ids_at("06:05:00").await, NONE);
    // It went quiet: the estimate goes on from there.
    let estimate = world.at("06:07:00").await.remove(0);
    assert_eq!(estimate.live.id, "EX:4321");
    assert!(estimate.live.latitude > position.lat);
}

#[tokio::test]
async fn vehicles_that_went_quiet_are_dropped() {
    let mut world = World::new(unchanged).await;
    world.realtime.apply_kv6([departed("06:02:00", None)]);
    assert_eq!(world.ids_at("06:16:30").await, ["EX:4321"]);
    // It would be on its way for another five minutes.
    assert_eq!(world.ids_at("06:17:00").await, NONE);
    // And back once it is heard of.
    world.realtime.apply_kv6([departed("06:17:20", None)]);
    assert_eq!(world.ids_at("06:17:30").await, ["EX:4321"]);
}

#[tokio::test]
async fn on_demand_trips_are_not_estimated() {
    let mut world = World::new(with_route("1,1")).await;
    assert_eq!(world.ids_at("06:05:00").await, NONE);
}

#[tokio::test]
async fn lines_that_should_report_are_given_time_and_dropped_when_silent() {
    let mut world = World::new(with_route("0,1")).await;
    assert_eq!(world.ids_at("06:01:00").await, NONE);
    let estimate = world.at("06:03:00").await.remove(0);
    assert_eq!(estimate.live.estimated.unwrap().monitored, Some(true));

    // Another line reported for weeks, this one never did.
    for day in [date(2026, 9, 15), DAY] {
        let mut other = departed("06:03:00", None);
        other.journey = journey("9", 1, day);
        other.vehicle_number = Some(99);
        world.realtime.apply_kv6([other]);
    }
    assert_eq!(world.ids_at("06:04:00").await, NONE);
}

#[tokio::test]
async fn silent_copies_of_a_reporting_trip_are_left_out() {
    // The same trip in the timetable of another operator.
    let mut world = World::new(|name, text| match name {
        "trips.txt" => {
            format!("{text}route-8,weekday,trip-copy,OT:8:7,Noordlaan,100,,0,shape-8,1,2,\n")
        }
        "stop_times.txt" => format!(
            "{text}trip-copy,08:00:00,08:00:00,platform-b,1,1,166.8\n\
             trip-copy,08:20:00,08:20:00,bus-north,3,1,305.6\n"
        ),
        _ => text,
    })
    .await;
    // Both silent: one of them.
    assert_eq!(world.ids_at("06:01:00").await, ["trip:trip-copy"]);
    world.realtime.apply_kv6([departed("06:02:00", None)]);
    assert_eq!(world.ids_at("06:03:00").await, ["EX:4321"]);
    world
        .realtime
        .apply_kv6([departed("06:03:10", Some(LatLon::new(52.0892, 5.1100)))]);
    assert_eq!(world.ids_at("06:03:20").await, NONE);
}

#[tokio::test]
async fn coupled_trains_are_one_vehicle() {
    let mut world = World::new(unchanged).await;
    // By their train number, in straight lines without a shape.
    let estimate = world.at("14:20:00").await;
    assert_eq!(estimate.len(), 1, "{estimate:?}");
    assert_eq!(estimate[0].live.id, "train:3052");
    assert_eq!(estimate[0].live.mode, Some(Mode::Rail));
    assert_eq!(estimate[0].live.operator.as_deref(), Some("example"));
    assert!(estimate[0].live.latitude > 52.1 && estimate[0].live.latitude < 52.37);
}
