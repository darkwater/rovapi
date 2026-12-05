//! The selected vehicle: its details, fetched from the API, and the panel
//! that shows them.

use std::sync::{Arc, Mutex, PoisonError};

use eframe::egui::{self, RichText};
use rovapi_models::{
    CallStatus, Date, LivePosition, Mode, StopCall, Timestamp, TripDetails, TripId, Vehicle,
    VehicleActivity, VehicleDay, VehicleId,
};

use crate::{api, times, tracks};

/// Seconds between refreshing the details while selected.
const REFRESH_SECONDS: f64 = 15.0;

pub struct Selection {
    pub id: VehicleId,
    /// The vehicle as last seen on the map, kept while it is out of view.
    live: Option<LivePosition>,
    details: Arc<Mutex<Details>>,
    fetched_at: f64,
    /// Its trip with live times per stop, and which trip was last asked for.
    trip: Arc<Mutex<Option<Arc<TripDetails>>>>,
    /// The trips it ran and those planned for it.
    day: Arc<Mutex<Option<VehicleDay>>>,
    trip_fetched: Option<(TripId, f64)>,
    /// The trip whose stop list has been scrolled to where the vehicle is.
    scrolled: Option<TripId>,
    /// Whether the map keeps the vehicle in its centre; until panned by hand.
    pub following: bool,
}

enum Details {
    Loading,
    Loaded(Box<Vehicle>),
    Failed(String),
}

impl Selection {
    pub fn new(id: VehicleId) -> Self {
        Self {
            id,
            live: None,
            details: Arc::new(Mutex::new(Details::Loading)),
            fetched_at: f64::NEG_INFINITY,
            trip: Arc::new(Mutex::new(None)),
            day: Arc::new(Mutex::new(None)),
            trip_fetched: None,
            scrolled: None,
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

    /// Fetches the vehicle's details and its trip's when they are due,
    /// keeping the last ones shown meanwhile.
    pub fn refresh(&mut self, context: &egui::Context, api: &str, now: f64) {
        if now - self.fetched_at >= REFRESH_SECONDS {
            self.fetched_at = now;
            let details = Arc::clone(&self.details);
            let url = format!(
                "{api}/vehicles/{}",
                rovapi_models::encode_path_segment(self.id.as_str())
            );
            api::fetch_json::<Vehicle>(context, url, move |result| {
                let fetched = match result {
                    Ok(vehicle) => Details::Loaded(Box::new(vehicle)),
                    Err(error) => Details::Failed(error),
                };
                let mut details = details.lock().unwrap_or_else(PoisonError::into_inner);
                // A failed refresh keeps what was already shown.
                if matches!(fetched, Details::Loaded(_)) || !matches!(*details, Details::Loaded(_))
                {
                    *details = fetched;
                }
            });
            let day = Arc::clone(&self.day);
            let url = format!(
                "{api}/vehicles/{}/trips",
                rovapi_models::encode_path_segment(self.id.as_str())
            );
            api::fetch_json::<VehicleDay>(context, url, move |result| {
                if let Ok(fetched) = result {
                    *day.lock().unwrap_or_else(PoisonError::into_inner) = Some(fetched);
                }
            });
        }
        // The trip right away once known (or changed), then along with the
        // vehicle.
        if let Some((trip, date)) = self.current_trip()
            && self
                .trip_fetched
                .as_ref()
                .is_none_or(|(fetched, at)| *fetched != trip || now - at >= REFRESH_SECONDS)
        {
            let shared = Arc::clone(&self.trip);
            let url = format!(
                "{api}/trips/{}?date={date}",
                rovapi_models::encode_path_segment(trip.as_str())
            );
            self.trip_fetched = Some((trip, now));
            api::fetch_json::<TripDetails>(context, url, move |result| match result {
                Ok(details) => {
                    *shared.lock().unwrap_or_else(PoisonError::into_inner) =
                        Some(Arc::new(details));
                }
                Err(error) => log::warn!("could not fetch the trip: {error}"),
            });
        }
        context.request_repaint_after_secs((self.fetched_at + REFRESH_SECONDS - now) as f32);
    }

    /// The scheduled trip the vehicle is on and its service date, once its
    /// details are in.
    fn current_trip(&self) -> Option<(TripId, Date)> {
        let details = self.details.lock().unwrap_or_else(PoisonError::into_inner);
        let Details::Loaded(vehicle) = &*details else {
            return None;
        };
        let trip = vehicle.trip.as_ref()?;
        Some((trip.trip.as_ref()?.id.clone(), trip.service_date))
    }

    pub fn trip_id(&self) -> Option<TripId> {
        self.current_trip().map(|(trip, _)| trip)
    }

    /// The current trip's stops and live times, once fetched.
    pub fn trip(&self) -> Option<Arc<TripDetails>> {
        let current = self.trip_id()?;
        let trip = self.trip.lock().unwrap_or_else(PoisonError::into_inner);
        trip.as_ref()
            .filter(|trip| trip.trip.id == current)
            .map(Arc::clone)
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
                if let Some(live) = live {
                    let (background, text) = tracks::badge_colours(live);
                    let label = live.line.as_deref().unwrap_or("?");
                    egui::Frame::new()
                        .fill(background)
                        .corner_radius(4.0)
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .show(ui, |ui| ui.label(RichText::new(label).strong().color(text)));
                }
                let title = live.map_or_else(|| self.id.to_string(), tracks::title);
                ui.add(egui::Label::new(RichText::new(title).heading()).truncate());
            },
            |ui| {
                if ui.button("✕").on_hover_text("Close").clicked() {
                    open = false;
                }
            },
        );

        {
            let details = self.details.lock().unwrap_or_else(PoisonError::into_inner);
            match &*details {
                Details::Loading => {
                    ui.spinner();
                }
                Details::Failed(error) => {
                    ui.label(format!("Could not load details: {error}"));
                }
                Details::Loaded(vehicle) => {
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
                    rows(ui, vehicle);
                }
            }
        }

        if let Some(trip) = self.trip() {
            ui.separator();
            let scroll = self.scrolled.as_ref() != Some(&trip.trip.id);
            stops(ui, &trip, scroll, times);
            self.scrolled = Some(trip.trip.id.clone());
        }
        let day = self.day.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(day) = day.as_ref().filter(|day| day.trips.len() > 1) {
            ui.separator();
            let line = self.live.as_ref().and_then(|live| live.line.as_deref());
            day_trips(ui, day, line, times);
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
    let plain = times::Format {
        style: times::Style::Planned,
        ..times
    };
    let rows: Vec<_> = day
        .trips
        .iter()
        .map(|trip| {
            let time = trip
                .departure_seconds
                .map(|seconds| plain.show(i64::from(seconds), None).time.0)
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
/// expected (or, once passed, actual) time is from it in seconds:
/// departures compared with departures, arrivals with arrivals.
fn call_time(call: &StopCall) -> Option<(i64, Option<i64>)> {
    let planned = call.departure_seconds.or(call.arrival_seconds)?;
    let delay = call.realtime.as_ref().and_then(|live| {
        let pairs = [
            (live.expected_departure, call.departure),
            (live.expected_arrival, call.arrival),
        ];
        pairs
            .into_iter()
            .find_map(|(expected, scheduled)| Some(expected?.duration_since(scheduled?).as_secs()))
    });
    Some((i64::from(planned), delay))
}

fn rows(ui: &mut egui::Ui, vehicle: &Vehicle) {
    let mut rows = Vec::new();
    let mut row = |label: &'static str, value: String| rows.push((label, value));
    row("Delay", delay(vehicle.delay_seconds));
    row("Status", activity(vehicle.activity).to_owned());
    let age = Timestamp::now()
        .duration_since(vehicle.observed_at)
        .as_secs()
        .max(0);
    let reported = match age {
        0..60 => format!("{age} s ago"),
        _ => format!("{} min ago", age / 60),
    };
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
    if trip
        .and_then(|trip| trip.route.as_ref())
        .is_none_or(|route| route.mode != Mode::Rail)
    {
        row("Vehicle", vehicle.number.to_string());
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

fn delay(seconds: Option<i32>) -> String {
    let Some(seconds) = seconds else {
        return "unknown".to_owned();
    };
    let minutes = (f64::from(seconds) / 60.0).round() as i64;
    match minutes {
        0 => "on time".to_owned(),
        1.. => format!("{minutes} min late"),
        _ => format!("{} min early", -minutes),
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
    fn the_header_is_one_line_high_in_a_scrolling_panel() {
        let context = egui::Context::default();
        let mut selection = Selection::new(VehicleId::from("QBUZZ:7468".to_owned()));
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

    #[test]
    fn delays_read_naturally() {
        assert_eq!(delay(None), "unknown");
        assert_eq!(delay(Some(20)), "on time");
        assert_eq!(delay(Some(150)), "3 min late");
        assert_eq!(delay(Some(-60)), "1 min early");
    }
}
