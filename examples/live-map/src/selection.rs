//! The selected vehicle: its details, fetched from the API, and the panel
//! that shows them.

use std::sync::{Arc, Mutex, PoisonError};

use eframe::egui::{self, Color32, RichText};
use rovapi_models::{
    CallStatus, Date, LivePosition, Mode, StopCall, Timestamp, TripDetails, TripId, Vehicle,
    VehicleActivity, VehicleId,
};

use crate::{api, tracks};

/// Seconds between refreshing the details while selected.
const REFRESH_SECONDS: f64 = 15.0;
/// Times read `HH:MM (+M)`: the planned time, then the delay in whole
/// minutes when there is one, red when late and blue when early.
const LATE: Color32 = Color32::from_rgb(0xf0, 0x84, 0x6c);
const EARLY: Color32 = Color32::from_rgb(0x6c, 0xa8, 0xf0);

pub struct Selection {
    pub id: VehicleId,
    /// The vehicle as last seen on the map, kept while it is out of view.
    live: Option<LivePosition>,
    details: Arc<Mutex<Details>>,
    fetched_at: f64,
    /// Its trip with live times per stop, and which trip was last asked for.
    trip: Arc<Mutex<Option<Arc<TripDetails>>>>,
    trip_fetched: Option<(TripId, f64)>,
    /// The trip whose stop list has been scrolled to where the vehicle is.
    scrolled: Option<TripId>,
    /// Whether the map has been centred on the vehicle since it was chosen.
    pub centred: bool,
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
            trip_fetched: None,
            scrolled: None,
            centred: false,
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

    /// The panel's contents. Returns false when it was closed.
    pub fn show(&mut self, ui: &mut egui::Ui) -> bool {
        let mut open = true;
        let live = self.live.as_ref();
        ui.horizontal(|ui| {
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
            ui.heading(title);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("✕").on_hover_text("Close").clicked() {
                    open = false;
                }
            });
        });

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
                        ui.label(RichText::new(format!("to {}", destination.name)).size(16.0));
                    }
                    ui.add_space(6.0);
                    egui::Grid::new("vehicle details")
                        .num_columns(2)
                        .spacing([12.0, 4.0])
                        .show(ui, |ui| rows(ui, vehicle));
                }
            }
        }

        if let Some(trip) = self.trip() {
            ui.separator();
            let scroll = self.scrolled.as_ref() != Some(&trip.trip.id);
            stops(ui, &trip, scroll);
            self.scrolled = Some(trip.trip.id.clone());
        }
        open
    }
}

/// The trip's stops with their times, the passed ones dimmed and the
/// list scrolled once to where the vehicle is.
fn stops(ui: &mut egui::Ui, trip: &TripDetails, scroll: bool) {
    let mut scrolled = !scroll;
    egui::Grid::new("stops")
        .num_columns(2)
        .spacing([12.0, 3.0])
        .show(ui, |ui| {
            for call in &trip.calls {
                let status = call.realtime.as_ref().and_then(|live| live.status);
                let (planned, delay) = call_time(call);
                let style = |text: RichText| match status {
                    Some(CallStatus::Departed) => text.weak(),
                    Some(CallStatus::Skipped) => text.weak().strikethrough(),
                    Some(CallStatus::AtStop) => text.strong(),
                    _ => text,
                };
                let row = ui
                    .horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        ui.label(style(RichText::new(planned).monospace()));
                        if let Some((text, late)) = delay_minutes(delay) {
                            let colour = if late { LATE } else { EARLY };
                            ui.label(style(RichText::new(text).monospace().color(colour)));
                        }
                    })
                    .response;
                ui.label(style(RichText::new(&call.stop.name)));
                ui.end_row();
                if !scrolled && status != Some(CallStatus::Departed) {
                    row.scroll_to_me(Some(egui::Align::Center));
                    scrolled = true;
                }
            }
        });
}

/// A delay as `(+M)` or `(-M)` in whole minutes, and whether it is late;
/// `None` when it rounds to no delay.
fn delay_minutes(seconds: i64) -> Option<(String, bool)> {
    let minutes = (seconds as f64 / 60.0).round() as i64;
    match minutes {
        0 => None,
        1.. => Some((format!("(+{minutes})"), true)),
        _ => Some((format!("({minutes})"), false)),
    }
}

/// A call's planned local clock time, and how far the expected time is
/// from it in seconds.
fn call_time(call: &StopCall) -> (String, i64) {
    let Some(planned) = call.departure_seconds.or(call.arrival_seconds) else {
        return (String::new(), 0);
    };
    let delay = call
        .realtime
        .as_ref()
        .and_then(|live| {
            let expected = live.expected_departure.or(live.expected_arrival)?;
            let scheduled = call.departure.or(call.arrival)?;
            Some(expected.duration_since(scheduled).as_secs())
        })
        .unwrap_or(0);
    (clock(i64::from(planned)), delay)
}

/// Seconds into a service day as `HH:MM`, past midnight wrapping round.
fn clock(seconds: i64) -> String {
    let minutes = seconds.div_euclid(60);
    format!(
        "{:02}:{:02}",
        minutes.div_euclid(60).rem_euclid(24),
        minutes.rem_euclid(60)
    )
}

fn rows(ui: &mut egui::Ui, vehicle: &Vehicle) {
    let mut row = |label: &str, value: String| {
        ui.label(RichText::new(label).weak());
        ui.label(value);
        ui.end_row();
    };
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
    fn service_day_times_read_as_clock_times() {
        assert_eq!(clock(8 * 3600 + 5 * 60), "08:05");
        assert_eq!(clock(25 * 3600 + 30 * 60 + 59), "01:30");
    }

    #[test]
    fn delays_read_in_whole_minutes() {
        assert_eq!(delay_minutes(20), None);
        assert_eq!(delay_minutes(150), Some(("(+3)".to_owned(), true)));
        assert_eq!(delay_minutes(-60), Some(("(-1)".to_owned(), false)));
    }

    #[test]
    fn delays_read_naturally() {
        assert_eq!(delay(None), "unknown");
        assert_eq!(delay(Some(20)), "on time");
        assert_eq!(delay(Some(150)), "3 min late");
        assert_eq!(delay(Some(-60)), "1 min early");
    }
}
