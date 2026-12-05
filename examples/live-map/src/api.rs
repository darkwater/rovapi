//! Talking to the HTTP API: fetching JSON, and keeping what does not change.

use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, PoisonError},
};

use eframe::egui;
use serde::de::DeserializeOwned;

/// Seconds before a failed fetch is tried again.
const RETRY_SECONDS: f64 = 30.0;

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

/// `text` as one path segment, so IDs like `NL:ARR:ServiceJourney:1#LN:2`
/// survive the trip.
pub fn segment(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~:".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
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
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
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
            let mut inner = shared.lock().unwrap_or_else(PoisonError::into_inner);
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
    fn ids_become_single_path_segments() {
        assert_eq!(
            segment("NL:ARR:ServiceJourney:714540:444:6037#LN:P11557"),
            "NL:ARR:ServiceJourney:714540:444:6037%23LN:P11557"
        );
        assert_eq!(segment("a b/c"), "a%20b%2Fc");
    }
}
