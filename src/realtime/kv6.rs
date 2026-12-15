//! KV6posinfo parser.

use super::{Kv6Event, Kv6Kind, ParseError, bison::parse_journey, xml::Element};
use crate::{dutch_time::parse_timestamp, geo::Rd};

fn kind_of(name: &str) -> Option<Kv6Kind> {
    Some(match name {
        "INIT" => Kv6Kind::Init,
        "ARRIVAL" => Kv6Kind::Arrival,
        "ONSTOP" => Kv6Kind::OnStop,
        "DEPARTURE" => Kv6Kind::Departure,
        "ONROUTE" => Kv6Kind::OnRoute,
        "OFFROUTE" => Kv6Kind::OffRoute,
        "DELAY" => Kv6Kind::Delay,
        "END" => Kv6Kind::End,
        _ => return None,
    })
}

fn optional<T: std::str::FromStr>(node: &Element, name: &str) -> Option<T> {
    node.field(name)?.parse().ok()
}

fn parse_event(kind: Kv6Kind, node: &Element) -> Option<Kv6Event> {
    let (journey, reinforcement) = parse_journey(node)?;
    let timestamp = parse_timestamp(node.field("timestamp")?)?;
    let position = match (optional::<f64>(node, "rd-x"), optional::<f64>(node, "rd-y")) {
        (Some(x), Some(y)) if x > 0.0 && y > 0.0 => Some(Rd::new(x, y).to_wgs84()),
        _ => None,
    };
    Some(Kv6Event {
        kind,
        journey,
        reinforcement,
        timestamp,
        user_stop_code: node.field("userstopcode").map(str::to_owned),
        passage_sequence: optional(node, "passagesequencenumber"),
        vehicle_number: optional(node, "vehiclenumber"),
        punctuality: optional(node, "punctuality"),
        position,
        distance_since_last_stop: optional(node, "distancesincelastuserstop"),
    })
}

/// Parses one decompressed KV6posinfo document (`VV_TM_PUSH`).
///
/// Malformed records are skipped; only an unparseable document is an error.
pub fn parse(xml: &[u8]) -> Result<Vec<Kv6Event>, ParseError> {
    let root = Element::parse(xml)?;
    let mut events = Vec::new();
    for posinfo in root.children_named("KV6posinfo") {
        for record in &posinfo.children {
            let Some(kind) = kind_of(&record.name) else {
                tracing::debug!(element = %record.name, "skipping unknown KV6 element");
                continue;
            };
            match parse_event(kind, record) {
                Some(event) => events.push(event),
                None => {
                    let owner = record.field("dataownercode").unwrap_or("unknown");
                    crate::metrics::KV6_REPORTS
                        .get(owner)
                        .get("malformed")
                        .increment();
                    tracing::debug!(element = %record.name, "skipping malformed KV6 record");
                }
            }
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geo::LatLon;

    const GVB: &[u8] = include_bytes!("../../tests/fixtures/ndov/kv6-gvb-default-namespace.xml");
    const ARR: &[u8] = include_bytes!("../../tests/fixtures/ndov/kv6-arr-naive-timestamps.xml");
    const IVU: &[u8] = include_bytes!("../../tests/fixtures/ndov/kv6-ivu-prefixed.xml");
    const QBUZZ: &[u8] = include_bytes!("../../tests/fixtures/ndov/kv6-qbuzz-delay-offroute.xml");

    fn count(events: &[Kv6Event], kind: Kv6Kind) -> usize {
        events.iter().filter(|event| event.kind == kind).count()
    }

    fn plausible(position: LatLon) -> bool {
        (50.5..53.7).contains(&position.lat) && (3.0..7.5).contains(&position.lon)
    }

    #[test]
    fn default_namespace_counts() {
        let events = parse(GVB).unwrap();
        assert_eq!(events.len(), 19);
        assert_eq!(count(&events, Kv6Kind::Arrival), 4);
        assert_eq!(count(&events, Kv6Kind::Departure), 2);
        assert_eq!(count(&events, Kv6Kind::Init), 1);
        assert_eq!(count(&events, Kv6Kind::End), 1);
        assert_eq!(count(&events, Kv6Kind::OnRoute), 11);
        for event in events.iter().filter_map(|event| event.position) {
            assert!(plausible(event), "{event:?}");
        }
    }

    #[test]
    fn prefixed_namespace_exact_fields() {
        let events = parse(IVU).unwrap();
        assert_eq!(events.len(), 3);
        let first = &events[0];
        assert_eq!(first.kind, Kv6Kind::OnRoute);
        assert_eq!(first.journey.data_owner, "CXX");
        assert_eq!(first.journey.line_planning_number, "U021");
        assert_eq!(first.journey.operating_day.to_string(), "2026-12-04");
        assert_eq!(first.journey.journey_number, 51);
        assert_eq!(first.journey.realtime_id().to_string(), "CXX:U021:51");
        assert_eq!(first.reinforcement, 0);
        assert_eq!(first.user_stop_code.as_deref(), Some("50105990"));
        assert_eq!(first.vehicle_number, Some(6022));
        assert_eq!(first.punctuality, Some(-14));
        assert_eq!(first.distance_since_last_stop, Some(1385));
        assert_eq!(first.timestamp.to_string(), "2026-12-04T10:27:28Z");
        assert!(plausible(first.position.unwrap()));
    }

    #[test]
    fn naive_timestamps_are_amsterdam_time() {
        let events = parse(ARR).unwrap();
        assert_eq!(events.len(), 18);
        assert_eq!(count(&events, Kv6Kind::OnRoute), 9);
        assert_eq!(count(&events, Kv6Kind::Arrival), 4);
        assert_eq!(count(&events, Kv6Kind::Departure), 5);
        // 11:27:23 in Amsterdam (CET, UTC+1) is 10:27:23 UTC.
        assert_eq!(events[0].timestamp.to_string(), "2026-12-04T10:27:23Z");
        assert_eq!(events[0].punctuality, Some(94));
        assert_eq!(events[1].punctuality, Some(-158));
        assert_eq!(events[1].distance_since_last_stop, None);
    }

    #[test]
    fn summer_naive_timestamp_uses_dst() {
        let timestamp = parse_timestamp("2026-07-01T12:00:00").unwrap();
        assert_eq!(timestamp.to_string(), "2026-07-01T10:00:00Z");
        assert!(parse_timestamp("garbage").is_none());
    }

    #[test]
    fn delay_and_onstop() {
        let events = parse(QBUZZ).unwrap();
        assert_eq!(events.len(), 31);
        assert_eq!(count(&events, Kv6Kind::Delay), 1);
        assert_eq!(count(&events, Kv6Kind::OnStop), 5);
        assert_eq!(count(&events, Kv6Kind::Init), 1);
    }

    #[test]
    fn unknown_coordinates_and_bad_records() {
        let xml = br#"<?xml version="1.0"?>
<VV_TM_PUSH xmlns="x"><KV6posinfo>
<ONROUTE><dataownercode>A</dataownercode><lineplanningnumber>1</lineplanningnumber><operatingday>2026-12-04</operatingday><journeynumber>7</journeynumber><reinforcementnumber>0</reinforcementnumber><timestamp>2026-12-04T11:00:00+01:00</timestamp><rd-x>-1</rd-x><rd-y>-1</rd-y></ONROUTE>
<ONROUTE><dataownercode>A</dataownercode><operatingday>nope</operatingday></ONROUTE>
<FOO><dataownercode>A</dataownercode></FOO>
<END><dataownercode>A</dataownercode><lineplanningnumber>1</lineplanningnumber><operatingday>2026-12-04</operatingday><journeynumber>7</journeynumber><timestamp>2026-12-04T11:00:00Z</timestamp></END>
</KV6posinfo></VV_TM_PUSH>"#;
        let events = parse(xml).unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].position, None);
        assert_eq!(events[1].kind, Kv6Kind::End);
    }

    #[test]
    fn broken_document_is_an_error() {
        assert!(parse(b"<a><b></a>").is_err());
        assert!(parse(b"").is_err());
    }
}
