//! Turns scanned records into raw tables that [`super::resolve`] joins.

use std::collections::HashMap;

use jiff::{Timestamp, civil::Date};

use super::{Mode, NetexHeader, Operator, ParseError, StopPoint, xml::Node};
use crate::{
    geo::Rd,
    sources::days::{DateRange, DaySet},
};

/// The first stop of a pattern, or a timing point passed on the way.
#[derive(Debug)]
pub(super) struct PatternPoint {
    pub id: String,
    /// A `ScheduledStopPoint` or `TimingPoint` id.
    pub point_ref: String,
    pub link: Option<String>,
    pub is_stop: bool,
    pub access: Access,
    /// Whether vehicles that are early wait here for their departure time.
    pub waits: bool,
}

/// Whether riders may board and alight at a stop, where the data says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Access {
    pub boarding: Option<bool>,
    pub alighting: Option<bool>,
}

impl Access {
    /// The `ForBoarding` and `ForAlighting` of a node.
    fn of(node: &Node) -> Self {
        Self {
            boarding: node.text_of("ForBoarding").and_then(parse_bool),
            alighting: node.text_of("ForAlighting").and_then(parse_bool),
        }
    }

    /// This access, with what it leaves open taken from `fallback`.
    pub fn or(self, fallback: Self) -> Self {
        Self {
            boarding: self.boarding.or(fallback.boarding),
            alighting: self.alighting.or(fallback.alighting),
        }
    }

    /// Whether riders may board and alight: yes, unless the data says no.
    pub fn resolve(self) -> (bool, bool) {
        (
            self.boarding.unwrap_or(true),
            self.alighting.unwrap_or(true),
        )
    }
}

#[derive(Debug, Default)]
pub(super) struct Pattern {
    pub route: Option<String>,
    pub direction: Option<u8>,
    pub destination: Option<String>,
    pub points: Vec<PatternPoint>,
}

#[derive(Debug, Default)]
pub(super) struct Route {
    pub line: Option<String>,
    pub direction: Option<u8>,
    /// The route points in order, with the route link leaving each.
    pub points: Vec<(String, Option<String>)>,
}

#[derive(Debug)]
pub(super) struct RouteLink {
    pub geometry: Vec<Rd>,
    pub distance: Option<f64>,
    pub from: Option<String>,
    pub to: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct TimeDemand {
    /// Seconds per timing link.
    pub runs: HashMap<String, f64>,
    /// Seconds per stop or timing point.
    pub waits: HashMap<String, f64>,
}

#[derive(Debug)]
pub(super) struct Condition {
    pub available: bool,
    /// The days marked in `ValidDayBits`.
    pub days: DaySet,
}

#[derive(Debug, Default)]
pub(super) struct DayTypeDef {
    /// Bit 0 is Monday.
    pub days_of_week: Option<u8>,
    /// Assigned dates, and whether the day type is available on each.
    pub dates: Vec<(Date, bool)>,
}

impl DayTypeDef {
    /// The days this day type stands for within `validity`: its available
    /// dates, or else every day; on its days of the week, less its
    /// unavailable dates. `None` when it says nothing about days at all.
    pub fn days(&self, validity: DateRange) -> Option<DaySet> {
        let dates = |available: bool| -> DaySet {
            self.dates
                .iter()
                .filter(|(_, is_available)| *is_available == available)
                .map(|(date, _)| *date)
                .collect()
        };
        let (available, unavailable) = (dates(true), dates(false));
        let mut days = if !available.is_empty() {
            available
        } else if self.days_of_week.is_some() || !unavailable.is_empty() {
            validity.days().collect()
        } else {
            return None;
        };
        if let Some(mask) = self.days_of_week {
            days.retain_weekdays(mask);
        }
        Some(days.difference(&unavailable))
    }
}

#[derive(Debug)]
pub(super) struct Passing {
    pub pattern_point: Option<String>,
    pub arrival: Option<u32>,
    pub departure: Option<u32>,
}

#[derive(Debug)]
pub(super) struct RawJourney {
    pub id: String,
    pub number: u32,
    /// Seconds since the start of the operating day, including the day offset.
    pub departure: u32,
    pub pattern: String,
    pub time_demand: Option<String>,
    pub conditions: Vec<String>,
    pub day_types: Vec<String>,
    pub vehicle_type: Option<String>,
    pub direction: Option<u8>,
    pub destination: Option<String>,
    pub passing: Vec<Passing>,
}

#[derive(Default)]
pub(super) struct Collected {
    pub header: HeaderBuilder,
    pub operators: Vec<Operator>,
    pub brands: Vec<super::Brand>,
    pub lines: Vec<super::Line>,
    pub stops: Vec<StopPoint>,
    pub stop_access: HashMap<String, Access>,
    pub quays: HashMap<String, String>,
    pub destinations: HashMap<String, String>,
    pub routes: HashMap<String, Route>,
    pub route_links: HashMap<String, RouteLink>,
    pub route_points: HashMap<String, Rd>,
    pub patterns: HashMap<String, Pattern>,
    pub time_demands: HashMap<String, TimeDemand>,
    pub conditions: HashMap<String, Condition>,
    pub day_types: HashMap<String, DayTypeDef>,
    pub vehicle_access: HashMap<String, Option<bool>>,
    pub journeys: Vec<RawJourney>,
    /// Journey id to block id.
    pub blocks: HashMap<String, String>,
}

#[derive(Default)]
pub(super) struct HeaderBuilder {
    publication: Option<Timestamp>,
    validity: Option<DateRange>,
}

impl HeaderBuilder {
    pub fn record(&mut self, node: &Node) {
        match node.name.as_str() {
            "PublicationTimestamp" if self.publication.is_none() => {
                self.publication = parse_timestamp(&node.text);
            }
            "ValidBetween" if self.validity.is_none() => {
                if let (Some(from), Some(to)) = (
                    node.text_of("FromDate").and_then(parse_date),
                    node.text_of("ToDate").and_then(parse_date),
                ) {
                    self.validity = Some(DateRange::new(from, to));
                }
            }
            _ => {}
        }
    }

    pub fn complete(&self) -> bool {
        self.publication.is_some() && self.validity.is_some()
    }

    pub fn finish(&self) -> Result<NetexHeader, ParseError> {
        let publication = self
            .publication
            .ok_or_else(|| ParseError("no valid PublicationTimestamp".into()))?;
        let validity = self
            .validity
            .ok_or_else(|| ParseError("no valid ValidBetween".into()))?;
        Ok(NetexHeader {
            publication,
            validity,
        })
    }
}

/// Parses an ISO date or date time, keeping the date part.
pub(super) fn parse_date(text: &str) -> Option<Date> {
    text.get(..10)?.parse().ok()
}

use crate::dutch_time::parse_timestamp;

/// Parses an ISO 8601 duration such as `PT1M35.4S` into seconds.
pub(super) fn parse_duration(text: &str) -> Option<f64> {
    let rest = text.trim().strip_prefix('P')?;
    let mut seconds = 0.0;
    let mut in_time = false;
    let mut number = String::new();
    for c in rest.chars() {
        match c {
            'T' => in_time = true,
            '0'..='9' | '.' => number.push(c),
            unit => {
                let value: f64 = number.parse().ok()?;
                number.clear();
                seconds += value
                    * match (in_time, unit) {
                        (false, 'D') => 86_400.0,
                        (true, 'H') => 3_600.0,
                        (true, 'M') => 60.0,
                        (true, 'S') => 1.0,
                        _ => return None,
                    };
            }
        }
    }
    number.is_empty().then_some(seconds)
}

/// Parses `HH:MM:SS` (any fraction or zone is ignored) into seconds.
fn parse_time(text: &str) -> Option<u32> {
    let mut parts = text.get(..8)?.split(':');
    let h: u32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let s: u32 = parts.next()?.parse().ok()?;
    Some(h * 3600 + m * 60 + s)
}

fn parse_bool(text: &str) -> Option<bool> {
    match text.trim() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

/// `NL:GVB:Line:19` becomes `GVB`.
fn data_owner(id: &str) -> String {
    let mut parts = id.split(':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(_), Some(owner), Some(_)) => owner.to_string(),
        _ => String::new(),
    }
}

fn private_code<'a>(node: &'a Node, kind: &str) -> Option<&'a str> {
    node.child("privateCodes")?
        .children_named("PrivateCode")
        .find(|c| c.kind == kind)
        .map(|c| c.text.as_str())
        .filter(|t| !t.is_empty())
}

fn direction(text: Option<&str>) -> Option<u8> {
    match text? {
        "outbound" => Some(0),
        "inbound" => Some(1),
        _ => None,
    }
}

fn mode(text: Option<&str>) -> Mode {
    match text {
        Some("bus") | Some("trolleyBus") => Mode::Bus,
        Some("tram") => Mode::Tram,
        Some("metro") => Mode::Metro,
        Some("water") => Mode::Ferry,
        Some("rail") => Mode::Rail,
        _ => Mode::Other,
    }
}

fn days_of_week(text: &str) -> u8 {
    const NAMES: [&str; 7] = [
        "Monday",
        "Tuesday",
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
    ];
    let mut mask = 0;
    for word in text.split_whitespace() {
        match word {
            "Weekdays" => mask |= 0b001_1111,
            "Weekend" => mask |= 0b110_0000,
            "EveryDay" => mask |= 0b111_1111,
            _ => {
                if let Some(i) = NAMES.iter().position(|n| *n == word) {
                    mask |= 1 << i;
                }
            }
        }
    }
    mask
}

fn rd_pos(text: &str) -> Option<Rd> {
    let mut it = text.split_whitespace();
    Some(Rd::new(it.next()?.parse().ok()?, it.next()?.parse().ok()?))
}

fn pos_list(text: &str) -> Vec<Rd> {
    let mut it = text.split_whitespace().map(|v| v.parse::<f64>());
    let mut out = Vec::new();
    while let (Some(Ok(x)), Some(Ok(y))) = (it.next(), it.next()) {
        out.push(Rd::new(x, y));
    }
    out
}

fn quay_code(reference: &str) -> Option<String> {
    reference
        .strip_prefix("NL:CHB:Quay:")
        .filter(|rest| !rest.is_empty())
        .map(|rest| format!("NL:Q:{rest}"))
}

impl Collected {
    pub fn record(&mut self, node: Node) {
        self.header.record(&node);
        match node.name.as_str() {
            "Operator" => self.operator(&node),
            "Branding" => {
                if let Some(name) = node.text_of("Name").or_else(|| node.text_of("ShortName"))
                    && !node.id.is_empty()
                {
                    self.brands.push(super::Brand {
                        id: node.id.clone(),
                        name: name.trim().to_owned(),
                        url: node.text_of("Url").map(|url| url.trim().to_owned()),
                    });
                }
            }
            "Line" => self.line(&node),
            "ScheduledStopPoint" => self.stop(&node),
            "PassengerStopAssignment" => {
                if let (Some(stop), Some(quay)) = (
                    node.ref_of("ScheduledStopPointRef"),
                    node.ref_of("QuayRef").and_then(quay_code),
                ) {
                    self.quays.entry(stop.to_string()).or_insert(quay);
                }
            }
            "DestinationDisplay" => {
                let text = node
                    .text_of("FrontText")
                    .or_else(|| node.text_of("Name"))
                    .or_else(|| node.text_of("SideText"));
                if let Some(text) = text {
                    self.destinations.insert(node.id.clone(), text.to_string());
                }
            }
            "Route" => self.route(node),
            "RouteLink" => self.route_link(&node),
            "RoutePoint" => {
                if let Some(pos) = node
                    .path(&["Location", "pos"])
                    .and_then(|p| rd_pos(&p.text))
                {
                    self.route_points.insert(node.id.clone(), pos);
                }
            }
            "ServiceJourneyPattern" => self.pattern(&node),
            "TimeDemandType" => self.time_demand(&node),
            "AvailabilityCondition" => self.condition(&node),
            "DayType" => {
                let mask = node
                    .child("properties")
                    .into_iter()
                    .flat_map(|p| p.children_named("PropertyOfDay"))
                    .filter_map(|p| p.text_of("DaysOfWeek"))
                    .fold(None, |acc: Option<u8>, t| {
                        Some(acc.unwrap_or(0) | days_of_week(t))
                    });
                self.day_types.entry(node.id).or_default().days_of_week = mask;
            }
            "DayTypeAssignment" => {
                if let (Some(date), Some(day_type)) = (
                    node.text_of("Date").and_then(parse_date),
                    node.ref_of("DayTypeRef"),
                ) {
                    let available = node
                        .text_of("IsAvailable")
                        .and_then(parse_bool)
                        .unwrap_or(true);
                    self.day_types
                        .entry(day_type.to_string())
                        .or_default()
                        .dates
                        .push((date, available));
                } else {
                    tracing::debug!(id = node.id, "skipping DayTypeAssignment without a date");
                }
            }
            "ServiceJourney" => self.journey(&node),
            "Block" => {
                if let Some(journeys) = node.child("journeys") {
                    for j in journeys.children_named("ServiceJourneyRef") {
                        self.blocks
                            .entry(j.reference.clone())
                            .or_insert_with(|| node.id.clone());
                    }
                }
            }
            "VehicleType" => {
                let low = node.text_of("LowFloor").and_then(parse_bool);
                let lift = node.text_of("HasLiftOrRamp").and_then(parse_bool);
                let access = match (low, lift) {
                    (None, None) => None,
                    (a, b) => Some(a == Some(true) || b == Some(true)),
                };
                self.vehicle_access.insert(node.id, access);
            }
            _ => {}
        }
    }

    fn operator(&mut self, node: &Node) {
        let Some(name) = node.text_of("Name").or_else(|| node.text_of("ShortName")) else {
            return;
        };
        let contact = node
            .child("CustomerServiceContactDetails")
            .or_else(|| node.child("ContactDetails"));
        let get = |tag: &str| {
            contact
                .and_then(|c| c.text_of(tag))
                .map(ToString::to_string)
        };
        self.operators.push(Operator {
            data_owner_code: data_owner(&node.id),
            name: name.to_string(),
            url: get("Url"),
            phone: get("Phone"),
        });
    }

    fn line(&mut self, node: &Node) {
        if node.id.is_empty() {
            return;
        }
        let presentation = node.child("Presentation");
        let colour = |tag: &str| {
            presentation
                .and_then(|p| p.text_of(tag))
                .map(|c| c.trim_start_matches('#').to_ascii_uppercase())
        };
        self.lines.push(super::Line {
            id: node.id.clone(),
            data_owner_code: data_owner(&node.id),
            line_planning_number: private_code(node, "LinePlanningNumber").map(Into::into),
            public_code: node.text_of("PublicCode").map(Into::into),
            name: node
                .text_of("Name")
                .or_else(|| node.text_of("ShortName"))
                .unwrap_or_default()
                .to_string(),
            mode: mode(node.text_of("TransportMode")),
            colour: colour("Colour"),
            text_colour: colour("TextColour"),
            on_demand: node
                .ref_of("TypeOfServiceRef")
                .is_some_and(|service| service.ends_with(":Flex")),
            monitored: node.text_of("Monitored").and_then(parse_bool),
            brand: node.ref_of("BrandingRef").map(ToString::to_string),
            wheelchair_accessible: node
                .path(&["AccessibilityAssessment", "MobilityImpairedAccess"])
                .and_then(|n| parse_bool(&n.text)),
        });
    }

    fn stop(&mut self, node: &Node) {
        let position = node
            .path(&["Location", "pos"])
            .and_then(|p| rd_pos(&p.text))
            .map(Rd::to_wgs84);
        self.stop_access.insert(node.id.clone(), Access::of(node));
        self.stops.push(StopPoint {
            id: node.id.clone(),
            user_stop_code: private_code(node, "UserStopCode").map(Into::into),
            name: node.text_of("Name").unwrap_or_default().to_string(),
            position,
            quay_code: None,
        });
    }

    fn route(&mut self, node: Node) {
        let mut route = Route {
            line: node.ref_of("LineRef").map(Into::into),
            direction: direction(node.text_of("DirectionType")),
            points: Vec::new(),
        };
        if let Some(points) = node.child("pointsInSequence") {
            for p in points.children_named("PointOnRoute") {
                if let Some(point) = p.ref_of("RoutePointRef") {
                    route.points.push((
                        point.to_string(),
                        p.ref_of("OnwardRouteLinkRef").map(Into::into),
                    ));
                }
            }
        }
        self.routes.insert(node.id, route);
    }

    fn route_link(&mut self, node: &Node) {
        let geometry = node
            .path(&["LineString", "posList"])
            .map(|p| pos_list(&p.text))
            .unwrap_or_default();
        self.route_links.insert(
            node.id.clone(),
            RouteLink {
                geometry,
                distance: node.text_of("Distance").and_then(|d| d.parse().ok()),
                from: node.ref_of("FromPointRef").map(Into::into),
                to: node.ref_of("ToPointRef").map(Into::into),
            },
        );
    }

    fn pattern(&mut self, node: &Node) {
        let mut pattern = Pattern {
            route: node.ref_of("RouteRef").map(Into::into),
            direction: direction(node.text_of("DirectionType")),
            destination: node.ref_of("DestinationDisplayRef").map(Into::into),
            points: Vec::new(),
        };
        if let Some(points) = node.child("pointsInSequence") {
            for p in &points.children {
                let (is_stop, reference) = match p.name.as_str() {
                    "StopPointInJourneyPattern" => (true, p.ref_of("ScheduledStopPointRef")),
                    "TimingPointInJourneyPattern" => (false, p.ref_of("TimingPointRef")),
                    _ => continue,
                };
                let Some(reference) = reference else {
                    tracing::debug!(id = p.id, "pattern point without a reference");
                    continue;
                };
                if pattern.destination.is_none() {
                    pattern.destination = p.ref_of("DestinationDisplayRef").map(Into::into);
                }
                pattern.points.push(PatternPoint {
                    id: p.id.clone(),
                    point_ref: reference.to_string(),
                    link: p.ref_of("OnwardTimingLinkRef").map(Into::into),
                    is_stop,
                    access: Access::of(p),
                    waits: p.text_of("IsWaitPoint").and_then(parse_bool) == Some(true),
                });
            }
        }
        self.patterns.insert(node.id.clone(), pattern);
    }

    fn time_demand(&mut self, node: &Node) {
        let mut tdt = TimeDemand::default();
        if let Some(runs) = node.child("runTimes") {
            for r in runs.children_named("JourneyRunTime") {
                match (
                    r.ref_of("TimingLinkRef"),
                    r.text_of("RunTime").and_then(parse_duration),
                ) {
                    (Some(link), Some(secs)) => {
                        tdt.runs.insert(link.to_string(), secs);
                    }
                    _ => tracing::debug!(id = r.id, "skipping malformed JourneyRunTime"),
                }
            }
        }
        if let Some(waits) = node.child("waitTimes") {
            for w in waits.children_named("JourneyWaitTime") {
                let point = w
                    .ref_of("ScheduledStopPointRef")
                    .or_else(|| w.ref_of("TimingPointRef"));
                match (point, w.text_of("WaitTime").and_then(parse_duration)) {
                    (Some(point), Some(secs)) => {
                        tdt.waits.insert(point.to_string(), secs);
                    }
                    _ => tracing::debug!(id = w.id, "skipping malformed JourneyWaitTime"),
                }
            }
        }
        self.time_demands.insert(node.id.clone(), tdt);
    }

    fn condition(&mut self, node: &Node) {
        let (Some(from), Some(bits)) = (
            node.text_of("FromDate").and_then(parse_date),
            node.text_of("ValidDayBits"),
        ) else {
            tracing::debug!(id = node.id, "skipping AvailabilityCondition without bits");
            return;
        };
        let available = node
            .text_of("IsAvailable")
            .and_then(parse_bool)
            .unwrap_or(true);
        let days = DaySet::from_bits(from, bits.as_bytes());
        self.conditions
            .insert(node.id.clone(), Condition { available, days });
    }

    fn journey(&mut self, node: &Node) {
        let Some(departure) = node.text_of("DepartureTime").and_then(parse_time) else {
            tracing::debug!(id = node.id, "skipping journey without DepartureTime");
            return;
        };
        let Some(pattern) = node.ref_of("ServiceJourneyPatternRef") else {
            tracing::debug!(id = node.id, "skipping journey without a pattern");
            return;
        };
        let offset: u32 = node
            .text_of("DepartureDayOffset")
            .and_then(|o| o.parse().ok())
            .unwrap_or(0);
        let passing = node
            .child("passingTimes")
            .into_iter()
            .flat_map(|p| p.children_named("TimetabledPassingTime"))
            .map(|p| {
                let time = |tag: &str, off: &str| {
                    let base = p.text_of(tag).and_then(parse_time)?;
                    let days: u32 = p.text_of(off).and_then(|o| o.parse().ok()).unwrap_or(0);
                    Some(base + days * 86_400)
                };
                Passing {
                    pattern_point: p
                        .ref_of("StopPointInJourneyPatternRef")
                        .or_else(|| p.ref_of("TimingPointInJourneyPatternRef"))
                        .map(Into::into),
                    arrival: time("ArrivalTime", "ArrivalDayOffset"),
                    departure: time("DepartureTime", "DepartureDayOffset"),
                }
            })
            .collect();
        let number = private_code(node, "JourneyNumber")
            .and_then(|n| n.parse().ok())
            .unwrap_or(0);
        let refs = |container: &str, tag: &str| -> Vec<String> {
            node.child(container)
                .into_iter()
                .flat_map(|c| c.children_named(tag))
                .map(|r| r.reference.clone())
                .collect()
        };
        self.journeys.push(RawJourney {
            id: node.id.clone(),
            number,
            departure: departure + offset * 86_400,
            pattern: pattern.to_string(),
            time_demand: node.ref_of("TimeDemandTypeRef").map(Into::into),
            conditions: refs("validityConditions", "AvailabilityConditionRef"),
            day_types: refs("dayTypes", "DayTypeRef"),
            vehicle_type: node.ref_of("VehicleTypeRef").map(Into::into),
            direction: direction(node.text_of("DirectionType")),
            destination: node.ref_of("DestinationDisplayRef").map(Into::into),
            passing,
        });
    }
}
