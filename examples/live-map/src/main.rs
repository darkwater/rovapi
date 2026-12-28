//! A map of live vehicle positions, fed by ROVAPI's `/vehicles/live`
//! WebSocket. Runs natively (`cargo run -p rovapi-live-map`) and in the
//! browser (`trunk serve` in this directory).
//!
//! The background is CARTO Dark Matter (see `basemap`).
//!
//! Stops are squares, more of them the further the map is zoomed in.
//!
//! Tapping a vehicle or a stop selects it: a panel shows its details, on the
//! right in landscape or below the map in portrait. The map follows a
//! selected vehicle.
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
mod stop_panel;
mod stops;
mod stroke;
mod table;
mod times;
mod tracks;

use eframe::egui::{self, Pos2};
use rovapi_models::{Bounds, StopDetails, TripShape};
use walkers::{HttpTiles, Map, MapMemory, Projector, lat_lon};

use debug::Debug;
use live::LiveStream;
use selection::{Selected, Tap};
use stroke::Pen;
use tracks::{Dot, PaintStats, Show, TAP_RADIUS, Tracks};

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
/// Stops pointed at whose lines are kept.
const CACHED_STOPS: usize = 256;

/// What the map shows; chosen on the map.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Shown {
    pub vehicles: bool,
    pub stops: bool,
}

impl Default for Shown {
    fn default() -> Self {
        Self {
            vehicles: true,
            stops: true,
        }
    }
}

/// What can be adjusted (mostly in the debug window, for now): what is on the
/// map, how it is drawn and how times are shown.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub shown: Shown,
    pub trails: tracks::Settings,
    pub stops: stops::Settings,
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
    stops: stops::StopLayer,
    selection: Option<Selected>,
    shapes: api::Cache<TripShape>,
    /// The stops pointed at, for their lines.
    stop_details: api::Cache<StopDetails>,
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
            stops: stops::StopLayer::default(),
            selection: None,
            shapes: api::Cache::new(CACHED_SHAPES),
            stop_details: api::Cache::new(CACHED_STOPS),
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

/// What the pointer is on.
enum Near<'a> {
    Vehicle(&'a Dot<'a>),
    Stop(&'a stops::Marker<'a>),
}

/// The vehicle or stop nearest `point`, if within a finger's reach of it.
fn nearest<'a>(
    point: Pos2,
    dots: &'a [Dot<'a>],
    stops: &'a [stops::Marker<'a>],
) -> Option<Near<'a>> {
    let dots = dots.iter().map(|dot| (dot.at, Near::Vehicle(dot)));
    let stops = stops.iter().map(|stop| (stop.at, Near::Stop(stop)));
    // Of several at the same distance the first is taken: vehicles, as they
    // are on top.
    dots.chain(stops)
        .map(|(at, near)| (at.distance_sq(point), near))
        .filter(|(distance, _)| *distance <= TAP_RADIUS * TAP_RADIUS)
        .min_by(|(a, _), (b, _)| a.total_cmp(b))
        .map(|(_, near)| near)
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
    /// Details of the selected vehicle or stop: beside the map when there is
    /// room, below it on tall screens. The map follows a selected vehicle.
    fn panel(&mut self, ui: &mut egui::Ui, now: f64) {
        let Some(selection) = &mut self.selection else {
            return;
        };
        let context = ui.ctx().clone();
        let key = match &mut *selection {
            Selected::Vehicle(vehicle) => {
                vehicle.refresh(&context, &self.api, &self.shapes, now);
                vehicle.remember(self.tracks.latest(&vehicle.id));
                vehicle.id.to_string()
            }
            Selected::Stop(stop) => {
                stop.refresh(&context, now);
                stop.stop.id.to_string()
            }
        };
        let portrait = ui.available_height() > ui.available_width();
        let panel = if portrait {
            egui::Panel::bottom("details").exact_size(ui.available_height() * BOTTOM_PANEL_SHARE)
        } else {
            egui::Panel::right("details").exact_size(SIDE_PANEL_WIDTH)
        };
        let times = self.preferences.times;
        let open = panel
            .resizable(false)
            .show(ui, |ui| {
                // Each has its own place in its list.
                egui::ScrollArea::vertical()
                    .id_salt(key)
                    .show(ui, |ui| match &mut *selection {
                        Selected::Vehicle(vehicle) => vehicle.show(ui, times),
                        Selected::Stop(stop) => stop.show(ui, times),
                    })
                    .inner
            })
            .inner;
        if let Some(vehicle) = selection.vehicle()
            && let Some(live) = vehicle.live()
            && vehicle.following
        {
            self.memory
                .center_at(lat_lon(live.latitude, live.longitude));
        }
        if !open {
            self.selection = None;
        }
    }

    /// The map with the vehicles, the stops and the selected vehicle's route;
    /// handles taps and panning, and keeps what is fetched around the
    /// viewport. Returns what was drawn and where.
    fn map(&mut self, ui: &mut egui::Ui, now: f64) -> (PaintStats, egui::Rect) {
        let vehicle = self.selection.as_ref().and_then(Selected::vehicle);
        let overlay = vehicle.map(|vehicle| vehicle.overlay());
        let selected = vehicle.map(|vehicle| &vehicle.id);
        let selected_stop = self.selection.as_ref().and_then(Selected::stop);
        let (api, stop_details) = (&self.api, &self.stop_details);
        let tracks = &self.tracks;
        let full_size = &self.preferences.trails;
        let stop_settings = &self.preferences.stops;
        let shown = self.preferences.shown;
        let stops: &[_] = if shown.stops { self.stops.stops() } else { &[] };
        let special = stops::Special {
            trip: overlay.as_ref().and_then(|overlay| overlay.trip.as_deref()),
            vehicle_selected: selected.is_some(),
            selected: selected_stop,
        };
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
            let half = stop_settings.half_side(full_size.scale(memory.zoom()));
            // With a vehicle selected, its route shows instead of any paths.
            let show = match selected {
                _ if !shown.vehicles => Show::Only(selected),
                Some(_) => Show::WithoutPaths,
                None => Show::WithPaths,
            };
            let projected = tracks.project(projector, settings, Pen::for_screen(ui.ctx()), show);
            let markers = stops::place(projector, stops, special);
            let tap = response
                .clicked()
                .then(|| response.interact_pointer_pos())
                .flatten()
                .map(|at| match nearest(at, projected.dots(), &markers) {
                    Some(Near::Vehicle(dot)) => Tap::Vehicle(dot.vehicle.id.clone()),
                    Some(Near::Stop(marker)) => Tap::Stop(Box::new(marker.stop.clone())),
                    None => Tap::Empty,
                });
            // What the pointer is on is marked, unless it is selected.
            let highlight = ui.visuals().strong_text_color();
            let tooltip = |at, gap, describe: &dyn Fn(&mut egui::Ui)| {
                egui::Tooltip::always_open(ui.ctx().clone(), response.layer_id, response.id, at)
                    .gap(gap)
                    .show(|ui| {
                        // As wide as its text, not as the last tooltip was.
                        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                        describe(ui);
                    });
            };
            let hovered = response
                .hover_pos()
                .and_then(|at| nearest(at, projected.dots(), &markers));
            let mut marks = match hovered {
                Some(Near::Vehicle(dot)) if Some(&dot.vehicle.id) != selected => {
                    tooltip(dot.at, settings.dot_radius + 6.0, &|ui| {
                        look::describe(ui, dot.vehicle);
                    });
                    vec![settings.hover_ring(dot.at, highlight)]
                }
                Some(Near::Stop(marker))
                    if Some(&marker.stop.id) != selected_stop.map(|stop| &stop.id) =>
                {
                    let details = stop_details.get(ui.ctx(), &api.stop(&marker.stop.id), now);
                    // Clear of the arrow.
                    tooltip(marker.at, half + stops::ARROW_REACH + 3.0, &|ui| {
                        look::describe_stop(ui, marker.stop, details.as_deref());
                    });
                    let ring = stops::hover_ring(marker, half, highlight);
                    std::iter::once(ring)
                        .chain(stops::arrow(marker, half))
                        .collect()
                }
                _ => Vec::new(),
            };
            // The selected stop keeps its arrow.
            let selected_marker = markers
                .iter()
                .find(|marker| Some(&marker.stop.id) == selected_stop.map(|stop| &stop.id));
            marks.extend(selected_marker.and_then(|marker| stops::arrow(marker, half)));
            let stats = projected.stats;
            let layers = projected.layers(selected, ui.pixels_per_point());
            // Within the map, not over panels beside it. From the bottom up:
            // the selected vehicle's route, stops, vehicles, the selected
            // one, and the mark of what the pointer is on.
            let painter = ui.painter().with_clip_rect(projector.map_rect());
            if let Some(overlay) = &overlay {
                route::paint(&painter, projector, overlay, settings);
            }
            painter.extend(stops::squares(
                &markers,
                stop_settings.colours,
                half,
                selected_stop.map(|stop| &stop.id),
            ));
            painter.extend(layers.others);
            painter.extend(layers.selected);
            painter.extend(marks);
            let hidden_stop = selected_stop.filter(|stop| {
                !markers.iter().any(|marker| {
                    marker.stop.id == stop.id
                        && projector.map_rect().shrink(half).contains(marker.at)
                })
            });
            let hidden_stop = hidden_stop.and_then(|stop| stop.latitude.zip(stop.longitude));
            (
                viewport(projector),
                tap,
                stats,
                projector.map_rect(),
                hidden_stop,
            )
        });
        let (viewport, tap, paint, map_rect, hidden_stop) = map.inner;
        // The panel that opens for a stop can cover it: bring it back into
        // view, once.
        if let Some(Selected::Stop(stop)) = &mut self.selection
            && !std::mem::replace(&mut stop.revealed, true)
            && let Some((latitude, longitude)) = hidden_stop
        {
            self.memory.center_at(lat_lon(latitude, longitude));
            ui.ctx().request_repaint();
        }
        // Panning by hand stops following; pinching to zoom does not.
        let panned = map.response.dragged() && ui.ctx().multi_touch().is_none();
        if panned && let Some(Selected::Vehicle(vehicle)) = &mut self.selection {
            vehicle.following = false;
        }
        self.live.follow(
            ui.ctx(),
            viewport,
            self.preferences.trails.fade_seconds,
            now,
        );
        if self.preferences.shown.stops {
            let detail = self.preferences.stops.detail(self.memory.zoom());
            self.stops
                .follow(ui.ctx(), &self.api, detail, viewport, now);
        }
        if let Some(tap) = tap {
            selection::apply_tap(&mut self.selection, tap, &self.api);
        }
        (paint, map_rect)
    }

    /// What floats over the map: the debug window, the connection's status,
    /// what to show and the map's credits.
    fn hud(
        &mut self,
        context: &egui::Context,
        frame: &eframe::Frame,
        paint: PaintStats,
        map_rect: egui::Rect,
    ) {
        let zoom = self.memory.zoom();
        let (vehicles, points) = (self.tracks.len(), self.tracks.points());
        let stop_detail = self.preferences.stops.detail(zoom);
        self.debug.show(
            context,
            &mut self.preferences,
            &debug::Stats {
                cpu_seconds: frame.info().cpu_usage,
                paint,
                vehicles,
                stops: self.stops.stops().len(),
                stop_detail,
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
                // On one line: the area is as wide as its last text was.
                egui::Frame::popup(ui.style())
                    .show(ui, |ui| ui.add(egui::Label::new(status).extend()));
            });
        // In the map's own corners, clear of the details panel.
        egui::Area::new(egui::Id::unique("shown"))
            .pivot(egui::Align2::RIGHT_TOP)
            .fixed_pos(map_rect.right_top() + egui::vec2(-10.0, 10.0))
            .show(context, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let shown = &mut self.preferences.shown;
                        ui.toggle_value(&mut shown.vehicles, "Vehicles");
                        ui.toggle_value(&mut shown.stops, "Stops");
                    });
                });
            });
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
    fn the_nearest_vehicle_or_stop_within_reach_is_found() {
        let vehicle: rovapi_models::LivePosition = serde_json::from_value(serde_json::json!({
            "id": "A:1", "latitude": 52.0, "longitude": 5.0,
            "observed_at": "2026-12-05T12:00:00Z"
        }))
        .unwrap();
        let stop: rovapi_models::Stop = serde_json::from_value(serde_json::json!({
            "id": "s", "name": "S", "code": null, "latitude": 52.0, "longitude": 5.0,
            "location_type": "stop", "parent_id": null, "platform_code": null,
            "wheelchair_boarding": null, "bearing": null, "town": null, "modes": [],
            "major": false, "line_color": null
        }))
        .unwrap();
        let dots = [Dot {
            vehicle: &vehicle,
            at: Pos2::new(10.0, 0.0),
            colour: egui::Color32::WHITE,
        }];
        let stops = [10.0, 50.0].map(|x| stops::Marker {
            stop: &stop,
            at: Pos2::new(x, 0.0),
            part: stops::Part::Plain,
        });
        let found = |x| match nearest(Pos2::new(x, 0.0), &dots, &stops) {
            Some(Near::Vehicle(dot)) => Some(("vehicle", dot.at.x)),
            Some(Near::Stop(marker)) => Some(("stop", marker.at.x)),
            None => None,
        };
        // At the same place, the vehicle is on top.
        assert_eq!(found(0.0), Some(("vehicle", 10.0)));
        assert_eq!(found(45.0), Some(("stop", 50.0)));
        assert_eq!(found(50.0 + TAP_RADIUS + 1.0), None);
    }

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
