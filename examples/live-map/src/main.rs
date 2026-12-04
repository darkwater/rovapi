//! A map of live vehicle positions, fed by ROVAPI's `/vehicles/live`
//! WebSocket. Runs natively (`cargo run -p rovapi-live-map`) and in the
//! browser (`trunk serve` in this directory).
//!
//! The API defaults to `wss://rovapi.fbk.red/vehicles/live`. Point it
//! elsewhere with `?api=ws://127.0.0.1:3000/vehicles/live` on the web, or
//! the `ROVAPI_LIVE_URL` environment variable natively.

use std::collections::HashMap;

use eframe::egui;
use ewebsock::{WsEvent, WsMessage, WsReceiver, WsSender};
use rovapi_models::{Bounds, LiveMessage, LivePosition, LiveRequest, VehicleId};
use walkers::{HttpTiles, Map, MapMemory, lat_lon, sources::OpenStreetMap};

const DEFAULT_URL: &str = "wss://rovapi.fbk.red/vehicles/live";

/// For now the map follows the vehicles around Utrecht only.
const UTRECHT: Bounds = Bounds {
    min_lat: 51.98,
    min_lon: 4.95,
    max_lat: 52.20,
    max_lon: 5.30,
};

/// Seconds to wait before reconnecting, doubling up to the maximum.
const RETRY_MIN: f64 = 1.0;
const RETRY_MAX: f64 = 30.0;

enum Connection {
    Open {
        sender: WsSender,
        receiver: WsReceiver,
        subscribed: bool,
    },
    Waiting {
        retry_at: f64,
        reason: String,
    },
}

struct LiveMap {
    url: String,
    tiles: HttpTiles,
    memory: MapMemory,
    connection: Connection,
    retry_delay: f64,
    vehicles: HashMap<VehicleId, LivePosition>,
}

impl LiveMap {
    fn new(context: &egui::Context, url: String) -> Self {
        let mut memory = MapMemory::default();
        memory.set_zoom(13.0).ok();
        Self {
            url,
            tiles: HttpTiles::new(OpenStreetMap, context.clone()),
            memory,
            connection: Connection::Waiting {
                retry_at: 0.0,
                reason: "connecting".to_owned(),
            },
            retry_delay: RETRY_MIN,
            vehicles: HashMap::new(),
        }
    }

    fn connect(&mut self, context: &egui::Context, now: f64) {
        let wake = context.clone();
        let options = ewebsock::Options::default();
        self.connection =
            match ewebsock::connect_with_wakeup(&self.url, options, move || wake.request_repaint())
            {
                Ok((sender, receiver)) => Connection::Open {
                    sender,
                    receiver,
                    subscribed: false,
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
            sender,
            receiver,
            subscribed,
        } = &mut self.connection
        else {
            return;
        };
        let mut lost = None;
        while let Some(event) = receiver.try_recv() {
            match event {
                WsEvent::Opened => {
                    let request = LiveRequest::Subscribe { bounds: UTRECHT };
                    let text = serde_json::to_string(&request).expect("requests serialize");
                    sender.send(WsMessage::Text(text));
                    *subscribed = true;
                }
                WsEvent::Message(WsMessage::Text(text)) => {
                    match serde_json::from_str::<LiveMessage>(&text) {
                        Ok(message) => apply(&mut self.vehicles, message),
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
        if *subscribed && lost.is_none() {
            self.retry_delay = RETRY_MIN;
        }
        if let Some(mut reason) = lost {
            if !*subscribed {
                // Browsers hide why a connection failed.
                log::warn!("could not connect to {}: {reason}", self.url);
                reason = "couldn't connect".to_owned();
            }
            self.connection = self.retry(now, reason);
            context.request_repaint();
        }
    }

    fn status(&self) -> String {
        match &self.connection {
            Connection::Open {
                subscribed: true, ..
            } => format!("Live · {} vehicles", self.vehicles.len()),
            Connection::Open { .. } => "Connecting…".to_owned(),
            Connection::Waiting { reason, .. } => format!("Disconnected ({reason}), retrying…"),
        }
    }
}

fn apply(vehicles: &mut HashMap<VehicleId, LivePosition>, message: LiveMessage) {
    match message {
        LiveMessage::Snapshot { vehicles: snapshot } => {
            vehicles.clear();
            vehicles.extend(
                snapshot
                    .into_iter()
                    .map(|vehicle| (vehicle.id.clone(), vehicle)),
            );
        }
        LiveMessage::Update { vehicles: updates } => {
            vehicles.extend(
                updates
                    .into_iter()
                    .map(|vehicle| (vehicle.id.clone(), vehicle)),
            );
        }
        LiveMessage::Remove { ids } => {
            for id in ids {
                vehicles.remove(&id);
            }
        }
        LiveMessage::Error { message } => log::warn!("server: {message}"),
    }
}

impl eframe::App for LiveMap {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let context = ui.ctx().clone();
        let now = ui.input(|input| input.time);
        self.poll(&context, now);

        let centre = lat_lon(
            (UTRECHT.min_lat + UTRECHT.max_lat) / 2.0,
            (UTRECHT.min_lon + UTRECHT.max_lon) / 2.0,
        );
        let vehicles = &self.vehicles;
        Map::new(Some(&mut self.tiles), &mut self.memory, centre).show(
            ui,
            |ui, _response, projector, _memory| {
                let painter = ui.painter();
                for vehicle in vehicles.values() {
                    let point = projector
                        .project(lat_lon(vehicle.latitude, vehicle.longitude))
                        .to_pos2();
                    painter.circle(
                        point,
                        4.0,
                        egui::Color32::from_rgb(0x2b, 0x6c, 0xb0),
                        egui::Stroke::new(1.0, egui::Color32::WHITE),
                    );
                }
            },
        );

        egui::Area::new(egui::Id::unique("status"))
            .anchor(egui::Align2::LEFT_TOP, egui::vec2(10.0, 10.0))
            .show(&context, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(self.status()));
            });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> eframe::Result {
    env_logger::init();
    let url = std::env::var("ROVAPI_LIVE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
    eframe::run_native(
        "ROVAPI live map",
        eframe::NativeOptions::default(),
        Box::new(|cc| Ok(Box::new(LiveMap::new(&cc.egui_ctx, url)))),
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
                    Ok(Box::new(LiveMap::new(&cc.egui_ctx, url)))
                }),
            )
            .await;
        if let Err(error) = result {
            log::error!("failed to start: {error:?}");
        }
    });
}
