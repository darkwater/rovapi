//! Transport-independent request and response models for the ROVAPI HTTP API.
//!
//! These types describe the JSON bodies and query parameters exposed by the
//! server. The crate deliberately does not select an HTTP client or async
//! runtime, so applications can combine it with their preferred transport.
//!
//! Times are absolute [`Timestamp`]s (RFC 3339, UTC on the wire). Each
//! scheduled call also carries its GTFS `service_date`, the operating day it
//! belongs to; a call shortly after midnight usually belongs to the previous
//! service date.

use std::{borrow::Borrow, fmt};

pub use geo_types::{LineString, Point, Rect};
pub use jiff::{Timestamp, civil::Date};
use serde::{Deserialize, Serialize};

pub const DEFAULT_LIMIT: usize = 20;
pub const MAX_LIMIT: usize = 200;
pub const DEFAULT_RECT_LIMIT: usize = 10_000;
pub const MAX_RECT_LIMIT: usize = 25_000;
pub const MAX_NEARBY_RADIUS_METRES: f64 = 5_000.0;
/// Default and maximum look-ahead for the lines listed with a stop.
pub const DEFAULT_LINES_HOURS: u32 = 6;
pub const MAX_LINES_HOURS: u32 = 48;
/// Most stops a map query may return when it includes lines.
pub const MAX_RECT_LIMIT_WITH_LINES: usize = 2_000;

pub mod error_code {
    pub const BAD_REQUEST: &str = "bad_request";
    pub const INTERNAL_ERROR: &str = "internal_error";
    pub const METHOD_NOT_ALLOWED: &str = "method_not_allowed";
    pub const NOT_FOUND: &str = "not_found";
    pub const SCHEDULE_TIMEOUT: &str = "schedule_timeout";
    pub const SCHEDULE_UNAVAILABLE: &str = "schedule_unavailable";
    pub const TIMEOUT: &str = "timeout";
}

macro_rules! id_type {
    ($name:ident, $entity:literal) => {
        #[doc = concat!("An API ", $entity, " identifier.")]
        #[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }

            pub fn into_inner(self) -> String {
                self.0
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                self.as_str()
            }
        }

        impl Borrow<str> for $name {
            fn borrow(&self) -> &str {
                self.as_str()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(self.as_str())
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_owned())
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }

        impl PartialEq<str> for $name {
            fn eq(&self, other: &str) -> bool {
                self.as_str() == other
            }
        }

        impl PartialEq<&str> for $name {
            fn eq(&self, other: &&str) -> bool {
                self.as_str() == *other
            }
        }
    };
}

/// Characters common in IDs but not allowed (or confusing) in a URL path,
/// written as these safe ones instead, so URLs stay readable:
/// `NL:ARR:ServiceJourney:1#LN:2` becomes `NL:ARR:ServiceJourney:1~LN:2`.
const PATH_ALIASES: [(char, char); 3] = [('#', '~'), ('|', '!'), (' ', '+')];

/// An ID as one URL path segment: letters, digits and `-._:@*` as they are,
/// the characters in [`PATH_ALIASES`] as their safe stand-ins, and anything
/// else (the stand-ins themselves included) percent-encoded.
pub fn encode_path_segment(id: &str) -> String {
    let mut encoded = String::with_capacity(id.len());
    for character in id.chars() {
        if character.is_ascii_alphanumeric() || "-._:@*".contains(character) {
            encoded.push(character);
        } else if let Some(&(_, alias)) = PATH_ALIASES.iter().find(|(from, _)| *from == character) {
            encoded.push(alias);
        } else {
            let mut bytes = [0; 4];
            for byte in character.encode_utf8(&mut bytes).bytes() {
                encoded.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    encoded
}

/// The ID in a raw (still percent-encoded) URL path segment, undoing
/// [`encode_path_segment`]. `None` when the percent-encoding is broken.
pub fn decode_path_segment(segment: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(segment.len());
    let mut rest = segment.bytes();
    while let Some(byte) = rest.next() {
        match byte {
            b'%' => {
                let high = char::from(rest.next()?).to_digit(16)?;
                let low = char::from(rest.next()?).to_digit(16)?;
                bytes.push((high * 16 + low) as u8);
            }
            _ => match PATH_ALIASES
                .iter()
                .find(|(_, alias)| u32::from(*alias) == u32::from(byte))
            {
                Some(&(original, _)) => {
                    let mut buffer = [0; 4];
                    bytes.extend_from_slice(original.encode_utf8(&mut buffer).as_bytes());
                }
                None => bytes.push(byte),
            },
        }
    }
    String::from_utf8(bytes).ok()
}

id_type!(AgencyId, "agency");
id_type!(PatternId, "route pattern");
id_type!(RouteId, "route");
id_type!(ShapeId, "shape");
id_type!(StopId, "stop");
id_type!(TripId, "trip");
id_type!(VehicleId, "vehicle (`{operator}:{number}`)");

impl AgencyId {
    /// The name riders know: agencies are `OPERATOR:Brand`, or the operator
    /// alone.
    pub fn brand(&self) -> &str {
        self.0.rsplit_once(':').map_or(&self.0, |(_, brand)| brand)
    }
}

impl VehicleId {
    /// The operator code, such as `GVB` in `GVB:2090`: everything before
    /// the last colon, as the server splits it. `None` without a colon. For
    /// trains it is `train`.
    pub fn operator(&self) -> Option<&str> {
        self.0.rsplit_once(':').map(|(operator, _)| operator)
    }

    /// The vehicle's number, such as `2090` in `GVB:2090`: everything after
    /// the last colon, or the whole ID without one. For trains, the train
    /// number.
    pub fn number(&self) -> &str {
        self.0
            .rsplit_once(':')
            .map_or(&self.0, |(_, number)| number)
    }
}

/// GTFS location hierarchy type.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationType {
    /// A stop or platform where vehicles call: one side of a road, one track.
    #[default]
    Stop,
    /// A station grouping several stops or platforms.
    Station,
    Entrance,
    GenericNode,
    BoardingArea,
}

impl LocationType {
    pub fn from_gtfs(value: u8) -> Option<Self> {
        Some(match value {
            0 => Self::Stop,
            1 => Self::Station,
            2 => Self::Entrance,
            3 => Self::GenericNode,
            4 => Self::BoardingArea,
            _ => return None,
        })
    }
}

/// Vehicle mode, derived from the GTFS (extended) route type.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Tram,
    Metro,
    Rail,
    Bus,
    Ferry,
    CableTram,
    AerialLift,
    Funicular,
    Trolleybus,
    Monorail,
    Other,
}

impl Mode {
    pub fn from_route_type(route_type: u16) -> Self {
        match route_type {
            0 | 900..=999 => Self::Tram,
            1 | 400..=404 | 406..=499 => Self::Metro,
            2 | 100..=199 => Self::Rail,
            3 | 200..=299 | 700..=799 => Self::Bus,
            4 | 1000..=1299 => Self::Ferry,
            5 => Self::CableTram,
            6 | 1300..=1399 => Self::AerialLift,
            7 | 1400..=1499 => Self::Funicular,
            11 | 800..=899 => Self::Trolleybus,
            12 | 405 => Self::Monorail,
            _ => Self::Other,
        }
    }
}

/// Whether passengers may board (pickup) or alight (drop-off) at a call.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardingRule {
    #[default]
    Regular,
    None,
    PhoneAgency,
    CoordinateWithDriver,
}

impl BoardingRule {
    pub fn from_gtfs(value: Option<u8>) -> Self {
        match value {
            Some(1) => Self::None,
            Some(2) => Self::PhoneAgency,
            Some(3) => Self::CoordinateWithDriver,
            _ => Self::Regular,
        }
    }
}

/// Converts the GTFS 0 (unknown) / 1 (yes) / 2 (no) convention.
pub fn gtfs_tristate(value: Option<u8>) -> Option<bool> {
    match value {
        Some(1) => Some(true),
        Some(2) => Some(false),
        _ => None,
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: ErrorDetail,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorDetail {
    pub code: String,
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LiveResponse {
    pub status: String,
    pub uptime_seconds: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReadyResponse {
    pub status: String,
    pub schedule_version: Option<String>,
    /// Last service date the loaded schedule covers.
    pub schedule_end_date: Option<Date>,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Agency {
    pub id: AgencyId,
    pub name: String,
    pub url: String,
    pub timezone: String,
    pub phone: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Stop {
    pub id: StopId,
    pub name: String,
    pub code: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub location_type: LocationType,
    pub parent_id: Option<StopId>,
    pub platform_code: Option<String>,
    pub wheelchair_boarding: Option<bool>,
    /// Compass heading of departing vehicles in degrees clockwise from north,
    /// derived from the next stop on each route. Absent for stations and for
    /// stops where vehicles leave in different directions. Two stops on
    /// either side of a road differ by roughly 180°.
    pub bearing: Option<f64>,
    /// The town, for stops whose name does not already say where they are
    /// (`Hoofdstation` in `Groningen`); absent for stations, known by name.
    pub town: Option<String>,
    /// What calls here, or at any of a station's platforms. Empty when
    /// nothing does.
    pub modes: Vec<Mode>,
    /// Whether at least two lines start here or wait here when they are
    /// early. Only for stations and stops without one.
    pub major: bool,
    /// Every line that calls here in the timetable, or at any of a station's
    /// platforms, whenever it runs.
    pub all_lines: Vec<LineRef>,
}

/// The few line fields needed to label a stop.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LineRef {
    /// The public number, such as `12` or `IC28`.
    pub name: Option<String>,
    pub mode: Mode,
    /// `RRGGBB`, where the operator publishes one.
    pub color: Option<String>,
}

/// How many stops a map shows, each step adding to the one before, until
/// the last replaces stations by their platforms and stops.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopDetail {
    /// Train stations.
    Train,
    /// And metro stations.
    Metro,
    /// And major stops; see [`Stop::major`].
    Major,
    /// Every station, and every stop without one.
    Places,
    /// Every platform and stop where vehicles call, instead of stations.
    Platforms,
}

impl StopDetail {
    /// As it is written in a query.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Train => "train",
            Self::Metro => "metro",
            Self::Major => "major",
            Self::Places => "places",
            Self::Platforms => "platforms",
        }
    }
}

impl Stop {
    /// Returns the WGS84 position with longitude as `x` and latitude as `y`.
    pub fn point(&self) -> Option<Point<f64>> {
        Some(Point::new(self.longitude?, self.latitude?))
    }
}

/// The few stop fields needed to label a call.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StopRef {
    pub id: StopId,
    pub name: String,
    pub platform_code: Option<String>,
    /// The town, for stops whose name does not already say where they are.
    pub town: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RouteSummary {
    pub id: RouteId,
    pub agency_id: Option<AgencyId>,
    pub short_name: Option<String>,
    pub long_name: Option<String>,
    pub mode: Mode,
    pub route_type: u16,
    pub color: Option<String>,
    pub text_color: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Route {
    #[serde(flatten)]
    pub summary: RouteSummary,
    pub description: Option<String>,
    pub url: Option<String>,
}

/// One line (route, direction, headsign) departing from a stop or station
/// within the requested look-ahead window.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StopLine {
    pub route: RouteSummary,
    pub direction_id: Option<u8>,
    pub headsign: Option<String>,
    /// The platforms or stops where this line departs; one entry for a plain stop.
    pub stop_ids: Vec<StopId>,
    /// Departures within the window.
    pub departures: u32,
    pub next_departure: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StopDetails {
    pub stop: Stop,
    pub parent: Option<Stop>,
    pub children: Vec<Stop>,
    /// Lines departing here (or from any platform, for a station).
    pub lines: Vec<StopLine>,
    /// Operator messages in effect for this stop or its platforms.
    pub alerts: Vec<Alert>,
}

/// A stop in a list, with the lines departing there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StopWithLines {
    #[serde(flatten)]
    pub stop: Stop,
    /// Absent when the request did not ask for lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<StopLine>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NearbyStop {
    #[serde(flatten)]
    pub stop: StopWithLines,
    pub distance_metres: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StopsInRect {
    pub stops: Vec<StopWithLines>,
    /// True when more stops matched than `limit`.
    pub truncated: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TripSummary {
    pub id: TripId,
    /// Identifier used by realtime feeds, e.g. `IFF:IC:2835`. Not unique on its own.
    pub realtime_id: Option<String>,
    pub headsign: Option<String>,
    /// Public trip number, e.g. the train number.
    pub short_name: Option<String>,
    /// Product name, e.g. "Intercity" or "R-net".
    pub long_name: Option<String>,
    pub direction_id: Option<u8>,
    pub wheelchair_accessible: Option<bool>,
    pub bikes_allowed: Option<bool>,
}

/// Where a trip run is in its life cycle, according to realtime data.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TripProgress {
    /// A vehicle is assigned but has not left the first stop.
    NotStarted,
    Underway,
    Finished,
}

/// Where a vehicle is relative to one call of its trip.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallStatus {
    Upcoming,
    AtStop,
    Departed,
    /// The trip runs but no longer calls here.
    Skipped,
}

/// Realtime information for a scheduled call (or trip), when the trip run
/// has been reported. Absent means no realtime data, not "on time".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallRealtime {
    /// Seconds behind schedule at this call; negative when early. For calls
    /// passed, as reported there (absent when nothing was); for calls ahead,
    /// the vehicle's current delay.
    pub delay_seconds: Option<i32>,
    /// Expected times; for calls passed, the actual times reported there
    /// (absent when nothing was). A vehicle running early is assumed to
    /// wait, so it is never expected to depart before the scheduled time.
    pub expected_arrival: Option<Timestamp>,
    pub expected_departure: Option<Timestamp>,
    pub cancelled: bool,
    pub progress: TripProgress,
    pub vehicle_id: Option<VehicleId>,
    /// Time of the last report about this trip run.
    pub observed_at: Timestamp,
    /// Known once the vehicle has reported a stop of this trip, or when the
    /// operator skips this call.
    pub status: Option<CallStatus>,
    /// Explanations from the operator for changes to this trip or call.
    pub messages: Vec<String>,
    /// The platform the train actually uses, when known (trains only).
    pub platform: Option<String>,
    /// Whether that differs from the scheduled platform.
    pub platform_changed: bool,
    /// The train's rolling stock, in departure order (trains only).
    pub composition: Vec<TrainUnit>,
}

/// One rolling-stock unit of a train.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TrainUnit {
    /// Type, e.g. `SLT` or `VIRM`.
    pub kind: String,
    /// Usually the number of carriages, e.g. `6`.
    pub designation: Option<String>,
    pub length_metres: Option<u32>,
    /// Where this unit goes, when the train splits.
    pub destination: Option<String>,
}

/// A message from an operator to travellers at one or more stops (KV15).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Alert {
    /// `{operator}:{date}:{number}`.
    pub id: String,
    pub operator: String,
    /// `CALAMITY`, `PTPROCESS`, `COMMERCIAL` or `MISC`.
    pub priority: String,
    pub text: String,
    pub reason: Option<String>,
    pub effect: Option<String>,
    pub measure: Option<String>,
    pub advice: Option<String>,
    pub starts_at: Option<Timestamp>,
    pub ends_at: Option<Timestamp>,
    pub stop_ids: Vec<StopId>,
    /// Line planning numbers the alert concerns; empty for all.
    pub lines: Vec<String>,
}

/// A scheduled call of a trip at the requested stop.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Departure {
    pub service_date: Date,
    pub stop: StopRef,
    pub stop_sequence: u32,
    pub arrival: Option<Timestamp>,
    pub departure: Option<Timestamp>,
    /// Seconds since the start of the service day (noon minus 12 hours). May exceed 86400.
    pub arrival_seconds: Option<u32>,
    pub departure_seconds: Option<u32>,
    /// Headsign shown at this stop.
    pub headsign: Option<String>,
    /// The trip's final stop.
    pub destination: Option<StopRef>,
    pub pickup: BoardingRule,
    pub drop_off: BoardingRule,
    pub first_stop: bool,
    pub last_stop: bool,
    /// The later call at the `to` stop, when the request filtered on one.
    pub to: Option<DestinationCall>,
    pub trip: TripSummary,
    pub route: RouteSummary,
    pub realtime: Option<CallRealtime>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DestinationCall {
    pub stop: StopRef,
    pub stop_sequence: u32,
    pub arrival: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeparturesPage {
    pub departures: Vec<Departure>,
    /// Operator messages in effect for the stop or its platforms.
    pub alerts: Vec<Alert>,
    /// Pass as `cursor` to continue after the last departure.
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct StopCall {
    pub stop: Stop,
    pub stop_sequence: u32,
    /// Absolute times; present when the service date is known.
    pub arrival: Option<Timestamp>,
    pub departure: Option<Timestamp>,
    /// Seconds since the start of the service day (noon minus 12 hours). May exceed 86400.
    pub arrival_seconds: Option<u32>,
    pub departure_seconds: Option<u32>,
    pub headsign: Option<String>,
    pub pickup: BoardingRule,
    pub drop_off: BoardingRule,
    /// Whether a vehicle that is early waits here for its departure time.
    /// Absent for operators that do not say, and for trains.
    pub timepoint: Option<bool>,
    /// Distance along the trip shape, in the feed's shape units (metres for OVapi).
    pub shape_distance: Option<f64>,
    /// Present when `date` was given and the trip run has been reported.
    pub realtime: Option<CallRealtime>,
}

impl StopCall {
    /// How far the expected time is from the scheduled one, in seconds
    /// (for calls passed, the actual time): departures compared with
    /// departures, arrivals with arrivals.
    ///
    /// This differs from [`CallRealtime::delay_seconds`] on purpose: it
    /// agrees with the expected times, and a vehicle running early is
    /// expected to wait, so an upcoming departure is never early here even
    /// when the vehicle currently is.
    pub fn expected_delay_seconds(&self) -> Option<i64> {
        let live = self.realtime.as_ref()?;
        [
            (live.expected_departure, self.departure),
            (live.expected_arrival, self.arrival),
        ]
        .into_iter()
        .find_map(|(expected, scheduled)| Some(expected?.duration_since(scheduled?).as_secs()))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TripDetails {
    pub trip: TripSummary,
    pub route: RouteSummary,
    pub pattern_id: Option<PatternId>,
    pub shape_id: Option<ShapeId>,
    pub block_id: Option<String>,
    /// The service date the times below refer to, if one was requested.
    pub service_date: Option<Date>,
    /// Every service date on which this trip runs.
    pub service_dates: Vec<Date>,
    pub calls: Vec<StopCall>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TripShape {
    pub shape_id: ShapeId,
    /// `[longitude, latitude]` pairs in order, as in GeoJSON.
    pub coordinates: Vec<[f64; 2]>,
    /// Distance along the shape for each coordinate, when the feed provides it.
    pub distances: Option<Vec<f64>>,
}

impl TripShape {
    pub fn line_string(&self) -> LineString<f64> {
        self.coordinates.iter().map(|&[x, y]| (x, y)).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pattern {
    pub id: PatternId,
    pub direction_id: Option<u8>,
    pub headsign: Option<String>,
    pub trip_count: u32,
    pub stops: Vec<StopRef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteDetails {
    pub route: Route,
    pub agency: Option<Agency>,
    /// Distinct stop sequences, most frequent first.
    pub patterns: Vec<Pattern>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScheduledTrip {
    pub service_date: Date,
    pub trip: TripSummary,
    pub pattern_id: Option<PatternId>,
    pub origin: Option<StopRef>,
    pub destination: Option<StopRef>,
    pub first_departure: Option<Timestamp>,
    pub last_arrival: Option<Timestamp>,
    /// Realtime information for the run, when reported.
    pub realtime: Option<TripRealtime>,
}

/// Realtime information for a whole trip run, when it has been reported.
/// Absent means no realtime data, not "on time".
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TripRealtime {
    /// The run's current delay; negative when early.
    pub delay_seconds: Option<i32>,
    pub expected_first_departure: Option<Timestamp>,
    pub expected_last_arrival: Option<Timestamp>,
    pub cancelled: bool,
    pub progress: TripProgress,
    pub vehicle_id: Option<VehicleId>,
    /// Time of the last report about this trip run.
    pub observed_at: Timestamp,
    /// Explanations from the operator for changes to this trip.
    pub messages: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteTripsPage {
    pub trips: Vec<ScheduledTrip>,
    pub next_cursor: Option<String>,
}

/// What a vehicle last reported doing.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VehicleActivity {
    /// Assigned to a trip, not yet departed.
    Waiting,
    AtStop,
    InTransit,
    OffRoute,
    /// Finished its last trip.
    Idle,
}

/// A vehicle's current trip run, matched to the schedule where possible.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VehicleTrip {
    /// The run's realtime ID, e.g. `GVB:19:31484`.
    pub realtime_id: String,
    pub service_date: Date,
    /// Absent for runs that are not in the schedule, such as reinforcements.
    pub trip: Option<TripSummary>,
    pub route: Option<RouteSummary>,
    pub destination: Option<StopRef>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Vehicle {
    pub id: VehicleId,
    /// The operator's code; empty when it is not known.
    pub operator: String,
    /// Absent when only the trip is known, not the vehicle on it.
    pub number: Option<u32>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    /// Heading of travel in degrees clockwise from north, from recent movement.
    pub bearing: Option<f64>,
    pub delay_seconds: Option<i32>,
    pub activity: VehicleActivity,
    pub observed_at: Timestamp,
    /// No report for a few minutes; the position may be outdated.
    pub stale: bool,
    pub trip: Option<VehicleTrip>,
    /// Present when the vehicle does not report its position, and this is
    /// where it probably is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated: Option<Estimated>,
}

impl Vehicle {
    pub fn point(&self) -> Option<Point<f64>> {
        Some(Point::new(self.longitude?, self.latitude?))
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RealtimeSource {
    pub operator: String,
    pub last_received_at: Option<Timestamp>,
    pub messages: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RealtimeStatus {
    pub enabled: bool,
    pub tracked_trips: usize,
    pub tracked_vehicles: usize,
    pub sources: Vec<RealtimeSource>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FeedInfo {
    pub publisher_name: String,
    pub publisher_url: String,
    pub feed_lang: String,
    pub default_lang: Option<String>,
    pub start_date: Option<Date>,
    pub end_date: Option<Date>,
    pub source_version: Option<String>,
    pub contact_email: Option<String>,
    pub contact_url: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduleMetadata {
    pub schedule_version: Option<String>,
    pub imported_at: Option<Timestamp>,
    pub timezone: String,
    /// First and last service dates with any scheduled trips.
    pub first_service_date: Option<Date>,
    pub last_service_date: Option<Date>,
    pub feed: Option<FeedInfo>,
}

const fn default_limit() -> usize {
    DEFAULT_LIMIT
}

const fn default_rect_limit() -> usize {
    DEFAULT_RECT_LIMIT
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SearchQuery {
    pub q: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
/// The lines listed with stops are those departing within `hours` (default
/// [`DEFAULT_LINES_HOURS`]) from `from` (default now).
pub struct StopSearchQuery {
    pub q: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    pub from: Option<Timestamp>,
    pub hours: Option<u32>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StopQuery {
    pub from: Option<Timestamp>,
    pub hours: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NearbyStopsQuery {
    pub lat: f64,
    pub lon: f64,
    /// Metres, at most [`MAX_NEARBY_RADIUS_METRES`].
    pub radius: f64,
    #[serde(default = "default_limit")]
    pub limit: usize,
    pub from: Option<Timestamp>,
    pub hours: Option<u32>,
}

impl NearbyStopsQuery {
    /// Creates a nearby-stop query from a WGS84 point.
    pub fn from_point(point: Point<f64>, radius: f64, limit: usize) -> Self {
        Self {
            lat: point.y(),
            lon: point.x(),
            radius,
            limit,
            from: None,
            hours: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RectQuery {
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
    #[serde(default = "default_rect_limit")]
    pub limit: usize,
    /// Include departing lines; limits the result to [`MAX_RECT_LIMIT_WITH_LINES`].
    #[serde(default)]
    pub lines: bool,
    /// Only the stops for a map with this much detail; all by default.
    pub detail: Option<StopDetail>,
    pub from: Option<Timestamp>,
    pub hours: Option<u32>,
}

impl RectQuery {
    pub fn bounds(&self) -> Bounds {
        Bounds {
            min_lat: self.min_lat,
            min_lon: self.min_lon,
            max_lat: self.max_lat,
            max_lon: self.max_lon,
        }
    }

    pub fn from_rect(rect: Rect<f64>, limit: usize) -> Self {
        Self {
            min_lat: rect.min().y,
            min_lon: rect.min().x,
            max_lat: rect.max().y,
            max_lon: rect.max().x,
            limit,
            lines: false,
            detail: None,
            from: None,
            hours: None,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct DeparturesQuery {
    /// Start of a 24-hour window; defaults to now.
    pub from: Option<Timestamp>,
    /// Instead of `from`: every departure of trips belonging to this operating
    /// day, which runs from 04:00 until trips starting before 04:00 the next
    /// morning (night services included, early-morning ones excluded).
    pub date: Option<Date>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
    /// Comma-separated route IDs to keep.
    pub routes: Option<String>,
    pub direction: Option<u8>,
    /// Only trips that later call at this stop or station.
    pub to: Option<StopId>,
    /// Also return calls where the trip terminates (arrival only).
    #[serde(default)]
    pub include_terminating: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct TripQuery {
    /// Service date for absolute times.
    pub date: Option<Date>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct RouteTripsQuery {
    /// Operating day (see [`DeparturesQuery::date`]); defaults to the current one.
    pub date: Option<Date>,
    pub direction: Option<u8>,
    pub cursor: Option<String>,
    pub limit: Option<usize>,
}

/// A vehicle's day: the trips it has run and those planned for it, by time.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VehicleDay {
    pub vehicle_id: VehicleId,
    pub trips: Vec<VehicleDayTrip>,
}

/// One trip of a vehicle's day. Trips it ran come from its own reports
/// (`driven`), kept for six hours; planned ones from the operator's block,
/// the trips one vehicle is scheduled to run in turn. Not every operator
/// publishes blocks; for those that do not, the plan is learned from which
/// trips vehicles ran in turn on earlier days (`learned`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VehicleDayTrip {
    pub service_date: Date,
    /// The run's realtime ID, e.g. `GVB:19:31484`.
    pub realtime_id: Option<String>,
    /// Absent for runs that are not in the schedule.
    pub trip: Option<TripSummary>,
    pub route: Option<RouteSummary>,
    pub origin: Option<StopRef>,
    pub destination: Option<StopRef>,
    /// Scheduled departure from the first stop and arrival at the last.
    pub departure: Option<Timestamp>,
    pub arrival: Option<Timestamp>,
    /// The same as seconds into the service day, as in the timetable.
    pub departure_seconds: Option<u32>,
    pub arrival_seconds: Option<u32>,
    /// When the vehicle reported being on this trip, if it did.
    pub driven: Option<DrivenSpan>,
    /// Whether the trip is planned for the vehicle: by the operator's
    /// block, or learned (see `learned`).
    pub planned: bool,
    /// Whether the plan for this trip was learned from earlier days rather
    /// than published by the operator; a good guess, not a promise.
    #[serde(default)]
    pub learned: bool,
    /// Whether the vehicle is on this trip now.
    pub current: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct DrivenSpan {
    pub first_report: Timestamp,
    pub last_report: Timestamp,
}

/// Bounds for the live vehicle stream, in WGS84 degrees.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bounds {
    pub min_lat: f64,
    pub min_lon: f64,
    pub max_lat: f64,
    pub max_lon: f64,
}

impl Bounds {
    pub fn contains(&self, latitude: f64, longitude: f64) -> bool {
        (self.min_lat..=self.max_lat).contains(&latitude)
            && (self.min_lon..=self.max_lon).contains(&longitude)
    }

    /// Whether both corners are WGS84 coordinates and the minimums do not
    /// exceed the maximums.
    pub fn is_valid(&self) -> bool {
        let latitude = |value: f64| (-90.0..=90.0).contains(&value);
        let longitude = |value: f64| (-180.0..=180.0).contains(&value);
        latitude(self.min_lat)
            && latitude(self.max_lat)
            && longitude(self.min_lon)
            && longitude(self.max_lon)
            && self.min_lat <= self.max_lat
            && self.min_lon <= self.max_lon
    }

    /// The least bounds with both of these `(latitude, longitude)` places.
    pub fn spanning(one: (f64, f64), other: (f64, f64)) -> Self {
        Self {
            min_lat: one.0.min(other.0),
            min_lon: one.1.min(other.1),
            max_lat: one.0.max(other.0),
            max_lon: one.1.max(other.1),
        }
    }

    /// Whether these bounds and `other` have any place in common.
    pub fn overlaps(&self, other: &Bounds) -> bool {
        self.min_lat <= other.max_lat
            && self.max_lat >= other.min_lat
            && self.min_lon <= other.max_lon
            && self.max_lon >= other.min_lon
    }

    /// Whether `inner` lies wholly within these bounds.
    pub fn covers(&self, inner: &Bounds) -> bool {
        self.min_lat <= inner.min_lat
            && self.min_lon <= inner.min_lon
            && self.max_lat >= inner.max_lat
            && self.max_lon >= inner.max_lon
    }

    /// The area in square degrees, for comparing bounds with each other.
    pub fn area(&self) -> f64 {
        (self.max_lat - self.min_lat) * (self.max_lon - self.min_lon)
    }

    /// These bounds grown by `fraction` of their size on every side, kept
    /// on Earth.
    pub fn expand(&self, fraction: f64) -> Bounds {
        let latitude = (self.max_lat - self.min_lat) * fraction;
        let longitude = (self.max_lon - self.min_lon) * fraction;
        Bounds {
            min_lat: (self.min_lat - latitude).max(-90.0),
            min_lon: (self.min_lon - longitude).max(-180.0),
            max_lat: (self.max_lat + latitude).min(90.0),
            max_lon: (self.max_lon + longitude).min(180.0),
        }
    }
}

/// A message from the client on the `/vehicles/live` WebSocket, as JSON text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveRequest {
    /// Follow the vehicles inside `bounds`. Send again whenever the viewport
    /// changes; the server answers each with a fresh snapshot.
    Subscribe {
        bounds: Bounds,
        /// How much of each vehicle's path before its position to send in
        /// snapshots, as its `trail`; up to [`MAX_TRAIL_SECONDS`]. When not
        /// zero, updates carry how the vehicle got there, as `via`.
        #[serde(default)]
        trail_seconds: u32,
    },
}

/// The longest trails a live subscription can ask for: half an hour.
pub const MAX_TRAIL_SECONDS: u32 = 30 * 60;

/// A past position: `[latitude, longitude, observed_at]` on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Waypoint(pub f64, pub f64, pub Timestamp);

/// A message from the server on the `/vehicles/live` WebSocket, as JSON text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LiveMessage {
    /// Every vehicle currently inside the bounds, or whose trail (as long as
    /// asked for) comes through them. Replaces what the client had; sent
    /// after each subscribe, and again if the client fell behind.
    Snapshot { vehicles: Vec<LivePosition> },
    /// Vehicles that moved, and are inside the bounds or have a trail that
    /// comes through them. Sent as soon as the position report is received.
    Update { vehicles: Vec<LivePosition> },
    /// Vehicles that left the bounds, trail included, or are no longer
    /// tracked.
    Remove { ids: Vec<VehicleId> },
    /// The last request could not be handled; the connection stays open.
    Error { message: String },
}

/// A vehicle's latest position, as pushed on the live stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LivePosition {
    /// The same ID as `/vehicles/{id}`.
    pub id: VehicleId,
    /// Where the vehicle is: on its scheduled route when it reported being
    /// close to it, otherwise as reported.
    pub latitude: f64,
    pub longitude: f64,
    /// Heading of travel in degrees clockwise from north, when known.
    pub bearing: Option<f64>,
    /// When the vehicle reported this position, or was estimated to be here.
    pub observed_at: Timestamp,
    /// The mode of the route the vehicle runs on; trains are always `rail`.
    /// Absent when its run is not in the schedule.
    pub mode: Option<Mode>,
    /// The route's public name, such as `12` or `RS7`; for trains without a
    /// line number, what they are, such as `Intercity`.
    pub line: Option<String>,
    /// Whose route it is, by the name riders know.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    /// The route's colour as hex RGB without `#`, when the operator has one.
    pub color: Option<String>,
    /// In snapshots, when asked for: where the vehicle has been, oldest first
    /// and ending with this position. It starts at or just before the time
    /// asked for, and follows the vehicle's scheduled route where the vehicle
    /// did. Detail too small to see on a map of the bounds is left out.
    /// Empty otherwise.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trail: Vec<Waypoint>,
    /// In updates, when a trail was asked for: what to extend it with. The
    /// corners of the route since the previous position, then this position
    /// moved onto the route. Empty when the vehicle is not on its route; the
    /// trail then goes straight to the position itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub via: Vec<Waypoint>,
    /// Present when the vehicle does not report its position, and this is
    /// where it probably is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated: Option<Estimated>,
}

/// What an estimated position is based on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Estimated {
    pub basis: EstimateBasis,
    /// Whether the line's vehicles are supposed to report live data; absent
    /// when not known. With the basis `timetable`: when true, this trip is
    /// expected to report but has not, so it may not be running.
    pub monitored: Option<bool>,
    /// Seconds behind schedule, as last reported; negative when early.
    pub delay_seconds: Option<i32>,
    /// When something was last reported about the trip.
    pub reported_at: Option<Timestamp>,
    /// The stop it is at or left last, with when it leaves or left.
    pub previous: Option<EstimatedCall>,
    /// The next stop, with when it arrives.
    pub next: Option<EstimatedCall>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EstimateBasis {
    /// Live times: the vehicle is known to run, only not where it is.
    Live,
    /// The timetable alone: nothing was reported about this trip.
    Timetable,
}

/// A stop an estimated vehicle is between, with its expected time there.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EstimatedCall {
    pub stop_id: StopId,
    pub name: String,
    pub at: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_through_readable_path_segments() {
        for (id, segment) in [
            (
                "NL:ARR:ServiceJourney:714540:444:6037#LN:P11557",
                "NL:ARR:ServiceJourney:714540:444:6037~LN:P11557",
            ),
            ("CXX:Hermes Bravo", "CXX:Hermes+Bravo"),
            ("RET:12|3", "RET:12!3"),
            ("a/b?c", "a%2Fb%3Fc"),
            ("odd~!+", "odd%7E%21%2B"),
            ("Café", "Caf%C3%A9"),
            ("NL:S:ut*1@x_y-z.w", "NL:S:ut*1@x_y-z.w"),
        ] {
            assert_eq!(encode_path_segment(id), segment);
            assert_eq!(decode_path_segment(segment).as_deref(), Some(id));
        }
        // Plain percent-encoding works too.
        assert_eq!(decode_path_segment("a%23b%20c").as_deref(), Some("a#b c"));
        assert_eq!(decode_path_segment("bad%2"), None);
    }

    #[test]
    fn identifiers_are_transparent_strings_on_the_wire() {
        let id = StopId::new("stoparea:17843");
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, r#""stoparea:17843""#);
        assert_eq!(serde_json::from_str::<StopId>(&json).unwrap(), id);
    }

    #[test]
    fn enums_use_snake_case_names() {
        assert_eq!(
            serde_json::to_string(&LocationType::BoardingArea).unwrap(),
            r#""boarding_area""#
        );
        assert_eq!(
            serde_json::to_string(&BoardingRule::PhoneAgency).unwrap(),
            r#""phone_agency""#
        );
        assert_eq!(serde_json::to_string(&Mode::Rail).unwrap(), r#""rail""#);
    }

    #[test]
    fn modes_cover_basic_and_extended_route_types() {
        assert_eq!(Mode::from_route_type(2), Mode::Rail);
        assert_eq!(Mode::from_route_type(109), Mode::Rail);
        assert_eq!(Mode::from_route_type(700), Mode::Bus);
        assert_eq!(Mode::from_route_type(900), Mode::Tram);
        assert_eq!(Mode::from_route_type(1000), Mode::Ferry);
        assert_eq!(Mode::from_route_type(1700), Mode::Other);
    }

    #[test]
    fn timestamps_and_dates_use_iso_formats() {
        let query: DeparturesQuery =
            serde_json::from_str(r#"{"from":"2026-10-06T08:00:00+02:00","to":"stoparea:17843"}"#)
                .unwrap();
        assert_eq!(
            query.from.unwrap(),
            "2026-10-06T06:00:00Z".parse::<Timestamp>().unwrap()
        );
        let query: TripQuery = serde_json::from_str(r#"{"date":"2026-10-06"}"#).unwrap();
        assert_eq!(query.date, Some(jiff::civil::date(2026, 10, 6)));
    }

    #[test]
    fn vehicle_ids_split_at_the_last_colon() {
        let id = VehicleId::new("GVB:2090");
        assert_eq!((id.operator(), id.number()), (Some("GVB"), "2090"));
        let id = VehicleId::new("A:B:7");
        assert_eq!((id.operator(), id.number()), (Some("A:B"), "7"));
        let id = VehicleId::new("7");
        assert_eq!((id.operator(), id.number()), (None, "7"));
    }

    #[test]
    fn bounds_grow_and_cover() {
        let view = Bounds {
            min_lat: 52.0,
            min_lon: 5.0,
            max_lat: 52.1,
            max_lon: 5.2,
        };
        let bounds = view.expand(0.5);
        assert!(bounds.covers(&view));
        assert!(!view.covers(&bounds));
        assert!((bounds.area() / view.area() - 4.0).abs() < 1e-9);
        let world = Bounds {
            min_lat: -80.0,
            min_lon: -170.0,
            max_lat: 80.0,
            max_lon: 170.0,
        }
        .expand(0.5);
        assert_eq!((world.min_lat, world.max_lon), (-90.0, 180.0));
    }

    #[test]
    fn shapes_convert_to_a_line_string() {
        let shape = TripShape {
            shape_id: "s".into(),
            coordinates: vec![[5.0, 52.0], [6.0, 53.0]],
            distances: None,
        };
        assert_eq!(
            shape.line_string(),
            LineString::from(vec![(5.0, 52.0), (6.0, 53.0)])
        );
    }
}
