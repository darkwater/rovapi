//! The selected vehicle: its details, fetched from the API, and the panel
//! that shows them.

use std::sync::Arc;

use eframe::egui::{self, Color32, RichText};
use rovapi_models::{
    CallStatus, Date, LivePosition, StopCall, TripDetails, TripId, TripShape, Vehicle,
    VehicleActivity, VehicleDay, VehicleId,
};

use crate::{
    api::{self, Remote},
    look::{self, VehicleLook},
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

/// A tap on the map: near a vehicle, or away from all of them.
pub enum Tap {
    Vehicle(VehicleId),
    Empty,
}

/// Selects a tapped vehicle, or follows it again when it was selected
/// already; a tap away from vehicles clears the selection.
pub fn apply_tap(selection: &mut Option<Selection>, tap: Tap, api: &api::Client) {
    match tap {
        Tap::Vehicle(id) => match selection {
            Some(selected) if selected.id == id => selected.following = true,
            _ => *selection = Some(Selection::new(id, api)),
        },
        Tap::Empty => *selection = None,
    }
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
        if let Some(live) = live {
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
        let mut open = true;
        let live = self.live.as_ref();
        // One line: the close button on the right, placed first, so a long
        // title truncates instead of pushing it away.
        egui::Sides::new().shrink_left().truncate().show(
            ui,
            |ui| {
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
            },
            |ui| {
                if ui.button("✕").on_hover_text("Close").clicked() {
                    open = false;
                }
            },
        );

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
    let delay_width = rows
        .iter()
        .filter_map(|(_, _, shown)| shown.delay.as_ref())
        .map(|(text, _)| text_width(ui, RichText::new(text)))
        .fold(0.0, f32::max);
    for (call, status, shown) in rows {
        let style = |text: RichText| match status {
            Some(CallStatus::Departed) => text.weak(),
            Some(CallStatus::Skipped) => text.weak().strikethrough(),
            Some(CallStatus::AtStop) => text.strong(),
            _ => text,
        };
        let row = ui
            .horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let (time, colour) = &shown.time;
                let mut time = style(RichText::new(time));
                if let Some(colour) = colour {
                    time = time.color(*colour);
                }
                ui.label(time);
                if delay_width > 0.0 {
                    column(ui, delay_width, |ui| {
                        if let Some((text, colour)) = &shown.delay {
                            ui.label(style(RichText::new(text).color(*colour)));
                        }
                    });
                }
                let name = place_name(ui, &call.stop.name, call.stop.town.as_deref(), style);
                ui.add(egui::Label::new(name).truncate());
            })
            .response;
        if !scrolled && status != Some(CallStatus::Departed) {
            row.scroll_to_me(Some(egui::Align::Center));
            scrolled = true;
        }
    }
}

/// A stop's name with its town after it, dimmed, as one text, so the
/// whole is cut short together when it does not fit.
fn place_name(
    ui: &egui::Ui,
    name: &str,
    town: Option<&str>,
    style: impl Fn(RichText) -> RichText,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let mut add = |text: RichText| {
        text.append_to(
            &mut job,
            ui.style(),
            egui::FontSelection::Default,
            egui::Align::Center,
        );
    };
    add(style(RichText::new(name)));
    if let Some(town) = town {
        add(style(RichText::new(format!(" {town}"))).weak());
    }
    job
}

/// A column `width` wide, its contents on the left.
fn column(ui: &mut egui::Ui, width: f32, contents: impl FnOnce(&mut egui::Ui)) {
    let height = ui.spacing().interact_size.y;
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            contents(ui);
        },
    );
}

/// How wide `text` is drawn in this ui's style.
fn text_width(ui: &egui::Ui, text: RichText) -> f32 {
    let galley = egui::WidgetText::from(text).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::TextStyle::Body,
    );
    galley.size().x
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
    let time_width = rows
        .iter()
        .map(|(_, time, _)| text_width(ui, RichText::new(time)))
        .fold(0.0, f32::max);
    let line_width = rows
        .iter()
        .filter_map(|(_, _, line)| line.as_ref())
        .map(|line| text_width(ui, RichText::new(line)))
        .fold(0.0, f32::max);
    // A day can hold dozens of short trips: show those around the current
    // one (or the latest run), and count the rest.
    let anchor = rows
        .iter()
        .position(|(trip, ..)| trip.current)
        .or_else(|| rows.iter().rposition(|(trip, ..)| trip.driven.is_some()))
        .unwrap_or(0);
    let first = anchor.saturating_sub(TRIPS_BEFORE);
    let last = (anchor + TRIPS_AFTER + 1).min(rows.len());
    if first > 0 {
        ui.label(RichText::new(format!("{first} earlier")).weak().italics());
    }
    let later = rows.len() - last;
    for (trip, time, line) in rows.into_iter().skip(first).take(last - first) {
        let done = trip.driven.is_some() && !trip.current;
        let style = |text: RichText| {
            if trip.current {
                text.strong()
            } else if done {
                text.weak()
            } else {
                text
            }
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            column(ui, time_width, |ui| {
                ui.label(style(RichText::new(time)));
            });
            if line_width > 0.0 {
                column(ui, line_width, |ui| {
                    if let Some(line) = &line {
                        ui.label(style(RichText::new(line)));
                    }
                });
            }
            let name = match &trip.destination {
                Some(stop) => place_name(ui, &stop.name, stop.town.as_deref(), style),
                None => place_name(ui, "Not in the timetable", None, |text| {
                    style(text).italics()
                }),
            };
            ui.add(egui::Label::new(name).truncate());
        });
    }
    if later > 0 {
        ui.label(RichText::new(format!("{later} later")).weak().italics());
    }
}

/// How many of the vehicle's trips to list before and after its current one.
const TRIPS_BEFORE: usize = 2;
const TRIPS_AFTER: usize = 6;

/// A call's planned time in seconds into the service day, and how far the
/// expected (or, once passed, actual) time is from it in seconds.
fn call_time(call: &StopCall) -> Option<(i64, Option<i64>)> {
    let planned = call.departure_seconds.or(call.arrival_seconds)?;
    Some((i64::from(planned), call.expected_delay_seconds()))
}

fn rows(ui: &mut egui::Ui, vehicle: &Vehicle) {
    let mut rows = Vec::new();
    let mut row = |label: &'static str, value: String| rows.push((label, value));
    row("Delay", times::delay_words(vehicle.delay_seconds));
    row("Status", activity(vehicle.activity).to_owned());
    let reported = times::ago(vehicle.observed_at);
    row(
        "Last report",
        if vehicle.stale {
            format!("{reported} (position may be outdated)")
        } else {
            reported
        },
    );
    let trip = vehicle.trip.as_ref();
    let operator = trip
        .and_then(|trip| trip.route.as_ref())
        .and_then(|route| route.agency_id.as_ref())
        .map_or(vehicle.operator.clone(), |agency| {
            // Agencies are `OPERATOR:Brand`; the brand is what riders see.
            agency
                .as_str()
                .rsplit_once(':')
                .map_or(agency.to_string(), |(_, brand)| brand.to_owned())
        });
    row("Operator", operator);
    let mode = trip
        .and_then(|trip| trip.route.as_ref())
        .map(|route| route.mode);
    if let Some(number) = look::vehicle_number(mode, vehicle.number) {
        row("Vehicle", number.to_string());
    }
    let width = rows
        .iter()
        .map(|(label, _)| text_width(ui, RichText::new(*label).weak()))
        .fold(0.0, f32::max);
    for (label, value) in rows {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0;
            column(ui, width, |ui| {
                ui.label(RichText::new(label).weak());
            });
            ui.add(egui::Label::new(value).truncate());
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

    #[test]
    fn taps_select_follow_again_and_clear() {
        let api = api::Client::beside_stream("ws://127.0.0.1/vehicles/live");
        let (a, b) = (VehicleId::new("A:1"), VehicleId::new("A:2"));
        let mut selection = None;
        apply_tap(&mut selection, Tap::Vehicle(a.clone()), &api);
        let selected = selection.as_mut().unwrap();
        assert!(selected.id == a && selected.following);
        selected.following = false;
        apply_tap(&mut selection, Tap::Vehicle(a.clone()), &api);
        assert!(selection.as_ref().is_some_and(|s| s.id == a && s.following));
        apply_tap(&mut selection, Tap::Vehicle(b.clone()), &api);
        assert!(selection.as_ref().is_some_and(|s| s.id == b));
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
