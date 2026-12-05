//! The background map: CARTO's Dark Matter raster tiles, drawn from
//! OpenStreetMap data. Free with attribution for light, non-commercial use.

use walkers::{
    TileId,
    sources::{Attribution, TileUrls},
};

pub struct DarkMatter;

impl TileUrls for DarkMatter {
    fn tile_url(&self, tile: TileId) -> String {
        // Spread requests over CARTO's four hosts.
        let host = ["a", "b", "c", "d"][((tile.x + tile.y) % 4) as usize];
        format!(
            "https://{host}.basemaps.cartocdn.com/dark_all/{}/{}/{}.png",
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
