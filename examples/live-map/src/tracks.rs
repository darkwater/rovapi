//! The recent path of every vehicle on the map, built from live updates.

use std::collections::{HashMap, HashSet, VecDeque};

use eframe::egui::{Color32, Painter, Stroke};
use rovapi_models::{LiveMessage, LivePosition, Mode, VehicleId};
use walkers::{Projector, lat_lon};

/// Positions kept per vehicle: the path is drawn as this many minus one
/// segments.
const MAX_POINTS: usize = 8;
/// Each older segment is drawn this much more transparent than the next.
const FADE: f32 = 0.7;
/// A jump this far (in degrees, roughly 2 km) is not a path but a vehicle
/// that was gone for a while; its path starts over.
const MAX_STEP_DEGREES: f64 = 0.02;
const LINE_WIDTH: f32 = 3.5;
const DOT_RADIUS: f32 = 3.5;

/// The colour of a vehicle's path, by the mode of its route.
fn colour(mode: Option<Mode>) -> Color32 {
    match mode {
        Some(Mode::Bus | Mode::Trolleybus) => Color32::from_rgb(0x25, 0x63, 0xeb),
        Some(Mode::Tram | Mode::CableTram) => Color32::from_rgb(0xdc, 0x26, 0x26),
        Some(Mode::Metro | Mode::Monorail) => Color32::from_rgb(0x7c, 0x3a, 0xed),
        Some(Mode::Rail) => Color32::from_rgb(0xd9, 0x77, 0x06),
        Some(Mode::Ferry) => Color32::from_rgb(0x08, 0x91, 0xb2),
        // Runs that are not in the schedule, and rarer modes.
        _ => Color32::from_rgb(0x6b, 0x72, 0x80),
    }
}

#[derive(Default)]
struct Track {
    /// Oldest first, as `(latitude, longitude)`.
    points: VecDeque<(f64, f64)>,
    mode: Option<Mode>,
}

#[derive(Default)]
pub struct Tracks {
    tracks: HashMap<VehicleId, Track>,
}

impl Tracks {
    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn clear(&mut self) {
        self.tracks.clear();
    }

    pub fn apply(&mut self, message: LiveMessage) {
        match message {
            LiveMessage::Snapshot { vehicles } => {
                // Keep the paths of vehicles that are still in view.
                let present: HashSet<&VehicleId> =
                    vehicles.iter().map(|vehicle| &vehicle.id).collect();
                self.tracks.retain(|id, _| present.contains(id));
                for vehicle in &vehicles {
                    self.push(vehicle);
                }
            }
            LiveMessage::Update { vehicles } => {
                for vehicle in &vehicles {
                    self.push(vehicle);
                }
            }
            LiveMessage::Remove { ids } => {
                for id in ids {
                    self.tracks.remove(&id);
                }
            }
            LiveMessage::Error { message } => log::warn!("server: {message}"),
        }
    }

    fn push(&mut self, vehicle: &LivePosition) {
        let point = (vehicle.latitude, vehicle.longitude);
        let track = self.tracks.entry(vehicle.id.clone()).or_default();
        track.mode = vehicle.mode;
        let track = &mut track.points;
        match track.back() {
            Some(&last) if last == point => return,
            Some(&(latitude, longitude))
                if (latitude - point.0).abs() > MAX_STEP_DEGREES
                    || (longitude - point.1).abs() > MAX_STEP_DEGREES =>
            {
                track.clear();
            }
            _ => {}
        }
        track.push_back(point);
        if track.len() > MAX_POINTS {
            track.pop_front();
        }
    }

    /// Draws each vehicle as its path, newest segment strongest; vehicles
    /// seen in one place only are dots.
    pub fn paint(&self, painter: &Painter, projector: &Projector) {
        let visible = painter.clip_rect().expand(50.0);
        for track in self.tracks.values() {
            let colour = colour(track.mode);
            let screen: Vec<_> = track
                .points
                .iter()
                .map(|&(latitude, longitude)| {
                    projector.project(lat_lon(latitude, longitude)).to_pos2()
                })
                .collect();
            if !screen.iter().any(|point| visible.contains(*point)) {
                continue;
            }
            if let [point] = screen[..] {
                painter.circle_filled(point, DOT_RADIUS, colour);
                continue;
            }
            let mut alpha = 1.0;
            for segment in screen.windows(2).rev() {
                painter.line_segment(
                    [segment[0], segment[1]],
                    Stroke::new(LINE_WIDTH, colour.gamma_multiply(alpha)),
                );
                alpha *= FADE;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(id: &str, latitude: f64, longitude: f64) -> LivePosition {
        LivePosition {
            id: VehicleId::from(id.to_owned()),
            latitude,
            longitude,
            bearing: None,
            observed_at: "2026-12-05T12:00:00Z".parse().unwrap(),
            mode: Some(Mode::Bus),
            line: Some("12".to_owned()),
            color: None,
        }
    }

    fn track(tracks: &Tracks, id: &str) -> Vec<(f64, f64)> {
        tracks.tracks[id].points.iter().copied().collect()
    }

    #[test]
    fn paths_grow_with_distinct_positions_up_to_a_limit() {
        let mut tracks = Tracks::default();
        for step in 0..12 {
            let latitude = 52.0 + f64::from(step) * 0.001;
            let update = vec![at("A:1", latitude, 5.0), at("A:1", latitude, 5.0)];
            tracks.apply(LiveMessage::Update { vehicles: update });
        }
        let path = track(&tracks, "A:1");
        assert_eq!(path.len(), MAX_POINTS);
        assert_eq!(path.last(), Some(&(52.011, 5.0)));

        // A vehicle that reappears far away starts a new path.
        tracks.apply(LiveMessage::Update {
            vehicles: vec![at("A:1", 52.5, 5.0)],
        });
        assert_eq!(track(&tracks, "A:1"), [(52.5, 5.0)]);
    }

    #[test]
    fn snapshots_keep_paths_of_vehicles_still_in_view() {
        let mut tracks = Tracks::default();
        tracks.apply(LiveMessage::Update {
            vehicles: vec![at("A:1", 52.0, 5.0), at("A:2", 52.0, 5.0)],
        });
        tracks.apply(LiveMessage::Snapshot {
            vehicles: vec![at("A:1", 52.001, 5.0)],
        });
        assert_eq!(tracks.len(), 1);
        assert_eq!(track(&tracks, "A:1"), [(52.0, 5.0), (52.001, 5.0)]);
        tracks.apply(LiveMessage::Remove {
            ids: vec![VehicleId::from("A:1".to_owned())],
        });
        assert_eq!(tracks.len(), 0);
    }
}
