//! A debug window, hidden until asked for: statistics about drawing and the
//! live stream, and the drawing settings.

use std::collections::BTreeSet;

use eframe::egui;
use rovapi_models::{Bounds, LiveMessage, MAX_TRAIL_SECONDS, StopDetail};

use crate::{Preferences, stops::Colours, tracks::PaintStats};

/// Fingers touching at once that toggle the window.
const TOGGLE_TOUCHES: usize = 5;

#[derive(Default)]
pub struct Debug {
    open: bool,
    /// Whether the keys were held last frame, to toggle once per press.
    keys_held: bool,
    /// Fingers on the screen, followed per event: a quick tap can begin and
    /// end within one frame, where egui's own count would miss it.
    touches: BTreeSet<egui::TouchId>,
}

/// What came in over the live stream on this page.
#[derive(Default)]
pub struct StreamStats {
    pub messages: u64,
    pub bytes: u64,
    pub subscriptions: u64,
    pub snapshots: u64,
    pub last_snapshot: Option<(usize, usize)>,
    pub updates: u64,
    pub updated_vehicles: u64,
    pub removed_vehicles: u64,
}

impl StreamStats {
    pub fn received(&mut self, message: &LiveMessage, bytes: usize) {
        self.messages += 1;
        self.bytes += bytes as u64;
        match message {
            LiveMessage::Snapshot { vehicles } => {
                self.snapshots += 1;
                self.last_snapshot = Some((vehicles.len(), bytes));
            }
            LiveMessage::Update { vehicles } => {
                self.updates += 1;
                self.updated_vehicles += vehicles.len() as u64;
            }
            LiveMessage::Remove { ids } => self.removed_vehicles += ids.len() as u64,
            LiveMessage::Error { .. } => {}
        }
    }
}

pub struct Stats<'a> {
    /// CPU time of the previous frame, where the platform reports it.
    pub cpu_seconds: Option<f32>,
    pub paint: PaintStats,
    pub vehicles: usize,
    pub stops: usize,
    pub stop_detail: StopDetail,
    pub points: usize,
    pub stream: &'a StreamStats,
    pub zoom: f64,
    pub subscribed: Option<Bounds>,
    pub url: &'a str,
}

impl Debug {
    /// Toggles the window when Ctrl+Shift+Alt are all held, or a fifth
    /// finger touches the screen (a five-finger tap).
    pub fn toggle_on_gesture(&mut self, context: &egui::Context) {
        context.input(|input| {
            let keys_held = input.modifiers.ctrl && input.modifiers.shift && input.modifiers.alt;
            if keys_held && !self.keys_held {
                self.open = !self.open;
            }
            self.keys_held = keys_held;

            for event in &input.raw.events {
                let egui::Event::Touch { id, phase, .. } = event else {
                    continue;
                };
                match phase {
                    egui::TouchPhase::Start => {
                        self.touches.insert(*id);
                        if self.touches.len() == TOGGLE_TOUCHES {
                            self.open = !self.open;
                        }
                    }
                    egui::TouchPhase::End | egui::TouchPhase::Cancel => {
                        self.touches.remove(id);
                    }
                    egui::TouchPhase::Move => {}
                }
            }
        });
    }

    pub fn show(&mut self, context: &egui::Context, preferences: &mut Preferences, stats: &Stats) {
        egui::Window::new("Debug")
            .open(&mut self.open)
            .default_pos([10.0, 50.0])
            .resizable(false)
            .show(context, |ui| {
                ui.heading("Drawing");
                egui::Grid::new("drawing").num_columns(2).show(ui, |ui| {
                    row(
                        ui,
                        "CPU per frame",
                        match stats.cpu_seconds {
                            Some(seconds) => format!("{:.2} ms", seconds * 1000.0),
                            None => "not reported".to_owned(),
                        },
                    );
                    row(
                        ui,
                        "Frame interval",
                        format!("{:.0} ms", ui.input(|input| input.stable_dt) * 1000.0),
                    );
                    row(
                        ui,
                        "Pixels per point",
                        format!("{:.2}", context.pixels_per_point()),
                    );
                    row(ui, "Zoom", format!("{:.2}", stats.zoom));
                    row(
                        ui,
                        "Vehicles drawn",
                        format!("{} of {}", stats.paint.vehicles, stats.vehicles),
                    );
                    row(ui, "Positions held", stats.points.to_string());
                    row(
                        ui,
                        "Path mesh",
                        format!(
                            "{} vertices, {} triangles",
                            stats.paint.vertices, stats.paint.triangles
                        ),
                    );
                });

                ui.separator();
                ui.heading("Live stream");
                let stream = stats.stream;
                egui::Grid::new("stream").num_columns(2).show(ui, |ui| {
                    row(ui, "Server", stats.url.to_owned());
                    row(
                        ui,
                        "Messages",
                        format!("{} ({})", stream.messages, size(stream.bytes as usize)),
                    );
                    row(ui, "Subscriptions", stream.subscriptions.to_string());
                    row(
                        ui,
                        "Last snapshot",
                        match stream.last_snapshot {
                            Some((vehicles, bytes)) => {
                                format!("{vehicles} vehicles, {}", size(bytes))
                            }
                            None => "none yet".to_owned(),
                        },
                    );
                    row(
                        ui,
                        "Updates",
                        format!(
                            "{} messages, {} positions",
                            stream.updates, stream.updated_vehicles
                        ),
                    );
                    row(ui, "Removals", stream.removed_vehicles.to_string());
                    row(
                        ui,
                        "Subscribed area",
                        match stats.subscribed {
                            Some(bounds) => format!(
                                "{:.3},{:.3} – {:.3},{:.3}",
                                bounds.min_lat, bounds.min_lon, bounds.max_lat, bounds.max_lon
                            ),
                            None => "none".to_owned(),
                        },
                    );
                });

                ui.separator();
                ui.heading("Trails");
                let settings = &mut preferences.trails;
                let mut minutes = settings.fade_seconds / 60.0;
                if ui
                    .add(
                        egui::Slider::new(&mut minutes, 0.5..=f64::from(MAX_TRAIL_SECONDS) / 60.0)
                            .text("fade out after (min)"),
                    )
                    .changed()
                {
                    settings.fade_seconds = minutes * 60.0;
                }
                ui.checkbox(&mut settings.taper, "Narrow with the fade");
                ui.add(egui::Slider::new(&mut settings.line_width, 0.5..=12.0).text("line width"));
                ui.add(egui::Slider::new(&mut settings.dot_radius, 0.0..=10.0).text("dot radius"));
                ui.label(format!(
                    "Drawn at {:.0}% of these at this zoom",
                    settings.scale(stats.zoom) * 100.0
                ));
                ui.add(
                    egui::Slider::new(&mut settings.full_size_zoom, 5.0..=18.0)
                        .text("full size from zoom"),
                );
                ui.add(
                    egui::Slider::new(&mut settings.shrink_per_zoom, 0.5..=1.0)
                        .text("size kept per zoom level out"),
                );
                ui.add(
                    egui::Slider::new(&mut settings.min_scale, 0.05..=1.0).text("smallest size"),
                );

                ui.separator();
                ui.heading("Stops");
                ui.label(format!(
                    "{} {} at zoom {:.1}",
                    stats.stops,
                    match stats.stop_detail {
                        StopDetail::Train => "train stations",
                        StopDetail::Metro => "train and metro stations",
                        StopDetail::Major => "stations and major stops",
                        StopDetail::Places => "stations and stops",
                        StopDetail::Platforms => "platforms and separate stops",
                    },
                    stats.zoom
                ));
                let settings = &mut preferences.stops;
                for (from, text) in [
                    (&mut settings.metro_zoom, "metro stations from zoom"),
                    (&mut settings.major_zoom, "major stops from zoom"),
                    (&mut settings.places_zoom, "all stops from zoom"),
                    (&mut settings.platforms_zoom, "separate platforms from zoom"),
                ] {
                    ui.add(egui::Slider::new(from, 5.0..=20.0).step_by(0.1).text(text));
                }
                egui::ComboBox::from_label("stop colours")
                    .selected_text(settings.colours.name())
                    .show_ui(ui, |ui| {
                        for colours in Colours::ALL {
                            ui.selectable_value(&mut settings.colours, colours, colours.name());
                        }
                    });
                ui.add(egui::Slider::new(&mut settings.size, 1.0..=20.0).text("stop size"));
                ui.add(egui::Slider::new(&mut settings.min_size, 0.5..=8.0).text("smallest size"));

                ui.separator();
                ui.heading("Display");
                ui.label("Times");
                ui.horizontal_wrapped(|ui| {
                    for style in crate::times::Style::ALL {
                        ui.radio_value(&mut preferences.times.style, style, style.example());
                    }
                });
                ui.checkbox(&mut preferences.times.seconds, "Show seconds");
                if ui.button("Defaults").clicked() {
                    *preferences = Preferences::default();
                }
            });
    }
}

fn row(ui: &mut egui::Ui, label: &str, value: String) {
    ui.label(label);
    ui.label(value);
    ui.end_row();
}

fn size(bytes: usize) -> String {
    match bytes {
        0..1024 => format!("{bytes} B"),
        1024..1_048_576 => format!("{:.1} KB", bytes as f64 / 1024.0),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(id: u64, phase: egui::TouchPhase) -> egui::Event {
        egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: egui::TouchId(id),
            phase,
            pos: egui::Pos2::ZERO,
            force: None,
        }
    }

    #[test]
    fn a_five_finger_tap_within_one_frame_toggles_once() {
        let context = egui::Context::default();
        let mut debug = Debug::default();
        let mut events: Vec<_> = (0..5)
            .map(|id| touch(id, egui::TouchPhase::Start))
            .collect();
        events.extend((0..5).map(|id| touch(id, egui::TouchPhase::End)));
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        context
            .run_ui(input, |ui| debug.toggle_on_gesture(ui.ctx()))
            .textures_delta
            .clear();
        assert!(debug.open);
        assert!(debug.touches.is_empty());

        // Four fingers do nothing.
        let input = egui::RawInput {
            events: (0..4)
                .map(|id| touch(id, egui::TouchPhase::Start))
                .collect(),
            ..Default::default()
        };
        context
            .run_ui(input, |ui| debug.toggle_on_gesture(ui.ctx()))
            .textures_delta
            .clear();
        assert!(debug.open);
    }
}
