//! The recent path of every vehicle on the map, built from live updates.

use std::collections::{HashMap, HashSet, VecDeque};

use eframe::egui::{self, Color32, Response, RichText, Stroke, Ui};
use rovapi_models::{LiveMessage, LivePosition, Mode, Timestamp, VehicleId};
use walkers::{Projector, lat_lon};

/// Positions kept per vehicle, and asked of the server on subscribing: about
/// five minutes for most vehicles (measured: trains report every 10 s; nine
/// in ten buses moved at most 29 times in five minutes).
pub const MAX_POINTS: usize = 32;
/// Paths fade linearly with the age of each stretch, to nothing at this
/// many seconds old.
const FADE_SECONDS: f64 = 8.0 * 60.0;
/// Pieces per segment, so the transparency fades smoothly along it.
const PIECES: usize = 4;
/// A jump this far (in degrees, roughly 2 km) is not a path but a vehicle
/// that was gone for a while; its path starts over.
const MAX_STEP_DEGREES: f64 = 0.02;
const LINE_WIDTH: f32 = 3.5;
const DOT_RADIUS: f32 = 3.5;
/// How close (in points) the pointer must be to a dot to describe it.
const HOVER_RADIUS: f32 = 12.0;

/// The least intensity (0 black, 1 white) a vehicle is drawn with. Some
/// line colours, night buses' especially, are black or navy and vanish on
/// the dark map; they are lifted towards white until they reach this.
///
/// NOTE: this is tuned for the dark basemap (see `basemap`). When a light
/// map is added, flip it into a maximum for that map, darkening colours
/// that are too close to white.
const MIN_INTENSITY: f32 = 0.3;

/// `colour`, lightened just enough to stand out on the dark map.
fn legible(colour: Color32) -> Color32 {
    let intensity = colour.intensity();
    if intensity >= MIN_INTENSITY {
        return colour;
    }
    // Intensity is linear in the gamma-space mix with white.
    let mix = (MIN_INTENSITY - intensity) / (1.0 - intensity);
    colour.lerp_to_gamma(Color32::WHITE, mix)
}

/// The colour of a vehicle: its line's colour when the operator publishes
/// one, otherwise a muted colour for its mode, so the two are not confused.
fn colour(vehicle: &LivePosition) -> Color32 {
    if let Some(colour) = vehicle.color.as_deref().and_then(parse_hex) {
        return legible(colour);
    }
    match vehicle.mode {
        Some(Mode::Bus | Mode::Trolleybus) => Color32::from_rgb(0x7d, 0x8a, 0xa3),
        Some(Mode::Tram | Mode::CableTram) => Color32::from_rgb(0xa8, 0x7f, 0x86),
        Some(Mode::Metro | Mode::Monorail) => Color32::from_rgb(0x94, 0x88, 0xad),
        Some(Mode::Rail) => Color32::from_rgb(0xb0, 0xa0, 0x7a),
        Some(Mode::Ferry) => Color32::from_rgb(0x7a, 0x9f, 0xa6),
        // Runs that are not in the schedule, and rarer modes.
        _ => Color32::from_rgb(0x8c, 0x8c, 0x8c),
    }
}

/// `RRGGBB`, as GTFS route colours are written.
fn parse_hex(hex: &str) -> Option<Color32> {
    let value = u32::from_str_radix(hex, 16)
        .ok()
        .filter(|_| hex.len() == 6)?;
    let [_, red, green, blue] = value.to_be_bytes();
    Some(Color32::from_rgb(red, green, blue))
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Bus => "Bus",
        Mode::Trolleybus => "Trolleybus",
        Mode::Tram | Mode::CableTram => "Tram",
        Mode::Metro => "Metro",
        Mode::Rail => "Train",
        Mode::Ferry => "Ferry",
        Mode::Monorail => "Monorail",
        Mode::AerialLift => "Cable car",
        Mode::Funicular => "Funicular",
        Mode::Other => "Vehicle",
    }
}

struct Track {
    /// Oldest first.
    points: VecDeque<Point>,
    latest: LivePosition,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    latitude: f64,
    longitude: f64,
    /// When the vehicle was here, in Unix seconds.
    at: f64,
}

fn unix_seconds(at: Timestamp) -> f64 {
    at.as_millisecond() as f64 / 1000.0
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
                for vehicle in vehicles {
                    self.push(vehicle);
                }
            }
            LiveMessage::Update { vehicles } => {
                for vehicle in vehicles {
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

    fn push(&mut self, mut vehicle: LivePosition) {
        let point = Point {
            latitude: vehicle.latitude,
            longitude: vehicle.longitude,
            at: unix_seconds(vehicle.observed_at),
        };
        let trail = std::mem::take(&mut vehicle.trail);
        let track = self
            .tracks
            .entry(vehicle.id.clone())
            .or_insert_with(|| Track {
                points: VecDeque::new(),
                latest: vehicle.clone(),
            });
        track.latest = vehicle;
        if !trail.is_empty() {
            // The server's memory of the path replaces ours; it ends here.
            track.points.clear();
            for waypoint in trail {
                let point = Point {
                    latitude: waypoint.0,
                    longitude: waypoint.1,
                    at: unix_seconds(waypoint.2),
                };
                extend(&mut track.points, point);
            }
        }
        extend(&mut track.points, point);
    }

    /// Draws each vehicle as a dot at its last position, trailing its path
    /// faded by age, and describes the vehicle nearest the pointer.
    pub fn paint(&self, ui: &Ui, response: &Response, projector: &Projector) {
        let now = unix_seconds(Timestamp::now());
        let painter = ui.painter();
        let visible = painter.clip_rect().expand(50.0);
        let pointer = response.hover_pos();
        let mut nearest: Option<(f32, egui::Pos2, &Track)> = None;
        for track in self.tracks.values() {
            let colour = colour(&track.latest);
            let screen: Vec<_> = track
                .points
                .iter()
                .map(|point| {
                    let position = lat_lon(point.latitude, point.longitude);
                    (projector.project(position).to_pos2(), point.at)
                })
                .collect();
            if !screen.iter().any(|(point, _)| visible.contains(*point)) {
                continue;
            }
            // Newest first; each piece is as opaque as its stretch is recent.
            for segment in screen.windows(2).rev() {
                let [(older, older_at), (newer, newer_at)] = [segment[0], segment[1]];
                if now - newer_at >= FADE_SECONDS {
                    break;
                }
                for piece in 0..PIECES {
                    let start = piece as f32 / PIECES as f32;
                    let end = (piece + 1) as f32 / PIECES as f32;
                    let middle = f64::from((start + end) / 2.0);
                    let at = newer_at + (older_at - newer_at) * middle;
                    let alpha = (1.0 - (now - at) / FADE_SECONDS).clamp(0.0, 1.0) as f32;
                    if alpha <= 0.0 {
                        break;
                    }
                    painter.line_segment(
                        [newer.lerp(older, start), newer.lerp(older, end)],
                        Stroke::new(LINE_WIDTH, colour.gamma_multiply(alpha)),
                    );
                }
            }
            let Some(&(last, _)) = screen.last() else {
                continue;
            };
            painter.circle_filled(last, DOT_RADIUS, colour);
            if let Some(pointer) = pointer {
                let distance = last.distance_sq(pointer);
                if nearest.is_none_or(|(closest, _, _)| distance < closest) {
                    nearest = Some((distance, last, track));
                }
            }
        }

        let Some((distance, dot, track)) = nearest else {
            return;
        };
        if distance > HOVER_RADIUS * HOVER_RADIUS {
            return;
        }
        painter.circle_stroke(
            dot,
            DOT_RADIUS + 3.0,
            Stroke::new(2.0, ui.visuals().strong_text_color()),
        );
        egui::Tooltip::always_open(ui.ctx().clone(), response.layer_id, response.id, dot)
            .gap(DOT_RADIUS + 6.0)
            .show(|ui| describe(ui, &track.latest));
    }
}

/// Adds a position to a path, unless the path already ends there. A big
/// jump starts the path over.
fn extend(points: &mut VecDeque<Point>, point: Point) {
    match points.back() {
        Some(last) if (last.latitude, last.longitude) == (point.latitude, point.longitude) => {
            return;
        }
        Some(last)
            if (last.latitude - point.latitude).abs() > MAX_STEP_DEGREES
                || (last.longitude - point.longitude).abs() > MAX_STEP_DEGREES =>
        {
            points.clear();
        }
        _ => {}
    }
    points.push_back(point);
    if points.len() > MAX_POINTS {
        points.pop_front();
    }
}

fn describe(ui: &mut Ui, vehicle: &LivePosition) {
    let (operator, number) = vehicle
        .id
        .as_str()
        .split_once(':')
        .unwrap_or(("", vehicle.id.as_str()));
    let title = match (vehicle.mode, vehicle.line.as_deref()) {
        // Train "lines" are the service, such as Intercity; add the number.
        (Some(Mode::Rail), Some(service)) => format!("{service} {number}"),
        (Some(Mode::Rail), None) => format!("Train {number}"),
        (Some(mode), Some(line)) => format!("{} {line}", mode_name(mode)),
        (Some(mode), None) => mode_name(mode).to_owned(),
        (None, _) => "Not on a scheduled trip".to_owned(),
    };
    ui.label(RichText::new(title).strong());
    if vehicle.mode == Some(Mode::Rail) {
        ui.label(operator);
    } else {
        ui.label(format!("{operator} · vehicle {number}"));
    }
    let age = Timestamp::now()
        .duration_since(vehicle.observed_at)
        .as_secs()
        .max(0);
    ui.label(match age {
        0..60 => format!("Reported {age} s ago"),
        _ => format!("Reported {} min ago", age / 60),
    });
}

#[cfg(test)]
mod tests {
    use rovapi_models::Waypoint;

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
            trail: Vec::new(),
        }
    }

    fn track(tracks: &Tracks, id: &str) -> Vec<(f64, f64)> {
        tracks.tracks[id]
            .points
            .iter()
            .map(|point| (point.latitude, point.longitude))
            .collect()
    }

    #[test]
    fn paths_grow_with_distinct_positions_up_to_a_limit() {
        let mut tracks = Tracks::default();
        for step in 0..MAX_POINTS + 4 {
            let latitude = 52.0 + step as f64 * 0.001;
            let update = vec![at("A:1", latitude, 5.0), at("A:1", latitude, 5.0)];
            tracks.apply(LiveMessage::Update { vehicles: update });
        }
        let path = track(&tracks, "A:1");
        assert_eq!(path.len(), MAX_POINTS);
        assert_eq!(
            path.last(),
            Some(&(52.0 + (MAX_POINTS + 3) as f64 * 0.001, 5.0))
        );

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

    #[test]
    fn line_colours_come_first_then_muted_mode_colours() {
        let mut vehicle = at("A:1", 52.0, 5.0);
        assert_eq!(colour(&vehicle), Color32::from_rgb(0x7d, 0x8a, 0xa3));
        vehicle.color = Some("FF0010".to_owned());
        assert_eq!(colour(&vehicle), Color32::from_rgb(0xff, 0x00, 0x10));
        vehicle.color = Some("nonsense".to_owned());
        assert_eq!(colour(&vehicle), Color32::from_rgb(0x7d, 0x8a, 0xa3));
        assert_eq!(parse_hex("12345"), None);
    }

    #[test]
    fn server_trails_replace_the_path() {
        let mut tracks = Tracks::default();
        tracks.apply(LiveMessage::Update {
            vehicles: vec![at("A:1", 52.1, 5.0)],
        });
        let mut vehicle = at("A:1", 52.003, 5.0);
        vehicle.trail = [52.001, 52.002, 52.003]
            .map(|latitude| Waypoint(latitude, 5.0, vehicle.observed_at))
            .to_vec();
        tracks.apply(LiveMessage::Snapshot {
            vehicles: vec![vehicle],
        });
        assert_eq!(
            track(&tracks, "A:1"),
            [(52.001, 5.0), (52.002, 5.0), (52.003, 5.0)]
        );
    }

    #[test]
    fn dark_line_colours_are_lifted_and_others_kept() {
        let navy = Color32::from_rgb(0x00, 0x33, 0x66);
        let lifted = legible(navy);
        assert!(lifted.intensity() >= MIN_INTENSITY - 0.01);
        assert!(lifted.b() > lifted.r(), "keeps its hue: {lifted:?}");
        assert!(legible(Color32::BLACK).intensity() >= MIN_INTENSITY - 0.01);
        let red = Color32::from_rgb(0xed, 0x19, 0x44);
        assert_eq!(legible(red), red);
    }
}
