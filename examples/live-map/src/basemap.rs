//! The background map: CARTO's Dark Matter raster tiles, drawn from
//! OpenStreetMap data.
//!
//! Vehicle colours are adjusted to stand out on this dark map; a light map
//! needs the opposite adjustment (see `tracks::MIN_INTENSITY`).
//!
//! CARTO wants a (free) key; without one every tile says so. A browser key
//! is public anyway, so it lives here; `CARTO_API_KEY` at build time
//! overrides it.

use walkers::{
    TileId,
    sources::{Attribution, TileUrls},
};

const API_KEY: &str = match option_env!("CARTO_API_KEY") {
    Some(key) => key,
    None => "cb1_5l9f_1_1e9f400eb074fa3e103fa49d",
};

pub struct DarkMatter;

impl TileUrls for DarkMatter {
    fn tile_url(&self, tile: TileId) -> String {
        format!(
            "https://basemaps.cartocdn.com/rastertiles/dark_all/{}/{}/{}.png?key={API_KEY}",
            tile.zoom, tile.x, tile.y
        )
    }

    fn attribution(&self) -> Attribution {
        Attribution {
            text: "© OpenStreetMap contributors © CARTO",
            url: "https://carto.com/attributions",
            logo_light: None,
            logo_dark: None,
        }
    }

    fn max_zoom(&self) -> u8 {
        20
    }
}

/// The credits the tile terms ask for, as egui links: small and grey,
/// straight on the dark map.
pub fn credits(ui: &mut eframe::egui::Ui) {
    let grey = eframe::egui::Color32::from_gray(150);
    ui.visuals_mut().override_text_color = Some(grey);
    ui.visuals_mut().hyperlink_color = grey;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.small("©");
        ui.hyperlink_to(
            eframe::egui::RichText::new("OpenStreetMap contributors").small(),
            "https://www.openstreetmap.org/copyright",
        );
        ui.small("©");
        ui.hyperlink_to(
            eframe::egui::RichText::new("CARTO").small(),
            "https://carto.com/attributions",
        );
    });
}
