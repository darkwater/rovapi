//! The `/vehicles/live` WebSocket, over a real connection.

use std::{sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use jiff::civil::date;
use rovapi::{
    AppState,
    geo::{LatLon, Line},
    realtime::{JourneyKey, Kv6Event, Kv6Kind, state::RealtimeState},
    router,
};
use rovapi_models::{Bounds, LiveMessage, LiveRequest, Waypoint};
use tokio::net::TcpListener;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

type Client = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;

fn report(vehicle: u32, at: &str, position: (f64, f64)) -> Kv6Event {
    Kv6Event {
        kind: Kv6Kind::OnRoute,
        journey: JourneyKey {
            data_owner: "QBUZZ".to_owned(),
            line_planning_number: "u012".to_owned(),
            operating_day: date(2026, 12, 4),
            journey_number: vehicle,
        },
        reinforcement: 0,
        timestamp: at.parse().unwrap(),
        user_stop_code: None,
        passage_sequence: None,
        vehicle_number: Some(vehicle),
        punctuality: Some(30),
        position: Some(LatLon::new(position.0, position.1)),
        distance_since_last_stop: None,
    }
}

async fn serve(realtime: Arc<RealtimeState>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = router(AppState::new().with_realtime(realtime));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("ws://{address}/vehicles/live")
}

async fn receive(client: &mut Client) -> LiveMessage {
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), client.next())
            .await
            .expect("a message within five seconds")
            .unwrap()
            .unwrap();
        if let Message::Text(text) = message {
            return serde_json::from_str(&text).unwrap();
        }
    }
}

async fn subscribe(client: &mut Client, bounds: Bounds) {
    subscribe_with_trail(client, bounds, 0).await;
}

async fn subscribe_with_trail(client: &mut Client, bounds: Bounds, trail_seconds: u32) {
    let request = serde_json::to_string(&LiveRequest::Subscribe {
        bounds,
        trail_seconds,
    })
    .unwrap();
    client.send(Message::text(request)).await.unwrap();
}

const UTRECHT: Bounds = Bounds {
    min_lat: 52.05,
    min_lon: 5.05,
    max_lat: 52.13,
    max_lon: 5.18,
};

#[tokio::test]
async fn pushes_snapshots_then_moves_within_the_bounds() {
    let realtime = Arc::new(RealtimeState::new());
    realtime.apply_kv6([
        report(1, "2026-12-04T10:00:00Z", (52.09, 5.11)),
        report(2, "2026-12-04T10:00:00Z", (52.37, 4.89)),
    ]);
    let (mut client, _) = connect_async(serve(Arc::clone(&realtime)).await)
        .await
        .unwrap();

    subscribe(&mut client, UTRECHT).await;
    let LiveMessage::Snapshot { vehicles } = receive(&mut client).await else {
        panic!("expected a snapshot first");
    };
    assert_eq!(vehicles.len(), 1);
    assert_eq!(vehicles[0].id, "QBUZZ:1");

    // A move inside the bounds is pushed; one far away is not.
    realtime.apply_kv6([report(2, "2026-12-04T10:00:05Z", (52.38, 4.89))]);
    realtime.apply_kv6([report(1, "2026-12-04T10:00:05Z", (52.091, 5.11))]);
    let LiveMessage::Update { vehicles } = receive(&mut client).await else {
        panic!("expected an update");
    };
    assert_eq!(vehicles[0].id, "QBUZZ:1");
    assert_eq!(vehicles[0].latitude, 52.091);
    assert_eq!(vehicles[0].bearing, Some(0.0));

    // Leaving the bounds removes it.
    realtime.apply_kv6([report(1, "2026-12-04T10:00:10Z", (52.2, 5.11))]);
    assert_eq!(
        receive(&mut client).await,
        LiveMessage::Remove {
            ids: vec!["QBUZZ:1".to_owned().into()]
        }
    );

    // A new viewport gets a new snapshot.
    subscribe(
        &mut client,
        Bounds {
            min_lat: 52.3,
            min_lon: 4.8,
            max_lat: 52.4,
            max_lon: 5.0,
        },
    )
    .await;
    let LiveMessage::Snapshot { vehicles } = receive(&mut client).await else {
        panic!("expected a snapshot");
    };
    assert_eq!(vehicles.len(), 1);
    assert_eq!(vehicles[0].id, "QBUZZ:2");

    // Bad requests are answered without closing the connection.
    client.send(Message::text("{}")).await.unwrap();
    assert!(matches!(
        receive(&mut client).await,
        LiveMessage::Error { .. }
    ));
    subscribe(&mut client, UTRECHT).await;
    assert!(matches!(
        receive(&mut client).await,
        LiveMessage::Snapshot { .. }
    ));
}

#[tokio::test]
async fn snapshots_carry_the_trail_asked_for() {
    let realtime = Arc::new(RealtimeState::new());
    // Three positions far enough apart to be remembered, and one jitter.
    realtime.apply_kv6([report(1, "2026-12-04T10:00:00Z", (52.090, 5.11))]);
    realtime.apply_kv6([report(1, "2026-12-04T10:00:10Z", (52.091, 5.11))]);
    realtime.apply_kv6([report(1, "2026-12-04T10:00:15Z", (52.09101, 5.11))]);
    realtime.apply_kv6([report(1, "2026-12-04T10:00:20Z", (52.092, 5.11))]);
    let (mut client, _) = connect_async(serve(Arc::clone(&realtime)).await)
        .await
        .unwrap();

    subscribe_with_trail(&mut client, UTRECHT, 10).await;
    let LiveMessage::Snapshot { vehicles } = receive(&mut client).await else {
        panic!("expected a snapshot");
    };
    assert_eq!(
        vehicles[0].trail,
        [
            Waypoint(52.091, 5.11, "2026-12-04T10:00:10Z".parse().unwrap()),
            Waypoint(52.092, 5.11, "2026-12-04T10:00:20Z".parse().unwrap()),
        ]
    );

    // Without asking, there is no trail; updates never carry one.
    subscribe(&mut client, UTRECHT).await;
    let LiveMessage::Snapshot { vehicles } = receive(&mut client).await else {
        panic!("expected a snapshot");
    };
    assert!(vehicles[0].trail.is_empty());
    realtime.apply_kv6([report(1, "2026-12-04T10:00:30Z", (52.093, 5.11))]);
    let LiveMessage::Update { vehicles } = receive(&mut client).await else {
        panic!("expected an update");
    };
    assert!(vehicles[0].trail.is_empty());

    subscribe_with_trail(&mut client, UTRECHT, 1801).await;
    assert!(matches!(
        receive(&mut client).await,
        LiveMessage::Error { .. }
    ));
}

#[tokio::test]
async fn vehicles_are_sent_while_their_trail_is_in_the_bounds() {
    let realtime = Arc::new(RealtimeState::new());
    let now = jiff::Timestamp::now();
    let ago = |seconds: i64| (now - jiff::SignedDuration::from_secs(seconds)).to_string();
    // North, out of the bounds, a minute ago.
    realtime.apply_kv6([report(1, &ago(90), (52.120, 5.11))]);
    realtime.apply_kv6([report(1, &ago(60), (52.128, 5.11))]);
    realtime.apply_kv6([report(1, &ago(30), (52.136, 5.11))]);
    realtime.apply_kv6([report(1, &ago(20), (52.140, 5.11))]);
    let (mut client, _) = connect_async(serve(Arc::clone(&realtime)).await)
        .await
        .unwrap();
    for (trail_seconds, seen) in [(0, 0), (25, 0), (120, 1)] {
        subscribe_with_trail(&mut client, UTRECHT, trail_seconds).await;
        let LiveMessage::Snapshot { vehicles } = receive(&mut client).await else {
            panic!("expected a snapshot");
        };
        assert_eq!(vehicles.len(), seen, "{trail_seconds}");
    }
    realtime.apply_kv6([report(1, &ago(10), (52.145, 5.11))]);
    let LiveMessage::Update { vehicles } = receive(&mut client).await else {
        panic!("expected an update");
    };
    assert_eq!(vehicles[0].latitude, 52.145);
}

#[tokio::test]
async fn updates_carry_the_way_along_the_shape_when_a_trail_is_asked_for() {
    let realtime = Arc::new(RealtimeState::new());
    let mut wanted = realtime.wanted_shapes();
    realtime.apply_kv6([report(1, "2026-12-04T10:00:00Z", (52.090, 5.11))]);
    // North, then east.
    let shape = [(52.090, 5.11), (52.092, 5.11), (52.092, 5.12)];
    let shape = Line::new(&shape.map(|(lat, lon)| LatLon::new(lat, lon))).unwrap();
    realtime.set_shapes([(wanted.try_recv().unwrap(), Arc::new(shape))]);

    let url = serve(Arc::clone(&realtime)).await;
    let (mut with_trail, _) = connect_async(&url).await.unwrap();
    subscribe_with_trail(&mut with_trail, UTRECHT, 60).await;
    receive(&mut with_trail).await;
    let (mut without, _) = connect_async(&url).await.unwrap();
    subscribe(&mut without, UTRECHT).await;
    receive(&mut without).await;

    realtime.apply_kv6([report(1, "2026-12-04T10:00:30Z", (52.0921, 5.113))]);
    let LiveMessage::Update { vehicles } = receive(&mut with_trail).await else {
        panic!("expected an update");
    };
    assert_eq!(
        (vehicles[0].latitude, vehicles[0].longitude),
        (52.092, 5.113)
    );
    let via = vehicles[0].via.clone();
    let places: Vec<_> = via.iter().map(|point| (point.0, point.1)).collect();
    assert_eq!(places, [(52.092, 5.11), (52.092, 5.113)]);
    let LiveMessage::Update { vehicles } = receive(&mut without).await else {
        panic!("expected an update");
    };
    assert!(vehicles[0].via.is_empty());

    // A new snapshot has the same path.
    subscribe_with_trail(&mut with_trail, UTRECHT, 60).await;
    let LiveMessage::Snapshot { vehicles } = receive(&mut with_trail).await else {
        panic!("expected a snapshot");
    };
    assert_eq!(vehicles[0].trail[1..], via);
}
