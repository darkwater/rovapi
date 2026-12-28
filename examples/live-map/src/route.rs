//! The selected vehicle's route on the map: its trip's shape. Its stops are
//! drawn with the others; see `stops`.

use eframe::egui::{self, Mesh, Painter};
use walkers::{Projector, lat_lon};

use crate::{selection::Overlay, stroke::Pen, tracks::Settings};

/// The route is drawn this much narrower than vehicle paths.
const SHAPE_WIDTH_SHARE: f32 = 0.6;

pub fn paint(painter: &Painter, projector: &Projector, overlay: &Overlay, settings: &Settings) {
    let Some(shape) = &overlay.shape else {
        return;
    };
    let width = settings.line_width * SHAPE_WIDTH_SHARE;
    let points: Vec<_> = shape
        .coordinates
        .iter()
        .map(|&[longitude, latitude]| {
            let at = projector.project(lat_lon(latitude, longitude)).to_pos2();
            (at, overlay.colour, width)
        })
        .collect();
    let mut mesh = Mesh::default();
    Pen::for_screen(painter.ctx()).add_path(&mut mesh, &points);
    painter.add(egui::Shape::mesh(mesh));
}
