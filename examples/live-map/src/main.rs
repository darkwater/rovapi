//! A map of live vehicle positions, fed by ROVAPI's `/vehicles/live`
//! WebSocket. Runs natively (`cargo run -p rovapi-live-map`) and in the
//! browser (`trunk serve` in this directory).
//!
//! The background is CARTO Dark Matter (see `basemap`).
//!
//! Tapping a vehicle selects it: a panel shows its details, on the right
//! in landscape or below the map in portrait, where the map then follows
//! the vehicle.
//!
//! Holding Ctrl+Shift+Alt, or touching with five fingers, toggles a debug
//! window with statistics and drawing options.
//!
//! The API defaults to `wss://rovapi.dark.red/vehicles/live`. Point it
//! elsewhere with `?api=ws://127.0.0.1:4941/vehicles/live` on the web, or
//! the `ROVAPI_LIVE_URL` environment variable natively.

mod api;
mod basemap;
mod debug;
mod live;
mod look;
mod route;
mod selection;
mod stroke;
mod table;
mod times;
mod tracks;

use eframe::egui;
use rovapi_models::{Bounds, TripShape};
use walkers::{HttpTiles, Map, MapMemory, Projector, lat_lon};

use debug::Debug;
use live::LiveStream;
use selection::{Selection, Tap};
use stroke::Pen;
use tracks::{PaintStats, Tracks};

const DEFAULT_URL: &str = "wss://rovapi.dark.red/vehicles/live";

/// Utrecht Centraal, where the map starts the first time.
const START: (f64, f64) = (52.0894, 5.1101);
const START_ZOOM: f64 = 13.0;
/// A remembered zoom is brought within this on load: neither the whole
/// country (a heavy first snapshot) nor absurdly close.
const RESTORED_ZOOM: std::ops::RangeInclusive<f64> = 10.0..=16.0;

/// The width of the details panel in landscape, and the share of the
/// height it takes in portrait.
const SIDE_PANEL_WIDTH: f32 = 340.0;
const BOTTOM_PANEL_SHARE: f32 = 0.55;

/// Trip shapes kept; a shape never changes for a trip.
const CACHED_SHAPES: usize = 64;

/// What can be adjusted (in the debug window, for now): how trails are
/// drawn and how times are shown.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub trails: tracks::Settings,
    pub times: times::Format,
}

/// What is remembered between visits (localStorage on the web).
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Saved {
    map: Option<MapView>,
    preferences: Option<Preferences>,
    /// The time format, from before all preferences were remembered.
    #[serde(skip_serializing)]
    times: Option<times::Format>,
}

impl Saved {
    fn preferences(&self) -> Preferences {
        self.preferences.clone().unwrap_or_else(|| Preferences {
            times: self.times.unwrap_or_default(),
            ..Preferences::default()
        })
    }
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct MapView {
    latitude: f64,
    longitude: f64,
    zoom: f64,
}

struct LiveMap {
    live: LiveStream,
    /// The HTTP API next to the live stream, for details.
    api: api::Client,
    tiles: HttpTiles,
    memory: MapMemory,
    preferences: Preferences,
    tracks: Tracks,
    debug: Debug,
    selection: Option<Selection>,
    shapes: api::Cache<TripShape>,
}

impl LiveMap {
    fn new(context: &egui::Context, storage: Option<&dyn eframe::Storage>, url: String) -> Self {
        let saved: Saved = storage
            .and_then(|storage| eframe::get_value(storage, eframe::APP_KEY))
            .unwrap_or_default();
        let mut memory = MapMemory::default();
        memory.set_zoom(START_ZOOM).ok();
        if let Some(view) = saved.map {
            let zoom = view
                .zoom
                .clamp(*RESTORED_ZOOM.start(), *RESTORED_ZOOM.end());
            memory.set_zoom(zoom).ok();
            memory.center_at(lat_lon(view.latitude, view.longitude));
        }
        Self {
            api: api::Client::beside_stream(&url),
            live: LiveStream::new(url),
            tiles: HttpTiles::new(basemap::DarkMatter, context.clone()),
            memory,
            preferences: saved.preferences(),
            tracks: Tracks::default(),
            debug: Debug::default(),
            selection: None,
            shapes: api::Cache::new(CACHED_SHAPES),
        }
    }

    /// Takes in what the live stream received since the last frame.
    fn poll(&mut self, context: &egui::Context, now: f64) {
        let received = self.live.poll(context, now);
        if received.reconnected {
            // Paths from before the reconnect would join up with new ones.
            self.tracks.clear();
        }
        for message in received.messages {
            self.tracks
                .apply(message, self.preferences.trails.fade_seconds);
        }
    }
}

/// The area the map shows.
fn viewport(projector: &Projector) -> Bounds {
    let rect = projector.map_rect();
    let top_left = projector.unproject(rect.left_top().to_vec2());
    let bottom_right = projector.unproject(rect.right_bottom().to_vec2());
    Bounds {
        min_lat: bottom_right.y(),
        min_lon: top_left.x(),
        max_lat: top_left.y(),
        max_lon: bottom_right.x(),
    }
}

impl eframe::App for LiveMap {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let centre = self
            .memory
            .detached()
            .unwrap_or_else(|| lat_lon(START.0, START.1));
        let saved = Saved {
            map: Some(MapView {
                latitude: centre.y(),
                longitude: centre.x(),
                zoom: self.memory.zoom(),
            }),
            preferences: Some(self.preferences.clone()),
            times: None,
        };
        eframe::set_value(storage, eframe::APP_KEY, &saved);
    }

    /// Often, as mobile browsers may close the page without warning.
    fn auto_save_interval(&self) -> std::time::Duration {
        std::time::Duration::from_secs(5)
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let context = ui.ctx().clone();
        let now = ui.input(|input| input.time);
        self.poll(&context, now);
        // Paths keep fading with age, also when nothing new arrives.
        context.request_repaint_after_secs(1.0);
        self.debug.toggle_on_gesture(&context);
        if context.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.selection = None;
        }
        self.panel(ui, now);
        let (paint, map_rect) = self.map(ui, now);
        self.hud(&context, frame, paint, map_rect);
    }
}

impl LiveMap {
    /// The selected vehicle's details: beside the map when there is room,
    /// below it on tall screens, where the map then follows the vehicle.
    fn panel(&mut self, ui: &mut egui::Ui, now: f64) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let context = ui.ctx().clone();
        selection.refresh(&context, &self.api, &self.shapes, now);
        selection.remember(self.tracks.latest(&selection.id));
        let portrait = ui.available_height() > ui.available_width();
        let panel = if portrait {
            egui::Panel::bottom("vehicle").exact_size(ui.available_height() * BOTTOM_PANEL_SHARE)
        } else {
            egui::Panel::right("vehicle").exact_size(SIDE_PANEL_WIDTH)
        };
        let times = self.preferences.times;
        let open = panel
            .resizable(false)
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .show(ui, |ui| selection.show(ui, times))
                    .inner
            })
            .inner;
        if let Some(live) = selection.live()
            && selection.following
        {
            self.memory
                .center_at(lat_lon(live.latitude, live.longitude));
        }
        if !open {
            self.selection = None;
        }
    }

    /// The map with the vehicles and the selected one's route; handles taps
    /// and panning, and keeps the subscription around the viewport. Returns
    /// what was drawn and where.
    fn map(&mut self, ui: &mut egui::Ui, now: f64) -> (PaintStats, egui::Rect) {
        let overlay = self.selection.as_ref().map(Selection::overlay);
        let tracks = &self.tracks;
        let full_size = &self.preferences.trails;
        let selected = self.selection.as_ref().map(|selection| &selection.id);
        let map = Map::new(
            Some(&mut self.tiles),
            &mut self.memory,
            lat_lon(START.0, START.1),
        )
        // The wheel zooms, as on most web maps; dragging pans.
        .zoom_with_ctrl(false)
        .show(ui, |ui, response, projector, memory| {
            // Smaller when zoomed out, where more vehicles share the screen.
            let settings = &full_size.at_zoom(memory.zoom());
            // With a vehicle selected, its route shows instead of any paths.
            let projected = tracks.project(
                projector,
                settings,
                Pen::for_screen(ui.ctx()),
                selected.is_none(),
            );
            let tap = response
                .clicked()
                .then(|| response.interact_pointer_pos())
                .flatten()
                .map(|at| match projected.nearest(at) {
                    Some(dot) => Tap::Vehicle(dot.vehicle.id.clone()),
                    None => Tap::Empty,
                });
            let hovered = response
                .hover_pos()
                .and_then(|at| projected.nearest(at))
                .filter(|dot| Some(&dot.vehicle.id) != selected)
                .map(|dot| (dot.vehicle, dot.at));
            let stats = projected.stats;
            let layers = projected.layers(selected, ui.pixels_per_point());
            // Within the map, not over panels beside it. Other vehicles go
            // lowest; then the selected vehicle's route and stops (no paths
            // are drawn while one is selected), its dot, and the ring of the
            // vehicle the pointer is on.
            let painter = ui.painter().with_clip_rect(projector.map_rect());
            painter.extend(layers.others);
            if let Some(overlay) = &overlay {
                route::paint(&painter, projector, overlay, settings);
            }
            painter.extend(layers.selected);
            if let Some((vehicle, at)) = hovered {
                painter.add(settings.hover_ring(at, ui.visuals().strong_text_color()));
                egui::Tooltip::always_open(ui.ctx().clone(), response.layer_id, response.id, at)
                    .gap(settings.dot_radius + 6.0)
                    .show(|ui| look::describe(ui, vehicle));
            }
            (viewport(projector), tap, stats, projector.map_rect())
        });
        let (viewport, tap, paint, map_rect) = map.inner;
        // Panning by hand stops following; pinching to zoom does not.
        let panned = map.response.dragged() && ui.ctx().multi_touch().is_none();
        if panned && let Some(selection) = &mut self.selection {
            selection.following = false;
        }
        self.live.follow(
            ui.ctx(),
            viewport,
            self.preferences.trails.fade_seconds,
            now,
        );
        if let Some(tap) = tap {
            selection::apply_tap(&mut self.selection, tap, &self.api);
        }
        (paint, map_rect)
    }

    /// What floats over the map: the debug window, the connection's status
    /// and the map's credits.
    fn hud(
        &mut self,
        context: &egui::Context,
        frame: &eframe::Frame,
        paint: PaintStats,
        map_rect: egui::Rect,
    ) {
        let zoom = self.memory.zoom();
        let (vehicles, points) = (self.tracks.len(), self.tracks.points());
        self.debug.show(
            context,
            &mut self.preferences,
            &debug::Stats {
                cpu_seconds: frame.info().cpu_usage,
                paint,
                vehicles,
                points,
                stream: &self.live.stats,
                zoom,
                subscribed: self.live.subscribed(),
                url: self.live.url(),
            },
        );

        let status = self.live.status(self.tracks.len());
        egui::Area::new(egui::Id::unique("status"))
            .anchor(egui::Align2::LEFT_TOP, egui::vec2(10.0, 10.0))
            .show(context, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(status));
            });
        // In the map's own corner, clear of the details panel.
        egui::Area::new(egui::Id::unique("credits"))
            .pivot(egui::Align2::RIGHT_BOTTOM)
            .fixed_pos(map_rect.right_bottom() - egui::vec2(6.0, 4.0))
            .show(context, basemap::credits);
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> eframe::Result {
    env_logger::init();
    let url = std::env::var("ROVAPI_LIVE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
    eframe::run_native(
        "ROVAPI live map",
        eframe::NativeOptions::default(),
        Box::new(|cc| Ok(Box::new(LiveMap::new(&cc.egui_ctx, cc.storage, url)))),
    )
}

#[cfg(target_arch = "wasm32")]
fn main() {
    use eframe::wasm_bindgen::JsCast as _;

    eframe::WebLogger::init(log::LevelFilter::Info).ok();
    wasm_bindgen_futures::spawn_local(async {
        let canvas = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id("map"))
            .and_then(|element| element.dyn_into::<web_sys::HtmlCanvasElement>().ok())
            .expect("the page has a <canvas id=\"map\">");
        let result = eframe::WebRunner::new()
            .start(
                canvas,
                eframe::WebOptions::default(),
                Box::new(|cc| {
                    let url = cc
                        .integration_info
                        .web_info
                        .location
                        .query_map
                        .get("api")
                        .and_then(|values| values.first().cloned())
                        .unwrap_or_else(|| DEFAULT_URL.to_owned());
                    Ok(Box::new(LiveMap::new(&cc.egui_ctx, cc.storage, url)))
                }),
            )
            .await;
        if let Err(error) = result {
            log::error!("failed to start: {error:?}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_format_saved_alone_is_kept() {
        let saved: Saved =
            serde_json::from_str(r#"{"times": {"style": "Estimated", "seconds": true}}"#).unwrap();
        let preferences = saved.preferences();
        assert_eq!(preferences.times.style, times::Style::Estimated);
        assert!(preferences.times.seconds);
        assert_eq!(preferences.trails, tracks::Settings::default());

        let saved = Saved {
            map: None,
            preferences: Some(preferences.clone()),
            times: None,
        };
        let json = serde_json::to_string(&saved).unwrap();
        assert!(!json.contains(r#""times":null"#), "{json}");
        let saved: Saved = serde_json::from_str(&json).unwrap();
        assert_eq!(saved.preferences(), preferences);
    }
}
