//! Polylines as triangle strips, each point with its own colour and width:
//! vehicle paths fading out, and routes.

use std::f32::consts::FRAC_PI_4;

use eframe::egui::{Color32, Context, Mesh, Pos2, Vec2, emath::Rot2};

/// Path points closer than this many physical pixels to the previous one
/// are skipped: tiny segments (roundabouts, seen from afar) overlap at
/// their joins and show as bright specks.
const MIN_SPACING_PIXELS: f32 = 2.0;

/// Turns with a smaller cosine than this, those over 90 degrees, are rounded
/// off: a mitre there would spike out, or leave nothing of the width.
const SHARP_TURN: f32 = 0.0;

/// A point of a path as drawn: where, in which colour, and how wide.
pub type PathPoint = (Pos2, Color32, f32);

/// How paths are stroked on a screen.
#[derive(Clone, Copy, Debug)]
pub struct Pen {
    /// Edges fade out over this many points, for anti-aliasing.
    pub feather: f32,
    /// Points within this many points of the previous one are skipped.
    pub spacing: f32,
}

impl Pen {
    /// One physical pixel of anti-aliasing, as egui does for its strokes,
    /// and points spaced at least [`MIN_SPACING_PIXELS`] apart.
    pub fn for_screen(context: &Context) -> Self {
        let pixel = 1.0 / context.pixels_per_point();
        Self {
            feather: pixel,
            spacing: MIN_SPACING_PIXELS * pixel,
        }
    }

    /// Adds a path to `mesh` as a strip, each point in its own colour and
    /// width (blended along the way).
    pub fn add_path(self, mesh: &mut Mesh, path: &[PathPoint]) {
        let spacing = self.spacing.max(0.1);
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
        mesh.reserve_vertices(points.len() * 4);
        mesh.reserve_triangles((points.len() - 1) * 6);
        let normal = |from: Pos2, to: Pos2| (to - from).normalized().rot90();
        let mut before = normal(points[0].0, points[1].0);
        let mut last = self.add_section(mesh, points[0], before);
        for (index, &point) in points.iter().enumerate().skip(1) {
            let after = points
                .get(index + 1)
                .map_or(before, |&(next, _, _)| normal(point.0, next));
            if before.dot(after) < SHARP_TURN {
                let end = self.add_section(mesh, point, before);
                add_strip(mesh, last, end);
                self.add_round_join(mesh, point, before, after);
                last = self.add_section(mesh, point, after);
            } else {
                let mitre = (before + after).normalized();
                let section = self.add_section(mesh, point, mitre / mitre.dot(before));
                add_strip(mesh, last, section);
                last = section;
            }
            before = after;
        }
    }

    /// Half the width of a stroke in full colour, and with its faded edge.
    fn radii(self, width: f32) -> (f32, f32) {
        let inner = (width - self.feather).max(0.0) / 2.0;
        (inner, (width + self.feather) / 2.0)
    }

    /// Adds the vertices across a path at one of its points; returns the
    /// index of the first.
    fn add_section(self, mesh: &mut Mesh, (at, colour, width): PathPoint, offset: Vec2) -> u32 {
        let first = mesh.vertices.len() as u32;
        let (inner, outer) = self.radii(width);
        mesh.colored_vertex(at - offset * outer, Color32::TRANSPARENT);
        mesh.colored_vertex(at - offset * inner, colour);
        mesh.colored_vertex(at + offset * inner, colour);
        mesh.colored_vertex(at + offset * outer, Color32::TRANSPARENT);
        first
    }

    /// Fills the outside of a turn between two segments, by their normals,
    /// with a slice of a circle.
    fn add_round_join(
        self,
        mesh: &mut Mesh,
        (at, colour, width): PathPoint,
        before: Vec2,
        after: Vec2,
    ) {
        let turn = (before.x * after.y - before.y * after.x).atan2(before.dot(after));
        // The outside is on the left when turning right, and vice versa.
        let start = if turn < 0.0 { -before } else { before };
        let steps = (turn.abs() / FRAC_PI_4).ceil().max(1.0) as u32;
        let (inner, outer) = self.radii(width);
        let centre = mesh.vertices.len() as u32;
        mesh.colored_vertex(at, colour);
        for step in 0..=steps {
            let offset = Rot2::from_angle(turn * step as f32 / steps as f32) * start;
            mesh.colored_vertex(at + offset * inner, colour);
            mesh.colored_vertex(at + offset * outer, Color32::TRANSPARENT);
        }
        for step in 0..steps {
            let from = centre + 1 + step * 2;
            let to = from + 2;
            mesh.add_triangle(centre, from, to);
            mesh.add_triangle(from, from + 1, to);
            mesh.add_triangle(from + 1, to + 1, to);
        }
    }
}

/// Fills a path between two sections across it.
fn add_strip(mesh: &mut Mesh, from: u32, to: u32) {
    for side in 0..3 {
        mesh.add_triangle(from + side, from + side + 1, to + side);
        mesh.add_triangle(from + side + 1, to + side + 1, to + side);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_have_four_vertices_per_point() {
        let pen = Pen {
            feather: 1.0,
            spacing: 0.1,
        };
        let path: Vec<PathPoint> = [0.0, 10.0, 15.0]
            .map(|x| (Pos2::new(x, 0.0), Color32::WHITE, 3.0))
            .to_vec();
        let mut mesh = Mesh::default();
        pen.add_path(&mut mesh, &path);
        assert_eq!(mesh.vertices.len(), 3 * 4);
        assert_eq!(mesh.indices.len(), 2 * 6 * 3);
        // A single point, or points on top of each other, draw nothing.
        pen.add_path(&mut mesh, &[(Pos2::ZERO, Color32::WHITE, 4.0); 2]);
        assert_eq!(mesh.vertices.len(), 3 * 4);
    }

    #[test]
    fn points_too_close_together_are_skipped() {
        // A roundabout seen from afar: many points within a pixel or two.
        let path: Vec<PathPoint> = (0..10)
            .map(|step| (Pos2::new(step as f32 * 0.5, 0.0), Color32::WHITE, 3.0))
            .collect();
        let mut mesh = Mesh::default();
        let pen = Pen {
            feather: 1.0,
            spacing: 2.0,
        };
        pen.add_path(&mut mesh, &path);
        // Kept: x = 0, 2, 4.
        assert_eq!(mesh.vertices.len(), 3 * 4);
    }

    #[test]
    fn sharp_turns_keep_their_width() {
        let pen = Pen {
            feather: 1.0,
            spacing: 0.1,
        };
        let corner = Pos2::new(50.0, 0.0);
        // Turning back entirely, nearly so to either side, and squarely.
        for end in [(0.0, 0.0), (0.0, 5.0), (0.0, -5.0), (40.0, 30.0)] {
            let path = [Pos2::ZERO, corner, Pos2::from(end)].map(|at| (at, Color32::WHITE, 5.0));
            let mut mesh = Mesh::default();
            pen.add_path(&mut mesh, &path);
            let opaque: Vec<Pos2> = mesh
                .vertices
                .iter()
                .filter(|vertex| vertex.color == Color32::WHITE)
                .map(|vertex| vertex.pos)
                .collect();
            let near = opaque.iter().filter(|at| at.distance(corner) < 10.0);
            // Rounded: as wide as the path all around, without spikes.
            assert!(near.clone().all(|at| at.distance(corner) < 2.01), "{end:?}");
            assert!(near.map(|at| at.x).fold(0.0, f32::max) > 51.8, "{end:?}");
        }
    }
}
