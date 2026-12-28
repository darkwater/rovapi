//! The recent path of every vehicle on the map, built from live updates.

use std::collections::{HashMap, HashSet, VecDeque};

use eframe::egui::{Color32, Mesh, Pos2, Rect, Shape, Stroke, epaint::CircleShape};
use rovapi_models::{LiveMessage, LivePosition, Timestamp, VehicleId};
use walkers::{Projector, lat_lon};

use crate::{
    look,
    stroke::{PathPoint, Pen},
};

/// A jump this far (in degrees, roughly 2 km) is not a path but a vehicle
/// that was gone for a while; its path starts over. The server sees to this
/// in the trails it sends, whose steps can be long where they are straight.
const MAX_STEP_DEGREES: f64 = 0.02;
/// How close (in points) the pointer or a tap must be to a vehicle to
/// describe or select it: generous, for fingers.
const TAP_RADIUS: f32 = 64.0;

/// The ring of an estimated vehicle's dot, as a share of the dot's radius.
const RING_SHARE: f32 = 0.45;
/// Rings smaller than this, in pixels of the screen, cannot be told from
/// dots, they only look murkier: estimated vehicles get a dot too then. It is
/// not in points, as dense screens show smaller rings well.
const MIN_RING_PIXELS: f32 = 2.25;

/// How paths and vehicles are drawn; adjustable in the debug window.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Paths fade linearly with the age of each stretch, to nothing at this
    /// many seconds old.
    pub fade_seconds: f64,
    /// Narrow paths along with their fade, to nothing where they end.
    pub taper: bool,
    pub line_width: f32,
    pub dot_radius: f32,
    /// Paths and dots are full size from this zoom level in; zoomed out
    /// further, where more vehicles share the screen, they shrink.
    pub full_size_zoom: f64,
    /// The size kept per zoom level below `full_size_zoom`.
    pub shrink_per_zoom: f32,
    /// The least share of full size they shrink to.
    pub min_scale: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            fade_seconds: 8.0 * 60.0,
            taper: true,
            line_width: 7.0,
            dot_radius: 10.0,
            full_size_zoom: 18.0,
            shrink_per_zoom: 0.8,
            min_scale: 0.05,
        }
    }
}

impl Settings {
    /// The share of full size paths and dots are drawn at, at `zoom`.
    pub fn scale(&self, zoom: f64) -> f32 {
        let levels_out = (self.full_size_zoom - zoom).max(0.0) as f32;
        self.shrink_per_zoom
            .powf(levels_out)
            .max(self.min_scale.min(1.0))
    }

    /// These settings with paths and dots sized for `zoom`.
    pub fn at_zoom(&self, zoom: f64) -> Self {
        let scale = self.scale(zoom);
        Self {
            line_width: self.line_width * scale,
            dot_radius: self.dot_radius * scale,
            ..self.clone()
        }
    }

    /// The ring around the vehicle the pointer is on, at `at`.
    pub fn hover_ring(&self, at: Pos2, colour: Color32) -> Shape {
        Shape::circle_stroke(at, self.dot_radius + 3.0, Stroke::new(2.0, colour))
    }
}

/// What the last frame drew.
#[derive(Clone, Copy, Debug, Default)]
pub struct PaintStats {
    pub vehicles: usize,
    pub vertices: usize,
    pub triangles: usize,
}

/// A vehicle in view this frame, and where its dot goes.
pub struct Dot<'a> {
    pub vehicle: &'a LivePosition,
    pub at: Pos2,
    colour: Color32,
}

impl Dot<'_> {
    /// A dot for a reported position; a ring of the same size, black inside,
    /// for an estimated one, unless it is too small to tell. `radius` is in
    /// points.
    fn shape(&self, radius: f32, pixels_per_point: f32) -> Shape {
        if self.vehicle.estimated.is_none() || radius * pixels_per_point < MIN_RING_PIXELS {
            return Shape::circle_filled(self.at, radius, self.colour);
        }
        let ring = radius * RING_SHARE;
        Shape::Circle(CircleShape {
            center: self.at,
            // Strokes are centred on the circle.
            radius: radius - ring / 2.0,
            fill: Color32::BLACK,
            stroke: Stroke::new(ring, self.colour),
        })
    }
}

/// The vehicles in view, projected onto the screen for one frame.
pub struct Projected<'a> {
    dots: Vec<Dot<'a>>,
    /// Their paths, faded by age, when drawn.
    paths: Mesh,
    dot_radius: f32,
    pub stats: PaintStats,
}

/// What a frame draws of the vehicles, in layers for the caller to stack
/// around the selected vehicle's route.
pub struct Layers {
    /// Paths (under) and dots of the vehicles not selected.
    pub others: Vec<Shape>,
    /// The selected vehicle's dot and the ring marking it.
    pub selected: Vec<Shape>,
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

impl Point {
    /// Whether going here from there is a jump rather than a path.
    fn is_far_from(&self, other: &Point) -> bool {
        (self.latitude - other.latitude).abs() > MAX_STEP_DEGREES
            || (self.longitude - other.longitude).abs() > MAX_STEP_DEGREES
    }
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

    /// Takes in a message from the live stream, keeping the last
    /// `keep_seconds` of each path.
    pub fn apply(&mut self, message: LiveMessage, keep_seconds: f64) {
        match message {
            LiveMessage::Snapshot { vehicles } => {
                // Keep the paths of vehicles that are still in view.
                let present: HashSet<&VehicleId> =
                    vehicles.iter().map(|vehicle| &vehicle.id).collect();
                self.tracks.retain(|id, _| present.contains(id));
                for vehicle in vehicles {
                    self.push(vehicle, keep_seconds);
                }
            }
            LiveMessage::Update { vehicles } => {
                for vehicle in vehicles {
                    self.push(vehicle, keep_seconds);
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

    fn push(&mut self, mut vehicle: LivePosition, keep_seconds: f64) {
        let point = Point {
            latitude: vehicle.latitude,
            longitude: vehicle.longitude,
            at: unix_seconds(vehicle.observed_at),
        };
        let trail = std::mem::take(&mut vehicle.trail);
        let via = std::mem::take(&mut vehicle.via);
        let track = self
            .tracks
            .entry(vehicle.id.clone())
            .or_insert_with(|| Track {
                points: VecDeque::new(),
                latest: vehicle.clone(),
            });
        track.latest = vehicle;
        if !trail.is_empty() {
            // The server's memory of the path replaces ours.
            track.points.clear();
        }
        if trail.is_empty() && via.is_empty() {
            if track
                .points
                .back()
                .is_some_and(|last| last.is_far_from(&point))
            {
                track.points.clear();
            }
            // Another position for the same second corrects the last one.
            if track
                .points
                .back()
                .is_some_and(|last| last.at >= point.at.floor())
            {
                track.points.pop_back();
            }
            extend(&mut track.points, point);
        }
        // These end at the vehicle's position, moved onto its route.
        for waypoint in trail.into_iter().chain(via) {
            let point = Point {
                latitude: waypoint.0,
                longitude: waypoint.1,
                at: unix_seconds(waypoint.2),
            };
            extend(&mut track.points, point);
        }
        // The point before the oldest kept is kept too: the path fades out
        // on the way to it.
        while track
            .points
            .get(1)
            .is_some_and(|second| second.at < point.at - keep_seconds)
        {
            track.points.pop_front();
        }
    }

    /// The vehicles in view, each at its last position, with (when `paths`)
    /// the path trailing it faded by age.
    pub fn project(
        &self,
        projector: &Projector,
        settings: &Settings,
        pen: Pen,
        paths: bool,
    ) -> Projected<'_> {
        let now = unix_seconds(Timestamp::now());
        let visible = projector.map_rect().expand(50.0);
        let mut mesh = Mesh::default();
        let mut dots = Vec::new();
        // Reused for every track: its points on screen newest first, and
        // the path drawn of them.
        let mut screen = Vec::new();
        let mut path = Vec::new();
        for track in self.tracks.values() {
            screen.clear();
            screen.extend(track.points.iter().rev().map(|point| {
                let position = lat_lon(point.latitude, point.longitude);
                (projector.project(position).to_pos2(), point.at)
            }));
            if !comes_through(&screen, visible) {
                continue;
            }
            let colour = look::colour(&track.latest);
            if paths {
                fade(&screen, now, colour, settings, &mut path);
                pen.add_path(&mut mesh, &path);
            }
            if let Some(&(at, _)) = screen.first() {
                dots.push(Dot {
                    vehicle: &track.latest,
                    at,
                    colour,
                });
            }
        }
        let stats = PaintStats {
            vehicles: dots.len(),
            vertices: mesh.vertices.len(),
            triangles: mesh.indices.len() / 3,
        };
        Projected {
            dots,
            paths: mesh,
            dot_radius: settings.dot_radius,
            stats,
        }
    }
}

impl<'a> Projected<'a> {
    /// The vehicle nearest `point`, if within a finger's reach of it.
    pub fn nearest(&self, point: Pos2) -> Option<&Dot<'a>> {
        self.dots
            .iter()
            .map(|dot| (dot.at.distance_sq(point), dot))
            .filter(|(distance, _)| *distance <= TAP_RADIUS * TAP_RADIUS)
            .min_by(|(a, _), (b, _)| a.total_cmp(b))
            .map(|(_, dot)| dot)
    }

    /// The paths and dots, the `selected` vehicle's dot ringed and apart.
    pub fn layers(self, selected: Option<&VehicleId>, pixels_per_point: f32) -> Layers {
        let radius = self.dot_radius;
        // Paths below dots.
        let mut others = vec![Shape::mesh(self.paths)];
        let mut chosen = Vec::new();
        for dot in self.dots {
            let shape = dot.shape(radius, pixels_per_point);
            if Some(&dot.vehicle.id) == selected {
                chosen.push(shape);
                chosen.push(Shape::circle_stroke(
                    dot.at,
                    radius + 4.0,
                    Stroke::new(3.0, Color32::WHITE),
                ));
            } else {
                others.push(shape);
            }
        }
        Layers {
            others,
            selected: chosen,
        }
    }
}

/// Whether a path may be seen in `area`: also when it has no points there,
/// but passes between two of them.
fn comes_through(screen: &[(Pos2, f64)], area: Rect) -> bool {
    screen.first().is_some_and(|(at, _)| area.contains(*at))
        || screen
            .windows(2)
            .any(|step| Rect::from_two_pos(step[0].0, step[1].0).intersects(area))
}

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

/// Adds a position to a path, unless the path already ends there.
fn extend(points: &mut VecDeque<Point>, point: Point) {
    let ends_there =
        |last: &Point| (last.latitude, last.longitude) == (point.latitude, point.longitude);
    if !points.back().is_some_and(ends_there) {
        points.push_back(point);
    }
}

#[cfg(test)]
mod tests {
    use rovapi_models::{Mode, Waypoint};

    use super::*;

    const KEEP: f64 = 300.0;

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
            operator: None,
            trail: Vec::new(),
            via: Vec::new(),
            estimated: None,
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
    fn paths_grow_with_distinct_positions_up_to_an_age() {
        let mut tracks = Tracks::default();
        for step in 0..40 {
            let latitude = 52.0 + step as f64 * 0.001;
            let mut vehicle = at("A:1", latitude, 5.0);
            vehicle.observed_at = Timestamp::from_second(1_796_378_400 + step * 10).unwrap();
            let update = vec![vehicle.clone(), vehicle];
            tracks.apply(LiveMessage::Update { vehicles: update }, KEEP);
        }
        let path = track(&tracks, "A:1");
        // Five minutes of steps, and the ends of the first and last.
        assert_eq!(path.len(), 32);
        assert_eq!(path.last(), Some(&(52.0 + 39.0 * 0.001, 5.0)));

        // A vehicle that reappears far away starts a new path.
        tracks.apply(
            LiveMessage::Update {
                vehicles: vec![at("A:1", 52.5, 5.0)],
            },
            KEEP,
        );
        assert_eq!(track(&tracks, "A:1"), [(52.5, 5.0)]);
    }

    #[test]
    fn snapshots_keep_paths_of_vehicles_still_in_view() {
        let mut tracks = Tracks::default();
        tracks.apply(
            LiveMessage::Update {
                vehicles: vec![at("A:1", 52.0, 5.0), at("A:2", 52.0, 5.0)],
            },
            KEEP,
        );
        let mut later = at("A:1", 52.001, 5.0);
        later.observed_at = "2026-12-05T12:00:10Z".parse().unwrap();
        let vehicles = vec![later.clone()];
        tracks.apply(LiveMessage::Snapshot { vehicles }, KEEP);
        assert_eq!(tracks.len(), 1);
        assert_eq!(track(&tracks, "A:1"), [(52.0, 5.0), (52.001, 5.0)]);

        // A position for the same time corrects the last one.
        later.longitude = 5.0001;
        let vehicles = vec![later];
        tracks.apply(LiveMessage::Update { vehicles }, KEEP);
        assert_eq!(track(&tracks, "A:1"), [(52.0, 5.0), (52.001, 5.0001)]);
        tracks.apply(
            LiveMessage::Remove {
                ids: vec![VehicleId::from("A:1".to_owned())],
            },
            KEEP,
        );
        assert_eq!(tracks.len(), 0);
    }

    #[test]
    fn server_trails_replace_the_path() {
        let mut tracks = Tracks::default();
        tracks.apply(
            LiveMessage::Update {
                vehicles: vec![at("A:1", 52.1, 5.0)],
            },
            KEEP,
        );
        let mut vehicle = at("A:1", 52.003, 5.0);
        vehicle.trail = [52.001, 52.002, 52.003]
            .map(|latitude| Waypoint(latitude, 5.0, vehicle.observed_at))
            .to_vec();
        tracks.apply(
            LiveMessage::Snapshot {
                vehicles: vec![vehicle],
            },
            KEEP,
        );
        assert_eq!(
            track(&tracks, "A:1"),
            [(52.001, 5.0), (52.002, 5.0), (52.003, 5.0)]
        );

        // Updates extend it with how the vehicle got to its position.
        let mut vehicle = at("A:1", 52.0051, 5.0011);
        vehicle.via = [(52.005, 5.0), (52.005, 5.001)]
            .map(|(latitude, longitude)| Waypoint(latitude, longitude, vehicle.observed_at))
            .to_vec();
        tracks.apply(
            LiveMessage::Update {
                vehicles: vec![vehicle],
            },
            KEEP,
        );
        assert_eq!(
            track(&tracks, "A:1")[2..],
            [(52.003, 5.0), (52.005, 5.0), (52.005, 5.001)]
        );
    }

    #[test]
    fn the_nearest_vehicle_within_reach_is_found() {
        let (near, far) = (at("A:1", 52.0, 5.0), at("A:2", 52.0, 5.0));
        let dot = |vehicle, x| Dot {
            vehicle,
            at: Pos2::new(x, 0.0),
            colour: Color32::WHITE,
        };
        let projected = Projected {
            dots: vec![dot(&far, 50.0), dot(&near, 10.0)],
            paths: Mesh::default(),
            dot_radius: 3.0,
            stats: PaintStats::default(),
        };
        let found = |x| projected.nearest(Pos2::new(x, 0.0)).map(|dot| dot.vehicle);
        assert_eq!(found(0.0), Some(&near));
        assert_eq!(found(45.0), Some(&far));
        assert_eq!(found(50.0 + TAP_RADIUS + 1.0), None);

        let layers = projected.layers(Some(&near.id), 1.0);
        // The paths, and the other vehicle's dot; the selected one's dot and ring.
        assert_eq!((layers.others.len(), layers.selected.len()), (2, 2));
    }

    #[test]
    fn sizes_shrink_below_the_full_size_zoom() {
        let settings = Settings {
            full_size_zoom: 13.0,
            shrink_per_zoom: 0.5,
            min_scale: 0.2,
            ..Settings::default()
        };
        assert_eq!(settings.scale(16.0), 1.0);
        assert_eq!(settings.scale(13.0), 1.0);
        assert_eq!(settings.scale(12.0), 0.5);
        assert_eq!(settings.scale(11.0), 0.25);
        assert_eq!(settings.scale(5.0), 0.2);
        let small = settings.at_zoom(12.0);
        assert_eq!(small.line_width, settings.line_width / 2.0);
        assert_eq!(small.dot_radius, settings.dot_radius / 2.0);
    }

    #[test]
    fn paths_end_where_they_fade_out() {
        let now = 10_000.0;
        let mut settings = Settings {
            taper: false,
            ..Settings::default()
        };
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
    fn paths_are_seen_between_their_points() {
        let area = Rect::from_min_max(Pos2::ZERO, Pos2::new(100.0, 100.0));
        let seen = |points: &[(f32, f32)]| {
            let screen: Vec<_> = points
                .iter()
                .map(|&(x, y)| (Pos2::new(x, y), 0.0))
                .collect();
            comes_through(&screen, area)
        };
        assert!(seen(&[(50.0, 50.0)]));
        assert!(!seen(&[(150.0, 50.0)]));
        assert!(seen(&[(-900.0, 40.0), (900.0, 60.0)]));
        assert!(seen(&[(50.0, -900.0), (50.0, 900.0)]));
        assert!(!seen(&[(-900.0, 140.0), (900.0, 160.0)]));
        assert!(!seen(&[]));
    }

    #[test]
    fn estimated_vehicles_are_rings_until_too_small() {
        let mut vehicle = at("A:1", 52.0, 5.0);
        let shape = |vehicle: &LivePosition, radius, pixels_per_point| {
            let dot = Dot {
                vehicle,
                at: Pos2::ZERO,
                colour: Color32::RED,
            };
            match dot.shape(radius, pixels_per_point) {
                Shape::Circle(circle) => circle,
                other => panic!("not a circle: {other:?}"),
            }
        };
        assert_eq!(shape(&vehicle, 3.5, 1.0).fill, Color32::RED);
        vehicle.estimated = Some(rovapi_models::Estimated {
            basis: rovapi_models::EstimateBasis::Live,
            monitored: None,
            delay_seconds: None,
            reported_at: None,
            previous: None,
            next: None,
        });
        let ring = shape(&vehicle, 3.5, 1.0);
        assert_eq!(ring.fill, Color32::BLACK);
        assert_eq!(ring.stroke.color, Color32::RED);
        assert!((ring.radius + ring.stroke.width / 2.0 - 3.5).abs() < 1e-6);
        assert_eq!(shape(&vehicle, 1.5, 1.0).fill, Color32::RED);
        // The same size in points has twice the pixels on a dense screen.
        assert_eq!(shape(&vehicle, 1.5, 2.0).fill, Color32::BLACK);
    }
}
