//! Builds whole feeds from the source fixtures and reads them back the way
//! the importer does.

use std::{
    collections::BTreeMap,
    fs::File,
    io::{Cursor, Read, Write},
    path::PathBuf,
};

use jiff::{
    Timestamp,
    civil::{Date, date},
};

use super::{stops::stop_town, *};
use crate::{
    gtfs::{self, GtfsArchive, ImportLimits},
    sources::{chb, iff, netex, rail_shapes::RailNetwork},
};

const CHB_EXPORT: &str = include_str!("../../../tests/fixtures/sources/chb/export.xml");
const CHB_ASSIGNMENTS: &str = include_str!("../../../tests/fixtures/sources/chb/assignments.xml");
const NETEX: &str = include_str!("../../../tests/fixtures/sources/netex/mini.xml");

/// Tracks near Utrecht and Amsterdam, too far from the stations to snap to:
/// trains get straight route lines.
const RAIL_NETWORK: &str = r#"{"elements":[
    {"type":"way","nodes":[1,2],"tags":{"railway":"rail","usage":"main"}},
    {"type":"node","id":1,"lat":51.0,"lon":4.0},
    {"type":"node","id":2,"lat":51.0,"lon":4.01}
]}"#;

macro_rules! iff_fixture {
    ($name:literal) => {
        (
            $name,
            &include_bytes!(concat!("../../../tests/fixtures/sources/iff/", $name))[..],
        )
    };
}

fn iff_timetable() -> iff::IffTimetable {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, data) in [
        iff_fixture!("delivery.dat"),
        iff_fixture!("company.dat"),
        iff_fixture!("stations.dat"),
        iff_fixture!("trnsmode.dat"),
        iff_fixture!("footnote.dat"),
        iff_fixture!("timetbls.dat"),
    ] {
        writer
            .start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(data).unwrap();
    }
    let mut archive = writer.finish().unwrap();
    archive.set_position(0);
    iff::parse(archive).unwrap()
}

/// One table, each row as column name → value so that column order does not
/// matter.
type Rows = Vec<BTreeMap<String, String>>;

struct BuiltFeed {
    zip: Vec<u8>,
    tables: BTreeMap<String, Rows>,
    summary: BuildSummary,
}

impl BuiltFeed {
    fn table(&self, name: &str) -> &Rows {
        &self.tables[name]
    }

    /// The rows of `table` whose `column` is `value`.
    fn rows(&self, table: &str, column: &str, value: &str) -> Vec<&BTreeMap<String, String>> {
        self.table(table)
            .iter()
            .filter(|row| row[column] == value)
            .collect()
    }
}

/// A scratch directory removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "rovapi-build-{name}-{}-{}",
            std::process::id(),
            Timestamp::now().as_nanosecond()
        ));
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Builds a feed from every fixture: the stop register, the NeTEx timetable
/// and the rail timetable, from 8 December 2026 on.
fn build_fixture_feed(name: &str) -> BuiltFeed {
    build_fixture_feed_from(name, date(2026, 12, 8))
}

fn build_fixture_feed_from(name: &str, first: Date) -> BuiltFeed {
    let window = DateRange::starting(first);
    let now: Timestamp = "2026-12-04T12:00:00Z".parse().unwrap();
    let mut register = chb::parse_export_at(CHB_EXPORT.as_bytes(), now).unwrap();
    // Utrecht Centraal in the register, so that trains use it.
    register.stop_places.push(chb::StopPlace {
        code: "NL:S:ut".to_owned(),
        name: "Utrecht C.".to_owned(),
        town: Some("Utrecht".to_owned()),
        kind: "railStation".to_owned(),
        quays: Vec::new(),
    });
    let mut assignments = chb::parse_assignments_at(CHB_ASSIGNMENTS.as_bytes(), now).unwrap();
    // Rietlandpark found through the operator's stop code.
    assignments.push(chb::StopAssignment {
        data_owner: "GVB".to_owned(),
        user_stop_code: "08012".to_owned(),
        quay_code: "NL:Q:64511020".to_owned(),
    });
    let scratch = Scratch::new(name);
    let mut builder =
        FeedBuilder::new(scratch.0.join("work"), window, register, assignments).unwrap();

    let mut timetable = netex::parse(NETEX.as_bytes()).unwrap();
    // Azartplein assigned to a quay in the file itself.
    for point in &mut timetable.stop_points {
        if point.id == "NL:GVB:ScheduledStopPoint:08013" {
            point.quay_code = Some("NL:Q:64511030".to_owned());
        }
    }
    let selected = select_netex(
        vec![(
            PathBuf::from("NeTEx_GVB_GVB_x.xml"),
            timetable.header.clone(),
        )],
        window,
    );
    for (index, file) in selected.iter().enumerate() {
        builder.add_netex(index, &timetable, &file.days).unwrap();
    }

    let network = RailNetwork::from_overpass_json(RAIL_NETWORK.as_bytes()).unwrap();
    builder.add_iff(&iff_timetable(), Some(&network)).unwrap();

    let output = scratch.0.join("feed.zip");
    let summary = builder.finish(&output, "test").unwrap();
    let mut zip = Vec::new();
    File::open(&output).unwrap().read_to_end(&mut zip).unwrap();
    let tables = read_tables(&zip);
    BuiltFeed {
        zip,
        tables,
        summary,
    }
}

fn read_tables(zip: &[u8]) -> BTreeMap<String, Rows> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).unwrap();
    let mut tables = BTreeMap::new();
    for index in 0..archive.len() {
        let file = archive.by_index(index).unwrap();
        let name = file.name().to_owned();
        let mut reader = csv::Reader::from_reader(file);
        let headers = reader.headers().unwrap().clone();
        let rows = reader
            .records()
            .map(|record| {
                headers
                    .iter()
                    .zip(record.unwrap().iter())
                    .map(|(column, value)| (column.to_owned(), value.to_owned()))
                    .collect()
            })
            .collect();
        tables.insert(name, rows);
    }
    tables
}

#[test]
fn fixture_feed_passes_the_importers_validation() {
    let feed = build_fixture_feed("valid");
    let mut archive = GtfsArchive::open(Cursor::new(&feed.zip), ImportLimits::large()).unwrap();
    let report = gtfs::validate(&mut archive).unwrap();
    assert!(report.is_valid(), "{:?}", report.issues);
    assert_eq!(report.counts.trips, feed.summary.trips as u64);
    assert_eq!(report.counts.stop_times, feed.summary.stop_times);

    // The importer's typed records read every table the builder writes.
    archive
        .visit(|_: gtfs::StopCode| Ok::<_, gtfs::GtfsError>(()))
        .unwrap();
    archive
        .visit(|_: gtfs::TrainNumber| Ok::<_, gtfs::GtfsError>(()))
        .unwrap();
}

#[test]
fn trains_keep_their_numbers_stops_and_route_lines() {
    let feed = build_fixture_feed("trains");
    let trip = feed.rows("trips.txt", "trip_id", "IFF:1")[0];
    assert_eq!(trip["realtime_trip_id"], "IFF:2744");
    assert_eq!(trip["trip_headsign"], "Amsterdam Centraal");
    assert_eq!(trip["trip_short_name"], "2744");
    assert_eq!(trip["trip_long_name"], "Intercity");
    assert_eq!(trip["route_id"], "IFF:NS:IC:IC27");
    let route = feed.rows("routes.txt", "route_id", "IFF:NS:IC:IC27")[0];
    assert_eq!(route["route_short_name"], "IC27");
    assert!(trip["shape_id"].starts_with("rail:"));

    // The passing point at Utrecht Zuilen is left out.
    let stops: Vec<_> = feed
        .rows("stop_times.txt", "trip_id", "IFF:1")
        .iter()
        .map(|row| {
            (
                row["stop_sequence"].as_str(),
                row["stop_id"].as_str(),
                row["pickup_type"].as_str(),
                row["drop_off_type"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        stops,
        [
            ("1", "NL:S:ut:7", "", "1"),
            ("2", "IFF:asb:1", "", ""),
            ("3", "IFF:asd:4b", "1", ""),
        ]
    );

    // Train 100 continues as 200 from the second stop.
    let numbers: Vec<_> = feed
        .rows("train_numbers.txt", "trip_id", "IFF:3")
        .iter()
        .map(|row| {
            (
                row["train_number"].as_str(),
                row["first_stop_sequence"].as_str(),
                row["last_stop_sequence"].as_str(),
            )
        })
        .collect();
    assert_eq!(numbers, [("100", "1", "2"), ("200", "2", "3")]);

    let station = feed.rows("stops.txt", "stop_id", "NL:S:ut")[0];
    assert_eq!(station["stop_name"], "Utrecht Centraal");
    assert_eq!(station["location_type"], "1");
    let platform = feed.rows("stops.txt", "stop_id", "NL:S:ut:7")[0];
    assert_eq!(platform["parent_station"], "NL:S:ut");
    assert_eq!(platform["platform_code"], "7");
    assert_eq!(platform["location_type"], "0");
}

/// The days of a trip's service.
fn trip_days(feed: &BuiltFeed, trip_id: &str) -> Vec<String> {
    let trip = feed.rows("trips.txt", "trip_id", trip_id)[0];
    feed.rows("calendar_dates.txt", "service_id", &trip["service_id"])
        .iter()
        .map(|row| row["date"].clone())
        .collect()
}

#[test]
fn rail_shapes_are_numbered_without_gaps() {
    // A first train between stations without positions gets no route line;
    // it once used up the number `rail:1` all the same.
    let mut timetable = iff_timetable();
    let mut unplaced = timetable.services[0].clone();
    unplaced.id = 99;
    for call in &mut unplaced.calls {
        call.station = format!("x{}", call.station);
    }
    timetable.services.insert(0, unplaced);
    let scratch = Scratch::new("rail-numbers");
    let mut builder = FeedBuilder::new(
        scratch.0.join("work"),
        DateRange::starting(date(2027, 1, 1)),
        ChbExport::default(),
        Vec::new(),
    )
    .unwrap();
    let network = RailNetwork::from_overpass_json(RAIL_NETWORK.as_bytes()).unwrap();
    builder.add_iff(&timetable, Some(&network)).unwrap();
    let output = scratch.0.join("feed.zip");
    builder.finish(&output, "test").unwrap();
    let mut zip = Vec::new();
    File::open(&output).unwrap().read_to_end(&mut zip).unwrap();
    let tables = read_tables(&zip);
    let shapes: Vec<_> = tables["trips.txt"]
        .iter()
        .map(|row| row["shape_id"].as_str())
        .collect();
    assert_eq!(shapes, ["", "rail:1", "rail:2", "rail:3", "rail:4"]);
}

#[test]
fn trains_keep_only_the_days_of_the_window() {
    // The rail timetable starts on 1 January; those days were once kept
    // while NeTEx days before the window were not.
    let feed = build_fixture_feed_from("rail-window", date(2027, 1, 3));
    assert_eq!(trip_days(&feed, "IFF:1").len(), 8);
    assert_eq!(trip_days(&feed, "IFF:1")[0], "20270103");
    assert_eq!(
        trip_days(&feed, "IFF:2"),
        ["20270104", "20270106", "20270108", "20270110"]
    );
    assert!(
        feed.table("calendar_dates.txt")
            .iter()
            .all(|row| row["date"].as_str() >= "20270103")
    );

    let after = build_fixture_feed_from("rail-after", date(2027, 1, 11));
    assert!(after.table("trips.txt").is_empty());
    assert!(after.table("calendar_dates.txt").is_empty());
}

#[test]
fn netex_journeys_keep_their_identity_and_days() {
    let feed = build_fixture_feed("netex");
    let trip = feed.rows("trips.txt", "trip_id", "NL:GVB:ServiceJourney:19-2")[0];
    assert_eq!(trip["realtime_trip_id"], "GVB:19:31485");
    assert_eq!(trip["route_id"], "NL:GVB:Line:19");
    let days: Vec<_> = feed
        .rows("calendar_dates.txt", "service_id", &trip["service_id"])
        .iter()
        .map(|row| row["date"].clone())
        .collect();
    // The weeks condition from 8 December: 7 December is before the window.
    assert_eq!(
        days,
        [
            "20261208", "20261209", "20261210", "20261211", "20261214", "20261215", "20261216",
            "20261217", "20261218"
        ]
    );
    // Register quays (with their stop place) where the stop point has one,
    // directly or through the operator's stop code; the point otherwise.
    let stops: Vec<_> = feed
        .rows("stop_times.txt", "trip_id", "NL:GVB:ServiceJourney:19-2")
        .iter()
        .map(|row| row["stop_id"].as_str())
        .collect();
    assert_eq!(
        stops,
        [
            "NL:Q:64511030",
            "NL:Q:64511020",
            "NL:GVB:ScheduledStopPoint:08260"
        ]
    );
    let quay = feed.rows("stops.txt", "stop_id", "NL:Q:64511020")[0];
    assert_eq!(quay["parent_station"], "NL:S:64511010");
    assert_eq!(quay["stop_name"], "Busstation Bladel");
    assert_eq!(quay["wheelchair_boarding"], "1");
    assert_eq!(quay["compass_direction"], "39");
    let place = feed.rows("stops.txt", "stop_id", "NL:S:64511010")[0];
    assert_eq!(place["location_type"], "1");
    assert_eq!(feed.summary.stops_outside_register, 1);
    let codes: Vec<_> = feed
        .rows("stop_codes.txt", "data_owner", "GVB")
        .iter()
        .map(|row| (row["stop_id"].as_str(), row["user_stop_code"].as_str()))
        .collect();
    assert_eq!(
        codes,
        [
            ("NL:GVB:ScheduledStopPoint:08260", "08260"),
            ("NL:Q:64511020", "08012"),
            ("NL:Q:64511030", "08013")
        ]
    );
    assert!(
        feed.table("shapes.txt")
            .iter()
            .any(|row| row["shape_id"].starts_with("NL:GVB:"))
    );
}

/// Prints the fixture feed, for comparing the converter's output before and
/// after a change: `cargo test print_fixture_feed -- --ignored --nocapture`.
#[test]
#[ignore = "prints the fixture feed for comparisons"]
fn print_fixture_feed() {
    let feed = build_fixture_feed("print");
    for (name, rows) in &feed.tables {
        println!("== {name}");
        for row in rows {
            println!("{row:?}");
        }
    }
    println!("{:?}", feed.summary);
}

fn header(publication: &str, from: Date, to: Date) -> NetexHeader {
    NetexHeader {
        publication: publication.parse::<Timestamp>().unwrap(),
        validity: DateRange::new(from, to),
    }
}

#[test]
fn newer_publications_take_the_days_they_cover() {
    let selected = select_netex(
        vec![
            (
                PathBuf::from("NeTEx_CXX_AML_20261130_x.xml.gz"),
                header(
                    "2026-11-30T15:00:00Z",
                    date(2026, 11, 30),
                    date(2026, 12, 3),
                ),
            ),
            (
                PathBuf::from("NeTEx_CXX_AML_20261202_y.xml.gz"),
                header(
                    "2026-12-02T16:00:00Z",
                    date(2026, 12, 2),
                    date(2026, 12, 13),
                ),
            ),
            (
                PathBuf::from("NeTEx_CXX_GOOI_20261127_z.xml.gz"),
                header(
                    "2026-11-27T15:00:00Z",
                    date(2026, 11, 27),
                    date(2026, 11, 28),
                ),
            ),
        ],
        DateRange::starting(date(2026, 12, 1)),
    );
    let days = |name: &str| {
        selected
            .iter()
            .find(|file| file.path.to_str() == Some(name))
            .map(|file| file.days.iter().collect::<Vec<_>>())
    };
    assert_eq!(
        days("NeTEx_CXX_AML_20261130_x.xml.gz"),
        Some(vec![date(2026, 12, 1)])
    );
    assert_eq!(
        days("NeTEx_CXX_AML_20261202_y.xml.gz").map(|dates| dates.len()),
        Some(12)
    );
    // Entirely in the past.
    assert_eq!(days("NeTEx_CXX_GOOI_20261127_z.xml.gz"), None);
}

#[test]
fn street_stops_get_their_town() {
    assert_eq!(
        stop_town("Hoofdstation", Some("Groningen"), "onstreetBus").as_deref(),
        Some("Groningen")
    );
    assert_eq!(
        stop_town("Utrecht Centraal", Some("Utrecht"), "railStation"),
        None
    );
    assert_eq!(
        stop_town("Amersfoort Centraal", Some("Amersfoort"), "busStation"),
        None
    );
    assert_eq!(stop_town("Oudenoord", None, "onstreetBus"), None);
}

#[test]
fn replacement_services_are_not_trains() {
    assert_eq!(iff_route_type("Intercity"), 2);
    assert_eq!(iff_route_type("Stopbus ipv trein"), 714);
    assert_eq!(iff_route_type("Toegankelijke bus"), 714);
    assert_eq!(iff_route_type("Metro ipv trein"), 1);
    assert_eq!(iff_route_type("Tram ipv trein"), 0);
    assert_eq!(iff_route_type("Nightjet"), 2);
}
