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
//! elsewhere with `?api=ws://127.0.0.1:3000/vehicles/live` on the web, or
//! the `ROVAPI_LIVE_URL` environment variable natively.

mod api;
mod basemap;
mod debug;
mod route;
mod selection;
mod times;
mod tracks;

use eframe::egui;
use ewebsock::{WsEvent, WsMessage, WsReceiver, WsSender};
use rovapi_models::{Bounds, LiveMessage, LiveRequest, MAX_LIVE_TRAIL, TripShape};
use walkers::{HttpTiles, Map, MapMemory, Projector, lat_lon};

use debug::{Debug, StreamStats};
use selection::Selection;
use tracks::Tracks;

const DEFAULT_URL: &str = "wss://rovapi.dark.red/vehicles/live";

/// Utrecht Centraal, where the map starts the first time.
const START: (f64, f64) = (52.0894, 5.1101);
const START_ZOOM: f64 = 13.0;
/// A remembered zoom is brought within this on load: neither the whole
/// country (a heavy first snapshot) nor absurdly close.
const RESTORED_ZOOM: std::ops::RangeInclusive<f64> = 10.0..=16.0;

/// The subscribed area extends this fraction of the viewport's size beyond
/// each edge, so small pans need no new subscription.
const MARGIN: f64 = 0.5;
/// Resubscribe with a smaller area once the subscribed one is this many
/// times larger than the viewport (after zooming in).
const MAX_OVERSIZE: f64 = 16.0;
/// Minimum seconds between subscriptions while the map moves.
const SUBSCRIBE_INTERVAL: f64 = 0.3;

/// The width of the details panel in landscape, and the share of the
/// height it takes in portrait.
const SIDE_PANEL_WIDTH: f32 = 340.0;
const BOTTOM_PANEL_SHARE: f32 = 0.55;

/// Trip shapes kept; a shape never changes for a trip.
const CACHED_SHAPES: usize = 64;

/// Seconds to wait before reconnecting, doubling up to the maximum.
const RETRY_MIN: f64 = 1.0;
const RETRY_MAX: f64 = 30.0;

enum Connection {
    Open {
        sender: WsSender,
        receiver: WsReceiver,
        opened: bool,
    },
    Waiting {
        retry_at: f64,
        reason: String,
    },
}

/// What is remembered between visits (localStorage on the web).
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Saved {
    map: Option<MapView>,
    times: Option<times::Format>,
}

#[derive(Clone, Copy, serde::Serialize, serde::Deserialize)]
struct MapView {
    latitude: f64,
    longitude: f64,
    zoom: f64,
}

struct LiveMap {
    url: String,
    /// The HTTP API next to the live stream, for details.
    api: String,
    tiles: HttpTiles,
    memory: MapMemory,
    connection: Connection,
    retry_delay: f64,
    /// The area the server sends updates for, on this connection.
    subscribed: Option<Bounds>,
    last_subscribed_at: f64,
    tracks: Tracks,
    stream: StreamStats,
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
            api: http_base(&url),
            url,
            tiles: HttpTiles::new(basemap::DarkMatter, context.clone()),
            memory,
            connection: Connection::Waiting {
                retry_at: 0.0,
                reason: "connecting".to_owned(),
            },
            retry_delay: RETRY_MIN,
            subscribed: None,
            last_subscribed_at: f64::NEG_INFINITY,
            tracks: Tracks::with_times(saved.times.unwrap_or_default()),
            stream: StreamStats::default(),
            debug: Debug::default(),
            selection: None,
            shapes: api::Cache::new(CACHED_SHAPES),
        }
    }

    fn connect(&mut self, context: &egui::Context, now: f64) {
        let wake = context.clone();
        let options = ewebsock::Options::default();
        self.subscribed = None;
        // Paths from before the reconnect would join up with new ones.
        self.tracks.clear();
        self.connection =
            match ewebsock::connect_with_wakeup(&self.url, options, move || wake.request_repaint())
            {
                Ok((sender, receiver)) => Connection::Open {
                    sender,
                    receiver,
                    opened: false,
                },
                Err(error) => self.retry(now, error),
            };
    }

    fn retry(&mut self, now: f64, reason: String) -> Connection {
        log::warn!("live connection lost: {reason}");
        let retry_at = now + self.retry_delay;
        self.retry_delay = (self.retry_delay * 2.0).min(RETRY_MAX);
        Connection::Waiting { retry_at, reason }
    }

    /// Handles everything the socket received since the last frame.
    fn poll(&mut self, context: &egui::Context, now: f64) {
        if let Connection::Waiting { retry_at, .. } = self.connection {
            if now < retry_at {
                context.request_repaint_after_secs((retry_at - now) as f32);
                return;
            }
            self.connect(context, now);
        }
        let Connection::Open {
            receiver, opened, ..
        } = &mut self.connection
        else {
            return;
        };
        let mut lost = None;
        while let Some(event) = receiver.try_recv() {
            match event {
                WsEvent::Opened => *opened = true,
                WsEvent::Message(WsMessage::Text(text)) => {
                    match serde_json::from_str::<LiveMessage>(&text) {
                        Ok(message) => {
                            self.stream.received(&message, text.len());
                            self.tracks.apply(message);
                        }
                        Err(error) => log::warn!("unexpected message: {error}"),
                    }
                }
                WsEvent::Message(_) => {}
                // A failure is reported as an error and then a close; the
                // first says more.
                WsEvent::Error(error) => {
                    lost.get_or_insert(error);
                }
                WsEvent::Closed => {
                    lost.get_or_insert_with(|| "closed by the server".to_owned());
                }
            }
        }
        if *opened && lost.is_none() {
            self.retry_delay = RETRY_MIN;
        }
        if let Some(mut reason) = lost {
            if !*opened {
                // Browsers hide why a connection failed.
                log::warn!("could not connect to {}: {reason}", self.url);
                reason = "couldn't connect".to_owned();
            }
            self.connection = self.retry(now, reason);
            context.request_repaint();
        }
    }

    /// Subscribes to the area around the viewport when it is not covered,
    /// or covered far too generously.
    fn follow(&mut self, context: &egui::Context, viewport: Bounds, now: f64) {
        let Connection::Open {
            sender,
            opened: true,
            ..
        } = &mut self.connection
        else {
            return;
        };
        let needed = self.subscribed.is_none_or(|subscribed| {
            !covers(&subscribed, &viewport) || area(&subscribed) > MAX_OVERSIZE * area(&viewport)
        });
        if !needed {
            return;
        }
        let wait = self.last_subscribed_at + SUBSCRIBE_INTERVAL - now;
        if wait > 0.0 {
            context.request_repaint_after_secs(wait as f32);
            return;
        }
        let bounds = expand(&viewport, MARGIN);
        let request = LiveRequest::Subscribe {
            bounds,
            trail: self.tracks.settings.points.min(MAX_LIVE_TRAIL),
        };
        self.stream.subscriptions += 1;
        sender.send(WsMessage::Text(
            serde_json::to_string(&request).expect("requests serialize"),
        ));
        self.subscribed = Some(bounds);
        self.last_subscribed_at = now;
    }

    fn status(&self) -> String {
        match &self.connection {
            Connection::Open { opened: true, .. } if self.subscribed.is_some() => {
                format!("Live · {} vehicles", self.tracks.len())
            }
            Connection::Open { .. } => "Connecting…".to_owned(),
            Connection::Waiting { reason, .. } => format!("Disconnected ({reason}), retrying…"),
        }
    }
}

/// The HTTP API serving the live stream at `url`: the same host, without
/// the stream's path.
fn http_base(url: &str) -> String {
    let url = url
        .strip_prefix("wss://")
        .map(|rest| format!("https://{rest}"))
        .or_else(|| {
            url.strip_prefix("ws://")
                .map(|rest| format!("http://{rest}"))
        })
        .unwrap_or_else(|| url.to_owned());
    url.strip_suffix("/vehicles/live")
        .unwrap_or(&url)
        .trim_end_matches('/')
        .to_owned()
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

fn covers(outer: &Bounds, inner: &Bounds) -> bool {
    outer.min_lat <= inner.min_lat
        && outer.min_lon <= inner.min_lon
        && outer.max_lat >= inner.max_lat
        && outer.max_lon >= inner.max_lon
}

fn area(bounds: &Bounds) -> f64 {
    (bounds.max_lat - bounds.min_lat) * (bounds.max_lon - bounds.min_lon)
}

/// `bounds` grown by `fraction` of its size on every side, kept on Earth.
fn expand(bounds: &Bounds, fraction: f64) -> Bounds {
    let latitude = (bounds.max_lat - bounds.min_lat) * fraction;
    let longitude = (bounds.max_lon - bounds.min_lon) * fraction;
    Bounds {
        min_lat: (bounds.min_lat - latitude).max(-90.0),
        min_lon: (bounds.min_lon - longitude).max(-180.0),
        max_lat: (bounds.max_lat + latitude).min(90.0),
        max_lon: (bounds.max_lon + longitude).min(180.0),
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
            times: Some(self.tracks.settings.times),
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

        // The selected vehicle's details: beside the map when there is room,
        // below it on tall screens, where the map then follows the vehicle.
        let portrait = ui.available_height() > ui.available_width();
        let times = self.tracks.settings.times;
        if let Some(selection) = &mut self.selection {
            selection.refresh(&context, &self.api, now);
            selection.remember(self.tracks.latest(&selection.id));
            let panel = if portrait {
                egui::Panel::bottom("vehicle")
                    .exact_size(ui.available_height() * BOTTOM_PANEL_SHARE)
            } else {
                egui::Panel::right("vehicle").exact_size(SIDE_PANEL_WIDTH)
            };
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

        // The route of the selected vehicle's trip, once known.
        let shape = self
            .selection
            .as_ref()
            .and_then(Selection::trip_id)
            .and_then(|trip| {
                let url = format!(
                    "{}/trips/{}/shape",
                    self.api,
                    rovapi_models::encode_path_segment(trip.as_str())
                );
                self.shapes.get(&context, &url, now)
            });
        let trip = self.selection.as_ref().and_then(Selection::trip);
        // Remembered, so the route keeps its colour with the vehicle out of
        // view.
        let route_colour = self
            .selection
            .as_ref()
            .and_then(Selection::live)
            .map_or(egui::Color32::GRAY, |live| tracks::badge_colours(live).0);

        let tracks = &self.tracks;
        let selected = self.selection.as_ref().map(|selection| &selection.id);
        let map = Map::new(
            Some(&mut self.tiles),
            &mut self.memory,
            lat_lon(START.0, START.1),
        )
        // The wheel zooms, as on most web maps; dragging pans.
        .zoom_with_ctrl(false)
        .show(ui, |ui, response, projector, _memory| {
            let mut painted = tracks.paint(ui, response, projector, selected);
            // Within the map, not over panels beside it. Other vehicles go
            // lowest; the selected one's trail, its route and stops, and its
            // dot on top.
            let painter = ui.painter().with_clip_rect(projector.map_rect());
            painter.extend(std::mem::take(&mut painted.others));
            route::paint(
                &painter,
                projector,
                shape.as_deref(),
                trip.as_deref(),
                route_colour,
                &tracks.settings,
            );
            painter.extend(std::mem::take(&mut painted.selected_dot));
            painter.extend(std::mem::take(&mut painted.overlay));
            (viewport(projector), painted, projector.map_rect())
        });
        let (viewport, painted, map_rect) = map.inner;
        // Panning by hand stops following; pinching to zoom does not.
        let panned = map.response.dragged() && context.multi_touch().is_none();
        if panned && let Some(selection) = &mut self.selection {
            selection.following = false;
        }
        self.follow(&context, viewport, now);
        match painted.tapped {
            Some(Some(id)) if self.selection.as_ref().is_none_or(|old| old.id != id) => {
                self.selection = Some(Selection::new(id));
            }
            // Tapping the selected vehicle again follows it again.
            Some(Some(_)) => {
                if let Some(selection) = &mut self.selection {
                    selection.following = true;
                }
            }
            Some(None) => self.selection = None,
            None => {}
        }
        let paint = painted.stats;

        let before = self.tracks.settings.clone();
        let zoom = self.memory.zoom();
        let (vehicles, points) = (self.tracks.len(), self.tracks.points());
        self.debug.show(
            &context,
            &mut self.tracks.settings,
            &debug::Stats {
                cpu_seconds: frame.info().cpu_usage,
                paint,
                vehicles,
                points,
                stream: &self.stream,
                zoom,
                subscribed: self.subscribed,
                url: &self.url,
            },
        );
        if self.tracks.settings.points != before.points {
            // Ask again, for trails of the new length.
            self.subscribed = None;
        }

        egui::Area::new(egui::Id::unique("status"))
            .anchor(egui::Align2::LEFT_TOP, egui::vec2(10.0, 10.0))
            .show(&context, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(self.status()));
            });
        // In the map's own corner, clear of the details panel.
        egui::Area::new(egui::Id::unique("credits"))
            .pivot(egui::Align2::RIGHT_BOTTOM)
            .fixed_pos(map_rect.right_bottom() - egui::vec2(6.0, 4.0))
            .show(&context, basemap::credits);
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

    const VIEW: Bounds = Bounds {
        min_lat: 52.0,
        min_lon: 5.0,
        max_lat: 52.1,
        max_lon: 5.2,
    };

    #[test]
    fn subscriptions_cover_a_margin_around_the_viewport() {
        let bounds = expand(&VIEW, MARGIN);
        assert!(covers(&bounds, &VIEW));
        assert!((area(&bounds) / area(&VIEW) - 4.0).abs() < 1e-9);
        let world = expand(
            &Bounds {
                min_lat: -80.0,
                min_lon: -170.0,
                max_lat: 80.0,
                max_lon: 170.0,
            },
            MARGIN,
        );
        assert_eq!((world.min_lat, world.max_lon), (-90.0, 180.0));
    }

    #[test]
    fn the_http_api_sits_beside_the_stream() {
        assert_eq!(
            http_base("wss://rovapi.dark.red/vehicles/live"),
            "https://rovapi.dark.red"
        );
        assert_eq!(
            http_base("ws://127.0.0.1:3000/vehicles/live"),
            "http://127.0.0.1:3000"
        );
    }
}
