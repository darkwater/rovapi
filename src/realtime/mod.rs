//! Realtime public-transport data from the NDOV loket.
//!
//! [`bison`] subscribes to the BISON ZeroMQ stream, [`kv6`] and [`kv17`] parse
//! its vehicle-position and journey-mutation messages, and [`state`] keeps the
//! current picture in memory. Journeys are matched to scheduled trips through
//! the trip's `realtime_id` (`{data owner}:{line}:{journey}`) on the GTFS
//! service date equal to the BISON operating day.

pub mod bison;
pub mod estimates;
pub mod ids;
pub mod infoplus;
pub mod kv15;
pub mod kv17;
pub mod kv6;
pub mod kv8;
pub mod lines;
pub(crate) mod path;
pub mod progress;
pub mod shapes;
pub mod state;
pub mod successors;
mod xml;

use std::{borrow::Cow, fmt, sync::Arc};

use jiff::Timestamp;

use self::{bison::BisonMessage, state::RealtimeState};
pub use ids::{JourneyKey, RealtimeTripId, RunKey, StopVisit, VehicleKey, VehicleRef};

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
    /// Converted from the RD coordinates.
    pub position: Option<crate::geo::LatLon>,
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
        write!(formatter, "invalid realtime message: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

/// Restores the checkpoint and what was learned, then every minute
/// forgets stale state and saves the state that is only sent when it
/// changes (KV15 messages, KV17 changes); what was learned (successors and
/// which lines report), which grows slowly and is larger, every fifteen
/// minutes.
pub async fn maintain(
    state: Arc<RealtimeState>,
    checkpoint: std::path::PathBuf,
    successors: std::path::PathBuf,
    lines: std::path::PathBuf,
) {
    if let Err(error) = state.load_checkpoint(&checkpoint, Timestamp::now()) {
        tracing::warn!(%error, "could not restore the realtime checkpoint");
    }
    if let Err(error) = state.load_successors(&successors) {
        tracing::warn!(%error, "could not restore the learned successors");
    }
    if let Err(error) = state.load_lines(&lines) {
        tracing::warn!(%error, "could not restore which lines report");
    }
    let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
    tick.tick().await;
    let mut minutes = 0_u64;
    loop {
        tick.tick().await;
        minutes += 1;
        state.prune(Timestamp::now());
        if let Err(error) = state.save_checkpoint(&checkpoint) {
            tracing::warn!(%error, "could not save the realtime checkpoint");
        }
        if minutes.is_multiple_of(15) {
            if let Err(error) = state.save_successors(&successors) {
                tracing::warn!(%error, "could not save the learned successors");
            }
            if let Err(error) = state.save_lines(&lines) {
                tracing::warn!(%error, "could not save which lines report");
            }
        }
    }
}

/// One of the NDOV loket's realtime streams.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Feed {
    /// BISON: KV6 vehicle positions, KV15 stop messages and KV17 journey
    /// mutations.
    Bison,
    /// GOVI's per-stop predictions (KV8), via OpenOV's KV78Turbo.
    Kv78,
    /// NS InfoPlus: train departures, runs and positions.
    InfoPlus,
}

impl Feed {
    /// Every feed, in the order they are started.
    pub const ALL: [Self; 3] = [Self::Bison, Self::Kv78, Self::InfoPlus];

    /// The environment variable that sets the feed's endpoint, or turns the
    /// feed off with `off`.
    pub fn env_var(self) -> &'static str {
        match self {
            Self::Bison => "ROVAPI_BISON_ENDPOINT",
            Self::Kv78 => "ROVAPI_KV78_ENDPOINT",
            Self::InfoPlus => "ROVAPI_INFOPLUS_ENDPOINT",
        }
    }

    /// The loket's free best-effort stream.
    pub fn default_endpoint(self) -> &'static str {
        match self {
            Self::Bison => "tcp://pubsub.besteffort.ndovloket.nl:7658",
            Self::Kv78 => "tcp://pubsub.besteffort.ndovloket.nl:7817",
            Self::InfoPlus => "tcp://pubsub.besteffort.ndovloket.nl:7664",
        }
    }

    /// What the feed brings, for the log.
    fn description(self) -> &'static str {
        match self {
            Self::Bison => "BISON realtime data",
            Self::Kv78 => "KV8 predictions",
            Self::InfoPlus => "NS InfoPlus realtime data",
        }
    }

    /// Starts feeding the stream at `endpoint` into `state`.
    pub fn spawn(self, endpoint: String, state: Arc<RealtimeState>) -> tokio::task::JoinHandle<()> {
        tracing::info!(%endpoint, "subscribing to {}", self.description());
        tokio::spawn(self.run(endpoint, state))
    }

    /// Feeds the stream at `endpoint` into `state` until the process ends.
    pub async fn run(self, endpoint: String, state: Arc<RealtimeState>) {
        let (sender, mut receiver) = tokio::sync::mpsc::channel(self.queue_length());
        let collector = tokio::spawn(bison::run(endpoint, sender));
        while let Some(message) = receiver.recv().await {
            self.ingest(&state, &message);
        }
        collector.abort();
    }

    /// Messages that may wait while the state is busy. InfoPlus documents
    /// are larger and fewer.
    fn queue_length(self) -> usize {
        match self {
            Self::Bison | Self::Kv78 => 1024,
            Self::InfoPlus => 256,
        }
    }

    fn ingest(self, state: &RealtimeState, message: &BisonMessage) {
        let Some(envelope) = Envelope::parse(&message.envelope) else {
            tracing::debug!(feed = ?self, envelope = %message.envelope, "skipping message with an unknown envelope");
            return;
        };
        let source = self.source(envelope);
        state.note_message(&source, Timestamp::now());
        let counts = crate::metrics::REALTIME_MESSAGES.get(&source);
        counts.get(envelope.dossier).increment();
        if let Err(error) = self.apply(state, envelope, &message.body) {
            counts.get("failed").increment();
            tracing::debug!(feed = ?self, envelope = %message.envelope, %error, "skipping message");
        }
    }

    /// The name a message is counted under in the realtime status: its data
    /// owner on BISON; on KV78Turbo too, but marked so it is told apart from
    /// the same operator's KV6; `NS` for every InfoPlus message.
    fn source(self, envelope: Envelope<'_>) -> Cow<'_, str> {
        match self {
            Self::Bison => Cow::Borrowed(envelope.owner),
            Self::Kv78 => Cow::Owned(format!("{} (KV8)", envelope.owner)),
            Self::InfoPlus => Cow::Borrowed("NS"),
        }
    }

    /// Parses the message and applies it to `state`. Dossiers the feed does
    /// not know are ignored.
    fn apply(
        self,
        state: &RealtimeState,
        envelope: Envelope<'_>,
        body: &[u8],
    ) -> Result<(), ParseError> {
        let dossier = envelope.dossier;
        match self {
            Self::Bison => match dossier {
                "KV6posinfo" => kv6::parse(body).map(|events| state.apply_kv6(events)),
                "KV17cvlinfo" => kv17::parse(body).map(|changes| state.apply_kv17(changes)),
                "KV15messages" => kv15::parse(body).map(|changes| state.apply_kv15(changes)),
                _ => Ok(()),
            },
            // KV78Turbo carries only KV8 pass times.
            Self::Kv78 => kv8::parse(body).map(|passes| state.apply_kv8(passes)),
            // InfoPlus dossiers carry their interface version, e.g.
            // `InfoPlusDVSInterface4`.
            Self::InfoPlus if dossier.starts_with("InfoPlusDVS") => {
                infoplus::parse_departures(body).map(|parsed| state.apply_train_departures(parsed))
            }
            Self::InfoPlus if dossier.starts_with("InfoPlusRIT") => {
                infoplus::parse_runs(body).map(|parsed| state.apply_train_runs(parsed))
            }
            Self::InfoPlus if dossier.starts_with("NStreinposities") => {
                infoplus::parse_positions(body).map(|parsed| state.apply_train_positions(parsed))
            }
            Self::InfoPlus => Ok(()),
        }
    }
}

/// A message's envelope (its ZeroMQ topic): `/{owner}/{dossier}`, e.g.
/// `/GVB/KV6posinfo`, or on KV78Turbo `/GOVI/{dossier}/{owner}`, e.g.
/// `/GOVI/KV8passtimes/ARR`, where GOVI passes the operator's data on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Envelope<'a> {
    /// The data owner, e.g. `GVB`.
    owner: &'a str,
    /// What the message holds, e.g. `KV6posinfo`.
    dossier: &'a str,
}

impl<'a> Envelope<'a> {
    fn parse(envelope: &'a str) -> Option<Self> {
        let mut parts = envelope.trim_matches('/').split('/');
        let first = parts.next()?;
        let dossier = parts.next()?;
        let owner = parts.next().unwrap_or(first);
        Some(Self { owner, dossier })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelopes_name_owner_and_dossier() {
        let envelope = |owner, dossier| Some(Envelope { owner, dossier });
        assert_eq!(
            Envelope::parse("/GVB/KV6posinfo"),
            envelope("GVB", "KV6posinfo")
        );
        assert_eq!(
            Envelope::parse("/GOVI/KV8passtimes/ARR"),
            envelope("ARR", "KV8passtimes")
        );
        assert_eq!(
            Envelope::parse("/RIG/InfoPlusDVSInterface4"),
            envelope("RIG", "InfoPlusDVSInterface4")
        );
        assert_eq!(Envelope::parse("/GVB"), None);
        assert_eq!(Envelope::parse(""), None);
    }

    #[test]
    fn kv8_sources_are_marked() {
        let envelope = Envelope::parse("/GOVI/KV8passtimes/ARR").unwrap();
        assert_eq!(Feed::Kv78.source(envelope), "ARR (KV8)");
        assert_eq!(Feed::Bison.source(envelope), "ARR");
        assert_eq!(Feed::InfoPlus.source(envelope), "NS");
    }
}
