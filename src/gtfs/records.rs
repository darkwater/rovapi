use serde::Deserialize;

use super::{GtfsDate, deserialize_optional, time::GtfsTime};

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Agency {
    #[serde(default)]
    pub agency_id: String,
    pub agency_name: String,
    pub agency_url: String,
    pub agency_timezone: String,
    #[serde(default)]
    pub agency_phone: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Stop {
    pub stop_id: String,
    #[serde(default)]
    pub stop_code: String,
    #[serde(default)]
    pub stop_name: String,
    #[serde(default)]
    pub stop_lat: Option<f64>,
    #[serde(default)]
    pub stop_lon: Option<f64>,
    #[serde(default)]
    pub location_type: Option<u8>,
    #[serde(default)]
    pub parent_station: String,
    #[serde(default)]
    pub platform_code: String,
    #[serde(default)]
    pub wheelchair_boarding: Option<u8>,
    /// ROVAPI extension: the stop register's compass direction, in degrees.
    #[serde(default)]
    pub compass_direction: Option<f64>,
    /// ROVAPI extension: the town, where the name alone does not say where
    /// the stop is.
    #[serde(default)]
    pub stop_town: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Route {
    pub route_id: String,
    #[serde(default)]
    pub agency_id: String,
    #[serde(default)]
    pub route_short_name: String,
    #[serde(default)]
    pub route_long_name: String,
    #[serde(default)]
    pub route_desc: String,
    pub route_type: u16,
    #[serde(default)]
    pub route_url: String,
    #[serde(default)]
    pub route_color: String,
    #[serde(default)]
    pub route_text_color: String,
    /// Our extension: 1 when it only runs when booked.
    #[serde(default)]
    pub on_demand: Option<u8>,
    /// Our extension: 1 when its vehicles are supposed to report live data,
    /// 0 when they do not; absent when not known.
    #[serde(default)]
    pub monitored: Option<u8>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Trip {
    pub route_id: String,
    pub service_id: String,
    pub trip_id: String,
    /// OVapi extension: the identifier GTFS-Realtime and KV6 messages use.
    #[serde(default)]
    pub realtime_trip_id: String,
    #[serde(default)]
    pub trip_headsign: String,
    #[serde(default)]
    pub trip_short_name: String,
    /// OVapi extension: product name such as "Intercity" or "R-net".
    #[serde(default)]
    pub trip_long_name: String,
    #[serde(default)]
    pub direction_id: Option<u8>,
    #[serde(default)]
    pub block_id: String,
    #[serde(default)]
    pub shape_id: String,
    #[serde(default)]
    pub wheelchair_accessible: Option<u8>,
    #[serde(default)]
    pub bikes_allowed: Option<u8>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct StopTime {
    pub trip_id: String,
    #[serde(default, deserialize_with = "deserialize_optional")]
    pub arrival_time: Option<GtfsTime>,
    #[serde(default, deserialize_with = "deserialize_optional")]
    pub departure_time: Option<GtfsTime>,
    pub stop_id: String,
    pub stop_sequence: u32,
    #[serde(default)]
    pub stop_headsign: String,
    #[serde(default)]
    pub pickup_type: Option<u8>,
    #[serde(default)]
    pub drop_off_type: Option<u8>,
    #[serde(default)]
    pub timepoint: Option<u8>,
    #[serde(default)]
    pub shape_dist_traveled: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ShapePoint {
    pub shape_id: String,
    pub shape_pt_lat: f64,
    pub shape_pt_lon: f64,
    pub shape_pt_sequence: u32,
    #[serde(default)]
    pub shape_dist_traveled: Option<f64>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Transfer {
    #[serde(default)]
    pub from_stop_id: String,
    #[serde(default)]
    pub to_stop_id: String,
    #[serde(default)]
    pub from_route_id: String,
    #[serde(default)]
    pub to_route_id: String,
    #[serde(default)]
    pub from_trip_id: String,
    #[serde(default)]
    pub to_trip_id: String,
    /// Use [`Transfer::transfer_type`]; empty means 0.
    #[serde(default, rename = "transfer_type")]
    pub raw_transfer_type: Option<u8>,
    #[serde(default)]
    pub min_transfer_time: Option<u32>,
}

impl Transfer {
    /// The transfer type, where an empty field means 0 (recommended transfer).
    pub fn transfer_type(&self) -> u8 {
        self.raw_transfer_type.unwrap_or(0)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct FeedInfo {
    pub feed_publisher_name: String,
    pub feed_publisher_url: String,
    pub feed_lang: String,
    #[serde(default)]
    pub default_lang: String,
    #[serde(default, deserialize_with = "deserialize_optional")]
    pub feed_start_date: Option<GtfsDate>,
    #[serde(default, deserialize_with = "deserialize_optional")]
    pub feed_end_date: Option<GtfsDate>,
    #[serde(default)]
    pub feed_version: String,
    #[serde(default)]
    pub feed_contact_email: String,
    #[serde(default)]
    pub feed_contact_url: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Calendar {
    pub service_id: String,
    pub monday: u8,
    pub tuesday: u8,
    pub wednesday: u8,
    pub thursday: u8,
    pub friday: u8,
    pub saturday: u8,
    pub sunday: u8,
    pub start_date: GtfsDate,
    pub end_date: GtfsDate,
}

impl Calendar {
    /// The weekday flags, Monday first.
    pub fn weekdays(&self) -> [u8; 7] {
        [
            self.monday,
            self.tuesday,
            self.wednesday,
            self.thursday,
            self.friday,
            self.saturday,
            self.sunday,
        ]
    }

    /// The dates in the calendar's range whose weekday it runs on.
    pub fn dates(&self) -> impl Iterator<Item = jiff::civil::Date> + use<> {
        let weekdays = self.weekdays();
        let end = self.end_date.to_civil();
        self.start_date
            .to_civil()
            .series(jiff::Span::new().days(1))
            .take_while(move |date| *date <= end)
            .filter(move |date| weekdays[date.weekday().to_monday_zero_offset() as usize] == 1)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct CalendarDate {
    pub service_id: String,
    pub date: GtfsDate,
    pub exception_type: u8,
}

/// ROVAPI extension (`stop_codes.txt`): the codes operators use for a stop in
/// realtime messages (KV6, KV15, KV17 `userstopcode`).
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct StopCode {
    pub stop_id: String,
    pub data_owner: String,
    pub user_stop_code: String,
}

/// ROVAPI extension (`train_numbers.txt`): for trains that change number on
/// the way, which train number applies to which stops.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct TrainNumber {
    pub trip_id: String,
    pub train_number: u32,
    pub first_stop_sequence: u32,
    pub last_stop_sequence: u32,
}
