//! How a vehicle is presented: its colour, what riders would call it, and
//! the short description shown when pointing at it.

use eframe::egui::{Color32, RichText, Ui};
use rovapi_models::{LivePosition, Mode};

use crate::times;

/// The least intensity (0 black, 1 white) a vehicle is drawn with. Some
/// line colours, night buses' especially, are black or navy and vanish on
/// the dark map; they are lifted towards white until they reach this.
///
/// NOTE: this is tuned for the dark basemap (see `basemap`). When a light
/// map is added, flip it into a maximum for that map, darkening colours
/// that are too close to white.
const MIN_INTENSITY: f32 = 0.3;

/// A vehicle's badge: its colour, the colour of text on it, and its title.
pub struct VehicleLook {
    pub colour: Color32,
    pub text: Color32,
    pub title: String,
}

impl VehicleLook {
    pub fn of(vehicle: &LivePosition) -> Self {
        let colour = colour(vehicle);
        let text = if colour.intensity() > 0.5 {
            Color32::BLACK
        } else {
            Color32::WHITE
        };
        Self {
            colour,
            text,
            title: title(vehicle),
        }
    }
}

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
pub fn colour(vehicle: &LivePosition) -> Color32 {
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

/// What riders would call the vehicle: "Bus 12", "Intercity 583".
pub fn title(vehicle: &LivePosition) -> String {
    let number = vehicle.id.number();
    match (vehicle.mode, vehicle.line.as_deref()) {
        // Train "lines" are the service, such as Intercity; add the number.
        (Some(Mode::Rail), Some(service)) => format!("{service} {number}"),
        (Some(Mode::Rail), None) => format!("Train {number}"),
        (Some(mode), Some(line)) => format!("{} {line}", mode_name(mode)),
        (Some(mode), None) => mode_name(mode).to_owned(),
        (None, _) => "Not on a scheduled trip".to_owned(),
    }
}

/// The number painted on the vehicle, worth showing: none for trains,
/// whose IDs carry the train number instead (part of their title).
pub fn vehicle_number<N>(mode: Option<Mode>, number: N) -> Option<N> {
    (mode != Some(Mode::Rail)).then_some(number)
}

/// A few lines about the vehicle, for a tooltip.
pub fn describe(ui: &mut Ui, vehicle: &LivePosition) {
    let operator = vehicle.id.operator().unwrap_or("");
    ui.label(RichText::new(title(vehicle)).strong());
    match vehicle_number(vehicle.mode, vehicle.id.number()) {
        Some(number) => ui.label(format!("{operator} · vehicle {number}")),
        None => ui.label(operator),
    };
    ui.label(format!("Reported {}", times::ago(vehicle.observed_at)));
}

#[cfg(test)]
mod tests {
    use rovapi_models::VehicleId;

    use super::*;

    fn bus() -> LivePosition {
        LivePosition {
            id: VehicleId::from("A:1".to_owned()),
            latitude: 52.0,
            longitude: 5.0,
            bearing: None,
            observed_at: "2026-12-05T12:00:00Z".parse().unwrap(),
            mode: Some(Mode::Bus),
            line: Some("12".to_owned()),
            color: None,
            trail: Vec::new(),
            via: Vec::new(),
        }
    }

    #[test]
    fn line_colours_come_first_then_muted_mode_colours() {
        let mut vehicle = bus();
        assert_eq!(colour(&vehicle), Color32::from_rgb(0x7d, 0x8a, 0xa3));
        vehicle.color = Some("FF0010".to_owned());
        assert_eq!(colour(&vehicle), Color32::from_rgb(0xff, 0x00, 0x10));
        vehicle.color = Some("nonsense".to_owned());
        assert_eq!(colour(&vehicle), Color32::from_rgb(0x7d, 0x8a, 0xa3));
        assert_eq!(parse_hex("12345"), None);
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
    fn trains_are_titled_by_service_and_number() {
        let mut vehicle = bus();
        assert_eq!(title(&vehicle), "Bus 12");
        assert_eq!(vehicle_number(vehicle.mode, 7), Some(7));
        vehicle.id = VehicleId::from("NS:583".to_owned());
        vehicle.mode = Some(Mode::Rail);
        vehicle.line = Some("Intercity".to_owned());
        assert_eq!(title(&vehicle), "Intercity 583");
        assert_eq!(vehicle_number(vehicle.mode, 7), None);
    }
}
