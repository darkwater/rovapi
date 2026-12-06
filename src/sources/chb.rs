//! The national stop register (CHB, Centraal Haltebestand).
//!
//! Two files are read:
//!
//! - `ExportCHB_*.xml`: stop places and their quays (platforms / stop posts)
//!   with name, position, bearing, transport modes and accessibility. Most
//!   fields are versioned (`validfrom` / `validthru` on every record); the
//!   record that is valid at the reference moment (the one with the latest
//!   `validfrom` that is not in the future and not expired) is used.
//! - `PassengerStopAssignmentExportCHB_*.xml`: which operator stop codes (the
//!   `userstopcode` used by KV6/KV1 and the timetables) belong to which quay
//!   or stop place.
//!
//! Both files are large (hundreds of megabytes), so they are streamed: one
//! `stopplace` (or `quay`) element at a time is turned into a small tree that
//! only contains the elements this module cares about, then converted.

use std::{fmt, io::BufRead};

use jiff::{Timestamp, civil};
use quick_xml::{Reader, events::Event};

use crate::geo::{LatLon, Rd};

/// An error that makes a whole file unusable (not a single bad record).
#[derive(Debug)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CHB parse error: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

impl From<quick_xml::Error> for ParseError {
    fn from(e: quick_xml::Error) -> Self {
        Self(e.to_string())
    }
}

/// The stop register: stop places that are currently valid and in use.
#[derive(Debug, Clone, Default)]
pub struct ChbExport {
    pub stop_places: Vec<StopPlace>,
}

#[derive(Debug, Clone)]
pub struct StopPlace {
    /// `NL:S:...`
    pub code: String,
    /// Public name.
    pub name: String,
    pub town: Option<String>,
    /// `stopplacetype`, e.g. `onstreetBus`, `railStation`, `busStation`.
    pub kind: String,
    pub quays: Vec<Quay>,
}

#[derive(Debug, Clone)]
pub struct Quay {
    /// `NL:Q:...`
    pub code: String,
    pub name: Option<String>,
    /// WGS84 `(latitude, longitude)`, converted from the RD coordinates.
    pub position: Option<LatLon>,
    /// Compass direction in degrees.
    pub bearing: Option<f64>,
    /// Transport modes (`bus`, `tram`, `metro`, `rail`, `ferry`).
    pub modes: Vec<String>,
    /// `None` when unknown.
    pub wheelchair_accessible: Option<bool>,
    pub level: Option<String>,
}

/// One operator stop code of a quay or stop place.
///
/// Rail stations are assigned to a stop place, so `quay_code` is then a
/// `NL:S:...` code instead of `NL:Q:...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StopAssignment {
    pub data_owner: String,
    pub user_stop_code: String,
    pub quay_code: String,
}

/// Parses the stop register as valid right now.
pub fn parse_export(reader: impl BufRead) -> Result<ChbExport, ParseError> {
    parse_export_at(reader, Timestamp::now())
}

/// Parses the stop register as valid at `now`.
///
/// Stop places and quays whose status is `expired`, `outofuse` or `plan`, or
/// that are not (yet) valid at `now`, are left out.
pub fn parse_export_at(reader: impl BufRead, now: Timestamp) -> Result<ChbExport, ParseError> {
    let mut stop_places = Vec::new();
    walk_items(reader, "stopplaces", "stopplace", |node| {
        match stop_place(&node, now) {
            Some(stop_place) => stop_places.push(stop_place),
            None => tracing::debug!("skipping stop place that is invalid, malformed or removed"),
        }
    })?;
    Ok(ChbExport { stop_places })
}

/// Parses the operator stop code assignments valid right now.
pub fn parse_assignments(reader: impl BufRead) -> Result<Vec<StopAssignment>, ParseError> {
    parse_assignments_at(reader, Timestamp::now())
}

/// Parses the operator stop code assignments valid at `now`.
pub fn parse_assignments_at(
    reader: impl BufRead,
    now: Timestamp,
) -> Result<Vec<StopAssignment>, ParseError> {
    let mut out = Vec::new();
    // The file has the same shape for quays and stop places.
    walk_items_multi(reader, &mut |section, node| {
        let code_name = match (section, node.name) {
            ("quays", "quay") => "quaycode",
            ("stopplaces", "stopplace") => "stopplacecode",
            _ => return,
        };
        let Some(code) = node.text_of(code_name) else {
            tracing::debug!("skipping assignment record without {code_name}");
            return;
        };
        for data in node
            .children_named("userstopcodes")
            .flat_map(|c| c.children_named("userstopcodedata"))
        {
            if !is_valid(data, now) {
                continue;
            }
            let (Some(owner), Some(user)) =
                (data.text_of("dataownercode"), data.text_of("userstopcode"))
            else {
                tracing::debug!("skipping incomplete assignment for {code}");
                continue;
            };
            out.push(StopAssignment {
                data_owner: owner.to_owned(),
                user_stop_code: user.to_owned(),
                quay_code: code.to_owned(),
            });
        }
    })?;
    Ok(out)
}

// ---------------------------------------------------------------------------
// Conversion

fn stop_place(node: &Node, now: Timestamp) -> Option<StopPlace> {
    if !is_valid(node, now) {
        return None;
    }
    let code = node.text_of("stopplacecode")?.to_owned();
    let kind = node.text_of("stopplacetype")?.to_owned();
    if let Some(status) = current(node.children_named("stopplacestatusdata"), now)
        .and_then(|s| s.text_of("stopplacestatus"))
        && !usable_status(status)
    {
        return None;
    }
    let name_record = current(node.children_named("stopplacename"), now)?;
    let name = name_record.text_of("publicname")?.to_owned();
    let town = name_record.text_of("town").map(str::to_owned);
    let quays = node
        .children_named("quays")
        .flat_map(|q| q.children_named("quay"))
        .filter_map(|q| quay(q, now))
        .collect();
    Some(StopPlace {
        code,
        name,
        town,
        kind,
        quays,
    })
}

fn quay(node: &Node, now: Timestamp) -> Option<Quay> {
    if !is_valid(node, now) {
        return None;
    }
    let code = node.text_of("quaycode")?.to_owned();
    if let Some(status) =
        current(node.children_named("quaystatusdata"), now).and_then(|s| s.text_of("quaystatus"))
        && !usable_status(status)
    {
        return None;
    }

    let location = current(node.children_named("quaylocationdata"), now);
    let position = location.and_then(|l| {
        let x: f64 = l.text_of("rd-x")?.parse().ok()?;
        let y: f64 = l.text_of("rd-y")?.parse().ok()?;
        // Inside the RD grid; also rejects the 0,0 placeholder.
        ((0.0..=300_000.0).contains(&x) && (289_000.0..=629_000.0).contains(&y))
            .then(|| Rd::new(x, y).to_wgs84())
    });
    let level = location.and_then(|l| l.text_of("level")).map(str::to_owned);

    let bearing = current(node.children_named("quaybearing"), now)
        .and_then(|b| b.text_of("compassdirection")?.parse().ok());
    let name = current(node.children_named("quaynamedata"), now)
        .and_then(|n| n.text_of("quayname"))
        .map(str::to_owned);

    // Every valid record is one mode (a quay can serve several at once).
    let mut modes: Vec<String> = Vec::new();
    for data in node
        .children_named("quaytransportmodes")
        .flat_map(|m| m.children_named("transportmodedata"))
        .filter(|d| is_valid(d, now))
    {
        if let Some(mode) = data.text_of("transportmode")
            && !modes.iter().any(|m| m == mode)
        {
            modes.push(mode.to_owned());
        }
    }

    let wheelchair_accessible = current(node.children_named("quaydisabledaccessible"), now)
        .and_then(|d| match d.text_of("wheelchairAccess") {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => match d.text_of("disabledaccessible") {
                Some("Y") => Some(true),
                Some("N") => Some(false),
                _ => None,
            },
        });

    Some(Quay {
        code,
        name,
        position,
        bearing,
        modes,
        wheelchair_accessible,
        level,
    })
}

/// Statuses that mean the stop is not (or not yet) in use.
fn usable_status(status: &str) -> bool {
    !matches!(status, "expired" | "outofuse" | "plan")
}

// ---------------------------------------------------------------------------
// Versioned records

/// Whether a record is valid at `now`: `validfrom` not in the future and
/// `validthru` (if any) not passed. Missing or unparseable bounds are open.
fn is_valid(node: &Node, now: Timestamp) -> bool {
    valid_from(node).is_none_or(|from| from <= now)
        && node
            .text_of("validthru")
            .and_then(parse_time)
            .is_none_or(|thru| now < thru)
}

fn valid_from(node: &Node) -> Option<Timestamp> {
    node.text_of("validfrom").and_then(parse_time)
}

/// The record valid at `now` with the latest `validfrom`; the last one wins a
/// tie.
fn current<'a>(records: impl Iterator<Item = &'a Node>, now: Timestamp) -> Option<&'a Node> {
    records
        .filter(|r| is_valid(r, now))
        .max_by_key(|r| valid_from(r).unwrap_or(Timestamp::MIN))
}

/// Parses `2015-08-27T00:00:00Z` or the assignment file's local
/// `2014-12-14 00:00:00` (Dutch time).
fn parse_time(text: &str) -> Option<Timestamp> {
    let text = text.trim();
    if let Ok(ts) = text.parse::<Timestamp>() {
        return Some(ts);
    }
    let civil: civil::DateTime = text.replace(' ', "T").parse().ok()?;
    civil
        .in_tz("Europe/Amsterdam")
        .ok()
        .map(|zoned| zoned.timestamp())
}

// ---------------------------------------------------------------------------
// Streaming

/// An element with only the children this module needs.
struct Node {
    name: &'static str,
    text: String,
    children: Vec<Node>,
}

impl Node {
    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// Trimmed, non-empty text of the first child called `name`.
    fn text_of(&self, name: &str) -> Option<&str> {
        let text = self.children.iter().find(|c| c.name == name)?.text.trim();
        (!text.is_empty()).then_some(text)
    }
}

/// The element names that are kept (everything else is skipped unparsed).
fn keep(local: &[u8]) -> Option<&'static str> {
    Some(match local {
        b"stopplace" => "stopplace",
        b"stopplacecode" => "stopplacecode",
        b"stopplacetype" => "stopplacetype",
        b"stopplacename" => "stopplacename",
        b"publicname" => "publicname",
        b"town" => "town",
        b"stopplacestatusdata" => "stopplacestatusdata",
        b"stopplacestatus" => "stopplacestatus",
        b"quays" => "quays",
        b"quay" => "quay",
        b"quaycode" => "quaycode",
        b"quaystatusdata" => "quaystatusdata",
        b"quaystatus" => "quaystatus",
        b"quaylocationdata" => "quaylocationdata",
        b"rd-x" => "rd-x",
        b"rd-y" => "rd-y",
        b"level" => "level",
        b"quaybearing" => "quaybearing",
        b"compassdirection" => "compassdirection",
        b"quaynamedata" => "quaynamedata",
        b"quayname" => "quayname",
        b"quaytransportmodes" => "quaytransportmodes",
        b"transportmodedata" => "transportmodedata",
        b"transportmode" => "transportmode",
        b"quaydisabledaccessible" => "quaydisabledaccessible",
        b"wheelchairAccess" => "wheelchairAccess",
        b"disabledaccessible" => "disabledaccessible",
        b"userstopcodes" => "userstopcodes",
        b"userstopcodedata" => "userstopcodedata",
        b"dataownercode" => "dataownercode",
        b"userstopcode" => "userstopcode",
        b"validfrom" => "validfrom",
        b"validthru" => "validthru",
        _ => return None,
    })
}

/// Reads the children and text of an element whose start tag was just read.
fn read_node(
    reader: &mut Reader<impl BufRead>,
    name: &'static str,
    empty: bool,
) -> Result<Node, ParseError> {
    let mut node = Node {
        name,
        text: String::new(),
        children: Vec::new(),
    };
    if empty {
        return Ok(node);
    }
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf)? {
            Event::Start(e) => match keep(e.local_name().as_ref()) {
                Some(child) => node.children.push(read_node(reader, child, false)?),
                None => {
                    let end = e.to_end().into_owned();
                    reader.read_to_end_into(end.name(), &mut Vec::new())?;
                }
            },
            Event::Empty(e) => {
                if let Some(child) = keep(e.local_name().as_ref()) {
                    node.children.push(read_node(reader, child, true)?);
                }
            }
            Event::Text(t) => {
                let text = t.decode().map_err(|e| ParseError(e.to_string()))?;
                node.text.push_str(&text);
            }
            Event::GeneralRef(r) => {
                if let Ok(Some(c)) = r.resolve_char_ref() {
                    node.text.push(c);
                } else {
                    match r.as_ref() {
                        b"amp" => node.text.push('&'),
                        b"lt" => node.text.push('<'),
                        b"gt" => node.text.push('>'),
                        b"quot" => node.text.push('"'),
                        b"apos" => node.text.push('\''),
                        _ => {}
                    }
                }
            }
            Event::CData(t) => {
                let text = t.decode().map_err(|e| ParseError(e.to_string()))?;
                node.text.push_str(&text);
            }
            Event::End(_) => return Ok(node),
            Event::Eof => return Err(ParseError("unexpected end of file".into())),
            _ => {}
        }
    }
}

/// Calls `f` for every `item` element directly inside a `section` element
/// (`root/section/item`).
fn walk_items(
    reader: impl BufRead,
    section: &str,
    item: &str,
    mut f: impl FnMut(Node),
) -> Result<(), ParseError> {
    walk_items_multi(reader, &mut |s, node| {
        if s == section && node.name == item {
            f(node);
        }
    })
}

/// Calls `f(section, item)` for every kept element directly inside a
/// section element (`root/section/item`), where `section` is the local name
/// of the parent.
fn walk_items_multi(reader: impl BufRead, f: &mut dyn FnMut(&str, Node)) -> Result<(), ParseError> {
    let mut reader = Reader::from_reader(reader);
    let mut buf = Vec::new();
    let mut depth = 0usize;
    let mut section = String::new();
    loop {
        buf.clear();
        match reader.read_event_into(&mut buf)? {
            Event::Start(e) => {
                let local = e.local_name();
                match (depth, keep(local.as_ref())) {
                    (1, _) => {
                        section = String::from_utf8_lossy(local.as_ref()).into_owned();
                        depth += 1;
                    }
                    (2, Some(item)) => f(&section, read_node(&mut reader, item, false)?),
                    (2, None) => {
                        let end = e.to_end().into_owned();
                        reader.read_to_end_into(end.name(), &mut Vec::new())?;
                    }
                    _ => depth += 1,
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
                if depth == 1 {
                    section.clear();
                }
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;

    use super::*;

    const EXPORT: &str = include_str!("../../tests/fixtures/sources/chb/export.xml");
    const VERSIONED: &str = include_str!("../../tests/fixtures/sources/chb/versioned.xml");
    const ASSIGNMENTS: &str = include_str!("../../tests/fixtures/sources/chb/assignments.xml");

    fn now() -> Timestamp {
        "2026-12-04T12:00:00Z".parse().unwrap()
    }

    fn export(xml: &str) -> ChbExport {
        parse_export_at(xml.as_bytes(), now()).unwrap()
    }

    fn find<'a>(export: &'a ChbExport, code: &str) -> &'a StopPlace {
        export
            .stop_places
            .iter()
            .find(|s| s.code == code)
            .unwrap_or_else(|| panic!("{code} missing"))
    }

    #[test]
    fn real_stop_places() {
        let e = export(EXPORT);
        let codes: Vec<_> = e.stop_places.iter().map(|s| s.code.as_str()).collect();
        assert_eq!(codes, ["NL:S:lwrsgv", "NL:S:13150003", "NL:S:64511010"]);

        let ferry = find(&e, "NL:S:lwrsgv");
        assert_eq!(ferry.name, "Veer");
        assert_eq!(ferry.town.as_deref(), Some("Lauwersoog"));
        assert_eq!(ferry.kind, "ferryPort");
        let quay = &ferry.quays[0];
        assert_eq!(quay.code, "NL:Q:10380001");
        assert_eq!(quay.name.as_deref(), Some("Veer"));
        assert_eq!(quay.bearing, Some(90.0));
        assert_eq!(quay.modes, ["ferry"]);
        assert_eq!(quay.level.as_deref(), Some("0"));
        assert_eq!(quay.wheelchair_accessible, None);
        let LatLon { lat, lon } = quay.position.unwrap();
        assert!((lat - 53.40).abs() < 0.05 && (lon - 6.20).abs() < 0.05);
    }

    #[test]
    fn multi_quay_and_rail() {
        let e = export(EXPORT);
        let bus = find(&e, "NL:S:64511010");
        assert_eq!(bus.kind, "busStation");
        assert_eq!(bus.quays.len(), 3);
        assert!(bus.quays.iter().all(|q| q.position.is_some()));
        let rail = find(&e, "NL:S:13150003");
        assert_eq!(rail.kind, "railStation");
        assert_eq!(rail.quays.len(), 1);
    }

    #[test]
    fn removed_stop_places_are_excluded() {
        // This real stop place and both its quays are `expired`.
        let e = export(EXPORT);
        assert!(e.stop_places.iter().all(|s| s.code != "NL:S:10005050"));
    }

    #[test]
    fn versions_pick_current_record() {
        let e = export(VERSIONED);
        let codes: Vec<_> = e.stop_places.iter().map(|s| s.code.as_str()).collect();
        // `v2` is expired and the third record has no code.
        assert_eq!(codes, ["NL:S:v1"]);
        let place = &e.stop_places[0];
        assert_eq!(place.name, "Current name");
        assert_eq!(place.town.as_deref(), Some("Nieuwstad"));
        // Future quay, planned quay and removed quay are dropped.
        assert_eq!(place.quays.len(), 1);
        let quay = &place.quays[0];
        assert_eq!(quay.code, "NL:Q:v1a");
        assert_eq!(quay.name.as_deref(), Some("Perron A"));
        // Newer location (Amsterdam), level 1.
        let LatLon { lat, lon } = quay.position.unwrap();
        assert!((lat - 52.37).abs() < 0.05 && (lon - 4.9).abs() < 0.1);
        assert_eq!(quay.level.as_deref(), Some("1"));
        // The 180 degree record expired in 2023.
        assert_eq!(quay.bearing, Some(90.0));
        // The metro record is in the future.
        assert_eq!(quay.modes, ["bus", "tram"]);
        assert_eq!(quay.wheelchair_accessible, Some(true));
    }

    #[test]
    fn versions_depend_on_now() {
        let early: Timestamp = "2016-06-01T00:00:00Z".parse().unwrap();
        let e = parse_export_at(VERSIONED.as_bytes(), early).unwrap();
        let place = &e.stop_places[0];
        assert_eq!(place.name, "Old name");
        // The removal in 2019 is still to come, so the removed quay exists.
        assert_eq!(place.quays.len(), 2);
        let a = place.quays.iter().find(|q| q.code == "NL:Q:v1a").unwrap();
        assert_eq!(a.bearing, Some(90.0));
        assert_eq!(a.wheelchair_accessible, Some(false));
        let LatLon { lat, .. } = a.position.unwrap();
        assert!((lat - 51.8).abs() < 0.3, "old location, {lat}");
    }

    #[test]
    fn assignments() {
        let a = parse_assignments_at(ASSIGNMENTS.as_bytes(), now()).unwrap();
        let tuple = |o: &str, u: &str, q: &str| StopAssignment {
            data_owner: o.into(),
            user_stop_code: u.into(),
            quay_code: q.into(),
        };
        assert_eq!(
            a,
            [
                tuple("WPD", "10380001", "NL:Q:10380001"),
                tuple("NS", "zlsh_1", "NL:Q:zlsh_1"),
                tuple("KEOLIS", "10101", "NL:Q:zlsh_1"),
                // Stop place assignments carry the stop place code.
                tuple("NS", "zlsh", "NL:S:zlsh"),
            ]
        );
        // The GVB assignment starts in 2027.
        let later: Timestamp = "2027-02-01T00:00:00Z".parse().unwrap();
        let a = parse_assignments_at(ASSIGNMENTS.as_bytes(), later).unwrap();
        assert!(a.contains(&tuple("GVB", "9999", "NL:Q:99999999")), "{a:?}");
    }

    #[test]
    fn truncated_file_is_an_error() {
        let cut = &EXPORT[..EXPORT.len() / 2];
        assert!(parse_export_at(cut.as_bytes(), now()).is_err());
    }

    /// Full real files, release mode recommended:
    /// `CHB_DIR=<dir> cargo test --release sources::chb::tests::full -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn full_files() {
        use std::{collections::BTreeMap, fs::File, time::Instant};

        let dir = std::env::var("CHB_DIR").expect("set CHB_DIR");
        let start = Instant::now();
        let file = File::open(format!("{dir}/chb.xml")).unwrap();
        let e = parse_export(BufReader::with_capacity(1 << 20, file)).unwrap();
        println!("export parsed in {:?}", start.elapsed());
        let mut by_kind: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
        let (mut quays, mut pos, mut bearing, mut wheel) = (0, 0, 0, 0);
        for s in &e.stop_places {
            let k = by_kind.entry(&s.kind).or_default();
            k.0 += 1;
            k.1 += s.quays.len();
            for q in &s.quays {
                quays += 1;
                pos += q.position.is_some() as usize;
                bearing += q.bearing.is_some() as usize;
                wheel += q.wheelchair_accessible.is_some() as usize;
            }
        }
        println!(
            "{} stop places, {quays} quays, {pos} with position, {bearing} with bearing, \
             {wheel} with wheelchair info",
            e.stop_places.len()
        );
        println!("by kind (places, quays): {by_kind:?}");

        let start = Instant::now();
        let file = File::open(format!("{dir}/assign.xml")).unwrap();
        let a = parse_assignments(BufReader::new(file)).unwrap();
        println!("assignments parsed in {:?}", start.elapsed());
        let mut by_owner: BTreeMap<&str, usize> = BTreeMap::new();
        for x in &a {
            *by_owner.entry(&x.data_owner).or_default() += 1;
        }
        println!("{} assignments: {by_owner:?}", a.len());
    }
}
