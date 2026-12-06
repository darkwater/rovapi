//! Rijksdriehoek (EPSG:28992) to WGS84 conversion.

use super::LatLon;

/// Reference point (Amersfoort) in RD metres and WGS84 degrees.
const X0: f64 = 155_000.0;
const Y0: f64 = 463_000.0;
const LAT0: f64 = 52.155_174_40;
const LON0: f64 = 5.387_206_21;

/// `(p, q, K)` terms, with `K` in arc seconds, of the Schreutelkamp & Strang
/// van Hees series for the latitude.
const LAT_TERMS: [(i32, i32, f64); 11] = [
    (0, 1, 3_235.653_89),
    (2, 0, -32.582_97),
    (0, 2, -0.247_50),
    (2, 1, -0.849_78),
    (0, 3, -0.065_50),
    (2, 2, -0.017_09),
    (1, 0, -0.007_38),
    (4, 0, 0.005_30),
    (2, 3, -0.000_39),
    (4, 1, 0.000_33),
    (1, 1, -0.000_12),
];

/// The same for the longitude.
const LON_TERMS: [(i32, i32, f64); 12] = [
    (1, 0, 5_260.529_16),
    (1, 1, 105.946_84),
    (1, 2, 2.456_56),
    (3, 0, -0.818_85),
    (1, 3, 0.055_94),
    (3, 1, -0.056_07),
    (0, 1, 0.011_99),
    (3, 2, -0.002_56),
    (1, 4, 0.001_28),
    (0, 2, 0.000_22),
    (2, 0, -0.000_22),
    (5, 0, 0.000_26),
];

fn series(terms: &[(i32, i32, f64)], dx: f64, dy: f64) -> f64 {
    terms
        .iter()
        .map(|&(p, q, k)| k * dx.powi(p) * dy.powi(q))
        .sum::<f64>()
        / 3600.0
}

/// A position in Rijksdriehoek metres.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rd {
    pub x: f64,
    pub y: f64,
}

impl Rd {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    /// Straight-line distance in metres.
    pub fn distance(self, other: Self) -> f64 {
        (other.x - self.x).hypot(other.y - self.y)
    }

    /// Converts to WGS84.
    ///
    /// Uses the standard polynomial approximation, accurate to about a metre
    /// within the Netherlands.
    pub fn to_wgs84(self) -> LatLon {
        let dx = (self.x - X0) / 100_000.0;
        let dy = (self.y - Y0) / 100_000.0;
        LatLon::new(
            LAT0 + series(&LAT_TERMS, dx, dy),
            LON0 + series(&LON_TERMS, dx, dy),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_wgs84(x: f64, y: f64) -> (f64, f64) {
        let position = Rd::new(x, y).to_wgs84();
        (position.lat, position.lon)
    }

    fn close(actual: (f64, f64), expected: (f64, f64)) {
        // The RD inputs below are only known to about a hundred metres, so
        // allow 0.003 degrees (a few hundred metres).
        assert!(
            (actual.0 - expected.0).abs() < 3e-3 && (actual.1 - expected.1).abs() < 3e-3,
            "{actual:?} != {expected:?}"
        );
    }

    #[test]
    fn amersfoort_reference_point() {
        let (lat, lon) = to_wgs84(155_000.0, 463_000.0);
        assert!((lat - 52.15517).abs() < 1e-5);
        assert!((lon - 5.38721).abs() < 1e-5);
    }

    #[test]
    fn dam_square_amsterdam() {
        // Dam Square is at about RD (121_360, 487_300) = 52.3731 N, 4.8932 E.
        close(to_wgs84(121_360.0, 487_300.0), (52.3731, 4.8932));
    }

    #[test]
    fn dom_tower_utrecht() {
        // Domtoren: RD (136_900, 455_900) = 52.0907 N, 5.1214 E.
        close(to_wgs84(136_900.0, 455_900.0), (52.0907, 5.1214));
    }

    #[test]
    fn monotonic_directions() {
        let (lat, lon) = to_wgs84(155_000.0, 464_000.0);
        assert!(lat > 52.1551 + 0.008);
        assert!((lon - 5.3872).abs() < 0.002);
        let (_, lon) = to_wgs84(156_000.0, 463_000.0);
        assert!(lon > 5.3872 + 0.01);
    }
}
