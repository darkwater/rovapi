//! The selected vehicle: its details, fetched from the API, and the panel
//! that shows them.

use std::{ops::Range, sync::Arc};

use eframe::egui::{self, Color32, RichText};
use rovapi_models::{
    CallStatus, Date, EstimateBasis, Estimated, LivePosition, Mode, Stop, StopCall, TripDetails,
    TripId, TripShape, Vehicle, VehicleActivity, VehicleDay, VehicleDayTrip, VehicleId,
};

use crate::{
    api::{self, Remote},
    look::{self, VehicleLook},
    stop_panel::StopSelection,
    table::{Columns, Emphasis, place_name},
    times,
};

/// Seconds between refreshing the details while selected.
const REFRESH_SECONDS: f64 = 15.0;

pub struct Selection {
    pub id: VehicleId,
    /// The vehicle as last seen on the map, kept while it is out of view.
    live: Option<LivePosition>,
    details: Remote<Vehicle>,
    /// The trips it ran and those planned for it.
    day: Remote<VehicleDay>,
    /// The scheduled trip it is on, once its details tell.
    trip: Option<SelectedTrip>,
    /// Whether the map keeps the vehicle in its centre; until panned by hand.
    pub following: bool,
}

/// The trip the selected vehicle is on, replaced as a whole when the
/// vehicle moves on to another, so nothing of the last one lingers.
struct SelectedTrip {
    id: TripId,
    date: Date,
    /// Its stops, with live times.
    details: Remote<TripDetails>,
    shape: Option<Arc<TripShape>>,
    /// Whether its stop list has been scrolled to where the vehicle is.
    scrolled: bool,
}

impl SelectedTrip {
    fn new(api: &api::Client, id: TripId, date: Date) -> Self {
        Self {
            details: Remote::new(api.trip(&id, date), REFRESH_SECONDS),
            id,
            date,
            shape: None,
            scrolled: false,
        }
    }
}

/// The selected vehicle's trip on the map: its route and stops, in the
/// vehicle's colour.
pub struct Overlay {
    pub shape: Option<Arc<TripShape>>,
    pub trip: Option<Arc<TripDetails>>,
    pub colour: Color32,
}

/// What is selected on the map, its details in the panel.
pub enum Selected {
    Vehicle(Box<Selection>),
    Stop(Box<StopSelection>),
}

impl Selected {
    pub fn vehicle(&self) -> Option<&Selection> {
        match self {
            Self::Vehicle(vehicle) => Some(vehicle),
            Self::Stop(_) => None,
        }
    }

    pub fn stop(&self) -> Option<&Stop> {
        match self {
            Self::Vehicle(_) => None,
            Self::Stop(selected) => Some(&selected.stop),
        }
    }
}

/// A tap on the map: near a vehicle or a stop, or away from all of them.
pub enum Tap {
    Vehicle(VehicleId),
    Stop(Box<Stop>),
    Empty,
}

/// Selects a tapped vehicle or stop, or follows the vehicle again when it
/// was selected already; a tap away from all clears the selection.
pub fn apply_tap(selection: &mut Option<Selected>, tap: Tap, api: &api::Client) {
    match (tap, &mut *selection) {
        (Tap::Vehicle(id), Some(Selected::Vehicle(selected))) if selected.id == id => {
            selected.following = true;
        }
        (Tap::Stop(stop), Some(Selected::Stop(selected))) if selected.stop.id == stop.id => {}
        (Tap::Vehicle(id), _) => {
            *selection = Some(Selected::Vehicle(Box::new(Selection::new(id, api))));
        }
        (Tap::Stop(stop), _) => {
            *selection = Some(Selected::Stop(Box::new(StopSelection::new(*stop, api))));
        }
        (Tap::Empty, _) => *selection = None,
    }
}

/// The top of the panel: what `title` adds, on one line with a button to
/// close it. Returns false when that was clicked.
pub fn title_bar(ui: &mut egui::Ui, title: impl FnOnce(&mut egui::Ui)) -> bool {
    let mut open = true;
    // The close button on the right, placed first, so a long title truncates
    // instead of pushing it away.
    egui::Sides::new()
        .shrink_left()
        .truncate()
        .show(ui, title, |ui| {
            if ui.button("✕").on_hover_text("Close").clicked() {
                open = false;
            }
        });
    open
}

impl Selection {
    pub fn new(id: VehicleId, api: &api::Client) -> Self {
        Self {
            details: Remote::new(api.vehicle(&id), REFRESH_SECONDS),
            day: Remote::new(api.vehicle_trips(&id), REFRESH_SECONDS),
            id,
            live: None,
            trip: None,
            following: true,
        }
    }

    /// Notes the vehicle's latest position, when it is in view.
    pub fn remember(&mut self, live: Option<&LivePosition>) {
        // Called every frame; positions change every few seconds.
        if let Some(live) = live
            && self.live.as_ref() != Some(live)
        {
            self.live = Some(live.clone());
        }
    }

    /// The vehicle as last seen on the map.
    pub fn live(&self) -> Option<&LivePosition> {
        self.live.as_ref()
    }

    /// Fetches the vehicle's details, its day and its trip's when they are
    /// due, keeping the last ones shown meanwhile. The trip is fetched
    /// right away once known (or changed), its shape once.
    pub fn refresh(
        &mut self,
        context: &egui::Context,
        api: &api::Client,
        shapes: &api::Cache<TripShape>,
        now: f64,
    ) {
        self.details.poll(context, now);
        self.day.poll(context, now);
        let current = self.details.value().and_then(|vehicle| {
            let trip = vehicle.trip.as_ref()?;
            Some((trip.trip.as_ref()?.id.clone(), trip.service_date))
        });
        let known = self.trip.as_ref().map(|trip| (&trip.id, trip.date));
        if current.as_ref().map(|(id, date)| (id, *date)) != known {
            self.trip = current.map(|(id, date)| SelectedTrip::new(api, id, date));
        }
        if let Some(trip) = &mut self.trip {
            trip.details.poll(context, now);
            if trip.shape.is_none() {
                trip.shape = shapes.get(context, &api.shape(&trip.id), now);
            }
        }
    }

    /// What goes on the map for the vehicle's trip, as far as known.
    pub fn overlay(&self) -> Overlay {
        let trip = self.trip.as_ref();
        Overlay {
            shape: trip.and_then(|trip| trip.shape.clone()),
            trip: trip.and_then(|trip| trip.details.value()),
            // Remembered, so the route keeps its colour with the vehicle
            // out of view.
            colour: self.live.as_ref().map_or(Color32::GRAY, look::colour),
        }
    }

    /// The panel's contents, times with seconds or not. Returns false when
    /// it was closed.
    pub fn show(&mut self, ui: &mut egui::Ui, times: times::Format) -> bool {
        let live = self.live.as_ref();
        let open = title_bar(ui, |ui| {
            let title = match live {
                Some(live) => {
                    let look = VehicleLook::of(live);
                    let label = live.line.as_deref().unwrap_or("?");
                    egui::Frame::new()
                        .fill(look.colour)
                        .corner_radius(4.0)
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.label(RichText::new(label).strong().color(look.text))
                        });
                    look.title
                }
                None => self.id.to_string(),
            };
            ui.add(egui::Label::new(RichText::new(title).heading()).truncate());
        });

        // A failed refresh keeps what was already shown.
        match (self.details.value(), self.details.error()) {
            (Some(vehicle), _) => {
                if let Some(destination) = vehicle
                    .trip
                    .as_ref()
                    .and_then(|trip| trip.destination.as_ref())
                {
                    let name = place_name(
                        ui,
                        &format!("to {}", destination.name),
                        destination.town.as_deref(),
                        |text| text.size(16.0),
                    );
                    ui.add(egui::Label::new(name).truncate());
                }
                if let Some(estimated) = &vehicle.estimated {
                    ui.add_space(6.0);
                    estimate_note(ui, estimated);
                }
                ui.add_space(6.0);
                rows(ui, &vehicle);
            }
            (None, Some(error)) => {
                ui.label(format!("Could not load details: {error}"));
            }
            (None, None) => {
                ui.spinner();
            }
        }

        if let Some(trip) = &mut self.trip
            && let Some(details) = trip.details.value()
        {
            ui.separator();
            stops(ui, &details, !trip.scrolled, times);
            trip.scrolled = true;
        }
        if let Some(day) = self.day.value().filter(|day| day.trips.len() > 1) {
            ui.separator();
            let line = self.live.as_ref().and_then(|live| live.line.as_deref());
            day_trips(ui, &day, line, times);
        }
        open
    }
}

/// How a stop stands out, by where the vehicle is relative to it.
fn call_emphasis(status: Option<CallStatus>) -> Emphasis {
    match status {
        Some(CallStatus::Departed) => Emphasis::Passed,
        Some(CallStatus::Skipped) => Emphasis::Skipped,
        Some(CallStatus::AtStop) => Emphasis::Current,
        _ => Emphasis::Plain,
    }
}

/// The trip's stops with their times, the passed ones dimmed and the
/// list scrolled once to where the vehicle is. Each row is the planned
/// time, a slot as wide as the widest delay, and the stop's name, cut short
/// with an ellipsis when it does not fit.
fn stops(ui: &mut egui::Ui, trip: &TripDetails, scroll: bool, times: times::Format) {
    let mut scrolled = !scroll;
    let rows: Vec<_> = trip
        .calls
        .iter()
        .map(|call| {
            let status = call.realtime.as_ref().and_then(|live| live.status);
            // Passed stops come with what happened there, or nothing.
            let shown = call_time(call)
                .map(|(planned, delay)| times.show(planned, delay))
                .unwrap_or_default();
            (call, status, shown)
        })
        .collect();
    let delays = rows
        .iter()
        .filter_map(|(_, _, shown)| shown.delay.as_ref())
        .map(|(text, _)| RichText::new(text));
    let columns = Columns::new(6.0, [Columns::<1>::widest(ui, delays)]);
    for (call, status, shown) in rows {
        let emphasis = call_emphasis(status);
        let row = columns.row(ui, |row| {
            let (time, colour) = &shown.time;
            let mut time = emphasis.apply(RichText::new(time));
            if let Some(colour) = colour {
                time = time.color(*colour);
            }
            row.label(time);
            let delay = shown
                .delay
                .as_ref()
                .map(|(text, colour)| emphasis.apply(RichText::new(text).color(*colour)));
            row.cell(0, delay);
            row.place(&call.stop.name, call.stop.town.as_deref(), |text| {
                emphasis.apply(text)
            });
        });
        if !scrolled && status != Some(CallStatus::Departed) {
            row.scroll_to_me(Some(egui::Align::Center));
            scrolled = true;
        }
    }
}

/// How many of the vehicle's trips to list before and after its current one.
const TRIPS_BEFORE: usize = 2;
const TRIPS_AFTER: usize = 6;

/// Which of a day's trips to list: a day can hold dozens of short ones, so
/// those around the current one (or the latest run), the rest counted.
fn trip_window(trips: &[VehicleDayTrip]) -> Range<usize> {
    let anchor = trips
        .iter()
        .position(|trip| trip.current)
        .or_else(|| trips.iter().rposition(|trip| trip.driven.is_some()))
        .unwrap_or(0);
    let first = anchor.saturating_sub(TRIPS_BEFORE);
    let last = (anchor + TRIPS_AFTER + 1).min(trips.len());
    first..last
}

/// The vehicle's other trips: earlier ones dimmed, the current one bold,
/// each with its planned departure, its line where that differs from the
/// current one, and where it goes.
fn day_trips(
    ui: &mut egui::Ui,
    day: &VehicleDay,
    current_line: Option<&str>,
    times: times::Format,
) {
    ui.label(RichText::new("Trips of this vehicle").weak());
    let window = trip_window(&day.trips);
    let rows: Vec<_> = day
        .trips
        .iter()
        .map(|trip| {
            let time = trip
                .departure_seconds
                .map(|seconds| times.clock(i64::from(seconds)))
                .unwrap_or_default();
            let line = trip
                .route
                .as_ref()
                .and_then(|route| route.short_name.clone())
                .filter(|line| Some(line.as_str()) != current_line);
            (trip, time, line)
        })
        .collect();
    // Measured over the whole day, so the columns keep their widths.
    let columns = Columns::new(
        6.0,
        [
            Columns::<2>::widest(ui, rows.iter().map(|(_, time, _)| RichText::new(time))),
            Columns::<2>::widest(
                ui,
                rows.iter()
                    .filter_map(|(_, _, line)| line.as_ref())
                    .map(RichText::new),
            ),
        ],
    );
    if window.start > 0 {
        let earlier = window.start;
        ui.label(RichText::new(format!("{earlier} earlier")).weak().italics());
    }
    let later = rows.len() - window.end;
    for (trip, time, line) in &rows[window] {
        let emphasis = if trip.current {
            Emphasis::Current
        } else if trip.driven.is_some() {
            Emphasis::Passed
        } else {
            Emphasis::Plain
        };
        columns.row(ui, |row| {
            row.cell(0, Some(emphasis.apply(RichText::new(time))));
            row.cell(
                1,
                line.as_ref()
                    .map(|line| emphasis.apply(RichText::new(line))),
            );
            match &trip.destination {
                Some(stop) => row.place(&stop.name, stop.town.as_deref(), |text| {
                    emphasis.apply(text)
                }),
                None => row.place("Not in the timetable", None, |text| {
                    emphasis.apply(text).italics()
                }),
            }
        });
    }
    if later > 0 {
        ui.label(RichText::new(format!("{later} later")).weak().italics());
    }
}

/// A call's planned time in seconds into the service day, and how far the
/// expected (or, once passed, actual) time is from it in seconds.
fn call_time(call: &StopCall) -> Option<(i64, Option<i64>)> {
    let planned = call.departure_seconds.or(call.arrival_seconds)?;
    Some((i64::from(planned), call.expected_delay_seconds()))
}

/// Says that the vehicle's position is estimated, from what, and how much
/// that is worth.
fn estimate_note(ui: &mut egui::Ui, estimated: &Estimated) {
    egui::Frame::new()
        .stroke(egui::Stroke::new(1.0, ui.visuals().weak_text_color()))
        .corner_radius(4.0)
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.label(RichText::new("Estimated position").strong());
            ui.add(egui::Label::new(estimate_reason(estimated)).wrap());
        });
}

fn estimate_reason(estimated: &Estimated) -> &'static str {
    match (estimated.basis, estimated.monitored) {
        (EstimateBasis::Live, _) => {
            "This vehicle does not share where it is. It is placed between stops by its live times."
        }
        (EstimateBasis::Timetable, Some(true)) => {
            "This trip should be reporting, but is not. It is placed by the timetable, and may not \
             be running at all."
        }
        (EstimateBasis::Timetable, Some(false)) => {
            "This line has no live data. It is placed by the timetable."
        }
        (EstimateBasis::Timetable, None) => {
            "There is no live data for this trip. It is placed by the timetable."
        }
    }
}

fn rows(ui: &mut egui::Ui, vehicle: &Vehicle) {
    let mut rows = Vec::new();
    let mut row = |label: &'static str, value: String| rows.push((label, value));
    row("Delay", times::delay_words(vehicle.delay_seconds));
    row("Status", activity(vehicle.activity).to_owned());
    row(
        "Last report",
        match &vehicle.estimated {
            Some(estimated) => estimated
                .reported_at
                .map_or("none for this trip".to_owned(), times::ago),
            None if vehicle.stale => format!(
                "{} (position may be outdated)",
                times::ago(vehicle.observed_at)
            ),
            None => times::ago(vehicle.observed_at),
        },
    );
    let trip = vehicle.trip.as_ref();
    let operator = trip
        .and_then(|trip| trip.route.as_ref())
        .and_then(|route| route.agency_id.as_ref())
        .map_or(vehicle.operator.as_str(), |agency| agency.brand());
    if !operator.is_empty() {
        row("Operator", operator.to_owned());
    }
    let mode = trip
        .and_then(|trip| trip.route.as_ref())
        .map(|route| route.mode);
    // What a train is, such as a Stoptrein, is the name of its trip.
    let service = trip
        .and_then(|trip| trip.trip.as_ref()?.long_name.clone())
        .filter(|_| mode == Some(Mode::Rail));
    let number = vehicle.number.map(|number| number.to_string());
    let known: Vec<String> = service.into_iter().chain(number).collect();
    if !known.is_empty() {
        let label = match mode {
            Some(Mode::Rail) => "Train",
            _ => "Vehicle",
        };
        row(label, known.join(" "));
    }
    let labels = rows.iter().map(|(label, _)| RichText::new(*label).weak());
    let columns = Columns::new(12.0, [Columns::<1>::widest(ui, labels)]);
    for (label, value) in rows {
        columns.row(ui, |row| {
            row.cell(0, Some(RichText::new(label).weak()));
            row.rest(value);
        });
    }
}

fn activity(activity: VehicleActivity) -> &'static str {
    match activity {
        VehicleActivity::Waiting => "waiting to depart",
        VehicleActivity::AtStop => "at a stop",
        VehicleActivity::InTransit => "on its way",
        VehicleActivity::OffRoute => "off its route",
        VehicleActivity::Idle => "not in service",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn day(trips: usize, driven: usize, current: Option<usize>) -> Vec<VehicleDayTrip> {
        let at: rovapi_models::Timestamp = "2026-12-05T12:00:00Z".parse().unwrap();
        (0..trips)
            .map(|index| VehicleDayTrip {
                service_date: Date::constant(2026, 12, 5),
                realtime_id: None,
                trip: None,
                route: None,
                origin: None,
                destination: None,
                departure: None,
                arrival: None,
                departure_seconds: None,
                arrival_seconds: None,
                driven: (index < driven).then_some(rovapi_models::DrivenSpan {
                    first_report: at,
                    last_report: at,
                }),
                planned: true,
                learned: false,
                current: current == Some(index),
            })
            .collect()
    }

    #[test]
    fn the_trips_listed_are_those_around_the_current_one() {
        assert_eq!(trip_window(&day(20, 11, Some(10))), 8..17);
        // Without a current one, around the last one run.
        assert_eq!(trip_window(&day(20, 5, None)), 2..11);
        // Near the ends, fewer.
        assert_eq!(trip_window(&day(4, 1, Some(0))), 0..4);
        assert_eq!(trip_window(&day(3, 0, None)), 0..3);
        assert_eq!(trip_window(&[]), 0..0);
    }

    #[test]
    fn taps_select_follow_again_and_clear() {
        let api = api::Client::beside_stream("ws://127.0.0.1/vehicles/live");
        let (a, b) = (VehicleId::new("A:1"), VehicleId::new("A:2"));
        let mut selection = None;
        apply_tap(&mut selection, Tap::Vehicle(a.clone()), &api);
        let Some(Selected::Vehicle(selected)) = &mut selection else {
            panic!("a vehicle is selected");
        };
        assert!(selected.id == a && selected.following);
        selected.following = false;
        apply_tap(&mut selection, Tap::Vehicle(a.clone()), &api);
        let vehicle = |selection: &Option<Selected>| {
            let vehicle = selection.as_ref().and_then(Selected::vehicle);
            vehicle.map(|vehicle| (vehicle.id.clone(), vehicle.following))
        };
        assert_eq!(vehicle(&selection), Some((a, true)));
        apply_tap(&mut selection, Tap::Vehicle(b.clone()), &api);
        assert_eq!(vehicle(&selection), Some((b, true)));
        let stop: Stop = serde_json::from_value(serde_json::json!({
            "id": "s", "name": "S", "code": null, "latitude": 52.0, "longitude": 5.0,
            "location_type": "stop", "parent_id": null, "platform_code": null,
            "wheelchair_boarding": null, "bearing": null, "town": null, "modes": ["bus"],
            "major": false, "line_color": null
        }))
        .unwrap();
        apply_tap(&mut selection, Tap::Stop(Box::new(stop)), &api);
        assert_eq!(vehicle(&selection), None);
        let selected = selection.as_ref().and_then(Selected::stop);
        assert!(selected.is_some_and(|stop| stop.id == "s"));
        apply_tap(&mut selection, Tap::Empty, &api);
        assert!(selection.is_none());
    }

    #[test]
    fn the_header_is_one_line_high_in_a_scrolling_panel() {
        let context = egui::Context::default();
        let api = api::Client::beside_stream("ws://127.0.0.1/vehicles/live");
        let mut selection = Selection::new(VehicleId::from("QBUZZ:7468".to_owned()), &api);
        let mut height = 0.0;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(400.0, 1000.0),
            )),
            ..Default::default()
        };
        context
            .run_ui(input, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    let top = ui.cursor().top();
                    selection.show(ui, times::Format::default());
                    height = ui.cursor().top() - top;
                });
            })
            .textures_delta
            .clear();
        // The header and a loading spinner, nowhere near the screen's height.
        assert!(height < 120.0, "panel content is {height} high");
    }
}
