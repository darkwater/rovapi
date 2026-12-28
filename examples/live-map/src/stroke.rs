//! Polylines as triangle strips, each point with its own colour and width:
//! vehicle paths fading out, and routes.

use eframe::egui::{Color32, Context, Mesh, Pos2, Vec2};

/// Path points closer than this many physical pixels to the previous one
/// are skipped: tiny segments (roundabouts, seen from afar) overlap at
/// their joins and show as bright specks.
const MIN_SPACING_PIXELS: f32 = 2.0;

/// Turns with a smaller cosine than this, those over 90 degrees, get a blunt
/// tip: a mitre there would spike out.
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
        let mut before = Segment::between(points[0].0, points[1].0);
        let mut last = self.add_section(mesh, points[0], Turn::new(before, before).mitred());
        for (index, &point) in points.iter().enumerate().skip(1) {
            let after = points
                .get(index + 1)
                .map_or(before, |&(next, _, _)| Segment::between(point.0, next));
            let turn = Turn::new(before, after);
            if before.normal.dot(after.normal) < SHARP_TURN {
                let end = self.add_section(mesh, point, turn.cut_off(before));
                add_strip(mesh, last, end);
                last = self.add_section(mesh, point, turn.cut_off(after));
                self.add_corner(mesh, point, &turn, end, last);
            } else {
                let section = self.add_section(mesh, point, turn.mitred());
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

    /// Adds the vertices across a path at one of its points, `edges` giving
    /// where both its edges are for half its width; returns the index of the
    /// first.
    fn add_section(
        self,
        mesh: &mut Mesh,
        (at, colour, width): PathPoint,
        edges: impl Fn(f32) -> [Vec2; 2],
    ) -> u32 {
        let first = mesh.vertices.len() as u32;
        let (inner, outer) = self.radii(width);
        let ([right, left], [far_right, far_left]) = (edges(inner), edges(outer));
        mesh.colored_vertex(at + far_right, Color32::TRANSPARENT);
        mesh.colored_vertex(at + right, colour);
        mesh.colored_vertex(at + left, colour);
        mesh.colored_vertex(at + far_left, Color32::TRANSPARENT);
        first
    }

    /// Fills the outside of a sharp turn, between the sections `from` and
    /// `to` that share its inside corner, with a blunt tip.
    fn add_corner(
        self,
        mesh: &mut Mesh,
        (at, colour, width): PathPoint,
        turn: &Turn,
        from: u32,
        to: u32,
    ) {
        let (inner, outer) = self.radii(width);
        let tip = mesh.vertices.len() as u32;
        mesh.colored_vertex(at + turn.out * inner, colour);
        mesh.colored_vertex(at + turn.out * outer, Color32::TRANSPARENT);
        // Within a section: the inside corner, the outside one and its faded
        // edge.
        let [inside, corner, edge] = if turn.left_is_out {
            [1, 2, 3]
        } else {
            [2, 1, 0]
        };
        mesh.add_triangle(from + inside, from + corner, to + corner);
        mesh.add_triangle(from + corner, tip, to + corner);
        for section in [from, to] {
            mesh.add_triangle(section + corner, section + edge, tip);
            mesh.add_triangle(section + edge, tip + 1, tip);
        }
    }
}

/// A stretch between two points of a path.
#[derive(Clone, Copy)]
struct Segment {
    /// To its left, one long.
    normal: Vec2,
    length: f32,
}

impl Segment {
    fn between(from: Pos2, to: Pos2) -> Self {
        let step = to - from;
        Self {
            normal: step.normalized().rot90(),
            length: step.length(),
        }
    }
}

/// Where two segments meet. Both end at one shared corner on the inside of
/// the turn, so they do not overlap: see-through paths would show that.
struct Turn {
    /// Straight to the outside of the turn, one long.
    out: Vec2,
    /// Whether the outside is on the side of the normals.
    left_is_out: bool,
    /// The cosine and sine of half the angle turned.
    cos: f32,
    sin: f32,
    /// How far back along the segments the inside corner may be.
    room: f32,
}

impl Turn {
    fn new(before: Segment, after: Segment) -> Self {
        let (from, to) = (before.normal, after.normal);
        let left_is_out = from.x * to.y - from.y * to.x >= 0.0;
        let side = if left_is_out { 1.0 } else { -1.0 };
        let middle = from + to;
        let out = if middle.length_sq() > 1e-6 {
            middle.normalized() * side
        } else {
            // Straight back: the outside is ahead.
            -from.rot90()
        };
        let cos = (out.dot(from) * side).clamp(0.0, 1.0);
        Self {
            out,
            left_is_out,
            cos,
            sin: (1.0 - cos * cos).sqrt(),
            room: before.length.min(after.length) / 2.0,
        }
    }

    /// The inside corner of a path with this half width.
    fn inside(&self, radius: f32) -> Vec2 {
        let mitre = radius / self.cos.max(1e-3);
        let limit = self.room / self.sin.max(1e-3);
        -self.out * mitre.min(limit)
    }

    fn sides(&self, inside: Vec2, outside: Vec2) -> [Vec2; 2] {
        if self.left_is_out {
            [inside, outside]
        } else {
            [outside, inside]
        }
    }

    /// Both edges meeting in a point.
    fn mitred(&self) -> impl Fn(f32) -> [Vec2; 2] {
        |radius| self.sides(self.inside(radius), self.out * (radius / self.cos))
    }

    /// The outside edge ending square to `segment`.
    fn cut_off(&self, segment: Segment) -> impl Fn(f32) -> [Vec2; 2] {
        let side = if self.left_is_out { 1.0 } else { -1.0 };
        move |radius| self.sides(self.inside(radius), segment.normal * side * radius)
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
            // The tip goes around the corner as wide as the path, without
            // spikes.
            let tip = opaque.iter().map(|at| at.x).fold(0.0, f32::max);
            assert!((51.7..52.01).contains(&tip), "{end:?}: {tip}");
        }
    }

    #[test]
    fn segments_do_not_overlap_where_they_meet() {
        let pen = Pen {
            feather: 1.0,
            spacing: 0.1,
        };
        let corner = Pos2::new(100.0, 0.0);
        // Turning by 10 to 160 degrees, to either side.
        for degrees in (-160..=160).step_by(10) {
            let (sin, cos) = (degrees as f32).to_radians().sin_cos();
            let end = corner + Vec2::new(cos, sin) * 100.0;
            let path = [Pos2::ZERO, corner, end].map(|at| (at, Color32::WHITE, 8.0));
            let mut mesh = Mesh::default();
            pen.add_path(&mut mesh, &path);
            // How many triangles a place is in, by more than `margin`.
            let covered = |at: Pos2, margin: f32| {
                let inside = |triangle: &[u32]| {
                    let [a, b, c] =
                        [0, 1, 2].map(|index| mesh.vertices[triangle[index] as usize].pos);
                    let side = |a: Pos2, b: Pos2| (b - a).rot90().dot(at - a);
                    let sides = [side(a, b), side(b, c), side(c, a)];
                    sides.iter().all(|side| *side > margin)
                        || sides.iter().all(|side| *side < -margin)
                };
                mesh.indices
                    .chunks(3)
                    .filter(|triangle| inside(triangle))
                    .count()
            };
            for x in -40..40 {
                for y in -40..40 {
                    // Off the edges of the triangles.
                    let at = corner + Vec2::new(x as f32 + 0.137, y as f32 + 0.291) * 0.25;
                    assert!(covered(at, 1e-3) <= 1, "{degrees} degrees, at {at:?}");
                    if at.distance(corner) < 2.0 {
                        assert!(covered(at, -1e-3) >= 1, "{degrees} degrees, at {at:?}");
                    }
                }
            }
        }
    }
}
