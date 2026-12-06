//! ZeroMQ subscriber for the NDOV BISON stream, and what its KV6 and KV17
//! messages share.
//!
//! NDOV loket rules: one connection per server at a time, and reconnect when
//! no data has arrived for five minutes.

use std::{io::Read, time::Duration};

use flate2::read::GzDecoder;
use tokio::{
    sync::mpsc,
    time::{Instant, timeout},
};
use zeromq::{Socket, SocketRecv, SubSocket, ZmqMessage};

use super::{JourneyKey, xml::Element};

/// The free best-effort BISON stream (KV6, KV15, KV17).
pub const BEST_EFFORT_ENDPOINT: &str = "tcp://pubsub.besteffort.ndovloket.nl:7658";
/// The free best-effort NS InfoPlus stream (train departures, runs, positions).
pub const INFOPLUS_BEST_EFFORT_ENDPOINT: &str = "tcp://pubsub.besteffort.ndovloket.nl:7664";
/// GOVI's per-stop predictions (KV8), via OpenOV's KV78Turbo.
pub const KV78_BEST_EFFORT_ENDPOINT: &str = "tcp://pubsub.besteffort.ndovloket.nl:7817";

const SILENCE_LIMIT: Duration = Duration::from_secs(5 * 60);
const BACKOFF_START: Duration = Duration::from_secs(5);
const BACKOFF_CAP: Duration = Duration::from_secs(5 * 60);
/// A connection that stayed up this long resets the backoff.
const HEALTHY_AFTER: Duration = Duration::from_secs(60);

/// One message: its envelope (e.g. `/GVB/KV6posinfo`) and decompressed body.
#[derive(Clone, Debug)]
pub struct BisonMessage {
    pub envelope: String,
    pub body: Vec<u8>,
}

/// Why a connection ended.
enum Ended {
    SinkClosed,
    Failed(String),
}

/// Subscribes to `endpoint` forever, forwarding every message to `sink`.
/// Returns when `sink` is closed.
pub async fn run(endpoint: String, sink: mpsc::Sender<BisonMessage>) {
    let mut backoff = BACKOFF_START;
    loop {
        let started = Instant::now();
        // The socket lives only inside `session`, so it is dropped (closed)
        // before the next connection is made.
        match session(&endpoint, &sink).await {
            Ended::SinkClosed => return,
            Ended::Failed(reason) => {
                if started.elapsed() >= HEALTHY_AFTER {
                    backoff = BACKOFF_START;
                }
                tracing::warn!(%endpoint, %reason, ?backoff, "BISON connection lost, reconnecting");
                tokio::select! {
                    () = tokio::time::sleep(backoff) => {}
                    () = sink.closed() => return,
                }
                backoff = (backoff * 2).min(BACKOFF_CAP);
            }
        }
    }
}

async fn session(endpoint: &str, sink: &mpsc::Sender<BisonMessage>) -> Ended {
    let mut socket = SubSocket::new();
    if let Err(error) = socket.connect(endpoint).await {
        return Ended::Failed(format!("connect: {error}"));
    }
    if let Err(error) = socket.subscribe("").await {
        return Ended::Failed(format!("subscribe: {error}"));
    }
    tracing::info!(%endpoint, "connected to BISON");

    let mut count = 0u64;
    let mut window = Instant::now();
    loop {
        let message = match timeout(SILENCE_LIMIT, socket.recv()).await {
            Err(_) => return Ended::Failed("no data for 5 minutes".into()),
            Ok(Err(error)) => return Ended::Failed(format!("receive: {error}")),
            Ok(Ok(message)) => message,
        };
        if let Some(message) = decode(&message) {
            if sink.send(message).await.is_err() {
                return Ended::SinkClosed;
            }
            count += 1;
        }
        if window.elapsed() >= Duration::from_secs(60) {
            tracing::debug!(count, "BISON messages in the last minute");
            count = 0;
            window = Instant::now();
        }
    }
}

/// Splits a multipart message into envelope and decompressed body.
fn decode(message: &ZmqMessage) -> Option<BisonMessage> {
    let mut frames = message.iter();
    let envelope = String::from_utf8_lossy(frames.next()?).into_owned();
    let compressed: Vec<u8> = frames.flat_map(|frame| frame.iter().copied()).collect();
    inflate(&compressed)
        .map(|body| BisonMessage { envelope, body })
        .inspect_err(|error| tracing::debug!(%error, "skipping undecompressable BISON message"))
        .ok()
}

fn inflate(compressed: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    GzDecoder::new(compressed).read_to_end(&mut body)?;
    Ok(body)
}

/// Reads the journey identification fields shared by KV6 and KV17, and the
/// reinforcement number (0, the planned vehicle, when absent).
pub(super) fn parse_journey(record: &Element) -> Option<(JourneyKey, u32)> {
    let journey = JourneyKey {
        data_owner: record.field("dataownercode")?.to_owned(),
        line_planning_number: record.field("lineplanningnumber")?.to_owned(),
        operating_day: record.field("operatingday")?.parse().ok()?,
        journey_number: record.field("journeynumber")?.parse().ok()?,
    };
    let reinforcement = match record.field("reinforcementnumber") {
        Some(text) => text.parse().ok()?,
        None => 0,
    };
    Some((journey, reinforcement))
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, io::Write};

    use flate2::{Compression, write::GzEncoder};

    use super::*;
    use crate::realtime::kv6;

    #[test]
    fn inflate_round_trip_and_garbage() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"<xml/>").unwrap();
        let compressed = encoder.finish().unwrap();
        assert_eq!(inflate(&compressed).unwrap(), b"<xml/>");
        assert!(inflate(b"not gzip").is_err());
    }

    /// Live smoke test; respects the NDOV fair-use rule of one connection.
    /// Run with `cargo test bison::tests::live -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "connects to the live NDOV loket"]
    async fn live_smoke() {
        let (sender, mut receiver) = mpsc::channel(64);
        let task = tokio::spawn(run(BEST_EFFORT_ENDPOINT.to_owned(), sender));
        let mut by_envelope: BTreeMap<String, usize> = BTreeMap::new();
        let (mut kv6_total, mut kv6_ok, mut events) = (0, 0, 0);
        let deadline = Duration::from_secs(45);
        let started = Instant::now();
        for _ in 0..20 {
            let Ok(Some(message)) =
                timeout(deadline.saturating_sub(started.elapsed()), receiver.recv()).await
            else {
                break;
            };
            *by_envelope.entry(message.envelope.clone()).or_default() += 1;
            if message.envelope.contains("KV6posinfo") {
                kv6_total += 1;
                if let Ok(parsed) = kv6::parse(&message.body) {
                    kv6_ok += 1;
                    events += parsed.len();
                }
            }
        }
        drop(receiver);
        task.await.unwrap();
        println!("envelopes: {by_envelope:#?}");
        println!("KV6 documents {kv6_ok}/{kv6_total} parsed, {events} events");
        assert!(!by_envelope.is_empty(), "no messages received");
    }
}
