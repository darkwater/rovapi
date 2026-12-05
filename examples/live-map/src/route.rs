//! The selected vehicle's route on the map: its trip's shape and stops.

use eframe::egui::{self, Color32, Mesh, Painter, Stroke};
use rovapi_models::{CallStatus, TripDetails, TripShape};
use walkers::{Projector, lat_lon};

use crate::tracks::{self, Settings};

const SHAPE_OPACITY: f32 = 0.35;
/// The route is drawn this much narrower than vehicle paths.
const SHAPE_WIDTH_SHARE: f32 = 0.6;
const STOP_RADIUS: f32 = 3.0;
const STOP_FILL: Color32 = Color32::from_gray(24);

pub fn paint(
    painter: &Painter,
    projector: &Projector,
    shape: Option<&TripShape>,
    trip: Option<&TripDetails>,
    colour: Color32,
    settings: &Settings,
) {
    let pixel = 1.0 / painter.ctx().pixels_per_point();
    if let Some(shape) = shape {
        let route = colour.gamma_multiply(SHAPE_OPACITY);
        let width = settings.line_width * SHAPE_WIDTH_SHARE;
        let points: Vec<_> = shape
            .coordinates
            .iter()
            .map(|&[longitude, latitude]| {
                let at = projector.project(lat_lon(latitude, longitude)).to_pos2();
                (at, route, width)
            })
            .collect();
        let mut mesh = Mesh::default();
        tracks::add_path(
            &mut mesh,
            &points,
            pixel,
            tracks::MIN_SPACING_PIXELS * pixel,
        );
        painter.add(egui::Shape::mesh(mesh));
    }
    let Some(trip) = trip else {
        return;
    };
    for call in &trip.calls {
        let (Some(latitude), Some(longitude)) = (call.stop.latitude, call.stop.longitude) else {
            continue;
        };
        let at = projector.project(lat_lon(latitude, longitude)).to_pos2();
        let passed = matches!(
            call.realtime.as_ref().and_then(|live| live.status),
            Some(CallStatus::Departed | CallStatus::Skipped)
        );
        let ring = if passed {
            colour.gamma_multiply(0.4)
        } else {
            colour
        };
        painter.circle(at, STOP_RADIUS, STOP_FILL, Stroke::new(1.5, ring));
    }
}
