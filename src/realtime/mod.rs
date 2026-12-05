//! Realtime public-transport data from the NDOV loket.
//!
//! [`bison`] subscribes to the BISON ZeroMQ stream, [`kv6`] and [`kv17`] parse
//! its vehicle-position and journey-mutation messages, and [`state`] keeps the
//! current picture in memory. Journeys are matched to scheduled trips through
//! the trip's `realtime_id` (`{data owner}:{line}:{journey}`) on the GTFS
//! service date equal to the BISON operating day.

pub mod bison;
pub mod infoplus;
pub mod kv15;
pub mod kv17;
pub mod kv6;
pub mod kv8;
pub mod rd;
pub mod state;

use std::fmt;

use jiff::{Timestamp, civil::Date};

/// A planned journey as BISON (KV1, KV6, KV17) identifies it.
#[derive(
    Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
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
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, serde::Serialize, serde::Deserialize)]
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

/// A KV17 change to a journey, or to one of its stops.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JourneyChange {
    /// The journey does not run (journey level) or does not call at the stop
    /// (stop level, `SHORTEN`).
    Cancel,
    /// Undoes an earlier cancellation.
    Recover,
    /// An explanation for travellers (`MUTATIONMESSAGE`).
    Message(String),
    /// Any other mutation, by its element name, e.g. `CHANGEDESTINATION` or
    /// `LAG`. Not interpreted yet.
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
    /// Which visit to that stop, for journeys calling at it more than once.
    pub passage_sequence: u32,
}

#[derive(Debug)]
pub struct ParseError(pub String);

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid BISON message: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

/// Feeds the NS InfoPlus stream at `endpoint` (train departures, runs and
/// positions) into `state` until the process ends.
pub async fn run_infoplus(endpoint: String, state: std::sync::Arc<state::RealtimeState>) {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(256);
    let collector = tokio::spawn(bison::run(endpoint, sender));
    while let Some(message) = receiver.recv().await {
        let dossier = message.envelope.rsplit('/').next().unwrap_or("");
        state.note_message("NS", Timestamp::now());
        let result = if dossier.starts_with("InfoPlusDVS") {
            infoplus::parse_departures(&message.body)
                .map(|parsed| state.apply_train_departures(parsed))
        } else if dossier.starts_with("InfoPlusRIT") {
            infoplus::parse_runs(&message.body).map(|parsed| state.apply_train_runs(parsed))
        } else if dossier.starts_with("NStreinposities") {
            infoplus::parse_positions(&message.body)
                .map(|parsed| state.apply_train_positions(parsed))
        } else {
            Ok(())
        };
        if let Err(error) = result {
            tracing::debug!(envelope = %message.envelope, %error, "skipping InfoPlus message");
        }
    }
    collector.abort();
}

/// Feeds GOVI's per-stop predictions (KV8, from the KV78Turbo stream at
/// `endpoint`) into `state` until the process ends.
pub async fn run_kv78(endpoint: String, state: std::sync::Arc<state::RealtimeState>) {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1024);
    let collector = tokio::spawn(bison::run(endpoint, sender));
    while let Some(message) = receiver.recv().await {
        // Envelopes look like `/GOVI/KV8passtimes/ARR`.
        let owner = message.envelope.rsplit('/').next().unwrap_or("");
        state.note_message(&format!("{owner} (KV8)"), Timestamp::now());
        match kv8::parse(&message.body) {
            Ok(passes) => state.apply_kv8(passes),
            Err(error) => {
                tracing::debug!(envelope = %message.envelope, %error, "skipping KV8 message");
            }
        }
    }
    collector.abort();
}

/// Restores the checkpoint, then every minute forgets stale state and saves
/// the state that is only sent when it changes (KV15 messages, KV17 changes).
pub async fn maintain(state: std::sync::Arc<state::RealtimeState>, checkpoint: std::path::PathBuf) {
    if let Err(error) = state.load_checkpoint(&checkpoint, Timestamp::now()) {
        tracing::warn!(%error, "could not restore the realtime checkpoint");
    }
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
    tick.tick().await;
    loop {
        tick.tick().await;
        state.prune(Timestamp::now());
        if let Err(error) = state.save_checkpoint(&checkpoint) {
            tracing::warn!(%error, "could not save the realtime checkpoint");
        }
    }
}

/// Feeds the BISON stream at `endpoint` (KV6, KV15, KV17) into `state` until
/// the process ends.
pub async fn run(endpoint: String, state: std::sync::Arc<state::RealtimeState>) {
    let (sender, mut receiver) = tokio::sync::mpsc::channel(1024);
    let collector = tokio::spawn(bison::run(endpoint, sender));
    while let Some(message) = receiver.recv().await {
        ingest(&state, &message);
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
        "KV15messages" => kv15::parse(&message.body).map(|changes| state.apply_kv15(changes)),
        _ => Ok(()),
    };
    if let Err(error) = result {
        tracing::debug!(envelope = %message.envelope, %error, "skipping BISON message");
    }
}
