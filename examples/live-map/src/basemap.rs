//! The background map: CARTO's Dark Matter raster tiles, drawn from
//! OpenStreetMap data.
//!
//! CARTO wants a (free) key; without one every tile says so. The key is
//! taken from `CARTO_API_KEY` at build time, so it stays out of the
//! repository; it is still visible to anyone using the built app.

use walkers::{
    TileId,
    sources::{Attribution, TileUrls},
};

const API_KEY: Option<&str> = option_env!("CARTO_API_KEY");

pub struct DarkMatter;

impl DarkMatter {
    pub fn has_key() -> bool {
        API_KEY.is_some_and(|key| !key.is_empty())
    }
}

impl TileUrls for DarkMatter {
    fn tile_url(&self, tile: TileId) -> String {
        let mut url = format!(
            "https://basemaps.cartocdn.com/rastertiles/dark_all/{}/{}/{}.png",
            tile.zoom, tile.x, tile.y
        );
        if let Some(key) = API_KEY.filter(|key| !key.is_empty()) {
            url.push_str("?key=");
            url.push_str(key);
        }
        url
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

/// The credits the tile terms ask for, as egui links.
pub fn credits(ui: &mut eframe::egui::Ui) {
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
