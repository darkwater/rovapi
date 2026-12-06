//! NS InfoPlus parsers: departures (DVS), whole train runs (RIT) and train
//! positions (NStreinposities), from the NDOV loket ZeroMQ stream.
//!
//! All three are namespaced XML whose prefixes vary, so elements are matched
//! by local name. Most values come as a `Gepland` (planned) and an `Actueel`
//! (actual) element distinguished by an `InfoStatus` attribute.
//!
//! Meaning of the `WijzigingType` codes, from the NS publication documents:
//!
//! | code | meaning |
//! |------|---------|
//! | 10 / 11 | departure / arrival delay |
//! | 12 / 13 | departure / arrival time moved in the plan |
//! | 20 / 21 | departure / arrival platform change |
//! | 22 / 23 | platform fixation by traffic management (not a change) |
//! | 24 | extra train (RIT, run level) |
//! | 25 | cancelled train (RIT, run level) |
//! | 30 | stopping pattern change |
//! | 31 / 38 | extra departure / arrival (extra stop) |
//! | 32 / 39 | cancelled departure / arrival (stop skipped) |
//! | 33 | diverted, 34 shortened, 35 / 37 extended, 36 shortened at the origin |
//! | 41 / 42 | destination / origin moved |
//! | 43 / 44 | extra / cancelled pass-through |
//! | 80 / 81 | unexpected rolling stock for an Intercity / Sprinter |
//! | 82 to 85 | unit closed / added / dropped / left (DVS, on the unit) |

use jiff::{SignedDuration, Timestamp, civil::Date};
use quick_xml::{Reader, events::Event};

use super::{ParseError, kv6::parse_timestamp};
use crate::geo::LatLon;

/// A departure is cancelled by `WijzigingType` 32 (vervallen vertrek).
const CANCELLED_DEPARTURE: u32 = 32;
/// A whole run is cancelled by `WijzigingType` 25 (vervallen trein).
const CANCELLED_RUN: u32 = 25;

/// One train's departure from one station (DVS).
#[derive(Clone, Debug, PartialEq)]
pub struct TrainDeparture {
    /// `TreinNummer`. Differs from `run_id` after "ritbeeldmatching", when
    /// NS replaces a train by one with a number such as 305600.
    pub train_number: u32,
    /// `RitId`, which NS advises to use for identifying the run.
    pub run_id: u32,
    pub date: Date,
    /// Station code, lowercase like IFF (`dvd`).
    pub station: String,
    pub planned_departure: Option<Timestamp>,
    pub actual_departure: Option<Timestamp>,
    /// `ExacteVertrekVertraging`, or the actual minus planned time.
    pub delay_seconds: Option<i32>,
    /// Platform with its section letter, e.g. `1b`; `5/6` when two apply.
    pub planned_track: Option<String>,
    pub actual_track: Option<String>,
    pub planned_destination: Option<String>,
    pub actual_destination: Option<String>,
    /// `TreinSoort` code, e.g. `SPR`.
    pub train_type: Option<String>,
    pub operator: Option<String>,
    /// The departure does not happen (`WijzigingType` 32).
    pub cancelled: bool,
    /// `NietInstappen`: the train does not take passengers here.
    pub do_not_board: bool,
    pub changes: Vec<TrainChange>,
    /// Dutch travel, boarding and remark texts, de-duplicated.
    pub tips: Vec<String>,
    /// Rolling stock in departure order.
    pub units: Vec<TrainUnit>,
    /// Message time.
    pub timestamp: Timestamp,
}

/// One `Wijziging`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrainChange {
    pub code: u32,
    /// The Dutch presentation text; the English one if there is no Dutch;
    /// else the long cause (e.g. "door een defecte trein").
    pub text: Option<String>,
}

/// One rolling-stock unit (`MaterieelDeelDVS`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrainUnit {
    /// `MaterieelSoort`, e.g. `SLT`.
    pub kind: String,
    /// `MaterieelAanduiding`, e.g. `6` (carriages) or `2/6`.
    pub designation: Option<String>,
    pub length_m: Option<u32>,
    pub number: Option<String>,
    pub destination: Option<String>,
}

/// A train run with all its stops (RIT). A logical run made of several train
/// numbers (combined or split trains) yields one `TrainRun` per number.
#[derive(Clone, Debug, PartialEq)]
pub struct TrainRun {
    pub train_number: u32,
    pub date: Date,
    /// The whole run is cancelled (`WijzigingType` 25).
    pub cancelled: bool,
    /// Only the stops: stations the train passes without stopping are left
    /// out, unless the train is planned or now expected to stop there.
    pub stops: Vec<TrainStop>,
    pub timestamp: Timestamp,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrainStop {
    /// Lowercase station code.
    pub station: String,
    pub planned_arrival: Option<Timestamp>,
    pub actual_arrival: Option<Timestamp>,
    pub planned_departure: Option<Timestamp>,
    pub actual_departure: Option<Timestamp>,
    /// The departure platform, or the arrival platform at the last stop.
    pub planned_track: Option<String>,
    pub actual_track: Option<String>,
    /// Planned to stop here, but the train no longer does.
    pub cancelled: bool,
    /// Not planned to stop here, but the train now does.
    pub extra: bool,
}

/// One train's position (NStreinposities), merged over its units.
#[derive(Clone, Debug, PartialEq)]
pub struct TrainPosition {
    pub train_number: u32,
    /// WGS84 `(latitude, longitude)` of the unit reported most recently.
    pub position: LatLon,
    pub speed_kmh: Option<f64>,
    /// Degrees clockwise from north; `None` below 10 km/h, where the GPS
    /// heading is unreliable.
    pub heading: Option<f64>,
    /// GPS time of the most recent unit. May be old for parked trains.
    pub timestamp: Timestamp,
    /// `MaterieelDeelNummer` of every unit reported for the train.
    pub units: Vec<String>,
}

/// An XML element with its attributes, prefixes stripped.
#[derive(Debug, Default)]
struct Elem {
    name: String,
    attrs: Vec<(String, String)>,
    text: String,
    children: Vec<Elem>,
}

impl Elem {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn kids<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Elem> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }

    fn child<'a>(&'a self, name: &str) -> Option<&'a Elem> {
        self.children.iter().find(|child| child.name == name)
    }

    /// Trimmed, non-empty text of the first child with this name.
    fn field(&self, name: &str) -> Option<&str> {
        let text = self.child(name)?.text.trim();
        (!text.is_empty()).then_some(text)
    }

    /// The child with this name and `InfoStatus`.
    fn status<'a>(&'a self, name: &str, status: &str) -> Option<&'a Elem> {
        self.children
            .iter()
            .find(|child| child.name == name && child.attr("InfoStatus") == Some(status))
    }

    fn status_field(&self, name: &str, status: &str) -> Option<&str> {
        let text = self.status(name, status)?.text.trim();
        (!text.is_empty()).then_some(text)
    }

    fn time(&self, name: &str, status: &str) -> Option<Timestamp> {
        parse_timestamp(self.status_field(name, status)?)
    }

    /// Every descendant (not `self`) with this name, outermost first, not
    /// descending into matches.
    fn find_all<'a>(&'a self, name: &str, out: &mut Vec<&'a Elem>) {
        for child in &self.children {
            if child.name == name {
                out.push(child);
            } else {
                child.find_all(name, out);
            }
        }
    }

    fn all(&self, name: &str) -> Vec<&Elem> {
        let mut out = Vec::new();
        self.find_all(name, &mut out);
        out
    }
}

fn local_name(raw: &[u8]) -> String {
    let local = raw.rsplit(|&byte| byte == b':').next().unwrap_or(raw);
    String::from_utf8_lossy(local).into_owned()
}

fn open_elem(start: &quick_xml::events::BytesStart<'_>) -> Elem {
    let attrs = start
        .attributes()
        .flatten()
        .filter_map(|attr| {
            let key = local_name(attr.key.as_ref());
            if key == "xmlns" || attr.key.as_ref().starts_with(b"xmlns:") {
                return None;
            }
            Some((key, attr.unescape_value().ok()?.into_owned()))
        })
        .collect();
    Elem {
        name: local_name(start.name().as_ref()),
        attrs,
        ..Elem::default()
    }
}

fn parse_tree(xml: &[u8]) -> Result<Elem, ParseError> {
    let mut reader = Reader::from_reader(xml);
    let mut stack: Vec<Elem> = Vec::new();
    let mut root = None;
    let mut buffer = Vec::new();
    loop {
        let event = reader
            .read_event_into(&mut buffer)
            .map_err(|error| ParseError(error.to_string()))?;
        match event {
            Event::Start(start) => stack.push(open_elem(&start)),
            Event::Empty(start) => {
                let elem = open_elem(&start);
                match stack.last_mut() {
                    Some(parent) => parent.children.push(elem),
                    None => root = Some(elem),
                }
            }
            Event::End(_) => {
                let elem = stack
                    .pop()
                    .ok_or_else(|| ParseError("unbalanced end tag".into()))?;
                match stack.last_mut() {
                    Some(parent) => parent.children.push(elem),
                    None => root = Some(elem),
                }
            }
            Event::Text(text) => {
                if let Some(elem) = stack.last_mut() {
                    let text = text
                        .decode()
                        .map_err(|error| ParseError(error.to_string()))?;
                    elem.text.push_str(&text);
                }
            }
            Event::CData(data) => {
                if let Some(elem) = stack.last_mut() {
                    elem.text.push_str(&String::from_utf8_lossy(&data));
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    if !stack.is_empty() {
        return Err(ParseError("unexpected end of document".into()));
    }
    root.ok_or_else(|| ParseError("empty document".into()))
}

/// Platforms of the given status, e.g. `4`, `1b` or `5/6`.
fn track(parent: &Elem, name: &str, status: &str) -> Option<String> {
    let tracks: Vec<String> = parent
        .kids(name)
        .filter(|elem| elem.attr("InfoStatus") == Some(status))
        .filter_map(|elem| {
            let number = elem.field("SpoorNummer")?;
            Some(format!("{number}{}", elem.field("SpoorFase").unwrap_or("")))
        })
        .collect();
    (!tracks.is_empty()).then(|| tracks.join("/"))
}

/// Text of the Dutch (else English, else any) `Uiting` of a presentation
/// element such as `PresentatieWijziging`.
fn presentation(parent: &Elem) -> Vec<&Elem> {
    let languages: Vec<&Elem> = parent.kids("Uitingen").collect();
    let chosen = ["nl", "en"]
        .iter()
        .find_map(|language| {
            languages
                .iter()
                .find(|uitingen| uitingen.attr("Taal") == Some(language))
        })
        .or_else(|| languages.first());
    chosen.map_or_else(Vec::new, |uitingen| uitingen.kids("Uiting").collect())
}

fn long_name(station: &Elem) -> Option<String> {
    station.field("LangeNaam").map(str::to_owned)
}

fn parse_changes(parent: &Elem) -> Vec<TrainChange> {
    parent
        .kids("Wijziging")
        .filter_map(|change| {
            let code = change.field("WijzigingType")?.parse().ok()?;
            let text = change
                .child("PresentatieWijziging")
                .and_then(|presented| {
                    presentation(presented)
                        .first()
                        .map(|uiting| uiting.text.trim().to_owned())
                })
                .or_else(|| change.field("WijzigingOorzaakLang").map(str::to_owned))
                .filter(|text| !text.is_empty());
            Some(TrainChange { code, text })
        })
        .collect()
}

fn parse_units(wing: &Elem) -> Vec<TrainUnit> {
    let mut units: Vec<(u32, TrainUnit)> = wing
        .kids("MaterieelDeelDVS")
        .filter_map(|unit| {
            let destination = unit
                .status("MaterieelDeelEindBestemming", "Actueel")
                .or_else(|| unit.status("MaterieelDeelEindBestemming", "Gepland"))
                .and_then(long_name);
            Some((
                unit.field("MaterieelDeelVolgordeVertrek")
                    .and_then(|order| order.parse().ok())
                    .unwrap_or(0),
                TrainUnit {
                    kind: unit.field("MaterieelSoort")?.to_owned(),
                    designation: unit.field("MaterieelAanduiding").map(str::to_owned),
                    length_m: unit.field("MaterieelLengte").and_then(|v| v.parse().ok()),
                    number: unit.field("MaterieelNummer").map(str::to_owned),
                    destination,
                },
            ))
        })
        .collect();
    units.sort_by_key(|(order, _)| *order);
    units.into_iter().map(|(_, unit)| unit).collect()
}

fn push_unique(texts: &mut Vec<String>, text: &str) {
    let text = text.trim();
    if !text.is_empty() && !texts.iter().any(|known| known == text) {
        texts.push(text.to_owned());
    }
}

fn parse_departure(state: &Elem, timestamp: Timestamp) -> Option<TrainDeparture> {
    let train = state.child("Trein")?;
    let train_number: u32 = train.field("TreinNummer")?.parse().ok()?;
    let run_id = state
        .field("RitId")
        .and_then(|id| id.parse().ok())
        .unwrap_or(train_number);
    let date: Date = state.field("RitDatum")?.parse().ok()?;
    let station = state
        .child("RitStation")?
        .field("StationCode")?
        .to_lowercase();

    let planned_departure = train.time("VertrekTijd", "Gepland");
    let actual_departure = train.time("VertrekTijd", "Actueel");
    let delay_seconds = train
        .field("ExacteVertrekVertraging")
        .and_then(|delay| delay.parse::<SignedDuration>().ok())
        .and_then(|delay| i32::try_from(delay.as_secs()).ok())
        .or_else(|| {
            let seconds = actual_departure?
                .duration_since(planned_departure?)
                .as_secs();
            i32::try_from(seconds).ok()
        });

    // Changes sit on the train; wings (`TreinVleugel`) repeat or add to them.
    let wings: Vec<&Elem> = train.kids("TreinVleugel").collect();
    let mut changes = parse_changes(train);
    for wing in &wings {
        for change in parse_changes(wing) {
            if !changes.iter().any(|known| known.code == change.code) {
                changes.push(change);
            }
        }
    }
    let cancelled = changes.iter().any(|c| c.code == CANCELLED_DEPARTURE);

    let mut tips = Vec::new();
    if let Some(remarks) = state.child("PresentatieOpmerkingen") {
        for uiting in presentation(remarks) {
            // Wijziging remarks are already in `changes`.
            if uiting.attr("ReferentieType") != Some("Wijziging") {
                push_unique(&mut tips, &uiting.text);
            }
        }
    }
    for (tip, presented) in [
        ("ReisTip", "PresentatieReisTip"),
        ("InstapTip", "PresentatieInstapTip"),
    ] {
        for tip in train.kids(tip) {
            if let Some(presented) = tip.child(presented) {
                for uiting in presentation(presented) {
                    push_unique(&mut tips, &uiting.text);
                }
            }
        }
    }

    Some(TrainDeparture {
        train_number,
        run_id,
        date,
        station,
        planned_departure,
        actual_departure,
        delay_seconds,
        planned_track: track(train, "TreinVertrekSpoor", "Gepland"),
        actual_track: track(train, "TreinVertrekSpoor", "Actueel"),
        planned_destination: train
            .status("TreinEindBestemming", "Gepland")
            .and_then(long_name),
        actual_destination: train
            .status("TreinEindBestemming", "Actueel")
            .and_then(long_name),
        train_type: train
            .child("TreinSoort")
            .and_then(|kind| kind.attr("Code"))
            .map(str::to_owned),
        operator: train.field("Vervoerder").map(str::to_owned),
        cancelled,
        do_not_board: train.field("NietInstappen") == Some("J"),
        changes,
        tips,
        units: wings.iter().flat_map(|wing| parse_units(wing)).collect(),
        timestamp,
    })
}

/// Parses one decompressed DVS document (`/RIG/InfoPlusDVSInterface4`).
///
/// Malformed records are skipped; only an unparseable document is an error.
pub fn parse_departures(xml: &[u8]) -> Result<Vec<TrainDeparture>, ParseError> {
    let root = parse_tree(xml)?;
    let mut departures = Vec::new();
    for product in root.all("ReisInformatieProductDVS") {
        let Some(timestamp) = product.attr("TimeStamp").and_then(parse_timestamp) else {
            tracing::debug!("skipping DVS product without a timestamp");
            continue;
        };
        for state in product.all("DynamischeVertrekStaat") {
            match parse_departure(state, timestamp) {
                Some(departure) => departures.push(departure),
                None => tracing::debug!("skipping malformed DVS record"),
            }
        }
    }
    Ok(departures)
}

fn parse_stop(station: &Elem) -> Option<TrainStop> {
    let code = station
        .child("Station")?
        .field("StationCode")?
        .to_lowercase();
    let stops = |status: &str, default: bool| {
        station
            .status_field("Stopt", status)
            .map_or(default, |stops| stops == "J")
    };
    let planned = stops("Gepland", false);
    let actual = stops("Actueel", planned);
    if !planned && !actual {
        return None;
    }
    let pick = |departure: Option<String>, arrival: Option<String>| departure.or(arrival);
    Some(TrainStop {
        station: code,
        planned_arrival: station.time("AankomstTijd", "Gepland"),
        actual_arrival: station.time("AankomstTijd", "Actueel"),
        planned_departure: station.time("VertrekTijd", "Gepland"),
        actual_departure: station.time("VertrekTijd", "Actueel"),
        planned_track: pick(
            track(station, "TreinVertrekSpoor", "Gepland"),
            track(station, "TreinAankomstSpoor", "Gepland"),
        ),
        actual_track: pick(
            track(station, "TreinVertrekSpoor", "Actueel"),
            track(station, "TreinAankomstSpoor", "Actueel"),
        ),
        cancelled: planned && !actual,
        extra: !planned && actual,
    })
}

fn has_change(parent: &Elem, code: u32) -> bool {
    parse_changes(parent)
        .iter()
        .any(|change| change.code == code)
}

/// Parses one decompressed RIT document (`/RIG/InfoPlusRITInterface5`).
///
/// A `LogischeRit` consists of one `LogischeRitDeel` per train number, each
/// with its own stops; every part becomes a [`TrainRun`]. A run is cancelled
/// when `WijzigingType` 25 is on the part or on the whole logical run.
pub fn parse_runs(xml: &[u8]) -> Result<Vec<TrainRun>, ParseError> {
    let root = parse_tree(xml)?;
    let mut runs = Vec::new();
    for product in root.all("ReisInformatieProductRitInfo") {
        let Some(timestamp) = product.attr("TimeStamp").and_then(parse_timestamp) else {
            tracing::debug!("skipping RIT product without a timestamp");
            continue;
        };
        for info in product.all("RitInfo") {
            let Some(date) = info.field("TreinDatum").and_then(|date| date.parse().ok()) else {
                tracing::debug!("skipping RIT record without a date");
                continue;
            };
            for logical in info.kids("LogischeRit") {
                let run_cancelled = has_change(logical, CANCELLED_RUN);
                for part in logical.kids("LogischeRitDeel") {
                    let Some(train_number) = part
                        .field("LogischeRitDeelNummer")
                        .and_then(|number| number.parse().ok())
                    else {
                        tracing::debug!("skipping RIT part without a train number");
                        continue;
                    };
                    runs.push(TrainRun {
                        train_number,
                        date,
                        cancelled: run_cancelled || has_change(part, CANCELLED_RUN),
                        stops: part
                            .kids("LogischeRitDeelStation")
                            .filter_map(parse_stop)
                            .collect(),
                        timestamp,
                    });
                }
            }
        }
    }
    Ok(runs)
}

/// GPS time, position, speed and heading of one unit.
type UnitFix = (Timestamp, LatLon, Option<f64>, Option<f64>);

fn parse_unit_position(unit: &Elem) -> Option<UnitFix> {
    let number = |name: &str| unit.field(name)?.parse::<f64>().ok();
    let (latitude, longitude) = (number("Latitude")?, number("Longitude")?);
    if latitude == 0.0 && longitude == 0.0 {
        return None;
    }
    Some((
        parse_timestamp(unit.field("GpsDatumTijd")?)?,
        LatLon::new(latitude, longitude),
        number("Snelheid"),
        number("Richting"),
    ))
}

/// Parses one decompressed position document
/// (`/RIG/NStreinpositiesInterface5`).
///
/// Positions are WGS84 degrees, reported per rolling-stock unit (one to
/// three per train). The result has one entry per train number, taking the
/// position and speed of its most recently reported unit.
pub fn parse_positions(xml: &[u8]) -> Result<Vec<TrainPosition>, ParseError> {
    let root = parse_tree(xml)?;
    let mut positions = Vec::new();
    for train in root.all("TreinLocation") {
        let Some(train_number) = train
            .field("TreinNummer")
            .and_then(|number| number.parse().ok())
        else {
            tracing::debug!("skipping position without a train number");
            continue;
        };
        let units: Vec<&Elem> = train.kids("TreinMaterieelDelen").collect();
        let freshest = units
            .iter()
            .filter_map(|unit| parse_unit_position(unit))
            .max_by_key(|(timestamp, ..)| *timestamp);
        let Some((timestamp, position, speed_kmh, heading)) = freshest else {
            tracing::debug!(train_number, "skipping train without a usable position");
            continue;
        };
        positions.push(TrainPosition {
            train_number,
            position,
            speed_kmh,
            heading: heading.filter(|_| speed_kmh.is_some_and(|speed| speed >= 10.0)),
            timestamp,
            units: units
                .iter()
                .filter_map(|unit| unit.field("MaterieelDeelNummer").map(str::to_owned))
                .collect(),
        });
    }
    Ok(positions)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELAY_CAUSE: &[u8] =
        include_bytes!("../../tests/fixtures/ndov/infoplus/dvs-delay-cause.xml");
    const DELAY_TIP: &[u8] =
        include_bytes!("../../tests/fixtures/ndov/infoplus/dvs-delay-instaptip.xml");
    const PLATFORM_CHANGE: &[u8] =
        include_bytes!("../../tests/fixtures/ndov/infoplus/dvs-platform-change.xml");
    const PLATFORM_FIXED: &[u8] =
        include_bytes!("../../tests/fixtures/ndov/infoplus/dvs-platform-fixed.xml");
    const REISTIP: &[u8] = include_bytes!("../../tests/fixtures/ndov/infoplus/dvs-reistip.xml");
    const CANCELLED: &[u8] =
        include_bytes!("../../tests/fixtures/ndov/infoplus/dvs-cancelled-departure.xml");
    const SHORTENED: &[u8] =
        include_bytes!("../../tests/fixtures/ndov/infoplus/rit-shortened-cancelled-stops.xml");
    const SPRINTER: &[u8] = include_bytes!("../../tests/fixtures/ndov/infoplus/rit-sprinter.xml");
    const EXTRA_STOP: &[u8] =
        include_bytes!("../../tests/fixtures/ndov/infoplus/rit-extra-stop.xml");
    const POSITIONS: &[u8] = include_bytes!("../../tests/fixtures/ndov/infoplus/positions.xml");

    fn at(text: &str) -> Option<Timestamp> {
        Some(text.parse().unwrap())
    }

    fn one<T: std::fmt::Debug>(mut items: Vec<T>) -> T {
        assert_eq!(items.len(), 1, "{items:?}");
        items.remove(0)
    }

    #[test]
    fn delay_with_cause() {
        let departure = one(parse_departures(DELAY_CAUSE).unwrap());
        assert_eq!(departure.train_number, 4350);
        assert_eq!(departure.run_id, 4350);
        assert_eq!(departure.date.to_string(), "2026-12-04");
        assert_eq!(departure.station, "dvd");
        assert_eq!(departure.planned_departure, at("2026-12-04T14:50:00Z"));
        assert_eq!(departure.actual_departure, at("2026-12-04T14:53:14Z"));
        assert_eq!(departure.delay_seconds, Some(194));
        assert_eq!(departure.planned_track.as_deref(), Some("4"));
        assert_eq!(departure.actual_track.as_deref(), Some("4"));
        assert_eq!(
            departure.planned_destination.as_deref(),
            Some("Den Haag Centraal")
        );
        assert_eq!(departure.train_type.as_deref(), Some("SPR"));
        assert_eq!(departure.operator.as_deref(), Some("NS"));
        assert!(!departure.cancelled);
        assert!(!departure.do_not_board);
        assert_eq!(
            departure.changes,
            [TrainChange {
                code: 10,
                text: Some("door een defecte trein".into())
            }]
        );
        assert_eq!(
            departure.units,
            [TrainUnit {
                kind: "SNG".into(),
                designation: Some("3".into()),
                length_m: Some(5900),
                number: Some("000000-02353-0".into()),
                destination: Some("Den Haag Centraal".into()),
            }]
        );
        assert_eq!(departure.timestamp, at("2026-12-04T14:42:44.377Z").unwrap());
    }

    #[test]
    fn boarding_tip_and_two_platforms() {
        let departure = one(parse_departures(DELAY_TIP).unwrap());
        assert_eq!(departure.delay_seconds, Some(132));
        assert_eq!(departure.planned_track.as_deref(), Some("5/6"));
        assert_eq!(
            departure.tips,
            ["16:14 IC Dordrecht spoor 5 of 6 eerder in Laan v NOI"]
        );
        assert_eq!(
            departure.changes,
            [TrainChange {
                code: 10,
                text: None
            }]
        );
    }

    #[test]
    fn platform_change() {
        let departure = one(parse_departures(PLATFORM_CHANGE).unwrap());
        assert_eq!(departure.train_number, 5958);
        assert_eq!(departure.planned_track.as_deref(), Some("3b"));
        assert_eq!(departure.actual_track.as_deref(), Some("1b"));
        assert_eq!(departure.delay_seconds, Some(0));
        // The change is on the train and its wing, but listed once.
        assert_eq!(
            departure.changes,
            [TrainChange {
                code: 20,
                text: Some("Dit is een gewijzigd vertrekspoor".into())
            }]
        );
        assert!(departure.tips.is_empty());
        assert!(!departure.cancelled);
    }

    #[test]
    fn platform_fixation_is_not_a_change_of_track() {
        let departure = one(parse_departures(PLATFORM_FIXED).unwrap());
        assert_eq!(
            departure.changes.iter().map(|c| c.code).collect::<Vec<_>>(),
            [22]
        );
        // Fixation narrows two planned platforms down to one.
        assert_eq!(departure.planned_track.as_deref(), Some("5/6"));
        assert_eq!(departure.actual_track.as_deref(), Some("6"));
    }

    #[test]
    fn travel_tip() {
        let departure = one(parse_departures(REISTIP).unwrap());
        assert_eq!(departure.train_number, 7257);
        assert_eq!(departure.train_type.as_deref(), Some("ST"));
        assert_eq!(departure.operator.as_deref(), Some("R-net Qb"));
        assert_eq!(departure.tips, ["Stopt niet in Hardinxveld-G."]);
        assert_eq!(departure.delay_seconds, Some(72));
        assert_eq!(departure.units[0].kind, "GTW-E-QB");
        assert_eq!(departure.units[0].designation.as_deref(), Some("2/6"));
        assert_eq!(departure.units[0].number, None);
    }

    #[test]
    fn cancelled_departure() {
        let departure = one(parse_departures(CANCELLED).unwrap());
        assert!(departure.cancelled);
        assert_eq!(departure.actual_departure, None);
        assert_eq!(departure.delay_seconds, None);
        assert_eq!(
            departure.changes.iter().map(|c| c.code).collect::<Vec<_>>(),
            [32]
        );
    }

    #[test]
    fn departures_reject_broken_xml() {
        assert!(parse_departures(b"<a><b></a>").is_err());
        assert!(parse_departures(b"").is_err());
        assert!(parse_departures(b"<a/>").unwrap().is_empty());
    }

    #[test]
    fn shortened_run_with_cancelled_stops() {
        let run = one(parse_runs(SHORTENED).unwrap());
        assert_eq!(run.train_number, 2247);
        assert_eq!(run.date.to_string(), "2026-12-04");
        assert!(!run.cancelled);
        assert_eq!(run.timestamp, at("2026-12-04T14:42:45.757Z").unwrap());
        // Passed-through stations are not stops.
        assert_eq!(run.stops.len(), 23);
        let first = &run.stops[0];
        assert_eq!(first.station, "asd");
        assert_eq!(first.planned_departure, at("2026-12-04T13:36:00Z"));
        assert_eq!(first.actual_departure, at("2026-12-04T13:36:26Z"));
        assert_eq!(first.planned_arrival, None);
        assert_eq!(first.planned_track.as_deref(), Some("2a"));
        assert!(!first.cancelled && !first.extra);
        let cancelled: Vec<&str> = run
            .stops
            .iter()
            .filter(|stop| stop.cancelled)
            .map(|stop| stop.station.as_str())
            .collect();
        assert_eq!(
            cancelled,
            [
                "bgn", "rb", "kbd", "krg", "bzl", "gs", "arn", "mdb", "vss", "vs"
            ]
        );
        let vs = run.stops.last().unwrap();
        assert_eq!(vs.planned_arrival, at("2026-12-04T16:39:00Z"));
        assert_eq!(vs.actual_arrival, None);
        let roosendaal = run.stops.iter().find(|stop| stop.station == "rsd").unwrap();
        assert_eq!(roosendaal.planned_arrival, at("2026-12-04T15:30:00Z"));
        assert_eq!(roosendaal.actual_arrival, at("2026-12-04T15:30:00Z"));
        assert_eq!(roosendaal.planned_departure, at("2026-12-04T15:36:00Z"));
        assert!(!roosendaal.cancelled);
    }

    #[test]
    fn delays_in_a_run() {
        let run = one(parse_runs(SPRINTER).unwrap());
        assert_eq!(run.train_number, 4650);
        assert_eq!(run.stops.len(), 11);
        let almere_buiten = &run.stops[1];
        assert_eq!(almere_buiten.station, "almb");
        assert_eq!(almere_buiten.planned_arrival, at("2026-12-04T14:27:00Z"));
        assert_eq!(almere_buiten.actual_arrival, at("2026-12-04T14:28:02Z"));
        assert_eq!(almere_buiten.actual_track.as_deref(), Some("1"));
        assert!(run.stops.iter().all(|stop| !stop.cancelled && !stop.extra));
        assert_eq!(run.stops.last().unwrap().planned_departure, None);
    }

    #[test]
    fn extra_stop_and_cancelled_run() {
        let run = one(parse_runs(EXTRA_STOP).unwrap());
        assert!(!run.cancelled);
        let extra: Vec<&TrainStop> = run.stops.iter().filter(|stop| stop.extra).collect();
        assert_eq!(extra.len(), 1);
        assert_eq!(extra[0].station, "gnd");
        assert_eq!(extra[0].planned_arrival, None);
        assert_eq!(extra[0].actual_arrival, at("2026-12-04T14:47:00Z"));
        assert_eq!(extra[0].actual_track.as_deref(), Some("2"));
        assert!(!extra[0].cancelled);

        let text = std::str::from_utf8(EXTRA_STOP).unwrap().replacen(
            "<LogischeRitDeelNummer>7257</LogischeRitDeelNummer>",
            "<LogischeRitDeelNummer>7257</LogischeRitDeelNummer>\
             <Wijziging><WijzigingType>25</WijzigingType></Wijziging>",
            1,
        );
        assert!(one(parse_runs(text.as_bytes()).unwrap()).cancelled);
    }

    #[test]
    fn runs_reject_broken_xml() {
        assert!(parse_runs(b"<a>").is_err());
    }

    #[test]
    fn positions_are_merged_per_train() {
        let positions = parse_positions(POSITIONS).unwrap();
        assert_eq!(positions.len(), 3);
        let single = &positions[0];
        assert_eq!(single.train_number, 8747);
        assert_eq!(single.units, ["2013"]);
        assert_eq!(
            single.position,
            LatLon::new(52.00912056690925, 4.657828224143073)
        );
        assert_eq!(single.speed_kmh, Some(69.19));
        assert_eq!(single.heading, Some(75.978));
        assert_eq!(single.timestamp, at("2026-12-04T14:42:49Z").unwrap());

        // Two units: the one reported at 14:42:47 wins.
        let double = &positions[1];
        assert_eq!(double.train_number, 8647);
        assert_eq!(double.units.len(), 2);
        assert_eq!(double.timestamp, at("2026-12-04T14:42:47Z").unwrap());
        for position in &positions {
            assert!((50.5..53.7).contains(&position.position.lat));
            assert!((3.0..7.5).contains(&position.position.lon));
        }
    }

    #[test]
    fn heading_is_dropped_when_standing_still() {
        let xml = "<A xmlns:t=\"x\"><t:TreinLocation><t:TreinNummer>1</t:TreinNummer>\
            <t:TreinMaterieelDelen><t:MaterieelDeelNummer>9</t:MaterieelDeelNummer>\
            <t:GpsDatumTijd>2026-12-04T14:42:49Z</t:GpsDatumTijd><t:Longitude>5</t:Longitude>\
            <t:Latitude>52</t:Latitude><t:Snelheid>0</t:Snelheid><t:Richting>273.77</t:Richting>\
            </t:TreinMaterieelDelen></t:TreinLocation>\
            <t:TreinLocation><t:TreinNummer>2</t:TreinNummer></t:TreinLocation></A>";
        let positions = parse_positions(xml.as_bytes()).unwrap();
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].speed_kmh, Some(0.0));
        assert_eq!(positions[0].heading, None);
    }
}
