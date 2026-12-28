//! How a vehicle is presented: its colour, what riders would call it, and
//! the short description shown when pointing at it.

use eframe::egui::{Color32, RichText, Ui};
use rovapi_models::{EstimateBasis, LivePosition, Mode, RouteSummary, Stop, StopDetails};

use crate::{stop_panel::distinct_lines, table::place_name, times};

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
        Self {
            colour,
            text: text_on(colour),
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

/// The colour of a vehicle: its line's.
pub fn colour(vehicle: &LivePosition) -> Color32 {
    line_colour(vehicle.color.as_deref(), vehicle.mode)
}

/// The colour of a line: the one its operator publishes, if any, otherwise a
/// muted colour for its mode, so the two are not confused.
fn line_colour(published: Option<&str>, mode: Option<Mode>) -> Color32 {
    if let Some(colour) = published.and_then(published_colour) {
        return colour;
    }
    match mode {
        Some(Mode::Bus | Mode::Trolleybus) => Color32::from_rgb(0x7d, 0x8a, 0xa3),
        Some(Mode::Tram | Mode::CableTram) => Color32::from_rgb(0xa8, 0x7f, 0x86),
        Some(Mode::Metro | Mode::Monorail) => Color32::from_rgb(0x94, 0x88, 0xad),
        Some(Mode::Rail) => Color32::from_rgb(0xb0, 0xa0, 0x7a),
        Some(Mode::Ferry) => Color32::from_rgb(0x7a, 0x9f, 0xa6),
        // Runs that are not in the schedule, and rarer modes.
        _ => Color32::from_rgb(0x8c, 0x8c, 0x8c),
    }
}

/// A line colour as operators publish them, legible on the map.
pub fn published_colour(hex: &str) -> Option<Color32> {
    parse_hex(hex).map(legible)
}

/// The colour of text on `background`.
fn text_on(background: Color32) -> Color32 {
    if background.intensity() > 0.5 {
        Color32::BLACK
    } else {
        Color32::WHITE
    }
}

/// A line's number on its colour.
pub fn line_badge(route: &RouteSummary) -> RichText {
    let colour = line_colour(route.color.as_deref(), Some(route.mode));
    let name = route.short_name.as_deref().unwrap_or("?");
    RichText::new(format!("\u{a0}{name}\u{a0}"))
        .strong()
        .color(text_on(colour))
        .background_color(colour)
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

/// What riders would call the vehicle: "Bus 12", "Train RS7", "Intercity".
pub fn title(vehicle: &LivePosition) -> String {
    match (vehicle.mode, vehicle.line.as_deref()) {
        // Trains without a line number are named by their service.
        (Some(Mode::Rail), Some(service)) if !service.contains(|c: char| c.is_ascii_digit()) => {
            service.to_owned()
        }
        (Some(mode), Some(line)) => format!("{} {line}", mode_name(mode)),
        (Some(mode), None) => mode_name(mode).to_owned(),
        (None, _) => "Not on a scheduled trip".to_owned(),
    }
}

/// What stops there and at which platform: "Platform 5 · Train".
pub fn about_stop(stop: &Stop) -> String {
    let platform = stop
        .platform_code
        .as_ref()
        .map(|platform| format!("Platform {platform}"));
    let modes = stop.modes.iter().map(|&mode| mode_name(mode).to_owned());
    platform
        .into_iter()
        .chain(modes)
        .collect::<Vec<_>>()
        .join(" · ")
}

/// How many lines a tooltip has on a row.
const LINES_PER_ROW: usize = 8;

/// A stop's name and what stops there, for a tooltip; its lines once known.
pub fn describe_stop(ui: &mut Ui, stop: &Stop, details: Option<&StopDetails>) {
    let name = place_name(ui, &stop.name, stop.town.as_deref(), RichText::strong);
    ui.label(name);
    let about = about_stop(stop);
    if !about.is_empty() {
        ui.label(about);
    }
    let lines = details.map_or_else(Vec::new, |details| distinct_lines(&details.lines));
    for row in lines.chunks(LINES_PER_ROW) {
        ui.horizontal(|ui| {
            for line in row {
                ui.label(line_badge(&line.route));
            }
        });
    }
}

/// Whether only the trip is known, not the vehicle on it: its ID has no
/// number then.
fn known_by_trip(vehicle: &LivePosition) -> bool {
    vehicle.id.as_str().starts_with("trip:")
}

/// The vehicle by its number: the one painted on it, or for trains the train
/// number.
fn number(vehicle: &LivePosition) -> Option<String> {
    let what = match vehicle.mode {
        Some(Mode::Rail) => "train",
        _ => "vehicle",
    };
    (!known_by_trip(vehicle)).then(|| format!("{what} {}", vehicle.id.number()))
}

/// A few lines about the vehicle, for a tooltip.
pub fn describe(ui: &mut Ui, vehicle: &LivePosition) {
    ui.label(RichText::new(title(vehicle)).strong());
    // Off their scheduled trip, vehicles are known by their operator's code.
    let operator = vehicle
        .operator
        .as_deref()
        .or_else(|| vehicle.id.operator().filter(|_| vehicle.mode.is_none()));
    let about: Vec<String> = operator
        .map(ToOwned::to_owned)
        .into_iter()
        .chain(number(vehicle))
        .collect();
    if !about.is_empty() {
        ui.label(about.join(" · "));
    }
    if let Some(estimated) = &vehicle.estimated {
        ui.label(match estimated.basis {
            EstimateBasis::Live => "Estimated from live times",
            EstimateBasis::Timetable => "Estimated from the timetable",
        });
        return;
    }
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
            operator: None,
            trail: Vec::new(),
            via: Vec::new(),
            estimated: None,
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
    fn trains_are_titled_by_line_or_service() {
        let mut vehicle = bus();
        assert_eq!(title(&vehicle), "Bus 12");
        assert_eq!(number(&vehicle).as_deref(), Some("vehicle 1"));
        vehicle.id = VehicleId::from("train:583".to_owned());
        vehicle.mode = Some(Mode::Rail);
        vehicle.line = Some("Intercity".to_owned());
        assert_eq!(title(&vehicle), "Intercity");
        vehicle.line = Some("RS7".to_owned());
        assert_eq!(title(&vehicle), "Train RS7");
        assert_eq!(number(&vehicle).as_deref(), Some("train 583"));
        vehicle.id = VehicleId::from("trip:IFF:13186".to_owned());
        assert_eq!(number(&vehicle), None);
    }
}
