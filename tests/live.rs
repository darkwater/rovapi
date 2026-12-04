//! The `/vehicles/live` WebSocket, over a real connection.

use std::{sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use jiff::civil::date;
use rovapi::{
    AppState,
    realtime::{JourneyKey, Kv6Event, Kv6Kind, state::RealtimeState},
    router,
};
use rovapi_models::{Bounds, LiveMessage, LiveRequest};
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
        position: Some(position),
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
    let request = serde_json::to_string(&LiveRequest::Subscribe { bounds }).unwrap();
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
