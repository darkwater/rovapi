use std::io::BufReader;

use jiff::civil::date;

use super::*;

const MINI: &str = include_str!("../../../tests/fixtures/sources/netex/mini.xml");

fn mini() -> NetexTimetable {
    parse(MINI.as_bytes()).unwrap()
}

fn journey(table: &NetexTimetable, number: u32) -> &Journey {
    table
        .journeys
        .iter()
        .find(|j| j.journey_number == number)
        .unwrap_or_else(|| panic!("journey {number}"))
}

fn dates(table: &NetexTimetable, number: u32) -> Vec<jiff::civil::Date> {
    table.days(journey(table, number)).iter().collect()
}

fn times(journey: &Journey) -> Vec<(Option<u32>, Option<u32>)> {
    journey
        .calls
        .iter()
        .map(|c| (c.arrival, c.departure))
        .collect()
}

#[test]
fn header_reads_publication_and_validity() {
    let header = read_header(MINI.as_bytes()).unwrap();
    // 18:18 Amsterdam time in December is 17:18 UTC.
    assert_eq!(header.publication, "2026-12-02T17:18:00Z".parse().unwrap());
    assert_eq!(header.validity.first, date(2026, 12, 7));
    assert_eq!(header.validity.last, date(2027, 3, 7));
    assert_eq!(mini().header, header);
}

#[test]
fn header_with_zone_and_namespace_prefix() {
    let xml = r#"<n:PublicationDelivery xmlns:n="http://www.netex.org.uk/netex">
        <n:PublicationTimestamp>2026-12-02T14:03:55.1277323Z</n:PublicationTimestamp>
        <n:dataObjects><n:CompositeFrame>
            <n:ValidBetween><n:FromDate>2026-12-13T04:00:00.000</n:FromDate>
            <n:ToDate>2027-03-21T04:00:00.000</n:ToDate></n:ValidBetween>
        </n:CompositeFrame></n:dataObjects></n:PublicationDelivery>"#;
    let header = read_header(xml.as_bytes()).unwrap();
    assert_eq!(
        header.publication,
        "2026-12-02T14:03:55.1277323Z".parse().unwrap()
    );
    assert_eq!(header.validity.first, date(2026, 12, 13));
    assert_eq!(header.validity.last, date(2027, 3, 21));
}

#[test]
fn header_stops_reading_early() {
    // Malformed after the header: only a full parse notices.
    let xml = format!("{}<broken", &MINI[..MINI.find("<frames>").unwrap()]);
    assert!(read_header(xml.as_bytes()).is_ok());
    assert!(parse(xml.as_bytes()).is_err());
    assert!(read_header("<PublicationDelivery/>".as_bytes()).is_err());
}

#[test]
fn operators_lines_and_stops() {
    let table = mini();
    assert_eq!(
        table.operators,
        vec![Operator {
            data_owner_code: "GVB".into(),
            name: "GVB & Co".into(),
            url: Some("http://www.gvb.nl/klantenservice".into()),
            phone: Some("0900-80 11".into()),
        }]
    );
    assert_eq!(
        table.lines,
        vec![Line {
            id: "NL:GVB:Line:19".into(),
            data_owner_code: "GVB".into(),
            line_planning_number: Some("19".into()),
            public_code: Some("19".into()),
            name: "Lijn 19".into(),
            mode: Mode::Tram,
            colour: Some("77216F".into()),
            text_colour: Some("FFFFFF".into()),
            on_demand: false,
            monitored: Some(true),
            brand: Some("NL:GVB:Branding:Tram".into()),
            wheelchair_accessible: Some(true),
        }]
    );
    assert_eq!(table.brands.len(), 1);
    assert_eq!(table.brands[0].name, "GVB Tram");
    assert_eq!(
        table.brands[0].url.as_deref(),
        Some("https://www.gvb.nl/tram")
    );
    assert_eq!(table.stop_points.len(), 3);
    let azartplein = &table.stop_points[0];
    assert_eq!(azartplein.id, "NL:GVB:ScheduledStopPoint:08013");
    assert_eq!(azartplein.user_stop_code.as_deref(), Some("08013"));
    assert_eq!(azartplein.name, "Azartplein");
    assert_eq!(azartplein.quay_code.as_deref(), Some("NL:Q:30007007"));
    let LatLon { lat, lon } = azartplein.position.unwrap();
    assert!((lat - 52.3766).abs() < 0.001 && (lon - 4.9373).abs() < 0.001);
    assert_eq!(table.stop_points[1].quay_code, None);
}

#[test]
fn stop_times_accumulate_run_and_wait_times() {
    let table = mini();
    let j = journey(&table, 31484);
    assert_eq!(j.id, "NL:GVB:ServiceJourney:19-1");
    assert_eq!(j.line, "NL:GVB:Line:19");
    assert_eq!(j.direction, Some(1));
    assert_eq!(j.headsign.as_deref(), Some("Bredius"));
    assert_eq!(j.block.as_deref(), Some("NL:GVB:Block:7"));
    assert_eq!(j.wheelchair_accessible, Some(true));
    // The timing point adds its running time but is not a call.
    assert_eq!(
        j.calls
            .iter()
            .map(|c| c.stop_point.as_str())
            .collect::<Vec<_>>(),
        [
            "NL:GVB:ScheduledStopPoint:08013",
            "NL:GVB:ScheduledStopPoint:08012",
            "NL:GVB:ScheduledStopPoint:08260"
        ]
    );
    // 06:00:00, then +95.4 s, a 30 s wait, +20.4 s, +56.5 s: the fractions
    // are accumulated and rounded per stop.
    assert_eq!(
        times(j),
        [
            (None, Some(21_600)),
            (Some(21_695), Some(21_725)),
            (Some(21_802), None)
        ]
    );
    assert!(j.calls.iter().all(|c| c.boarding && c.alighting));
    assert_eq!(
        j.calls.iter().map(|c| c.waits).collect::<Vec<_>>(),
        [Some(true), Some(false), Some(false)]
    );
}

#[test]
fn an_operator_that_marks_no_waits_leaves_them_unknown() {
    let xml = MINI.replace("<IsWaitPoint>true</IsWaitPoint>", "");
    let table = parse(xml.as_bytes()).unwrap();
    assert!(
        journey(&table, 31484)
            .calls
            .iter()
            .all(|c| c.waits.is_none())
    );
}

#[test]
fn times_continue_past_midnight() {
    let table = mini();
    assert_eq!(
        times(journey(&table, 31485)),
        [
            (None, Some(86_340)),
            (Some(86_435), Some(86_465)),
            (Some(86_542), None)
        ]
    );
    // A day offset of 1 starts the journey at 24:10.
    assert_eq!(
        times(journey(&table, 31486)),
        [
            (None, Some(87_000)),
            (Some(87_095), Some(87_125)),
            (Some(87_202), None)
        ]
    );
}

#[test]
fn explicit_passing_times_are_used_as_given() {
    let table = mini();
    let j = journey(&table, 31488);
    assert_eq!(
        times(j),
        [
            (None, Some(36_000)),
            (Some(36_180), Some(36_210)),
            (Some(86_700), None)
        ]
    );
}

#[test]
fn availability_bits_define_the_operating_days() {
    let table = mini();
    // Two weeks of weekdays minus the unavailable Tuesday; the journey's day
    // type (which lists a Saturday) is not consulted.
    let expected: Vec<_> = [7, 9, 10, 11, 14, 15, 16, 17, 18]
        .into_iter()
        .map(|d| date(2026, 12, d))
        .collect();
    assert_eq!(dates(&table, 31484), expected);
    assert_eq!(dates(&table, 31485).len(), 10);
    assert!(dates(&table, 31485).windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn day_types_are_used_without_availability_conditions() {
    // The weekday type and the explicit dates (Mon, Tue and a Saturday).
    assert_eq!(
        dates(&mini(), 31487),
        [date(2026, 12, 7), date(2026, 12, 8)]
    );
}

#[test]
fn unavailable_day_type_dates_are_left_out() {
    // Journey 31487 on weekdays only, with Wednesday 9 December marked
    // unavailable for that day type. This once left the journey without
    // any day, as an unavailable date counted as the type's only date.
    let xml = MINI
        .replace(
            r#"<DayTypeRef ref="NL:GVB:DayType:weekday" version="1"/>
                                <DayTypeRef ref="NL:GVB:DayType:dates" version="1"/>"#,
            r#"<DayTypeRef ref="NL:GVB:DayType:weekday" version="1"/>"#,
        )
        .replace(
            r#"<Date>2026-12-12</Date>
                            <DayTypeRef ref="NL:GVB:DayType:dates" version="1"/>"#,
            r#"<Date>2026-12-09</Date>
                            <DayTypeRef ref="NL:GVB:DayType:weekday" version="1"/>
                            <IsAvailable>false</IsAvailable>"#,
        );
    assert_ne!(xml, MINI);
    let table = parse(xml.as_bytes()).unwrap();
    let days = dates(&table, 31487);
    assert_eq!(
        days[..4],
        [
            date(2026, 12, 7),
            date(2026, 12, 8),
            date(2026, 12, 10),
            date(2026, 12, 11)
        ]
    );
    // Every weekday of the validity period (65 from 7 December to 7 March)
    // but the one.
    assert_eq!(days.len(), 64);
}

#[test]
fn dead_runs_are_not_journeys() {
    let table = mini();
    assert_eq!(table.journeys.len(), 5);
    assert!(table.journeys.iter().all(|j| j.journey_number != 10431));
}

#[test]
fn shapes_follow_the_route_with_distances() {
    let table = mini();
    assert_eq!(table.shapes.len(), 1);
    let shape = &table.shapes[0];
    assert_eq!(shape.id, "NL:GVB:Route:19-1");
    assert_eq!(
        journey(&table, 31484).shape.as_deref(),
        Some(shape.id.as_str())
    );
    // Link lengths use the declared distances: 700, 100 and 500 metres.
    let last = shape.points.last().unwrap();
    assert!((last.distance - 1300.0).abs() < 1e-6, "{last:?}");
    assert!(
        shape
            .points
            .windows(2)
            .all(|w| w[0].distance <= w[1].distance)
    );
    // The joints between links are not repeated: 3 + 2 + 2 points, 2 shared.
    assert_eq!(shape.points.len(), 5);
    let distances: Vec<_> = journey(&table, 31484)
        .calls
        .iter()
        .map(|c| c.distance.unwrap())
        .collect();
    assert_eq!(distances, [0.0, 700.0, 1300.0]);
}

#[test]
fn stops_nobody_can_use_at_the_ends_are_trimmed() {
    // Azartplein cannot be boarded: a trip does not start there.
    let xml = MINI.replacen(
        "<ForBoarding>true</ForBoarding>",
        "<ForBoarding>false</ForBoarding>",
        1,
    );
    let table = parse(xml.as_bytes()).unwrap();
    let j = journey(&table, 31484);
    assert_eq!(j.calls.len(), 2);
    assert_eq!(j.calls[0].stop_point, "NL:GVB:ScheduledStopPoint:08012");
    // Zeeburgerdijk cannot be alighted at: a trip does not end there.
    let xml = MINI.replacen(
        "<Name>Zeeburgerdijk</Name>",
        "<Name>Zeeburgerdijk</Name><ForAlighting>false</ForAlighting>",
        1,
    );
    let table = parse(xml.as_bytes()).unwrap();
    let j = journey(&table, 31484);
    assert_eq!(j.calls.len(), 2);
    assert_eq!(j.calls[1].stop_point, "NL:GVB:ScheduledStopPoint:08012");
}

#[test]
fn journeys_with_missing_data_are_skipped() {
    // No run time for the second link: the journeys using it are dropped,
    // the rest of the file is still read.
    let xml = MINI.replace("NL:GVB:TimingLink:08012-T1\" version=\"1\"/>\n                                    <RunTime>", "NL:GVB:TimingLink:other\" version=\"1\"/>\n                                    <RunTime>");
    let table = parse(xml.as_bytes()).unwrap();
    assert!(table.journeys.iter().all(|j| j.journey_number == 31488));
    assert_eq!(table.lines.len(), 1);
}

#[test]
fn durations() {
    assert_eq!(scan::parse_duration("PT1M35.4S"), Some(95.4));
    assert_eq!(scan::parse_duration("PT56.5S"), Some(56.5));
    assert_eq!(scan::parse_duration("PT1080S"), Some(1080.0));
    assert_eq!(scan::parse_duration("PT2M"), Some(120.0));
    assert_eq!(scan::parse_duration("P1DT1H"), Some(90_000.0));
    assert_eq!(scan::parse_duration("1M"), None);
}

/// Reports statistics over real files:
/// `NETEX_FILES=a.xml.gz:b.xml cargo test --release netex_real_files -- --ignored --nocapture`.
/// `NETEX_DUMP=19:31484` (line planning number and journey number pairs,
/// comma separated) also prints those journeys' calls.
#[test]
#[ignore = "needs real NeTEx files"]
fn netex_real_files() {
    let files = std::env::var("NETEX_FILES").expect("NETEX_FILES");
    let dump = std::env::var("NETEX_DUMP").unwrap_or_default();
    for path in files.split(':') {
        let file = std::fs::File::open(path).unwrap();
        let started = std::time::Instant::now();
        let table = if path.ends_with(".gz") {
            parse(BufReader::new(flate2::read::GzDecoder::new(file)))
        } else {
            parse(BufReader::with_capacity(1 << 20, file))
        }
        .unwrap();
        let elapsed = started.elapsed();
        let header = {
            let file = std::fs::File::open(path).unwrap();
            if path.ends_with(".gz") {
                read_header(BufReader::new(flate2::read::GzDecoder::new(file)))
            } else {
                read_header(BufReader::new(file))
            }
            .unwrap()
        };
        assert_eq!(header, table.header);
        let first = table
            .journeys
            .iter()
            .flat_map(|j| table.days(j).first())
            .min();
        let last = table
            .journeys
            .iter()
            .flat_map(|j| table.days(j).last())
            .max();
        println!(
            "{path}\n  header {:?}\n  operators {} lines {} stops {} (quay {}, user code {}, position {}) \
             shapes {} journeys {} calls {} (distance {})\n  dates {:?}..{:?} parse {:?}",
            table.header,
            table.operators.len(),
            table.lines.len(),
            table.stop_points.len(),
            table
                .stop_points
                .iter()
                .filter(|s| s.quay_code.is_some())
                .count(),
            table
                .stop_points
                .iter()
                .filter(|s| s.user_stop_code.is_some())
                .count(),
            table
                .stop_points
                .iter()
                .filter(|s| s.position.is_some())
                .count(),
            table.shapes.len(),
            table.journeys.len(),
            table.journeys.iter().map(|j| j.calls.len()).sum::<usize>(),
            table
                .journeys
                .iter()
                .flat_map(|j| &j.calls)
                .filter(|c| c.distance.is_some())
                .count(),
            first,
            last,
            elapsed,
        );
        let peak = std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("VmHWM"))
                    .map(str::to_string)
            });
        println!("  peak so far: {peak:?}");
        let planning = |line: &str| {
            table
                .lines
                .iter()
                .find(|l| l.id == line)
                .and_then(|l| l.line_planning_number.clone())
                .unwrap_or_default()
        };
        if let (Ok(day), Ok(out)) = (std::env::var("NETEX_DATE"), std::env::var("NETEX_OUT")) {
            use std::fmt::Write;
            let day: jiff::civil::Date = day.parse().unwrap();
            let codes: std::collections::HashMap<_, _> = table
                .stop_points
                .iter()
                .map(|s| {
                    let LatLon { lat, lon } = s.position.unwrap_or_default();
                    (s.id.as_str(), format!("{lat:.6},{lon:.6}"))
                })
                .collect();
            let mut text = String::new();
            for j in table
                .journeys
                .iter()
                .filter(|j| table.days(j).contains(day))
            {
                writeln!(
                    text,
                    "J\t{}\t{}\t{}",
                    planning(&j.line),
                    j.journey_number,
                    j.id
                )
                .unwrap();
                for c in &j.calls {
                    writeln!(
                        text,
                        "C\t{}\t{}\t{}",
                        codes[c.stop_point.as_str()],
                        c.arrival.map_or(-1, i64::from),
                        c.departure.map_or(-1, i64::from)
                    )
                    .unwrap();
                }
            }
            std::fs::write(out, text).unwrap();
        }
        for want in dump.split(',').filter(|w| !w.is_empty()) {
            for j in &table.journeys {
                if format!("{}:{}", planning(&j.line), j.journey_number) != want
                    && !want.ends_with(&format!("*:{}", j.journey_number))
                {
                    continue;
                }
                let d: Vec<_> = table.days(j).iter().map(|d| d.to_string()).collect();
                println!("JOURNEY {want} {} dates={}", j.id, d.join(","));
                for c in &j.calls {
                    println!(
                        "CALL {} {:?} {:?} {}",
                        c.stop_point,
                        c.arrival,
                        c.departure,
                        c.distance.unwrap_or(-1.0)
                    );
                }
            }
        }
    }
}
