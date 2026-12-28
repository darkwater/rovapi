//! Operator timetables in NeTEx (Dutch profile, "NeTEx NL / BISON") for bus,
//! tram, metro and ferry, as published on the NDOV loket.
//!
//! The parser streams the XML and returns plain structures. Stop times are
//! not stored in the files, so they are computed here: the first stop departs
//! at the journey's `DepartureTime` (plus `DepartureDayOffset` days), and the
//! run times of the journey's `TimeDemandType` are accumulated along the
//! pattern's timing links, with its wait times added at the stops they name.
//! A journey that lists `passingTimes` is used as given instead.
//!
//! Operating days come from the journey's `AvailabilityCondition`s: the
//! `ValidDayBits` string marks the available days from the condition's
//! `FromDate`, and conditions with `IsAvailable=false` remove days again.
//! Those bits already include holiday and exception handling, so the
//! journey's `DayType`s (a day of week, or explicit dates) are only used when
//! a journey has no availability condition at all; they would wrongly remove
//! days where a holiday follows a different weekday timetable.

mod resolve;
mod scan;
mod xml;

use std::{fmt, io::BufRead};

use jiff::Timestamp;

use crate::{
    geo::{LatLon, PathPoint},
    sources::days::{DateRange, DaySet, DaySetId, DaySets},
};

use xml::{Flow, scan as scan_xml};

/// An error while reading a NeTEx file.
#[derive(Debug)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NeTEx: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

/// When a file was published and which days it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetexHeader {
    /// The `PublicationTimestamp`. Timestamps without a zone are taken as
    /// Europe/Amsterdam local time.
    pub publication: Timestamp,
    /// The days the timetable is valid for.
    pub validity: DateRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Operator {
    /// The data owner code from the id (`NL:GVB:Operator:GVB` is `GVB`).
    pub data_owner_code: String,
    pub name: String,
    pub url: Option<String>,
    pub phone: Option<String>,
}

/// A brand lines are marketed under, such as U-OV or RRReis, which can
/// differ from the operator running them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Brand {
    /// The NeTEx id, such as `NL:CXX:Branding:UOV`.
    pub id: String,
    pub name: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Bus,
    Tram,
    Metro,
    Ferry,
    Rail,
    /// Anything else (`all`, `unknown`, coach, cableway, ...).
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// The NeTEx id, such as `NL:GVB:Line:19`.
    pub id: String,
    /// The data owner code from the id.
    pub data_owner_code: String,
    pub line_planning_number: Option<String>,
    pub public_code: Option<String>,
    pub name: String,
    pub mode: Mode,
    /// Hex `RRGGBB`.
    pub colour: Option<String>,
    /// Hex `RRGGBB`.
    pub text_colour: Option<String>,
    /// Whether it only runs when booked.
    pub on_demand: bool,
    /// Whether its vehicles are supposed to report live data.
    pub monitored: Option<bool>,
    /// The id of the line's brand, if it has one.
    pub brand: Option<String>,
    /// Whether the line is accessible with a wheelchair, where it says.
    pub wheelchair_accessible: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct StopPoint {
    /// The NeTEx id, such as `NL:GVB:ScheduledStopPoint:07001`.
    pub id: String,
    /// The `UserStopCode` private code.
    pub user_stop_code: Option<String>,
    pub name: String,
    /// Converted from RD New.
    pub position: Option<LatLon>,
    /// The CHB quay code (`NL:Q:30007007`) from the stop assignment.
    pub quay_code: Option<String>,
}

/// A line geometry, one per route.
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    /// The NeTEx route id.
    pub id: String,
    pub points: Vec<PathPoint>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// The id of a [`StopPoint`].
    pub stop_point: String,
    /// Seconds since the start of the operating day; may exceed 86400. `None`
    /// at the first point of the pattern.
    pub arrival: Option<u32>,
    /// Same scale as `arrival`. `None` at the last point of the pattern.
    pub departure: Option<u32>,
    pub boarding: bool,
    pub alighting: bool,
    /// Whether a vehicle that is early waits here for its departure time.
    /// `None` where the timetable does not mark such stops at all.
    pub waits: Option<bool>,
    /// Metres along the journey's shape.
    pub distance: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Journey {
    /// The NeTEx id, such as `NL:GVB:ServiceJourney:4-16695-5192574`.
    pub id: String,
    /// The id of a [`Line`].
    pub line: String,
    pub journey_number: u32,
    /// 0 for outbound, 1 for inbound.
    pub direction: Option<u8>,
    pub headsign: Option<String>,
    /// The operating days, in [`NetexTimetable::day_sets`].
    pub days: DaySetId,
    /// Passenger stops only; timing points only add to the running time.
    pub calls: Vec<Call>,
    /// The id of a [`Shape`] (the journey's route).
    pub shape: Option<String>,
    /// The id of the vehicle block (duty) the journey belongs to.
    pub block: Option<String>,
    pub wheelchair_accessible: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NetexTimetable {
    pub header: NetexHeader,
    pub operators: Vec<Operator>,
    pub brands: Vec<Brand>,
    pub lines: Vec<Line>,
    pub stop_points: Vec<StopPoint>,
    pub shapes: Vec<Shape>,
    pub journeys: Vec<Journey>,
    /// The distinct sets of operating days journeys refer to.
    pub day_sets: DaySets,
}

impl NetexTimetable {
    /// The days `journey` runs.
    pub fn days(&self, journey: &Journey) -> &DaySet {
        &self.day_sets[journey.days]
    }
}

/// Reads the publication time and validity period, stopping as soon as both
/// are known.
pub fn read_header(reader: impl BufRead) -> Result<NetexHeader, ParseError> {
    let mut header = scan::HeaderBuilder::default();
    scan_xml(reader, |node| {
        header.record(&node);
        if header.complete() {
            Flow::Stop
        } else {
            Flow::Continue
        }
    })?;
    header.finish()
}

/// Reads a whole file.
pub fn parse(reader: impl BufRead) -> Result<NetexTimetable, ParseError> {
    let mut raw = scan::Collected::default();
    scan_xml(reader, |node| {
        raw.record(node);
        Flow::Continue
    })?;
    resolve::resolve(raw)
}

#[cfg(test)]
mod tests;
