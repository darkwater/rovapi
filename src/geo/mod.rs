//! Positions on the earth and the flat-earth arithmetic used on them.
//!
//! Everything here works at the scale of the Netherlands: distances and
//! headings use an equirectangular approximation, which is accurate to well
//! under a percent over the tens of kilometres it is used for.

pub mod line;
pub mod rd;

pub use line::Line;
pub use rd::Rd;

/// Mean earth radius.
pub const EARTH_RADIUS_METRES: f64 = 6_371_000.0;

/// A WGS84 position in degrees.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LatLon {
    pub lat: f64,
    pub lon: f64,
}

impl LatLon {
    pub const fn new(lat: f64, lon: f64) -> Self {
        Self { lat, lon }
    }

    /// Whether this is a finite position within the WGS84 ranges.
    pub fn is_valid(self) -> bool {
        self.lat.is_finite()
            && self.lon.is_finite()
            && (-90.0..=90.0).contains(&self.lat)
            && (-180.0..=180.0).contains(&self.lon)
    }

    /// Distance to `other` in metres.
    pub fn distance(self, other: Self) -> f64 {
        Plane::around((self.lat + other.lat) / 2.0)
            .offset(self, other)
            .length()
    }

    /// Compass heading towards `other` in degrees clockwise from north,
    /// `[0, 360)`, rounded to a tenth of a degree.
    pub fn heading(self, other: Self) -> f64 {
        Plane::around(self.lat).offset(self, other).heading()
    }
}

/// A point along a line, with its distance from the line's start in metres.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PathPoint {
    pub position: LatLon,
    pub distance: f64,
}

/// Metres east and north in a local flat projection.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Xy {
    pub east: f64,
    pub north: f64,
}

impl Xy {
    pub fn length(self) -> f64 {
        self.east.hypot(self.north)
    }

    pub fn distance(self, other: Self) -> f64 {
        (other - self).length()
    }

    /// The point `fraction` of the way from `self` to `other`.
    pub fn lerp(self, other: Self, fraction: f64) -> Self {
        Self {
            east: self.east + (other.east - self.east) * fraction,
            north: self.north + (other.north - self.north) * fraction,
        }
    }

    /// The direction of this vector in degrees clockwise from north,
    /// `[0, 360)`, rounded to a tenth of a degree.
    pub fn heading(self) -> f64 {
        round_bearing(self.east.atan2(self.north).to_degrees())
    }

    /// The offset along the segment `start`–`end` of its point closest to
    /// `self`, and the distance to that point.
    pub fn onto_segment(self, start: Self, end: Self) -> (f64, f64) {
        let along = end - start;
        let length_squared = along.east * along.east + along.north * along.north;
        let t = if length_squared > 0.0 {
            let to = self - start;
            ((to.east * along.east + to.north * along.north) / length_squared).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (t * length_squared.sqrt(), self.distance(start.lerp(end, t)))
    }
}

impl std::ops::Sub for Xy {
    type Output = Self;

    fn sub(self, other: Self) -> Self {
        Self {
            east: self.east - other.east,
            north: self.north - other.north,
        }
    }
}

/// An equirectangular projection to metres, scaled for one latitude.
#[derive(Clone, Copy, Debug)]
pub struct Plane {
    origin: LatLon,
    scale: f64,
}

impl Plane {
    /// A projection with `origin` at `(0, 0)`.
    pub fn at(origin: LatLon) -> Self {
        Self {
            origin,
            scale: origin.lat.to_radians().cos(),
        }
    }

    /// A projection for offsets near `latitude`, without a fixed origin.
    fn around(latitude: f64) -> Self {
        Self {
            origin: LatLon::default(),
            scale: latitude.to_radians().cos(),
        }
    }

    pub fn project(&self, point: LatLon) -> Xy {
        self.offset(self.origin, point)
    }

    /// The inverse of [`project`](Self::project).
    pub fn unproject(&self, point: Xy) -> LatLon {
        LatLon {
            lat: self.origin.lat + (point.north / EARTH_RADIUS_METRES).to_degrees(),
            lon: self.origin.lon + (point.east / (EARTH_RADIUS_METRES * self.scale)).to_degrees(),
        }
    }

    /// The vector from `from` to `to`.
    fn offset(&self, from: LatLon, to: LatLon) -> Xy {
        Xy {
            east: (to.lon - from.lon).to_radians() * EARTH_RADIUS_METRES * self.scale,
            north: (to.lat - from.lat).to_radians() * EARTH_RADIUS_METRES,
        }
    }
}

/// A bearing in degrees normalised to `[0, 360)` and rounded to a tenth.
pub fn round_bearing(degrees: f64) -> f64 {
    ((degrees.rem_euclid(360.0) * 10.0).round() / 10.0) % 360.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances_match_the_degree_lengths() {
        let utrecht = LatLon::new(52.0, 5.0);
        let north = LatLon::new(52.001, 5.0);
        let east = LatLon::new(52.0, 5.001);
        assert!((utrecht.distance(north) - 111.2).abs() < 0.1);
        assert!((utrecht.distance(east) - 68.5).abs() < 0.1);
        assert_eq!(utrecht.distance(east), east.distance(utrecht));
    }

    #[test]
    fn headings_are_compass_bearings() {
        let from = LatLon::new(52.0, 5.0);
        assert_eq!(from.heading(LatLon::new(52.001, 5.0)), 0.0);
        assert_eq!(from.heading(LatLon::new(52.0, 5.001)), 90.0);
        assert_eq!(from.heading(LatLon::new(51.999, 5.0)), 180.0);
        assert_eq!(from.heading(LatLon::new(52.0, 4.999)), 270.0);
    }

    #[test]
    fn bearings_round_into_range() {
        assert_eq!(round_bearing(359.97), 0.0);
        assert_eq!(round_bearing(-90.0), 270.0);
        assert_eq!(round_bearing(12.34), 12.3);
    }

    #[test]
    fn points_project_onto_segments() {
        let start = Xy::default();
        let end = Xy {
            east: 10.0,
            north: 0.0,
        };
        let point = Xy {
            east: 4.0,
            north: 3.0,
        };
        assert_eq!(point.onto_segment(start, end), (4.0, 3.0));
        let beyond = Xy {
            east: 14.0,
            north: 3.0,
        };
        assert_eq!(beyond.onto_segment(start, end), (10.0, 5.0));
    }
}
