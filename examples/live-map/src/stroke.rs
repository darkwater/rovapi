//! Polylines as triangle strips, each point with its own colour and width:
//! vehicle paths fading out, and routes.

use eframe::egui::{Color32, Context, Mesh, Pos2};

/// Path points closer than this many physical pixels to the previous one
/// are skipped: tiny segments (roundabouts, seen from afar) overlap at
/// their joins and show as bright specks.
const MIN_SPACING_PIXELS: f32 = 2.0;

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
        let normal = |from: Pos2, to: Pos2| (to - from).normalized().rot90();
        let first = mesh.vertices.len() as u32;
        mesh.reserve_vertices(points.len() * 4);
        mesh.reserve_triangles((points.len() - 1) * 6);
        for (index, &(position, colour, width)) in points.iter().enumerate() {
            let inner = (width - self.feather).max(0.0) / 2.0;
            let outer = (width + self.feather) / 2.0;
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
}
