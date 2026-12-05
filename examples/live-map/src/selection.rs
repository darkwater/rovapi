//! The selected vehicle: its details, fetched from the API, and the panel
//! that shows them.

use std::sync::{Arc, Mutex, PoisonError};

use eframe::egui::{self, RichText};
use rovapi_models::{LivePosition, Mode, Timestamp, Vehicle, VehicleActivity, VehicleId};

use crate::tracks;

/// Seconds between refreshing the details while selected.
const REFRESH_SECONDS: f64 = 15.0;

pub struct Selection {
    pub id: VehicleId,
    details: Arc<Mutex<Details>>,
    fetched_at: f64,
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
            details: Arc::new(Mutex::new(Details::Loading)),
            fetched_at: f64::NEG_INFINITY,
            centred: false,
        }
    }

    /// Fetches the details when they are due, keeping the last ones shown
    /// meanwhile.
    pub fn refresh(&mut self, context: &egui::Context, api: &str, now: f64) {
        if now - self.fetched_at < REFRESH_SECONDS {
            context.request_repaint_after_secs((self.fetched_at + REFRESH_SECONDS - now) as f32);
            return;
        }
        self.fetched_at = now;
        let details = Arc::clone(&self.details);
        let context = context.clone();
        let request = ehttp::Request::get(format!("{api}/vehicles/{}", self.id));
        ehttp::fetch(request, move |response| {
            let fetched = match response {
                Ok(response) if response.ok => {
                    match serde_json::from_slice::<Vehicle>(&response.bytes) {
                        Ok(vehicle) => Details::Loaded(Box::new(vehicle)),
                        Err(error) => Details::Failed(format!("unexpected answer: {error}")),
                    }
                }
                Ok(response) if response.status == 404 => {
                    Details::Failed("no longer tracked".to_owned())
                }
                Ok(response) => Details::Failed(format!("the API answered {}", response.status)),
                Err(error) => Details::Failed(error),
            };
            let mut details = details.lock().unwrap_or_else(PoisonError::into_inner);
            // A failed refresh keeps what was already shown.
            if matches!(fetched, Details::Loaded(_)) || !matches!(*details, Details::Loaded(_)) {
                *details = fetched;
            }
            context.request_repaint();
        });
    }

    /// The panel's contents. Returns false when it was closed.
    pub fn show(&self, ui: &mut egui::Ui, live: Option<&LivePosition>) -> bool {
        let mut open = true;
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
        open
    }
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
    if let Some(trip) = trip {
        if let Some(route) = &trip.route
            && let Some(name) = &route.long_name
        {
            row("Route", name.clone());
        }
        row("Run", trip.realtime_id.clone());
        if trip.trip.is_none() {
            row("Schedule", "not in the timetable".to_owned());
        }
    } else {
        row("Trip", "none".to_owned());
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
    fn delays_read_naturally() {
        assert_eq!(delay(None), "unknown");
        assert_eq!(delay(Some(20)), "on time");
        assert_eq!(delay(Some(150)), "3 min late");
        assert_eq!(delay(Some(-60)), "1 min early");
    }
}
