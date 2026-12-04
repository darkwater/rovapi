//! Realtime public-transport data from the NDOV loket.
//!
//! [`bison`] subscribes to the BISON ZeroMQ stream, [`kv6`] and [`kv17`] parse
//! its vehicle-position and journey-mutation messages, and [`state`] keeps the
//! current picture in memory. Journeys are matched to scheduled trips through
//! the trip's `realtime_id` (`{data owner}:{line}:{journey}`) on the GTFS
//! service date equal to the BISON operating day.

pub mod bison;
pub mod kv17;
pub mod kv6;
pub mod rd;
pub mod state;

use std::fmt;

use jiff::{Timestamp, civil::Date};

/// A planned journey as BISON (KV1, KV6, KV17) identifies it.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct JourneyKey {
    pub data_owner: String,
    pub line_planning_number: String,
    pub operating_day: Date,
    pub journey_number: u32,
}

impl JourneyKey {
    /// The GTFS `realtime_trip_id` of this journey.
    pub fn realtime_id(&self) -> String {
        format!(
            "{}:{}:{}",
            self.data_owner, self.line_planning_number, self.journey_number
        )
    }
}

/// KV6 message types, in the order a journey normally produces them.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Kv6Kind {
    /// The vehicle is assigned to the journey.
    Init,
    Arrival,
    OnStop,
    Departure,
    /// Position update between stops.
    OnRoute,
    /// The vehicle left the planned route.
    OffRoute,
    /// Punctuality update before departure from the first stop.
    Delay,
    /// The journey has finished.
    End,
}

/// One KV6 position/punctuality report.
#[derive(Clone, Debug, PartialEq)]
pub struct Kv6Event {
    pub kind: Kv6Kind,
    pub journey: JourneyKey,
    /// 0 for the planned journey; higher for extra vehicles on the same journey.
    pub reinforcement: u32,
    pub timestamp: Timestamp,
    pub user_stop_code: Option<String>,
    pub passage_sequence: Option<u32>,
    pub vehicle_number: Option<u32>,
    /// Seconds behind schedule; negative when early.
    pub punctuality: Option<i32>,
    /// WGS84 `(latitude, longitude)`, converted from the RD coordinates.
    pub position: Option<(f64, f64)>,
    pub distance_since_last_stop: Option<u32>,
}

/// A journey-level KV17 change.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JourneyChange {
    Cancel,
    /// Undoes an earlier cancellation.
    Recover,
    /// Any other journey or stop mutation, by its element name, e.g.
    /// `SHORTEN` or `CHANGEDESTINATION`. Not interpreted yet.
    Other(String),
}

/// One KV17 mutation of a journey.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Kv17Mutation {
    pub journey: JourneyKey,
    pub reinforcement: u32,
    pub timestamp: Timestamp,
    pub change: JourneyChange,
    /// The stop the change applies to, for stop-level mutations.
    pub user_stop_code: Option<String>,
}

#[derive(Debug)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid BISON message: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

/// Feeds the BISON stream at `endpoint` into `state` until the process ends.
pub async fn run(endpoint: String, state: std::sync::Arc<state::RealtimeState>) {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1024);
    let collector = tokio::spawn(bison::run(endpoint, sender));
    let mut prune = tokio::time::interval(std::time::Duration::from_secs(60));
    loop {
        tokio::select! {
            message = receiver.recv() => {
                let Some(message) = message else { break };
                ingest(&state, &message);
            }
            _ = prune.tick() => state.prune(Timestamp::now()),
        }
    }
    collector.abort();
}

fn ingest(state: &state::RealtimeState, message: &bison::BisonMessage) {
    // Envelopes look like `/GVB/KV6posinfo`.
    let mut parts = message.envelope.trim_matches('/').split('/');
    let (Some(owner), Some(dossier)) = (parts.next(), parts.next()) else {
        return;
    };
    state.note_message(owner, Timestamp::now());
    let result = match dossier {
        "KV6posinfo" => kv6::parse(&message.body).map(|events| state.apply_kv6(events)),
        "KV17cvlinfo" => kv17::parse(&message.body).map(|changes| state.apply_kv17(changes)),
        _ => Ok(()),
    };
    if let Err(error) = result {
        tracing::debug!(envelope = %message.envelope, %error, "skipping BISON message");
    }
}
