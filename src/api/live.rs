//! `/vehicles/live`: a WebSocket that pushes vehicle positions as soon as
//! they are received.
//!
//! The client sends [`LiveRequest::Subscribe`] with the bounds it shows, and
//! again whenever they change. Each subscribe is answered with a snapshot of
//! the vehicles inside; after that the server sends updates for vehicles
//! that move inside or into the bounds, and removals for those that leave or
//! are forgotten. All messages are JSON text frames.

use std::{sync::Arc, time::Duration};

use axum::{
    extract::{
        State,
        ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use rovapi_models::{Bounds, LiveMessage, LiveRequest};
use tokio::{sync::broadcast::error::RecvError, time::timeout};
use tracing::debug;

use super::coordinate;
use crate::{
    error::ApiError,
    realtime::state::{LiveBatch, LiveChange, RealtimeState},
};

/// Keeps idle connections alive through proxies, and notices dead peers.
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// A client that does not take a message within this time is disconnected.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

pub(crate) async fn live(
    State(state): super::State,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let realtime = state.realtime.clone().ok_or_else(|| {
        ApiError::unavailable("realtime_unavailable", "realtime data is disabled")
    })?;
    Ok(upgrade.on_upgrade(move |socket| serve(socket, realtime)))
}

async fn serve(mut socket: WebSocket, realtime: Arc<RealtimeState>) {
    let mut changes = realtime.subscribe_live();
    let mut bounds: Option<Bounds> = None;
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.tick().await;
    loop {
        let replies = tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => match parse(&text) {
                    Ok(LiveRequest::Subscribe { bounds: new }) => {
                        // Changes from before the snapshot are in it already.
                        changes = changes.resubscribe();
                        bounds = Some(new);
                        vec![LiveMessage::Snapshot { vehicles: realtime.live_positions(&new) }]
                    }
                    Err(message) => vec![LiveMessage::Error { message }],
                },
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => Vec::new(),
            },
            batch = changes.recv() => match batch {
                Ok(batch) => bounds.map(|bounds| filter(&batch, &bounds)).unwrap_or_default(),
                Err(RecvError::Lagged(skipped)) => {
                    debug!(skipped, "live client fell behind; sending a snapshot");
                    changes = changes.resubscribe();
                    bounds
                        .map(|bounds| LiveMessage::Snapshot {
                            vehicles: realtime.live_positions(&bounds),
                        })
                        .into_iter()
                        .collect()
                }
                Err(RecvError::Closed) => break,
            },
            _ = ping.tick() => {
                if !send(&mut socket, Message::Ping(Default::default())).await {
                    break;
                }
                Vec::new()
            }
        };
        for reply in replies {
            let text = serde_json::to_string(&reply).expect("live messages serialize");
            if !send(&mut socket, Message::Text(Utf8Bytes::from(text))).await {
                break;
            }
        }
    }
}

async fn send(socket: &mut WebSocket, message: Message) -> bool {
    matches!(
        timeout(SEND_TIMEOUT, socket.send(message)).await,
        Ok(Ok(()))
    )
}

fn parse(text: &str) -> Result<LiveRequest, String> {
    let request: LiveRequest =
        serde_json::from_str(text).map_err(|error| format!("invalid request: {error}"))?;
    let LiveRequest::Subscribe { bounds } = &request;
    let valid = coordinate(bounds.min_lat, bounds.min_lon).is_ok()
        && coordinate(bounds.max_lat, bounds.max_lon).is_ok()
        && bounds.min_lat <= bounds.max_lat
        && bounds.min_lon <= bounds.max_lon;
    if valid {
        Ok(request)
    } else {
        Err("bounds must be WGS84 coordinates with minimums not above maximums".to_owned())
    }
}

/// What a subscriber with `bounds` should hear about a batch: an update for
/// vehicles now inside and a removal for those that left, either optional.
fn filter(batch: &LiveBatch, bounds: &Bounds) -> Vec<LiveMessage> {
    let inside = |(latitude, longitude): (f64, f64)| bounds.contains(latitude, longitude);
    let mut updates = Vec::new();
    let mut removals = Vec::new();
    for change in batch.iter() {
        match change {
            LiveChange::Moved { previous, position } => {
                if inside((position.latitude, position.longitude)) {
                    updates.push(position.clone());
                } else if previous.is_some_and(inside) {
                    removals.push(position.id.clone());
                }
            }
            LiveChange::Forgotten { id, last } => {
                if inside(*last) {
                    removals.push(id.clone());
                }
            }
        }
    }
    let mut messages = Vec::new();
    if !updates.is_empty() {
        messages.push(LiveMessage::Update { vehicles: updates });
    }
    if !removals.is_empty() {
        messages.push(LiveMessage::Remove { ids: removals });
    }
    messages
}

#[cfg(test)]
mod tests {
    use rovapi_models::{LivePosition, VehicleId};

    use super::*;

    fn moved(id: &str, previous: Option<(f64, f64)>, now: (f64, f64)) -> LiveChange {
        LiveChange::Moved {
            previous,
            position: LivePosition {
                id: VehicleId::from(id.to_owned()),
                latitude: now.0,
                longitude: now.1,
                bearing: None,
                observed_at: "2026-12-04T10:00:00Z".parse().unwrap(),
            },
        }
    }

    #[test]
    fn subscribers_hear_about_vehicles_inside_and_leaving_their_bounds() {
        let bounds = Bounds {
            min_lat: 52.0,
            min_lon: 5.0,
            max_lat: 52.2,
            max_lon: 5.2,
        };
        let batch: LiveBatch = vec![
            moved("A:1", None, (52.1, 5.1)),
            moved("A:2", Some((52.1, 5.1)), (52.3, 5.1)),
            moved("A:3", Some((52.3, 5.3)), (52.4, 5.3)),
            moved("A:4", Some((52.3, 5.1)), (52.19, 5.1)),
            LiveChange::Forgotten {
                id: VehicleId::from("A:5".to_owned()),
                last: (52.1, 5.1),
            },
            LiveChange::Forgotten {
                id: VehicleId::from("A:6".to_owned()),
                last: (50.0, 5.1),
            },
        ]
        .into();
        let messages = filter(&batch, &bounds);
        let [
            LiveMessage::Update { vehicles },
            LiveMessage::Remove { ids },
        ] = &messages[..]
        else {
            panic!("expected an update and a removal, got {messages:?}");
        };
        let updated: Vec<_> = vehicles.iter().map(|vehicle| vehicle.id.as_str()).collect();
        assert_eq!(updated, ["A:1", "A:4"]);
        assert_eq!(ids, &["A:2", "A:5"]);
        assert!(filter(&vec![moved("A:3", None, (40.0, 5.0))].into(), &bounds).is_empty());
    }

    #[test]
    fn requests_need_sensible_bounds() {
        let request = r#"{"type":"subscribe","bounds":{"min_lat":52.0,"min_lon":5.0,"max_lat":52.2,"max_lon":5.2}}"#;
        assert!(parse(request).is_ok());
        assert!(parse(&request.replace("52.2", "51.0")).is_err());
        assert!(parse(&request.replace("5.2", "500.0")).is_err());
        assert!(parse(r#"{"type":"teleport"}"#).is_err());
    }
}
