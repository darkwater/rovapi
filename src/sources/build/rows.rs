//! The rows of the GTFS tables the builder writes.
//!
//! Each table has its own row type whose field names are the column names,
//! so a value can't end up in the wrong column and the header can't drift
//! from the rows. How values are written (six decimals for coordinates, a
//! tenth of a metre for distances, GTFS's tristate booleans) lives here
//! rather than at every row. The importer reads the same columns into the
//! types in [`crate::gtfs`]; the builder's tests read every table back
//! through them.

use std::{
    collections::HashSet, fmt::Display, fs::File, io::BufWriter, marker::PhantomData, path::Path,
};

use jiff::civil::Date;
use serde::{Serialize, Serializer};

use super::BuildError;
use crate::gtfs::GtfsTime;

/// A row of one GTFS file.
///
/// `Default` only serves to name the columns, so that a table without rows
/// still has its header.
pub(super) trait Row: Serialize + Default {
    const FILE: &'static str;
}

/// One CSV table being written.
pub(super) struct Table<R> {
    writer: csv::Writer<BufWriter<File>>,
    rows: PhantomData<fn(&R)>,
}

impl<R: Row> Table<R> {
    pub fn create(directory: &Path) -> Result<Self, BuildError> {
        let file = BufWriter::new(File::create(directory.join(R::FILE))?);
        let mut writer = csv::WriterBuilder::new()
            .has_headers(false)
            .from_writer(file);
        writer.write_record(&header::<R>()?)?;
        Ok(Self {
            writer,
            rows: PhantomData,
        })
    }

    pub fn push(&mut self, row: &R) -> Result<(), BuildError> {
        self.writer.serialize(row)?;
        Ok(())
    }

    /// Flushes the table and returns its file name.
    pub fn finish(mut self) -> Result<&'static str, BuildError> {
        self.writer.flush()?;
        Ok(R::FILE)
    }
}

/// A table of rows identified by an id, each written once however often it
/// is asked for (an agency or route used by many trips).
pub(super) struct OnceTable<R> {
    table: Table<R>,
    written: HashSet<String>,
}

impl<R: Row> OnceTable<R> {
    pub fn create(directory: &Path) -> Result<Self, BuildError> {
        Ok(Self {
            table: Table::create(directory)?,
            written: HashSet::new(),
        })
    }

    pub fn contains(&self, id: &str) -> bool {
        self.written.contains(id)
    }

    /// Writes the row for `id` unless it was written before. Returns whether
    /// it wrote one.
    pub fn push_once(&mut self, id: &str, row: impl FnOnce() -> R) -> Result<bool, BuildError> {
        if self.written.contains(id) {
            return Ok(false);
        }
        self.table.push(&row())?;
        self.written.insert(id.to_owned());
        Ok(true)
    }

    pub fn finish(self) -> Result<&'static str, BuildError> {
        self.table.finish()
    }
}

/// Ids handed out so far, for sources whose ids may repeat across files.
#[derive(Default)]
pub(super) struct UniqueIds(HashSet<String>);

impl UniqueIds {
    /// `id`, or `{id}@{file_index}` when an earlier file already used it
    /// (overlapping publications of one dataset reuse their ids).
    pub fn unique(&mut self, id: &str, file_index: usize) -> String {
        let id = if self.0.contains(id) {
            format!("{id}@{file_index}")
        } else {
            id.to_owned()
        };
        self.0.insert(id.clone());
        id
    }
}

/// The column names of `R`, as csv derives them from its fields.
fn header<R: Row>() -> Result<csv::StringRecord, BuildError> {
    let mut sample = csv::Writer::from_writer(Vec::new());
    sample.serialize(R::default())?;
    let bytes = sample
        .into_inner()
        .map_err(|error| BuildError(error.to_string()))?;
    Ok(csv::Reader::from_reader(&bytes[..]).headers()?.clone())
}

#[derive(Debug, Default, Serialize)]
pub(super) struct AgencyRow {
    pub agency_id: String,
    pub agency_name: String,
    pub agency_url: String,
    pub agency_timezone: &'static str,
    pub agency_phone: Option<String>,
}

impl Row for AgencyRow {
    const FILE: &'static str = "agency.txt";
}

#[derive(Debug, Default, Serialize)]
pub(super) struct RouteRow {
    pub route_id: String,
    pub agency_id: String,
    pub route_short_name: Option<String>,
    pub route_long_name: Option<String>,
    pub route_type: u16,
    pub route_color: Option<String>,
    pub route_text_color: Option<String>,
    /// Our extension: 1 when it only runs when booked.
    pub on_demand: u8,
    /// Our extension: whether its vehicles are supposed to report live data;
    /// empty when not known.
    pub monitored: Option<u8>,
}

impl Row for RouteRow {
    const FILE: &'static str = "routes.txt";
}

#[derive(Debug, Default, Serialize)]
pub(super) struct TripRow {
    pub route_id: String,
    pub service_id: String,
    pub trip_id: String,
    pub realtime_trip_id: String,
    pub trip_headsign: Option<String>,
    pub trip_short_name: u32,
    pub trip_long_name: Option<String>,
    pub direction_id: Option<u8>,
    pub block_id: Option<String>,
    pub shape_id: Option<String>,
    #[serde(rename = "wheelchair_accessible", serialize_with = "tristate")]
    pub wheelchair: Option<bool>,
}

impl Row for TripRow {
    const FILE: &'static str = "trips.txt";
}

#[derive(Debug, Default, Serialize)]
pub(super) struct StopTimeRow {
    pub trip_id: String,
    #[serde(serialize_with = "optional_display")]
    pub arrival_time: Option<GtfsTime>,
    #[serde(serialize_with = "optional_display")]
    pub departure_time: Option<GtfsTime>,
    pub stop_id: String,
    pub stop_sequence: u32,
    /// Whether riders can board here.
    #[serde(rename = "pickup_type", serialize_with = "regular_or_none")]
    pub pickup: bool,
    /// Whether riders can alight here.
    #[serde(rename = "drop_off_type", serialize_with = "regular_or_none")]
    pub drop_off: bool,
    /// Whether a vehicle that is early waits here, if known.
    #[serde(rename = "timepoint", serialize_with = "one_or_zero")]
    pub waits: Option<bool>,
    pub shape_dist_traveled: Option<Metres>,
}

impl Row for StopTimeRow {
    const FILE: &'static str = "stop_times.txt";
}

#[derive(Debug, Default, Serialize)]
pub(super) struct ShapePointRow {
    pub shape_id: String,
    pub shape_pt_lat: Coordinate,
    pub shape_pt_lon: Coordinate,
    pub shape_pt_sequence: u32,
    pub shape_dist_traveled: Metres,
}

impl Row for ShapePointRow {
    const FILE: &'static str = "shapes.txt";
}

/// A day a service runs, as an addition in `calendar_dates.txt`.
#[derive(Debug, Default, Serialize)]
pub(super) struct CalendarDateRow {
    pub service_id: String,
    #[serde(serialize_with = "compact_date")]
    pub date: Date,
    pub exception_type: u8,
}

impl CalendarDateRow {
    /// GTFS `exception_type` for a day the service runs.
    pub const ADDED: u8 = 1;
}

impl Row for CalendarDateRow {
    const FILE: &'static str = "calendar_dates.txt";
}

#[derive(Debug, Default, Serialize)]
pub(super) struct StopCodeRow {
    pub stop_id: String,
    pub data_owner: String,
    pub user_stop_code: String,
}

impl Row for StopCodeRow {
    const FILE: &'static str = "stop_codes.txt";
}

#[derive(Debug, Default, Serialize)]
pub(super) struct TrainNumberRow {
    pub trip_id: String,
    pub train_number: u32,
    pub first_stop_sequence: u32,
    pub last_stop_sequence: u32,
}

impl Row for TrainNumberRow {
    const FILE: &'static str = "train_numbers.txt";
}

#[derive(Debug, Default, Serialize)]
pub(super) struct StopRow {
    pub stop_id: String,
    pub stop_name: String,
    pub stop_lat: Option<Coordinate>,
    pub stop_lon: Option<Coordinate>,
    pub location_type: u8,
    pub parent_station: Option<String>,
    pub platform_code: Option<String>,
    #[serde(rename = "wheelchair_boarding", serialize_with = "tristate")]
    pub wheelchair: Option<bool>,
    pub compass_direction: Option<Degrees>,
    pub stop_town: Option<String>,
}

impl Row for StopRow {
    const FILE: &'static str = "stops.txt";
}

#[derive(Debug, Default, Serialize)]
pub(super) struct FeedInfoRow {
    pub feed_publisher_name: &'static str,
    pub feed_publisher_url: &'static str,
    pub feed_lang: &'static str,
    pub feed_version: String,
}

impl Row for FeedInfoRow {
    const FILE: &'static str = "feed_info.txt";
}

/// A latitude or longitude, written to six decimals (about 10 cm).
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Coordinate(pub f64);

impl Serialize for Coordinate {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:.6}", self.0))
    }
}

/// A distance along a shape, written to a tenth of a metre.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Metres(pub f64);

impl Serialize for Metres {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:.1}", self.0))
    }
}

/// A compass direction, written in whole degrees.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Degrees(pub f64);

impl Serialize for Degrees {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:.0}", self.0))
    }
}

/// GTFS accessibility: 1 for yes, 2 for no, empty for unknown.
fn tristate<S: Serializer>(value: &Option<bool>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match value {
        Some(true) => "1",
        Some(false) => "2",
        None => "",
    })
}

/// Empty when not known.
fn one_or_zero<S: Serializer>(value: &Option<bool>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match value {
        Some(true) => "1",
        Some(false) => "0",
        None => "",
    })
}

/// GTFS pickup and drop-off types: empty for regular, 1 for not possible.
fn regular_or_none<S: Serializer>(possible: &bool, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(if *possible { "" } else { "1" })
}

fn optional_display<T: Display, S: Serializer>(
    value: &Option<T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.collect_str(value),
        None => serializer.serialize_str(""),
    }
}

/// `YYYYMMDD`.
fn compact_date<S: Serializer>(date: &Date, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&date.strftime("%Y%m%d"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_without_rows_keep_their_header() {
        let directory = std::env::temp_dir().join(format!("rovapi-rows-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let name = Table::<TrainNumberRow>::create(&directory)
            .unwrap()
            .finish()
            .unwrap();
        let written = std::fs::read_to_string(directory.join(name));
        let _ = std::fs::remove_dir_all(&directory);
        assert_eq!(
            written.unwrap(),
            "trip_id,train_number,first_stop_sequence,last_stop_sequence\n"
        );
    }

    fn line(row: &impl Serialize) -> String {
        let mut writer = csv::WriterBuilder::new()
            .has_headers(false)
            .from_writer(Vec::new());
        writer.serialize(row).unwrap();
        String::from_utf8(writer.into_inner().unwrap()).unwrap()
    }

    #[test]
    fn values_are_written_the_gtfs_way() {
        let stop_time = StopTimeRow {
            trip_id: "t".to_owned(),
            arrival_time: Some(GtfsTime::from_seconds(25 * 3600 + 61)),
            departure_time: None,
            stop_id: "s".to_owned(),
            stop_sequence: 3,
            pickup: false,
            drop_off: true,
            waits: Some(false),
            shape_dist_traveled: Some(Metres(12.345)),
        };
        assert_eq!(line(&stop_time), "t,25:01:01,,s,3,1,,0,12.3\n");
        let stop = StopRow {
            stop_id: "s".to_owned(),
            stop_name: "Stop, with comma".to_owned(),
            stop_lat: Some(Coordinate(52.123_456_78)),
            stop_lon: Some(Coordinate(5.1)),
            wheelchair: Some(false),
            compass_direction: Some(Degrees(89.6)),
            ..StopRow::default()
        };
        assert_eq!(
            line(&stop),
            "s,\"Stop, with comma\",52.123457,5.100000,0,,,2,90,\n"
        );
    }
}
