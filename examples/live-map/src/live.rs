//! The `/vehicles/live` WebSocket: connecting, reconnecting when it drops,
//! and subscribing to the area around the viewport.

use eframe::egui;
use ewebsock::{WsEvent, WsMessage, WsReceiver, WsSender};
use rovapi_models::{Bounds, LiveMessage, LiveRequest, MAX_TRAIL_SECONDS};

use crate::debug::StreamStats;

/// The subscribed area extends this fraction of the viewport's size beyond
/// each edge, so small pans need no new subscription.
const MARGIN: f64 = 0.5;
/// Resubscribe with a smaller area once the subscribed one is this many
/// times larger than the viewport (after zooming in).
const MAX_OVERSIZE: f64 = 16.0;
/// Minimum seconds between subscriptions while the map moves.
const SUBSCRIBE_INTERVAL: f64 = 0.3;

/// Seconds to wait before reconnecting, doubling up to the maximum.
const RETRY_MIN: f64 = 1.0;
const RETRY_MAX: f64 = 30.0;

pub struct LiveStream {
    url: String,
    connection: Connection,
    retry_delay: f64,
    /// What the server sends on this connection.
    subscription: Option<Subscription>,
    pub stats: StreamStats,
}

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

/// The last subscription sent on a connection.
#[derive(Clone, Copy, Debug)]
struct Subscription {
    bounds: Bounds,
    trail_seconds: u32,
    /// When it was sent, on the UI's clock.
    at: f64,
}

impl Subscription {
    /// Whether this still serves a map showing `viewport` with trails that
    /// long: covering it, not far too generously.
    fn serves(&self, viewport: &Bounds, trail_seconds: u32) -> bool {
        self.trail_seconds == trail_seconds
            && self.bounds.covers(viewport)
            && self.bounds.area() <= MAX_OVERSIZE * viewport.area()
    }
}

/// What came in since the last frame.
#[derive(Default)]
pub struct Received {
    /// A new connection was opened: anything kept from the last one is
    /// stale (paths would join up with new ones).
    pub reconnected: bool,
    pub messages: Vec<LiveMessage>,
}

impl LiveStream {
    pub fn new(url: String) -> Self {
        Self {
            url,
            connection: Connection::Waiting {
                retry_at: 0.0,
                reason: "connecting".to_owned(),
            },
            retry_delay: RETRY_MIN,
            subscription: None,
            stats: StreamStats::default(),
        }
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// The area the server sends updates for, on this connection.
    pub fn subscribed(&self) -> Option<Bounds> {
        self.subscription.map(|subscription| subscription.bounds)
    }

    fn connect(&mut self, context: &egui::Context, now: f64) {
        let wake = context.clone();
        let options = ewebsock::Options::default();
        self.subscription = None;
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

    /// Everything the socket received since the last frame, connecting
    /// again first when it is time to.
    pub fn poll(&mut self, context: &egui::Context, now: f64) -> Received {
        let mut received = Received::default();
        if let Connection::Waiting { retry_at, .. } = self.connection {
            if now < retry_at {
                context.request_repaint_after_secs((retry_at - now) as f32);
                return received;
            }
            self.connect(context, now);
            received.reconnected = true;
        }
        let Connection::Open {
            receiver, opened, ..
        } = &mut self.connection
        else {
            return received;
        };
        let mut lost = None;
        while let Some(event) = receiver.try_recv() {
            match event {
                WsEvent::Opened => *opened = true,
                WsEvent::Message(WsMessage::Text(text)) => {
                    match serde_json::from_str::<LiveMessage>(&text) {
                        Ok(message) => {
                            self.stats.received(&message, text.len());
                            received.messages.push(message);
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
        received
    }

    /// Subscribes to the area around the viewport, with trails of
    /// `trail_seconds`, unless the last subscription still serves.
    pub fn follow(
        &mut self,
        context: &egui::Context,
        viewport: Bounds,
        trail_seconds: f64,
        now: f64,
    ) {
        let Connection::Open {
            sender,
            opened: true,
            ..
        } = &mut self.connection
        else {
            return;
        };
        let trail_seconds = (trail_seconds.ceil() as u32).min(MAX_TRAIL_SECONDS);
        if self
            .subscription
            .is_some_and(|subscription| subscription.serves(&viewport, trail_seconds))
        {
            return;
        }
        if let Some(last) = self.subscription {
            let wait = last.at + SUBSCRIBE_INTERVAL - now;
            if wait > 0.0 {
                context.request_repaint_after_secs(wait as f32);
                return;
            }
        }
        let bounds = viewport.expand(MARGIN);
        let request = LiveRequest::Subscribe {
            bounds,
            trail_seconds,
        };
        self.stats.subscriptions += 1;
        sender.send(WsMessage::Text(
            serde_json::to_string(&request).expect("requests serialize"),
        ));
        self.subscription = Some(Subscription {
            bounds,
            trail_seconds,
            at: now,
        });
    }

    /// One line on the connection, `vehicles` being how many are in view.
    pub fn status(&self, vehicles: usize) -> String {
        match &self.connection {
            Connection::Open { opened: true, .. } if self.subscription.is_some() => {
                format!("Live · {vehicles} vehicles")
            }
            Connection::Open { .. } => "Connecting…".to_owned(),
            Connection::Waiting { reason, .. } => format!("Disconnected ({reason}), retrying…"),
        }
    }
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
    fn subscriptions_serve_until_left_zoomed_far_into_or_retrailed() {
        let subscription = Subscription {
            bounds: VIEW.expand(MARGIN),
            trail_seconds: 480,
            at: 0.0,
        };
        assert!(subscription.serves(&VIEW, 480));
        assert!(!subscription.serves(&VIEW, 60));
        assert!(!subscription.serves(&VIEW.expand(1.0), 480));
        let zoomed_in = Bounds {
            min_lat: 52.04,
            min_lon: 5.09,
            max_lat: 52.06,
            max_lon: 5.11,
        };
        assert!(!subscription.serves(&zoomed_in, 480));
    }
}
