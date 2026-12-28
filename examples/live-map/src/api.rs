//! Talking to the HTTP API: where things are, fetching JSON, keeping it
//! fresh, and keeping what does not change.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use eframe::egui;
use rovapi_models::{Bounds, Date, StopDetail, StopId, TripId, VehicleId, encode_path_segment};
use serde::de::DeserializeOwned;

/// Seconds before a failed fetch is tried again.
const RETRY_SECONDS: f64 = 30.0;
/// The most stops asked for at once, far more than fit on a screen.
const MAX_STOPS: usize = 5_000;

/// Where the HTTP API's resources are.
pub struct Client {
    base: String,
}

impl Client {
    /// The HTTP API serving the live stream at `url`: the same host,
    /// without the stream's path.
    pub fn beside_stream(url: &str) -> Self {
        let url = url
            .strip_prefix("wss://")
            .map(|rest| format!("https://{rest}"))
            .or_else(|| {
                url.strip_prefix("ws://")
                    .map(|rest| format!("http://{rest}"))
            })
            .unwrap_or_else(|| url.to_owned());
        let base = url
            .strip_suffix("/vehicles/live")
            .unwrap_or(&url)
            .trim_end_matches('/')
            .to_owned();
        Self { base }
    }

    pub fn vehicle(&self, id: &VehicleId) -> String {
        format!(
            "{}/vehicles/{}",
            self.base,
            encode_path_segment(id.as_str())
        )
    }

    /// The trips the vehicle ran and those planned for it.
    pub fn vehicle_trips(&self, id: &VehicleId) -> String {
        format!("{}/trips", self.vehicle(id))
    }

    /// The trip with its stops, and live times on `date`.
    pub fn trip(&self, id: &TripId, date: Date) -> String {
        format!("{}?date={date}", self.trip_path(id))
    }

    /// The stops within `bounds` for a map with this much detail.
    pub fn stops(&self, bounds: &Bounds, detail: StopDetail) -> String {
        let Bounds {
            min_lat,
            min_lon,
            max_lat,
            max_lon,
        } = bounds;
        format!(
            "{}/stops/in-rect?min_lat={min_lat}&min_lon={min_lon}&max_lat={max_lat}\
             &max_lon={max_lon}&limit={MAX_STOPS}&detail={}",
            self.base,
            detail.as_str()
        )
    }

    /// The stop with the lines leaving there in the next day.
    pub fn stop(&self, id: &StopId) -> String {
        format!("{}?hours=24", self.stop_path(id))
    }

    fn stop_path(&self, id: &StopId) -> String {
        format!("{}/stops/{}", self.base, encode_path_segment(id.as_str()))
    }

    /// What departs from the stop, or from any of a station's platforms.
    pub fn departures(&self, id: &StopId) -> String {
        format!("{}/departures", self.stop_path(id))
    }

    pub fn shape(&self, id: &TripId) -> String {
        format!("{}/shape", self.trip_path(id))
    }

    fn trip_path(&self, id: &TripId) -> String {
        format!("{}/trips/{}", self.base, encode_path_segment(id.as_str()))
    }
}

/// Fetches `url` and decodes its JSON, then calls `done` (on another
/// thread natively) and wakes the UI.
pub fn fetch_json<T: DeserializeOwned>(
    context: &egui::Context,
    url: String,
    done: impl FnOnce(Result<T, String>) + Send + 'static,
) {
    let context = context.clone();
    ehttp::fetch(ehttp::Request::get(url), move |response| {
        done(match response {
            Ok(response) if response.ok => serde_json::from_slice(&response.bytes)
                .map_err(|error| format!("unexpected answer: {error}")),
            Ok(response) if response.status == 404 => Err("not found".to_owned()),
            Ok(response) => Err(format!("the API answered {}", response.status)),
            Err(error) => Err(error),
        });
        context.request_repaint();
    });
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A value at one URL that changes, such as a vehicle's details: fetched
/// when first polled and again every so often, the last one kept through
/// failed refreshes.
pub struct Remote<T> {
    /// Where to fetch it from, asked for each time.
    url: Box<dyn Fn() -> String>,
    /// Seconds between fetches, on the UI's clock.
    every: f64,
    requested_at: f64,
    /// Requests sent, numbering them.
    sent: u64,
    shared: Arc<Mutex<Received<T>>>,
}

struct Received<T> {
    value: Option<Arc<T>>,
    /// Why the latest fetch failed, if it did.
    error: Option<String>,
    /// The request the latest answer was for: answers to older ones that
    /// arrive late are dropped.
    answered: u64,
}

impl<T: DeserializeOwned + Send + Sync + 'static> Remote<T> {
    pub fn new(url: String, every: f64) -> Self {
        Self::changing(move || url.clone(), every)
    }

    /// A value whose URL depends on the time.
    pub fn changing(url: impl Fn() -> String + 'static, every: f64) -> Self {
        Self {
            url: Box::new(url),
            every,
            requested_at: f64::NEG_INFINITY,
            sent: 0,
            shared: Arc::new(Mutex::new(Received {
                value: None,
                error: None,
                answered: 0,
            })),
        }
    }

    /// Fetches the value when it is due, and wakes the UI when it next
    /// will be. `now` is the UI's clock.
    pub fn poll(&mut self, context: &egui::Context, now: f64) {
        if now - self.requested_at >= self.every {
            self.requested_at = now;
            self.sent += 1;
            let request = self.sent;
            let shared = Arc::clone(&self.shared);
            let url = (self.url)();
            fetch_json::<T>(context, url.clone(), move |result| {
                if let Err(error) = &result {
                    log::warn!("could not fetch {url}: {error}");
                }
                lock(&shared).receive(request, result);
            });
        }
        context.request_repaint_after_secs((self.requested_at + self.every - now) as f32);
    }

    /// The latest value received, if any.
    pub fn value(&self) -> Option<Arc<T>> {
        lock(&self.shared).value.clone()
    }

    /// Why the latest fetch failed, if it did.
    pub fn error(&self) -> Option<String> {
        lock(&self.shared).error.clone()
    }
}

impl<T> Received<T> {
    /// Takes in the answer to request number `request`, unless a later
    /// request was answered already. A failure keeps the last value.
    fn receive(&mut self, request: u64, result: Result<T, String>) {
        if request < self.answered {
            return;
        }
        self.answered = request;
        match result {
            Ok(value) => {
                self.value = Some(Arc::new(value));
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }
}

/// Values that never change for a URL, such as a trip's shape: each is
/// fetched once and kept, up to `capacity` of them (oldest dropped first).
pub struct Cache<V> {
    inner: Arc<Mutex<Inner<V>>>,
    capacity: usize,
}

struct Inner<V> {
    entries: HashMap<String, Entry<V>>,
    /// URLs oldest first, for dropping.
    order: VecDeque<String>,
}

enum Entry<V> {
    Loading,
    Ready(Arc<V>),
    /// Fetching failed at this time; tried again after a while.
    Failed(f64),
}

impl<V: DeserializeOwned + Send + Sync + 'static> Cache<V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                entries: HashMap::new(),
                order: VecDeque::new(),
            })),
            capacity,
        }
    }

    /// The value at `url` if it has arrived; asks for it otherwise. `now`
    /// is the UI's clock, for retrying failures.
    pub fn get(&self, context: &egui::Context, url: &str, now: f64) -> Option<Arc<V>> {
        let mut inner = lock(&self.inner);
        match inner.entries.get(url) {
            Some(Entry::Ready(value)) => return Some(Arc::clone(value)),
            Some(Entry::Loading) => return None,
            Some(Entry::Failed(at)) if now - at < RETRY_SECONDS => return None,
            Some(Entry::Failed(_)) => {}
            None => {
                inner.order.push_back(url.to_owned());
                while inner.order.len() > self.capacity {
                    if let Some(oldest) = inner.order.pop_front() {
                        inner.entries.remove(&oldest);
                    }
                }
            }
        }
        inner.entries.insert(url.to_owned(), Entry::Loading);
        drop(inner);

        let shared = Arc::clone(&self.inner);
        let key = url.to_owned();
        fetch_json::<V>(context, url.to_owned(), move |result| {
            let mut inner = lock(&shared);
            // Dropped meanwhile: not wanted any more.
            if let Some(entry) = inner.entries.get_mut(&key) {
                *entry = match result {
                    Ok(value) => Entry::Ready(Arc::new(value)),
                    Err(error) => {
                        log::warn!("could not fetch {key}: {error}");
                        Entry::Failed(now)
                    }
                };
            }
        });
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_http_api_sits_beside_the_stream() {
        let client = Client::beside_stream("wss://rovapi.dark.red/vehicles/live");
        assert_eq!(client.base, "https://rovapi.dark.red");
        let client = Client::beside_stream("ws://127.0.0.1:4941/vehicles/live");
        assert_eq!(client.base, "http://127.0.0.1:4941");
    }

    #[test]
    fn late_answers_are_dropped_and_failures_keep_the_value() {
        let mut received = Received {
            value: None,
            error: None,
            answered: 0,
        };
        received.receive(2, Ok("newer"));
        received.receive(1, Ok("older"));
        assert_eq!(received.value.as_deref(), Some(&"newer"));
        received.receive(3, Err("down".to_owned()));
        assert_eq!(received.value.as_deref(), Some(&"newer"));
        assert_eq!(received.error.as_deref(), Some("down"));
        received.receive(4, Ok("newest"));
        assert_eq!(
            (received.value.as_deref(), received.error),
            (Some(&"newest"), None)
        );
    }

    #[test]
    fn urls_name_resources_by_their_ids() {
        let client = Client::beside_stream("ws://host/vehicles/live");
        let vehicle = VehicleId::new("GVB:2090");
        assert_eq!(client.vehicle(&vehicle), "http://host/vehicles/GVB:2090");
        assert_eq!(
            client.vehicle_trips(&vehicle),
            "http://host/vehicles/GVB:2090/trips"
        );
        let trip = TripId::new("a/b");
        let date = Date::constant(2026, 12, 6);
        assert_eq!(
            client.trip(&trip, date),
            "http://host/trips/a%2Fb?date=2026-12-06"
        );
        assert_eq!(client.shape(&trip), "http://host/trips/a%2Fb/shape");
    }
}
