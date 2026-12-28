//! The selected stop: what departs from it, and the panel that shows it.

use std::collections::HashSet;

use eframe::egui::{self, RichText};
use rovapi_models::{
    CallStatus, Departure, DeparturesPage, Stop, StopDetails, StopId, StopLine, Timestamp,
};

use crate::{
    api::{self, Remote},
    look,
    selection::title_bar,
    table::{Columns, Emphasis, place_name},
    times,
};

/// Seconds between refreshing the departures while selected.
const REFRESH_SECONDS: f64 = 15.0;
/// The lines hardly change.
const LINES_REFRESH_SECONDS: f64 = 600.0;
/// Departures planned this many seconds ago are asked for too, as late
/// vehicles may be yet to come.
const LOOK_BACK_SECONDS: i64 = 20 * 60;
/// How many departures to ask for, those from before now included.
const FETCHED: usize = 150;
/// How many departures to list.
const LISTED: usize = 30;

pub struct StopSelection {
    pub stop: Stop,
    details: Remote<StopDetails>,
    departures: Remote<DeparturesPage>,
    /// Whether the map was moved, if needed, for the stop not to be hidden
    /// by the panel.
    pub revealed: bool,
}

impl StopSelection {
    pub fn new(stop: Stop, api: &api::Client) -> Self {
        Self {
            details: Remote::new(api.stop(&stop.id), LINES_REFRESH_SECONDS),
            departures: Remote::changing(departures_url(api, &stop.id), REFRESH_SECONDS),
            stop,
            revealed: false,
        }
    }

    pub fn refresh(&mut self, context: &egui::Context, now: f64) {
        self.details.poll(context, now);
        self.departures.poll(context, now);
    }

    /// The panel's contents. Returns false when it was closed.
    pub fn show(&mut self, ui: &mut egui::Ui, times: times::Format) -> bool {
        let open = title_bar(ui, |ui| {
            let name = place_name(ui, &self.stop.name, self.stop.town.as_deref(), |text| {
                text.heading()
            });
            ui.add(egui::Label::new(name).truncate());
        });
        let about = look::about_stop(&self.stop);
        if !about.is_empty() {
            ui.label(RichText::new(about).weak());
        }
        if let Some(details) = self.details.value() {
            let lines = distinct_lines(&details.lines);
            if !lines.is_empty() {
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    for line in lines {
                        ui.label(look::line_badge(&line.route));
                    }
                });
            }
        }
        ui.separator();
        match (self.departures.value(), self.departures.error()) {
            (Some(page), _) => departures(ui, &page.departures, times),
            (None, Some(error)) => {
                ui.label(format!("Could not load departures: {error}"));
            }
            (None, None) => {
                ui.spinner();
            }
        }
        open
    }
}

fn departures_url(api: &api::Client, stop: &StopId) -> impl Fn() -> String + 'static {
    let base = api.departures(stop);
    move || {
        let from = Timestamp::now().as_second() - LOOK_BACK_SECONDS;
        let from = Timestamp::from_second(from).expect("a time near now");
        format!("{base}?from={from}&limit={FETCHED}")
    }
}

/// Each line once: the API lists them per direction and destination.
pub fn distinct_lines(lines: &[StopLine]) -> Vec<&StopLine> {
    let mut seen = HashSet::new();
    lines
        .iter()
        .filter(|line| seen.insert((&line.route.agency_id, &line.route.short_name)))
        .collect()
}

/// Whether the vehicle is yet to leave, or was to if it is cancelled.
fn is_ahead(departure: &Departure, now: Timestamp) -> bool {
    let live = departure.realtime.as_ref();
    if live.is_some_and(|live| live.status == Some(CallStatus::Departed)) {
        return false;
    }
    let expected = live
        .filter(|live| !live.cancelled)
        .and_then(|live| live.expected_departure);
    expected.or(departure.departure).is_some_and(|at| at >= now)
}

/// The departures still to come: when, which line, from which platform and
/// where to.
fn departures(ui: &mut egui::Ui, departures: &[Departure], times: times::Format) {
    let now = Timestamp::now();
    let rows: Vec<_> = departures
        .iter()
        .filter(|departure| is_ahead(departure, now))
        .take(LISTED)
        .map(|departure| {
            let live = departure.realtime.as_ref();
            let emphasis = if live
                .is_some_and(|live| live.cancelled || live.status == Some(CallStatus::Skipped))
            {
                Emphasis::Skipped
            } else {
                Emphasis::Plain
            };
            let delay = live
                .and_then(|live| live.expected_departure)
                .zip(departure.departure)
                .map(|(expected, planned)| expected.as_second() - planned.as_second())
                .filter(|_| emphasis == Emphasis::Plain);
            let shown = departure
                .departure_seconds
                .map(|seconds| times.show(i64::from(seconds), delay))
                .unwrap_or_default();
            let platform = live
                .and_then(|live| live.platform.clone())
                .or_else(|| departure.stop.platform_code.clone());
            (departure, emphasis, shown, platform)
        })
        .collect();
    if rows.is_empty() {
        ui.label(RichText::new("No departures soon").weak().italics());
        return;
    }
    let platform_text = |platform: &String| RichText::new(platform).weak();
    let columns = Columns::new(
        6.0,
        [
            Columns::<3>::widest(
                ui,
                rows.iter()
                    .filter_map(|(_, _, shown, _)| shown.delay.as_ref())
                    .map(|(text, _)| RichText::new(text)),
            ),
            Columns::<3>::widest(
                ui,
                rows.iter()
                    .map(|(departure, ..)| look::line_badge(&departure.route)),
            ),
            Columns::<3>::widest(
                ui,
                rows.iter()
                    .filter_map(|(.., platform)| platform.as_ref())
                    .map(platform_text),
            ),
        ],
    );
    for (departure, emphasis, shown, platform) in &rows {
        columns.row(ui, |row| {
            let (time, colour) = &shown.time;
            let mut time = emphasis.apply(RichText::new(time));
            if let Some(colour) = colour {
                time = time.color(*colour);
            }
            row.label(time);
            let delay = shown
                .delay
                .as_ref()
                .map(|(text, colour)| RichText::new(text).color(*colour));
            row.cell(0, delay);
            row.cell(1, Some(look::line_badge(&departure.route)));
            row.cell(2, platform.as_ref().map(platform_text));
            let destination = departure.destination.as_ref();
            match (&departure.headsign, destination) {
                (Some(headsign), _) => row.place(headsign, None, |text| emphasis.apply(text)),
                (None, Some(stop)) => row.place(&stop.name, stop.town.as_deref(), |text| {
                    emphasis.apply(text)
                }),
                (None, None) => {}
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn departure(realtime: serde_json::Value) -> Departure {
        serde_json::from_value(serde_json::json!({
            "service_date": "2026-12-28",
            "stop": {"id": "s", "name": "S", "platform_code": null, "town": null},
            "stop_sequence": 1,
            "arrival": null,
            "departure": "2026-12-28T12:00:00Z",
            "arrival_seconds": null,
            "departure_seconds": 46800,
            "headsign": "Centrum",
            "destination": null,
            "pickup": "regular",
            "drop_off": "regular",
            "first_stop": false,
            "last_stop": false,
            "to": null,
            "trip": {"id": "t", "realtime_id": null, "headsign": null, "short_name": null,
                     "long_name": null, "direction_id": null, "wheelchair_accessible": null,
                     "bikes_allowed": null},
            "route": {"id": "r", "agency_id": null, "short_name": "9", "long_name": null,
                      "mode": "bus", "route_type": 3, "color": null, "text_color": null},
            "realtime": realtime,
        }))
        .unwrap()
    }

    fn live(expected: &str, status: Option<&str>, cancelled: bool) -> serde_json::Value {
        serde_json::json!({
            "delay_seconds": null, "expected_arrival": null, "expected_departure": expected,
            "cancelled": cancelled, "progress": "underway", "vehicle_id": null,
            "observed_at": "2026-12-28T12:00:00Z", "status": status, "messages": [],
            "platform": null, "platform_changed": false, "composition": []
        })
    }

    #[test]
    fn late_vehicles_stay_listed_until_they_leave() {
        let at = |time: &str| -> Timestamp { format!("2026-12-28T{time}Z").parse().unwrap() };
        let planned = departure(serde_json::Value::Null);
        assert!(is_ahead(&planned, at("11:59:00")));
        assert!(!is_ahead(&planned, at("12:01:00")));

        let late = departure(live("2026-12-28T12:05:00Z", None, false));
        assert!(is_ahead(&late, at("12:04:00")));
        assert!(!is_ahead(&late, at("12:06:00")));
        // It left, though it was not expected to yet.
        let left = departure(live("2026-12-28T12:05:00Z", Some("departed"), false));
        assert!(!is_ahead(&left, at("12:04:00")));
        // Cancelled ones go by the timetable.
        let cancelled = departure(live("2026-12-28T12:05:00Z", None, true));
        assert!(is_ahead(&cancelled, at("11:59:00")));
        assert!(!is_ahead(&cancelled, at("12:04:00")));
    }
}
