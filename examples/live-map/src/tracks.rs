//! The recent path of every vehicle on the map, built from live updates.

use std::collections::{HashMap, HashSet, VecDeque};

use eframe::egui::{self, Color32, Mesh, Pos2, Response, RichText, Stroke, Ui};
use rovapi_models::{LiveMessage, LivePosition, Mode, Timestamp, VehicleId};
use walkers::{Projector, lat_lon};

/// A jump this far (in degrees, roughly 2 km) is not a path but a vehicle
/// that was gone for a while; its path starts over.
const MAX_STEP_DEGREES: f64 = 0.02;
/// How close (in points) the pointer or a tap must be to a vehicle to
/// describe or select it: generous, for fingers.
const TAP_RADIUS: f32 = 64.0;
/// Path points closer than this many physical pixels to the previous one
/// are skipped: tiny segments (roundabouts, seen from afar) overlap at
/// their joins and show as bright specks.
pub const MIN_SPACING_PIXELS: f32 = 2.0;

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

/// How paths and vehicles are drawn; adjustable in the debug window.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    /// Positions kept per vehicle, and asked of the server on subscribing.
    pub points: usize,
    /// Paths fade linearly with the age of each stretch, to nothing at this
    /// many seconds old.
    pub fade_seconds: f64,
    /// Narrow paths along with their fade, to nothing where they end.
    pub taper: bool,
    pub line_width: f32,
    pub dot_radius: f32,
    /// How times are shown.
    pub times: crate::times::Format,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            // About five minutes for most vehicles (measured: trains report
            // every 10 s; nine in ten buses moved at most 29 times in five
            // minutes).
            points: 32,
            fade_seconds: 8.0 * 60.0,
            taper: false,
            line_width: 3.5,
            dot_radius: 3.5,
            times: crate::times::Format::default(),
        }
    }
}

/// What the last frame drew.
#[derive(Clone, Copy, Debug, Default)]
pub struct PaintStats {
    pub vehicles: usize,
    pub vertices: usize,
    pub triangles: usize,
}

/// What a frame draws, in layers for the caller to stack: with a vehicle
/// selected, its route goes between its trail and its dot.
pub struct Painted {
    /// Paths (under) and dots of the vehicles not selected.
    pub others: Vec<egui::Shape>,
    pub selected_trail: Option<egui::Shape>,
    /// The selected vehicle's dot and the ring marking it.
    pub selected_dot: Vec<egui::Shape>,
    /// Highlights that go over everything, such as the hovered vehicle's ring.
    pub overlay: Vec<egui::Shape>,
    pub stats: PaintStats,
    /// `Some` when the map was tapped: the vehicle nearest the tap, or
    /// `None` when none was close.
    pub tapped: Option<Option<VehicleId>>,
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
    pub settings: Settings,
}

impl Tracks {
    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    /// The latest position of a vehicle in view.
    pub fn latest(&self, id: &VehicleId) -> Option<&LivePosition> {
        self.tracks.get(id).map(|track| &track.latest)
    }

    /// Positions held, over all vehicles.
    pub fn points(&self) -> usize {
        self.tracks.values().map(|track| track.points.len()).sum()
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
        let limit = self.settings.points;
        if !trail.is_empty() {
            // The server's memory of the path replaces ours; it ends here.
            track.points.clear();
            for waypoint in trail {
                let point = Point {
                    latitude: waypoint.0,
                    longitude: waypoint.1,
                    at: unix_seconds(waypoint.2),
                };
                extend(&mut track.points, point, limit);
            }
        }
        extend(&mut track.points, point, limit);
    }

    /// Draws each vehicle as a dot at its last position, trailing its path
    /// faded by age, and describes the vehicle nearest the pointer.
    pub fn paint(
        &self,
        ui: &Ui,
        response: &Response,
        projector: &Projector,
        selected: Option<&VehicleId>,
    ) -> Painted {
        let settings = &self.settings;
        let tap = response
            .clicked()
            .then(|| response.interact_pointer_pos())
            .flatten();
        let mut tapped: Option<(f32, &VehicleId)> = None;
        let mut selected_trail = Mesh::default();
        let mut selected_dot = Vec::new();
        let mut stats = PaintStats::default();
        let now = unix_seconds(Timestamp::now());
        let visible = projector.map_rect().expand(50.0);
        let pointer = response.hover_pos();
        // One physical pixel of anti-aliasing, as egui does for its strokes.
        let feather = 1.0 / ui.ctx().pixels_per_point();
        let spacing = MIN_SPACING_PIXELS / ui.ctx().pixels_per_point();
        let mut paths = Mesh::default();
        let mut dots = Vec::new();
        let mut nearest: Option<(f32, egui::Pos2, &Track)> = None;
        let mut path = Vec::with_capacity(settings.points + 1);
        for track in self.tracks.values() {
            let colour = colour(&track.latest);
            let screen: Vec<_> = track
                .points
                .iter()
                .rev()
                .map(|point| {
                    let position = lat_lon(point.latitude, point.longitude);
                    (projector.project(position).to_pos2(), point.at)
                })
                .collect();
            if !screen.iter().any(|(point, _)| visible.contains(*point)) {
                continue;
            }
            let is_selected = selected == Some(&track.latest.id);
            // With a vehicle selected, only its path is drawn.
            if is_selected {
                fade(&screen, now, colour, settings, &mut path);
                add_path(&mut selected_trail, &path, feather, spacing);
            } else if selected.is_none() {
                fade(&screen, now, colour, settings, &mut path);
                add_path(&mut paths, &path, feather, spacing);
            }
            stats.vehicles += 1;

            let Some(&(last, _)) = screen.first() else {
                continue;
            };
            let dot = egui::Shape::circle_filled(last, settings.dot_radius, colour);
            if is_selected {
                selected_dot.push(dot);
                selected_dot.push(egui::Shape::circle_stroke(
                    last,
                    settings.dot_radius + 4.0,
                    Stroke::new(3.0, Color32::WHITE),
                ));
            } else {
                dots.push(dot);
            }
            if let Some(tap) = tap {
                let distance = last.distance_sq(tap);
                if distance <= TAP_RADIUS * TAP_RADIUS
                    && tapped.is_none_or(|(closest, _)| distance < closest)
                {
                    tapped = Some((distance, &track.latest.id));
                }
            }
            if let Some(pointer) = pointer {
                let distance = last.distance_sq(pointer);
                if nearest.is_none_or(|(closest, _, _)| distance < closest) {
                    nearest = Some((distance, last, track));
                }
            }
        }
        stats.vertices = paths.vertices.len() + selected_trail.vertices.len();
        stats.triangles = (paths.indices.len() + selected_trail.indices.len()) / 3;
        // Paths below dots.
        let mut others = vec![egui::Shape::mesh(paths)];
        others.extend(dots);
        let mut painted = Painted {
            others,
            selected_trail: (!selected_trail.is_empty()).then(|| egui::Shape::mesh(selected_trail)),
            selected_dot,
            overlay: Vec::new(),
            stats,
            tapped: tap.map(|_| tapped.map(|(_, id)| id.clone())),
        };

        let Some((distance, dot, track)) = nearest else {
            return painted;
        };
        if distance > TAP_RADIUS * TAP_RADIUS || Some(&track.latest.id) == selected {
            return painted;
        }
        painted.overlay.push(egui::Shape::circle_stroke(
            dot,
            settings.dot_radius + 3.0,
            Stroke::new(2.0, ui.visuals().strong_text_color()),
        ));
        egui::Tooltip::always_open(ui.ctx().clone(), response.layer_id, response.id, dot)
            .gap(settings.dot_radius + 6.0)
            .show(|ui| describe(ui, &track.latest));
        painted
    }
}

/// A point of a path as drawn: where, in which colour, and how wide.
pub type PathPoint = (Pos2, Color32, f32);

/// The visible part of a path, `screen` being its points newest first with
/// when the vehicle was there: each point as opaque (and, tapering, as
/// wide) as it is recent, ending where the path has faded out, part way
/// along a segment.
fn fade(
    screen: &[(Pos2, f64)],
    now: f64,
    colour: Color32,
    settings: &Settings,
    path: &mut Vec<PathPoint>,
) {
    path.clear();
    let opacity = |at: f64| (1.0 - (now - at) / settings.fade_seconds) as f32;
    let width = |alpha: f32| {
        if settings.taper {
            settings.line_width * alpha
        } else {
            settings.line_width
        }
    };
    let mut newer: Option<(Pos2, f32)> = None;
    for &(position, at) in screen {
        let alpha = opacity(at);
        if alpha > 0.0 {
            let alpha = alpha.min(1.0);
            path.push((position, colour.gamma_multiply(alpha), width(alpha)));
            newer = Some((position, alpha));
            continue;
        }
        if let Some((newer, newer_alpha)) = newer {
            let cut = newer_alpha / (newer_alpha - alpha);
            path.push((newer.lerp(position, cut), Color32::TRANSPARENT, width(0.0)));
        }
        break;
    }
}

/// Adds a path to `mesh` as a strip, each point in its own colour and
/// width (blended along the way), with edges fading out over `feather` for
/// anti-aliasing. Points within `spacing` of the previous one are skipped.
pub fn add_path(mesh: &mut Mesh, path: &[PathPoint], feather: f32, spacing: f32) {
    let spacing = spacing.max(0.1);
    let mut points: Vec<PathPoint> = Vec::with_capacity(path.len());
    for &point in path {
        if points
            .last()
            .is_none_or(|(last, _, _)| last.distance_sq(point.0) >= spacing * spacing)
        {
            points.push(point);
        }
    }
    if points.len() < 2 {
        return;
    }
    let normal = |from: Pos2, to: Pos2| (to - from).normalized().rot90();
    let first = mesh.vertices.len() as u32;
    mesh.reserve_vertices(points.len() * 4);
    mesh.reserve_triangles((points.len() - 1) * 6);
    for (index, &(position, colour, width)) in points.iter().enumerate() {
        let inner = (width - feather).max(0.0) / 2.0;
        let outer = (width + feather) / 2.0;
        let before = index.checked_sub(1).map(|i| normal(points[i].0, position));
        let after = points
            .get(index + 1)
            .map(|&(next, _, _)| normal(position, next));
        // Mitred joins, limited so sharp turns do not spike out.
        let offset = match (before, after) {
            (Some(before), Some(after)) => {
                let mitre = (before + after).normalized();
                mitre / mitre.dot(before).max(0.5)
            }
            (Some(normal), None) | (None, Some(normal)) => normal,
            (None, None) => unreachable!("paths have two points or more"),
        };
        mesh.colored_vertex(position - offset * outer, Color32::TRANSPARENT);
        mesh.colored_vertex(position - offset * inner, colour);
        mesh.colored_vertex(position + offset * inner, colour);
        mesh.colored_vertex(position + offset * outer, Color32::TRANSPARENT);
    }
    for segment in 0..points.len() as u32 - 1 {
        let a = first + segment * 4;
        let b = a + 4;
        for side in 0..3 {
            mesh.add_triangle(a + side, a + side + 1, b + side);
            mesh.add_triangle(a + side + 1, b + side + 1, b + side);
        }
    }
}

/// Adds a position to a path, unless the path already ends there. A big
/// jump starts the path over.
fn extend(points: &mut VecDeque<Point>, point: Point, limit: usize) {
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
    while points.len() > limit.max(1) {
        points.pop_front();
    }
}

/// The operator code and number in a vehicle ID, such as `GVB` and `2090`.
fn operator_and_number(vehicle: &LivePosition) -> (&str, &str) {
    vehicle
        .id
        .as_str()
        .split_once(':')
        .unwrap_or(("", vehicle.id.as_str()))
}

/// What riders would call the vehicle: "Bus 12", "Intercity 583".
pub fn title(vehicle: &LivePosition) -> String {
    let (_, number) = operator_and_number(vehicle);
    match (vehicle.mode, vehicle.line.as_deref()) {
        // Train "lines" are the service, such as Intercity; add the number.
        (Some(Mode::Rail), Some(service)) => format!("{service} {number}"),
        (Some(Mode::Rail), None) => format!("Train {number}"),
        (Some(mode), Some(line)) => format!("{} {line}", mode_name(mode)),
        (Some(mode), None) => mode_name(mode).to_owned(),
        (None, _) => "Not on a scheduled trip".to_owned(),
    }
}

/// Background and text colours for a badge with the vehicle's line.
pub fn badge_colours(vehicle: &LivePosition) -> (Color32, Color32) {
    let background = colour(vehicle);
    let text = if background.intensity() > 0.5 {
        Color32::BLACK
    } else {
        Color32::WHITE
    };
    (background, text)
}

fn describe(ui: &mut Ui, vehicle: &LivePosition) {
    let (operator, number) = operator_and_number(vehicle);
    ui.label(RichText::new(title(vehicle)).strong());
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
        let limit = Settings::default().points;
        for step in 0..limit + 4 {
            let latitude = 52.0 + step as f64 * 0.001;
            let update = vec![at("A:1", latitude, 5.0), at("A:1", latitude, 5.0)];
            tracks.apply(LiveMessage::Update { vehicles: update });
        }
        let path = track(&tracks, "A:1");
        assert_eq!(path.len(), limit);
        assert_eq!(path.last(), Some(&(52.0 + (limit + 3) as f64 * 0.001, 5.0)));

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

    #[test]
    fn paths_end_where_they_fade_out() {
        let now = 10_000.0;
        let mut settings = Settings::default();
        let fade_seconds = settings.fade_seconds;
        let screen = [
            (Pos2::new(0.0, 0.0), now),
            (Pos2::new(10.0, 0.0), now - fade_seconds / 2.0),
            // Fades out halfway to this one.
            (Pos2::new(20.0, 0.0), now - fade_seconds * 1.5),
            (Pos2::new(30.0, 0.0), now - fade_seconds * 2.0),
        ];
        let mut path = Vec::new();
        fade(&screen, now, Color32::WHITE, &settings, &mut path);
        let positions: Vec<_> = path.iter().map(|(position, _, _)| position.x).collect();
        assert_eq!(positions, [0.0, 10.0, 15.0]);
        assert_eq!(path[0].1, Color32::WHITE);
        assert_eq!(path[2].1, Color32::TRANSPARENT);

        let mut mesh = Mesh::default();
        add_path(&mut mesh, &path, 1.0, 0.1);
        assert_eq!(mesh.vertices.len(), 3 * 4);
        assert_eq!(mesh.indices.len(), 2 * 6 * 3);
        // A single point, or points on top of each other, draw nothing.
        add_path(&mut mesh, &[(Pos2::ZERO, Color32::WHITE, 4.0); 2], 1.0, 0.1);
        assert_eq!(mesh.vertices.len(), 3 * 4);

        // Tapering, widths follow the fade down to nothing.
        let widths: Vec<_> = path.iter().map(|(_, _, width)| *width).collect();
        assert_eq!(widths, [settings.line_width; 3]);
        settings.taper = true;
        fade(&screen, now, Color32::WHITE, &settings, &mut path);
        let widths: Vec<_> = path.iter().map(|(_, _, width)| *width).collect();
        assert_eq!(
            widths,
            [settings.line_width, settings.line_width / 2.0, 0.0]
        );
    }

    #[test]
    fn points_too_close_together_are_skipped() {
        // A roundabout seen from afar: many points within a pixel or two.
        let path: Vec<PathPoint> = (0..10)
            .map(|step| (Pos2::new(step as f32 * 0.5, 0.0), Color32::WHITE, 3.0))
            .collect();
        let mut mesh = Mesh::default();
        add_path(&mut mesh, &path, 1.0, 2.0);
        // Kept: x = 0, 2, 4.
        assert_eq!(mesh.vertices.len(), 3 * 4);
    }
}
