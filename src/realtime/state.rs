//! In-memory realtime state, fed by KV6 and KV17 and read by the API.
//!
//! Journeys are keyed by their BISON identity; reinforcements (extra
//! vehicles on a planned journey) are tracked but never matched to a
//! scheduled trip. Older reports never overwrite newer ones.

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    sync::{Arc, PoisonError, RwLock},
};

use jiff::{SignedDuration, Timestamp, civil::Date};

use rovapi_models::{LivePosition, VehicleId, Waypoint};
use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;

use super::{
    JourneyChange, JourneyKey, Kv6Event, Kv6Kind, Kv17Mutation,
    infoplus::{TrainDeparture, TrainPosition, TrainRun},
    kv8::{Kv8Pass, PassStatus},
    kv15::{Kv15Change, MessageKey, StopMessage},
};

/// A vehicle is reported as stale when it has not reported for this long.
pub const STALE_AFTER: SignedDuration = SignedDuration::from_mins(3);
/// Vehicles silent for longer are forgotten.
const FORGET_VEHICLE_AFTER: SignedDuration = SignedDuration::from_mins(30);
/// Journeys are kept this long after their last report, so finished
/// journeys stay visible on boards for a while.
const FORGET_JOURNEY_AFTER: SignedDuration = SignedDuration::from_hours(6);
/// Journeys with KV17 changes are kept longer: a cancellation can be
/// announced in the morning for a trip in the evening.
const FORGET_CHANGED_JOURNEY_AFTER: SignedDuration = SignedDuration::from_hours(30);
/// Stop messages without an end are dropped after this long, in case their
/// deletion was missed.
const FORGET_OPEN_MESSAGE_AFTER: SignedDuration = SignedDuration::from_hours(24 * 7);
/// Minimum movement for a new heading, to ignore GPS jitter at standstill.
const MIN_HEADING_DISTANCE_METRES: f64 = 15.0;
/// Positions remembered per vehicle, for trails and history.
const HISTORY_POINTS: usize = 1024;
/// Runs remembered per vehicle.
const HISTORY_RUNS: usize = 256;
/// Stop passages (and predictions) remembered per journey; far more than
/// any trip has.
const MAX_PASSAGES: usize = 300;
/// Predictions of journeys not heard of for this long are dropped.
const FORGET_PREDICTIONS_AFTER: SignedDuration = SignedDuration::from_mins(30);
/// Positions older than this are forgotten, even for vehicles still seen.
const HISTORY_AGE: SignedDuration = SignedDuration::from_hours(6);
/// Batches of live changes a subscriber may fall behind by before it is
/// told it lagged (and then gets a fresh snapshot).
const LIVE_CHANNEL_CAPACITY: usize = 1024;

/// The run a live vehicle is on, to look up its route with.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum LiveRun {
    /// A BISON journey: its realtime ID on an operating day.
    Journey { realtime_id: String, date: Date },
    /// A train, by train number; the date is not reported.
    Train(u32),
}

/// A change to a vehicle's position, published to live subscribers.
#[derive(Clone, Debug, PartialEq)]
pub enum LiveChange {
    /// The vehicle moved or turned; `previous` is where it was before.
    /// The position's route fields are left empty.
    Moved {
        previous: Option<(f64, f64)>,
        position: LivePosition,
        run: Option<LiveRun>,
    },
    /// The vehicle is no longer tracked; `last` is its last position.
    Forgotten { id: VehicleId, last: (f64, f64) },
}

/// The changes from one received message, in order.
pub type LiveBatch = Arc<[LiveChange]>;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct VehicleKey {
    pub data_owner: String,
    pub number: u32,
}

impl fmt::Display for VehicleKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.data_owner, self.number)
    }
}

impl VehicleKey {
    pub fn parse(id: &str) -> Option<Self> {
        let (data_owner, number) = id.rsplit_once(':')?;
        Some(Self {
            data_owner: data_owner.to_owned(),
            number: number.parse().ok()?,
        })
    }
}

/// Where a journey is in its life cycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum JourneyProgress {
    /// A vehicle is assigned but has not left the first stop.
    NotStarted,
    Underway,
    Finished,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JourneyStatus {
    /// Seconds behind schedule at the last report; negative when early.
    pub punctuality: Option<i32>,
    pub vehicle: Option<VehicleKey>,
    pub progress: JourneyProgress,
    pub last_kind: Option<Kv6Kind>,
    /// Operator stop code of the last stop reported, and which visit to it.
    pub last_stop: Option<String>,
    pub last_passage: u32,
    /// Metres driven since `last_stop`, as of the last report that named
    /// that stop. Reports at a stop usually leave it out.
    #[serde(default)]
    pub distance_since_last_stop: Option<u32>,
    pub cancelled: bool,
    /// Stops the journey no longer calls at: (operator stop code, visit).
    pub skipped: Vec<(String, u32)>,
    /// Explanations from KV17, for the journey or for one of its stops.
    pub messages: Vec<JourneyMessage>,
    /// Time of the newest report about this journey.
    pub observed_at: Timestamp,
    /// Time of the newest KV17 cancellation or recovery.
    pub cancellation_at: Option<Timestamp>,
    /// Time of the newest KV6 report; older KV6 reports are ignored.
    pub kv6_at: Option<Timestamp>,
    /// What was reported at each stop passed: (operator stop code, visit).
    #[serde(default)]
    pub passages: Vec<((String, u32), StopPassage)>,
    /// GOVI's predictions per stop (KV8), in no particular order.
    #[serde(default)]
    pub predictions: Vec<StopPrediction>,
}

/// GOVI's view of one stop of a journey: expected times, and recorded ones
/// once passed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct StopPrediction {
    pub user_stop_code: String,
    /// The stop's place in the journey.
    pub order: u32,
    pub status: PassStatus,
    pub expected_arrival: Option<Timestamp>,
    pub expected_departure: Option<Timestamp>,
    pub recorded_arrival: Option<Timestamp>,
    pub recorded_departure: Option<Timestamp>,
    #[serde(default)]
    pub target_arrival: Option<Timestamp>,
    #[serde(default)]
    pub target_departure: Option<Timestamp>,
    pub updated_at: Timestamp,
}

impl StopPrediction {
    /// How far GOVI expects the journey to be from its schedule here.
    pub fn delay(&self) -> Option<i32> {
        let late = |expected: Option<Timestamp>, target: Option<Timestamp>| {
            i32::try_from(expected?.duration_since(target?).as_secs()).ok()
        };
        late(self.expected_departure, self.target_departure)
            .or_else(|| late(self.expected_arrival, self.target_arrival))
    }
}

/// When a journey arrived at and departed from one visit to a stop, and how
/// late it was then, as reported there.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct StopPassage {
    pub arrived_at: Option<Timestamp>,
    pub arrival_delay: Option<i32>,
    pub departed_at: Option<Timestamp>,
    pub departure_delay: Option<i32>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JourneyMessage {
    /// The stop (operator stop code, visit) it is about, if any.
    pub stop: Option<(String, u32)>,
    pub text: String,
}

impl JourneyStatus {
    fn new(observed_at: Timestamp) -> Self {
        Self {
            punctuality: None,
            vehicle: None,
            progress: JourneyProgress::NotStarted,
            last_kind: None,
            last_stop: None,
            last_passage: 0,
            distance_since_last_stop: None,
            cancelled: false,
            skipped: Vec::new(),
            messages: Vec::new(),
            observed_at,
            cancellation_at: None,
            kv6_at: None,
            passages: Vec::new(),
            predictions: Vec::new(),
        }
    }

    /// GOVI's prediction for a visit to a stop: the `visit`-th time the
    /// journey calls at `code`, in journey order.
    pub fn prediction(&self, (code, visit): &(String, u32)) -> Option<&StopPrediction> {
        let mut visits: Vec<&StopPrediction> = self
            .predictions
            .iter()
            .filter(|prediction| prediction.user_stop_code == *code)
            .collect();
        visits.sort_by_key(|prediction| prediction.order);
        visits.get(*visit as usize).copied()
    }

    fn apply_prediction(&mut self, pass: Kv8Pass) {
        let prediction = StopPrediction {
            user_stop_code: pass.user_stop_code,
            order: pass.order,
            status: pass.status,
            expected_arrival: pass.expected_arrival,
            expected_departure: pass.expected_departure,
            recorded_arrival: pass.recorded_arrival,
            recorded_departure: pass.recorded_departure,
            target_arrival: pass.target_arrival,
            target_departure: pass.target_departure,
            updated_at: pass.updated_at,
        };
        let known = self.predictions.iter().position(|known| {
            known.order == prediction.order && known.user_stop_code == prediction.user_stop_code
        });
        match known {
            Some(index) if self.predictions[index].updated_at <= prediction.updated_at => {
                self.predictions[index] = prediction;
            }
            Some(_) => {}
            None if self.predictions.len() < MAX_PASSAGES => self.predictions.push(prediction),
            None => {}
        }
    }

    /// What was reported at a visit to a stop, if anything.
    pub fn passage(&self, stop: &(String, u32)) -> Option<&StopPassage> {
        self.passages
            .iter()
            .find(|(at, _)| at == stop)
            .map(|(_, passage)| passage)
    }

    /// Records an arrival or departure report at a stop.
    fn record_passage(
        &mut self,
        stop: (String, u32),
        kind: Kv6Kind,
        at: Timestamp,
        delay: Option<i32>,
    ) {
        let index = match self.passages.iter().position(|(known, _)| *known == stop) {
            Some(index) => index,
            None if self.passages.len() >= MAX_PASSAGES => return,
            None => {
                self.passages.push((stop, StopPassage::default()));
                self.passages.len() - 1
            }
        };
        let passage = &mut self.passages[index].1;
        match kind {
            // Waiting at a stop counts as arriving, unless that was reported.
            Kv6Kind::Arrival | Kv6Kind::OnStop if passage.arrived_at.is_none() => {
                passage.arrived_at = Some(at);
                passage.arrival_delay = delay;
            }
            Kv6Kind::Departure => {
                passage.departed_at = Some(at);
                passage.departure_delay = delay;
            }
            _ => {}
        }
    }

    /// Whether KV17 changed anything about this journey.
    pub fn changed(&self) -> bool {
        self.cancellation_at.is_some() || !self.skipped.is_empty() || !self.messages.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VehicleStatus {
    pub journey: Option<(JourneyKey, u32)>,
    pub position: Option<(f64, f64)>,
    /// Heading in degrees clockwise from north, from the vehicle's movement.
    pub bearing: Option<f64>,
    pub punctuality: Option<i32>,
    pub last_kind: Kv6Kind,
    pub observed_at: Timestamp,
}

/// Per data owner: when its last message was received, and counts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SourceStatus {
    pub last_received_at: Option<Timestamp>,
    pub messages: u64,
}

pub struct RealtimeState {
    inner: RwLock<Inner>,
    live: broadcast::Sender<LiveBatch>,
}

impl Default for RealtimeState {
    fn default() -> Self {
        Self {
            inner: RwLock::default(),
            live: broadcast::Sender::new(LIVE_CHANNEL_CAPACITY),
        }
    }
}

#[derive(Default)]
struct Inner {
    journeys: HashMap<(JourneyKey, u32), JourneyStatus>,
    vehicles: HashMap<VehicleKey, VehicleStatus>,
    sources: HashMap<String, SourceStatus>,
    messages: HashMap<MessageKey, StopMessage>,
    /// NS InfoPlus departures by (train or run number, date, station code).
    train_departures: HashMap<(u32, Date, String), TrainDeparture>,
    /// NS InfoPlus runs by (train number, date).
    train_runs: HashMap<(u32, Date), TrainRun>,
    /// Latest position per train number.
    train_positions: HashMap<u32, TrainPosition>,
    /// Recent positions and runs per vehicle and train; kept after the
    /// vehicle itself is forgotten, until they age out.
    history: HashMap<VehicleId, History>,
}

/// What is remembered about a vehicle across its trips, oldest first.
#[derive(Debug, Default)]
struct History {
    points: VecDeque<Point>,
    runs: VecDeque<RunSpan>,
}

/// A run a vehicle was on, from its first to its last report on it.
#[derive(Clone, Debug, PartialEq)]
pub struct RunSpan {
    pub run: LiveRun,
    pub from: Timestamp,
    pub until: Timestamp,
}

/// A vehicle's remembered positions and runs, oldest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VehicleHistory {
    pub positions: Vec<Waypoint>,
    pub runs: Vec<RunSpan>,
}

impl History {
    fn remember(&mut self, position: (f64, f64), at: Timestamp) {
        self.points.push_back(Point::new(position, at));
        if self.points.len() > HISTORY_POINTS {
            self.points.pop_front();
        }
    }

    fn note_run(&mut self, run: LiveRun, at: Timestamp) {
        match self.runs.back_mut() {
            Some(span) if span.run == run => span.until = span.until.max(at),
            _ => {
                self.runs.push_back(RunSpan {
                    run,
                    from: at,
                    until: at,
                });
                if self.runs.len() > HISTORY_RUNS {
                    self.runs.pop_front();
                }
            }
        }
    }

    /// Forgets what happened before `oldest`; false when nothing is left.
    fn prune(&mut self, oldest: Timestamp) -> bool {
        let oldest_second = oldest.as_second();
        while self
            .points
            .front()
            .is_some_and(|point| point.at < oldest_second)
        {
            self.points.pop_front();
        }
        while self.runs.front().is_some_and(|span| span.until < oldest) {
            self.runs.pop_front();
        }
        !self.points.is_empty() || !self.runs.is_empty()
    }

    /// The last `count` positions.
    fn trail(&self, count: usize) -> Vec<Waypoint> {
        self.points
            .iter()
            .skip(self.points.len().saturating_sub(count))
            .map(|point| point.waypoint())
            .collect()
    }
}

/// A remembered position, compactly: microdegrees and Unix seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    latitude: i32,
    longitude: i32,
    at: i64,
}

impl Point {
    fn new((latitude, longitude): (f64, f64), at: Timestamp) -> Self {
        let micro = |degrees: f64| (degrees * 1e6).round() as i32;
        Self {
            latitude: micro(latitude),
            longitude: micro(longitude),
            at: at.as_second(),
        }
    }

    fn waypoint(self) -> Waypoint {
        Waypoint(
            f64::from(self.latitude) / 1e6,
            f64::from(self.longitude) / 1e6,
            Timestamp::from_second(self.at).unwrap_or(Timestamp::UNIX_EPOCH),
        )
    }
}

/// What survives a restart: state that is only sent when it changes.
#[derive(Default, Serialize, Deserialize)]
struct Checkpoint {
    journeys: Vec<(JourneyKey, u32, JourneyStatus)>,
    messages: Vec<StopMessage>,
}

impl fmt::Debug for RealtimeState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (journeys, vehicles) = self.counts();
        formatter
            .debug_struct("RealtimeState")
            .field("journeys", &journeys)
            .field("vehicles", &vehicles)
            .finish()
    }
}

impl RealtimeState {
    pub fn new() -> Self {
        Self::default()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Position changes from now on, one batch per received message.
    pub fn subscribe_live(&self) -> broadcast::Receiver<LiveBatch> {
        self.live.subscribe()
    }

    fn publish(&self, changes: Vec<LiveChange>) {
        if !changes.is_empty() {
            // Fails only when nobody is subscribed.
            let _ = self.live.send(changes.into());
        }
    }

    /// Every tracked vehicle and train with a position inside the bounds,
    /// with the run it is on.
    pub fn live_positions(
        &self,
        bounds: &rovapi_models::Bounds,
        trail: usize,
    ) -> Vec<(LivePosition, Option<LiveRun>)> {
        let inner = self.read();
        let vehicles = inner.vehicles.iter().filter_map(|(key, vehicle)| {
            let position = vehicle.position?;
            Some((
                vehicle_position(key, vehicle, position),
                vehicle_run(vehicle),
            ))
        });
        let trains = inner.train_positions.values().map(|train| {
            (
                train_position(train),
                Some(LiveRun::Train(train.train_number)),
            )
        });
        vehicles
            .chain(trains)
            .filter(|(live, _)| bounds.contains(live.latitude, live.longitude))
            .map(|(mut live, run)| {
                if trail > 0
                    && let Some(history) = inner.history.get(&live.id)
                {
                    live.trail = history.trail(trail);
                }
                (live, run)
            })
            .collect()
    }

    /// Where a vehicle or train has been and on which runs, across trips
    /// and also after it is no longer tracked, for up to six hours.
    pub fn vehicle_history(&self, id: &VehicleId) -> Option<VehicleHistory> {
        let inner = self.read();
        let history = inner.history.get(id)?;
        Some(VehicleHistory {
            positions: history.trail(usize::MAX),
            runs: history.runs.iter().cloned().collect(),
        })
    }

    /// Records that a message from `data_owner` was received at `now`.
    pub fn note_message(&self, data_owner: &str, now: Timestamp) {
        let mut inner = self.write();
        let source = inner.sources.entry(data_owner.to_owned()).or_default();
        source.last_received_at = Some(now);
        source.messages += 1;
    }

    pub fn apply_kv6(&self, events: impl IntoIterator<Item = Kv6Event>) {
        let changes = {
            let mut inner = self.write();
            events
                .into_iter()
                .filter_map(|event| inner.apply_kv6(event))
                .collect()
        };
        self.publish(changes);
    }

    pub fn apply_train_departures(&self, departures: impl IntoIterator<Item = TrainDeparture>) {
        let mut inner = self.write();
        for departure in departures {
            let mut numbers = vec![departure.run_id, departure.train_number];
            numbers.dedup();
            for number in numbers {
                let key = (number, departure.date, departure.station.clone());
                if inner
                    .train_departures
                    .get(&key)
                    .is_none_or(|known| known.timestamp <= departure.timestamp)
                {
                    inner.train_departures.insert(key, departure.clone());
                }
            }
        }
    }

    pub fn apply_train_runs(&self, runs: impl IntoIterator<Item = TrainRun>) {
        let mut inner = self.write();
        for run in runs {
            let key = (run.train_number, run.date);
            if inner
                .train_runs
                .get(&key)
                .is_none_or(|known| known.timestamp <= run.timestamp)
            {
                inner.train_runs.insert(key, run);
            }
        }
    }

    pub fn apply_train_positions(&self, positions: impl IntoIterator<Item = TrainPosition>) {
        let mut changes = Vec::new();
        {
            let mut inner = self.write();
            for position in positions {
                let known = inner.train_positions.get(&position.train_number);
                if known.is_some_and(|known| known.timestamp > position.timestamp) {
                    continue;
                }
                let previous = known.map(|known| (known.position, known.heading));
                let history = inner
                    .history
                    .entry(train_vehicle_id(position.train_number))
                    .or_default();
                history.note_run(LiveRun::Train(position.train_number), position.timestamp);
                if previous.is_none_or(|(known, _)| known != position.position) {
                    history.remember(position.position, position.timestamp);
                }
                if previous != Some((position.position, position.heading)) {
                    changes.push(LiveChange::Moved {
                        previous: previous.map(|(position, _)| position),
                        position: train_position(&position),
                        run: Some(LiveRun::Train(position.train_number)),
                    });
                }
                inner
                    .train_positions
                    .insert(position.train_number, position);
            }
        }
        self.publish(changes);
    }

    /// A train's departure from a station (lowercase IFF station code).
    pub fn train_departure(
        &self,
        number: u32,
        date: Date,
        station: &str,
    ) -> Option<TrainDeparture> {
        self.read()
            .train_departures
            .get(&(number, date, station.to_owned()))
            .cloned()
    }

    pub fn train_run(&self, number: u32, date: Date) -> Option<TrainRun> {
        self.read().train_runs.get(&(number, date)).cloned()
    }

    pub fn train_position(&self, number: u32) -> Option<TrainPosition> {
        self.read().train_positions.get(&number).cloned()
    }

    /// Trains with a position inside the rectangle.
    pub fn train_positions_in_rect(
        &self,
        (min_latitude, min_longitude): (f64, f64),
        (max_latitude, max_longitude): (f64, f64),
    ) -> Vec<TrainPosition> {
        self.read()
            .train_positions
            .values()
            .filter(|train| {
                let (latitude, longitude) = train.position;
                (min_latitude..=max_latitude).contains(&latitude)
                    && (min_longitude..=max_longitude).contains(&longitude)
            })
            .cloned()
            .collect()
    }

    /// GOVI's per-stop predictions (KV8). They may arrive before the
    /// vehicle reports anything.
    pub fn apply_kv8(&self, passes: impl IntoIterator<Item = Kv8Pass>) {
        let mut inner = self.write();
        for pass in passes {
            let key = (pass.journey.clone(), pass.reinforcement);
            let journey = inner
                .journeys
                .entry(key)
                .or_insert_with(|| JourneyStatus::new(pass.updated_at));
            journey.observed_at = journey.observed_at.max(pass.updated_at);
            journey.apply_prediction(pass);
        }
    }

    pub fn apply_kv15(&self, changes: impl IntoIterator<Item = Kv15Change>) {
        let mut inner = self.write();
        for change in changes {
            inner.apply_kv15(change);
        }
    }

    /// Stop messages in effect at `now` for any of the operator stop codes
    /// `(data owner, user stop code)`.
    pub fn stop_messages(&self, codes: &[(String, String)], now: Timestamp) -> Vec<StopMessage> {
        let inner = self.read();
        let mut messages: Vec<StopMessage> = inner
            .messages
            .values()
            .filter(|message| active(message, now))
            .filter(|message| {
                codes.iter().any(|(owner, code)| {
                    *owner == message.key.data_owner && message.user_stop_codes.contains(code)
                })
            })
            .cloned()
            .collect();
        messages.sort_by(|left, right| left.key.cmp(&right.key));
        messages
    }

    /// All stop messages in effect at `now`.
    pub fn active_stop_messages(&self, now: Timestamp) -> Vec<StopMessage> {
        let mut messages: Vec<StopMessage> = self
            .read()
            .messages
            .values()
            .filter(|message| active(message, now))
            .cloned()
            .collect();
        messages.sort_by(|left, right| left.key.cmp(&right.key));
        messages
    }

    /// Writes the state that is only sent on change to `path`.
    pub fn save_checkpoint(&self, path: &std::path::Path) -> std::io::Result<()> {
        let checkpoint = {
            let inner = self.read();
            Checkpoint {
                journeys: inner
                    .journeys
                    .iter()
                    .filter(|(_, journey)| journey.changed())
                    .map(|((key, reinforcement), journey)| {
                        (key.clone(), *reinforcement, journey.clone())
                    })
                    .collect(),
                messages: inner.messages.values().cloned().collect(),
            }
        };
        let bytes = serde_json::to_vec(&checkpoint).map_err(std::io::Error::other)?;
        let temporary = path.with_extension("tmp");
        std::fs::write(&temporary, bytes)?;
        std::fs::rename(temporary, path)
    }

    /// Restores a checkpoint written by [`save_checkpoint`](Self::save_checkpoint).
    pub fn load_checkpoint(&self, path: &std::path::Path, now: Timestamp) -> std::io::Result<()> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let checkpoint: Checkpoint =
            serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
        {
            let mut inner = self.write();
            for (key, reinforcement, journey) in checkpoint.journeys {
                inner
                    .journeys
                    .entry((key, reinforcement))
                    .or_insert(journey);
            }
            for message in checkpoint.messages {
                inner.messages.entry(message.key.clone()).or_insert(message);
            }
        }
        self.prune(now);
        Ok(())
    }

    pub fn apply_kv17(&self, mutations: impl IntoIterator<Item = Kv17Mutation>) {
        let mut inner = self.write();
        for mutation in mutations {
            inner.apply_kv17(mutation);
        }
    }

    /// The planned (non-reinforcement) journey with this GTFS realtime ID on
    /// this operating day.
    pub fn journey_by_realtime_id(&self, realtime_id: &str, date: Date) -> Option<JourneyStatus> {
        let key = parse_realtime_id(realtime_id, date)?;
        self.read().journeys.get(&(key, 0)).cloned()
    }

    pub fn vehicle(&self, key: &VehicleKey) -> Option<VehicleStatus> {
        self.read().vehicles.get(key).cloned()
    }

    /// Vehicles with a known position inside the rectangle.
    pub fn vehicles_in_rect(
        &self,
        (min_latitude, min_longitude): (f64, f64),
        (max_latitude, max_longitude): (f64, f64),
    ) -> Vec<(VehicleKey, VehicleStatus)> {
        self.read()
            .vehicles
            .iter()
            .filter(|(_, vehicle)| {
                vehicle.position.is_some_and(|(latitude, longitude)| {
                    (min_latitude..=max_latitude).contains(&latitude)
                        && (min_longitude..=max_longitude).contains(&longitude)
                })
            })
            .map(|(key, vehicle)| (key.clone(), vehicle.clone()))
            .collect()
    }

    pub fn sources(&self) -> Vec<(String, SourceStatus)> {
        let mut sources: Vec<_> = self
            .read()
            .sources
            .iter()
            .map(|(owner, status)| (owner.clone(), status.clone()))
            .collect();
        sources.sort_by(|left, right| left.0.cmp(&right.0));
        sources
    }

    pub fn counts(&self) -> (usize, usize) {
        let inner = self.read();
        (
            inner.journeys.len() + inner.train_runs.len(),
            inner.vehicles.len() + inner.train_positions.len(),
        )
    }

    /// Forgets vehicles and journeys that have been silent for long.
    pub fn prune(&self, now: Timestamp) {
        let mut forgotten = Vec::new();
        let mut inner = self.write();
        inner.vehicles.retain(|key, vehicle| {
            let keep = now.duration_since(vehicle.observed_at) < FORGET_VEHICLE_AFTER;
            if !keep && let Some(last) = vehicle.position {
                forgotten.push(LiveChange::Forgotten {
                    id: VehicleId::from(key.to_string()),
                    last,
                });
            }
            keep
        });
        inner.journeys.retain(|_, journey| {
            let keep = if journey.changed() {
                FORGET_CHANGED_JOURNEY_AFTER
            } else {
                FORGET_JOURNEY_AFTER
            };
            now.duration_since(journey.observed_at) < keep
        });
        inner.train_departures.retain(|_, departure| {
            now.duration_since(departure.timestamp) < FORGET_CHANGED_JOURNEY_AFTER
        });
        inner
            .train_runs
            .retain(|_, run| now.duration_since(run.timestamp) < FORGET_CHANGED_JOURNEY_AFTER);
        inner.train_positions.retain(|_, train| {
            let keep = now.duration_since(train.timestamp) < FORGET_VEHICLE_AFTER;
            if !keep {
                forgotten.push(LiveChange::Forgotten {
                    id: train_vehicle_id(train.train_number),
                    last: train.position,
                });
            }
            keep
        });
        inner.messages.retain(|_, message| match message.ends_at {
            Some(end) => end > now,
            None => message
                .published_at
                .is_none_or(|at| now.duration_since(at) < FORGET_OPEN_MESSAGE_AFTER),
        });
        let oldest = now - HISTORY_AGE;
        inner.history.retain(|_, history| history.prune(oldest));
        // Predictions are for what is still to come; drop them from journeys
        // that went quiet.
        for journey in inner.journeys.values_mut() {
            if !journey.predictions.is_empty()
                && now.duration_since(journey.observed_at) > FORGET_PREDICTIONS_AFTER
            {
                journey.predictions = Vec::new();
            }
        }
        drop(inner);
        self.publish(forgotten);
    }
}

/// The API ID of a train, as used by `/vehicles`.
pub fn train_vehicle_id(number: u32) -> VehicleId {
    VehicleId::from(format!("NS:{number}"))
}

fn vehicle_position(
    key: &VehicleKey,
    vehicle: &VehicleStatus,
    (latitude, longitude): (f64, f64),
) -> LivePosition {
    LivePosition {
        id: VehicleId::from(key.to_string()),
        latitude,
        longitude,
        bearing: vehicle.bearing,
        observed_at: vehicle.observed_at,
        mode: None,
        line: None,
        color: None,
        trail: Vec::new(),
    }
}

fn vehicle_run(vehicle: &VehicleStatus) -> Option<LiveRun> {
    // Reinforcements share their journey's route.
    vehicle
        .journey
        .as_ref()
        .map(|(journey, _)| LiveRun::Journey {
            realtime_id: journey.realtime_id(),
            date: journey.operating_day,
        })
}

fn train_position(train: &TrainPosition) -> LivePosition {
    LivePosition {
        id: train_vehicle_id(train.train_number),
        latitude: train.position.0,
        longitude: train.position.1,
        bearing: train.heading,
        observed_at: train.timestamp,
        mode: None,
        line: None,
        color: None,
        trail: Vec::new(),
    }
}

impl Inner {
    /// Applies one report; returns the position change it caused, if any.
    fn apply_kv6(&mut self, event: Kv6Event) -> Option<LiveChange> {
        let key = (event.journey.clone(), event.reinforcement);
        let vehicle_key = event.vehicle_number.map(|number| VehicleKey {
            data_owner: event.journey.data_owner.clone(),
            number,
        });

        let journey = self
            .journeys
            .entry(key.clone())
            .or_insert_with(|| JourneyStatus::new(event.timestamp));
        if journey.kv6_at.is_some_and(|at| event.timestamp < at) {
            return None;
        }
        journey.kv6_at = Some(event.timestamp);
        journey.observed_at = journey.observed_at.max(event.timestamp);
        journey.last_kind = Some(event.kind);
        if event.punctuality.is_some() {
            journey.punctuality = event.punctuality;
        }
        if let Some(code) = &event.user_stop_code {
            journey.last_stop = Some(code.clone());
            journey.last_passage = event.passage_sequence.unwrap_or(0);
            journey.distance_since_last_stop = event.distance_since_last_stop;
            if matches!(
                event.kind,
                Kv6Kind::Arrival | Kv6Kind::OnStop | Kv6Kind::Departure
            ) {
                journey.record_passage(
                    (code.clone(), journey.last_passage),
                    event.kind,
                    event.timestamp,
                    event.punctuality,
                );
            }
        }
        if vehicle_key.is_some() {
            journey.vehicle.clone_from(&vehicle_key);
        }
        journey.progress = match event.kind {
            Kv6Kind::Init | Kv6Kind::Delay => journey.progress,
            Kv6Kind::End => JourneyProgress::Finished,
            // Arriving at or waiting at the first stop is not yet underway.
            Kv6Kind::Arrival | Kv6Kind::OnStop
                if journey.progress == JourneyProgress::NotStarted =>
            {
                JourneyProgress::NotStarted
            }
            _ => JourneyProgress::Underway,
        };
        let punctuality = journey.punctuality;

        let vehicle_key = vehicle_key?;
        let vehicle = self
            .vehicles
            .entry(vehicle_key.clone())
            .or_insert_with(|| VehicleStatus {
                journey: None,
                position: None,
                bearing: None,
                punctuality: None,
                last_kind: event.kind,
                observed_at: event.timestamp,
            });
        if event.timestamp < vehicle.observed_at {
            return None;
        }
        let before = (vehicle.position, vehicle.bearing);
        let mut moved = false;
        vehicle.observed_at = event.timestamp;
        vehicle.last_kind = event.kind;
        vehicle.punctuality = punctuality;
        vehicle.journey = (event.kind != Kv6Kind::End).then_some(key);
        if let Some(position) = event.position {
            if let Some(previous) = vehicle.position
                && let Some(bearing) = heading(previous, position)
            {
                vehicle.bearing = Some(bearing);
            }
            if vehicle.position.is_none_or(|previous| {
                distance_metres(previous, position) >= MIN_HEADING_DISTANCE_METRES
            }) {
                vehicle.position = Some(position);
                moved = true;
            }
        }
        let history = self
            .history
            .entry(VehicleId::from(vehicle_key.to_string()))
            .or_default();
        // Every report names its run, the last one (END) included.
        history.note_run(
            LiveRun::Journey {
                realtime_id: event.journey.realtime_id(),
                date: event.journey.operating_day,
            },
            event.timestamp,
        );
        if moved && let Some(position) = vehicle.position {
            history.remember(position, event.timestamp);
        }
        let position = vehicle.position?;
        ((vehicle.position, vehicle.bearing) != before).then(|| LiveChange::Moved {
            previous: before.0,
            position: vehicle_position(&vehicle_key, vehicle, position),
            run: vehicle_run(vehicle),
        })
    }

    fn apply_kv17(&mut self, mutation: Kv17Mutation) {
        let journey = self
            .journeys
            .entry((mutation.journey, mutation.reinforcement))
            .or_insert_with(|| JourneyStatus::new(mutation.timestamp));
        journey.observed_at = journey.observed_at.max(mutation.timestamp);
        let stop = mutation
            .user_stop_code
            .map(|code| (code, mutation.passage_sequence));
        match (mutation.change, stop) {
            (change @ (JourneyChange::Cancel | JourneyChange::Recover), None) => {
                // Only a newer cancellation or recovery replaces an older one.
                if journey
                    .cancellation_at
                    .is_none_or(|at| mutation.timestamp >= at)
                {
                    journey.cancelled = change == JourneyChange::Cancel;
                    journey.cancellation_at = Some(mutation.timestamp);
                }
            }
            (JourneyChange::Cancel, Some(stop)) => {
                if !journey.skipped.contains(&stop) {
                    journey.skipped.push(stop);
                }
            }
            (JourneyChange::Recover, Some(stop)) => {
                journey.skipped.retain(|skipped| *skipped != stop)
            }
            (JourneyChange::Message(text), stop) => {
                journey.messages.retain(|message| message.stop != stop);
                journey.messages.push(JourneyMessage { stop, text });
            }
            (JourneyChange::Other(_), _) => {}
        }
    }

    fn apply_kv15(&mut self, change: Kv15Change) {
        match change {
            Kv15Change::Publish(message) => {
                self.messages.insert(message.key.clone(), *message);
            }
            Kv15Change::Delete(key) => {
                self.messages.remove(&key);
            }
        }
    }
}

fn active(message: &StopMessage, now: Timestamp) -> bool {
    message.starts_at.is_none_or(|start| start <= now)
        && message.ends_at.is_none_or(|end| end > now)
}

/// Splits a GTFS `realtime_trip_id` (`OWNER:LINE:JOURNEY`). The line planning
/// number may itself contain colons, so the outer separators are used.
pub fn parse_realtime_id(realtime_id: &str, operating_day: Date) -> Option<JourneyKey> {
    let (data_owner, rest) = realtime_id.split_once(':')?;
    let (line_planning_number, journey_number) = rest.rsplit_once(':')?;
    Some(JourneyKey {
        data_owner: data_owner.to_owned(),
        line_planning_number: line_planning_number.to_owned(),
        operating_day,
        journey_number: journey_number.parse().ok()?,
    })
}

/// Expected times for one scheduled call, from a journey's punctuality.
///
/// The delay is assumed to persist for the rest of the journey, except that a
/// vehicle running early waits at stops: it is not expected to depart before
/// its scheduled time. Before the journey is underway, a vehicle cannot leave
/// earlier than scheduled either.
pub fn expected_times(
    journey: &JourneyStatus,
    scheduled_arrival: Option<Timestamp>,
    scheduled_departure: Option<Timestamp>,
) -> (Option<Timestamp>, Option<Timestamp>) {
    let Some(delay) = journey
        .punctuality
        .map(|seconds| SignedDuration::from_secs(seconds.into()))
    else {
        return (None, None);
    };
    let late_only = delay.max(SignedDuration::ZERO);
    let arrival_delay = match journey.progress {
        JourneyProgress::Underway => delay,
        _ => late_only,
    };
    (
        scheduled_arrival.map(|at| at + arrival_delay),
        scheduled_departure.map(|at| at + late_only),
    )
}

fn distance_metres(from: (f64, f64), to: (f64, f64)) -> f64 {
    let scale = from.0.to_radians().cos();
    let north = (to.0 - from.0).to_radians() * 6_371_000.0;
    let east = (to.1 - from.1).to_radians() * 6_371_000.0 * scale;
    east.hypot(north)
}

fn heading(from: (f64, f64), to: (f64, f64)) -> Option<f64> {
    if distance_metres(from, to) < MIN_HEADING_DISTANCE_METRES {
        return None;
    }
    let scale = from.0.to_radians().cos();
    let north = to.0 - from.0;
    let east = (to.1 - from.1) * scale;
    let degrees = east.atan2(north).to_degrees().rem_euclid(360.0);
    Some((degrees * 10.0).round() / 10.0 % 360.0)
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn journey(number: u32) -> JourneyKey {
        JourneyKey {
            data_owner: "GVB".to_owned(),
            line_planning_number: "19".to_owned(),
            operating_day: date(2026, 12, 4),
            journey_number: number,
        }
    }

    fn event(
        kind: Kv6Kind,
        at: &str,
        punctuality: Option<i32>,
        position: Option<(f64, f64)>,
    ) -> Kv6Event {
        Kv6Event {
            kind,
            journey: journey(31484),
            reinforcement: 0,
            timestamp: at.parse().unwrap(),
            user_stop_code: Some("02174".to_owned()),
            passage_sequence: Some(0),
            vehicle_number: Some(2090),
            punctuality,
            position,
            distance_since_last_stop: None,
        }
    }

    #[test]
    fn predictions_arrive_before_the_vehicle_and_match_by_visit() {
        let state = RealtimeState::new();
        let pass =
            |order, code: &str, updated: &str, expected: &str| crate::realtime::kv8::Kv8Pass {
                journey: journey(31484),
                reinforcement: 0,
                order,
                user_stop_code: code.to_owned(),
                status: PassStatus::Planned,
                expected_arrival: Some(expected.parse().unwrap()),
                expected_departure: Some(expected.parse().unwrap()),
                recorded_arrival: None,
                recorded_departure: None,
                target_arrival: None,
                target_departure: None,
                updated_at: updated.parse().unwrap(),
            };
        // A loop calling at A twice, and an older update that must not win.
        state.apply_kv8([
            pass(3, "A", "2026-12-04T10:00:00Z", "2026-12-04T10:20:00Z"),
            pass(1, "A", "2026-12-04T10:00:00Z", "2026-12-04T10:10:00Z"),
            pass(2, "B", "2026-12-04T10:00:00Z", "2026-12-04T10:15:00Z"),
            pass(2, "B", "2026-12-04T09:59:00Z", "2026-12-04T10:16:00Z"),
        ]);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        let expected = |code: &str, visit| {
            journey
                .prediction(&(code.to_owned(), visit))
                .and_then(|prediction| prediction.expected_arrival)
                .map(|at| at.to_string())
        };
        assert_eq!(expected("A", 0).as_deref(), Some("2026-12-04T10:10:00Z"));
        assert_eq!(expected("A", 1).as_deref(), Some("2026-12-04T10:20:00Z"));
        assert_eq!(expected("B", 0).as_deref(), Some("2026-12-04T10:15:00Z"));
        assert_eq!(expected("A", 2), None);

        // Dropped once the journey has been quiet for a while.
        state.prune("2026-12-04T11:00:00Z".parse().unwrap());
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert!(journey.predictions.is_empty());
    }

    #[test]
    fn records_arrivals_and_departures_per_visit() {
        let state = RealtimeState::new();
        let at_stop = |kind, at: &str, code: &str, passage, delay| {
            let mut report = event(kind, at, Some(delay), None);
            report.user_stop_code = Some(code.to_owned());
            report.passage_sequence = Some(passage);
            report
        };
        state.apply_kv6([
            at_stop(Kv6Kind::Arrival, "2026-12-04T10:00:00Z", "A", 0, 30),
            at_stop(Kv6Kind::OnStop, "2026-12-04T10:00:20Z", "A", 0, 40),
            at_stop(Kv6Kind::Departure, "2026-12-04T10:00:50Z", "A", 0, 50),
            // Waiting at the next stop counts as arriving there.
            at_stop(Kv6Kind::OnStop, "2026-12-04T10:02:00Z", "B", 0, 60),
            // A loop: the second visit to A is its own.
            at_stop(Kv6Kind::Departure, "2026-12-04T10:05:00Z", "A", 1, 90),
        ]);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        let first = journey.passage(&("A".to_owned(), 0)).unwrap();
        assert_eq!(
            first.arrived_at,
            Some("2026-12-04T10:00:00Z".parse().unwrap())
        );
        assert_eq!(first.arrival_delay, Some(30));
        assert_eq!(
            first.departed_at,
            Some("2026-12-04T10:00:50Z".parse().unwrap())
        );
        assert_eq!(first.departure_delay, Some(50));
        let next = journey.passage(&("B".to_owned(), 0)).unwrap();
        assert_eq!((next.arrival_delay, next.departed_at), (Some(60), None));
        let again = journey.passage(&("A".to_owned(), 1)).unwrap();
        assert_eq!((again.arrived_at, again.departure_delay), (None, Some(90)));
    }

    #[test]
    fn remembers_the_distance_driven_since_the_last_stop() {
        let state = RealtimeState::new();
        let mut report = event(Kv6Kind::OnRoute, "2026-12-04T10:00:00Z", None, None);
        report.distance_since_last_stop = Some(240);
        state.apply_kv6([report]);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(journey.last_stop.as_deref(), Some("02174"));
        assert_eq!(journey.distance_since_last_stop, Some(240));

        // Arriving at the next stop names it without a distance.
        let mut arrival = event(Kv6Kind::Arrival, "2026-12-04T10:01:00Z", None, None);
        arrival.user_stop_code = Some("02175".to_owned());
        state.apply_kv6([arrival]);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(journey.last_stop.as_deref(), Some("02175"));
        assert_eq!(journey.distance_since_last_stop, None);
    }

    #[test]
    fn history_outlives_the_vehicle_until_it_ages_out() {
        let state = RealtimeState::new();
        let id = VehicleId::from("GVB:2090".to_owned());
        for step in 0..HISTORY_POINTS + 10 {
            let at = Timestamp::from_second(1_796_378_400 + step as i64 * 10).unwrap();
            let latitude = 52.0 + step as f64 * 0.001;
            state.apply_kv6([event(
                Kv6Kind::OnRoute,
                &at.to_string(),
                None,
                Some((latitude, 5.0)),
            )]);
        }
        let history = state.vehicle_history(&id).unwrap();
        assert_eq!(history.positions.len(), HISTORY_POINTS);
        let last = history.positions.last().unwrap();
        assert_eq!((last.0, last.1), (53.033, 5.0));
        let [span] = &history.runs[..] else {
            panic!("expected one run, got {:?}", history.runs);
        };
        assert_eq!(span.until, last.2);

        // The vehicle is forgotten after half an hour; its history stays.
        let last_seen = last.2;
        state.prune(last_seen + SignedDuration::from_hours(1));
        assert_eq!(state.counts().1, 0);
        assert!(state.vehicle_history(&id).is_some());
        state.prune(last_seen + SignedDuration::from_hours(7));
        assert_eq!(state.vehicle_history(&id), None);
    }

    #[test]
    fn history_follows_the_vehicle_across_its_trips() {
        let state = RealtimeState::new();
        let mut first = event(
            Kv6Kind::OnRoute,
            "2026-12-04T10:00:00Z",
            None,
            Some((52.0, 5.0)),
        );
        let mut end = event(
            Kv6Kind::End,
            "2026-12-04T10:30:00Z",
            None,
            Some((52.1, 5.0)),
        );
        let mut next = event(
            Kv6Kind::Departure,
            "2026-12-04T10:40:00Z",
            None,
            Some((52.1, 5.001)),
        );
        next.journey.journey_number = 31486;
        for report in [&mut first, &mut end, &mut next] {
            report.user_stop_code = None;
        }
        state.apply_kv6([first, end, next]);
        let history = state
            .vehicle_history(&VehicleId::from("GVB:2090".to_owned()))
            .unwrap();
        let runs: Vec<_> = history
            .runs
            .iter()
            .map(|span| match &span.run {
                LiveRun::Journey { realtime_id, .. } => (
                    realtime_id.as_str(),
                    span.from.to_string(),
                    span.until.to_string(),
                ),
                LiveRun::Train(_) => unreachable!(),
            })
            .collect();
        assert_eq!(
            runs,
            [
                (
                    "GVB:19:31484",
                    "2026-12-04T10:00:00Z".to_owned(),
                    "2026-12-04T10:30:00Z".to_owned()
                ),
                (
                    "GVB:19:31486",
                    "2026-12-04T10:40:00Z".to_owned(),
                    "2026-12-04T10:40:00Z".to_owned()
                ),
            ]
        );
        assert_eq!(history.positions.len(), 3);
    }

    #[test]
    fn moves_and_forgotten_vehicles_are_published() {
        let state = RealtimeState::new();
        let mut live = state.subscribe_live();
        state.apply_kv6([event(
            Kv6Kind::Departure,
            "2026-12-04T10:00:00Z",
            None,
            Some((52.0, 5.0)),
        )]);
        let batch = live.try_recv().unwrap();
        let [
            LiveChange::Moved {
                previous: None,
                position,
                run:
                    Some(LiveRun::Journey {
                        realtime_id,
                        date: run_date,
                    }),
            },
        ] = &batch[..]
        else {
            panic!("expected one move, got {batch:?}");
        };
        assert_eq!(position.id, "GVB:2090");
        assert_eq!((position.latitude, position.longitude), (52.0, 5.0));
        assert_eq!(
            (realtime_id.as_str(), *run_date),
            ("GVB:19:31484", date(2026, 12, 4))
        );

        // Standing still is not news; moving is, with where it came from.
        state.apply_kv6([event(
            Kv6Kind::OnRoute,
            "2026-12-04T10:00:10Z",
            None,
            Some((52.0, 5.0)),
        )]);
        assert!(live.try_recv().is_err());
        state.apply_kv6([event(
            Kv6Kind::OnRoute,
            "2026-12-04T10:00:20Z",
            None,
            Some((52.001, 5.0)),
        )]);
        let batch = live.try_recv().unwrap();
        let [
            LiveChange::Moved {
                previous: Some(previous),
                position,
                ..
            },
        ] = &batch[..]
        else {
            panic!("expected one move, got {batch:?}");
        };
        assert_eq!(*previous, (52.0, 5.0));
        assert_eq!(position.bearing, Some(0.0));

        let bounds = rovapi_models::Bounds {
            min_lat: 51.9,
            min_lon: 4.9,
            max_lat: 52.1,
            max_lon: 5.1,
        };
        assert_eq!(state.live_positions(&bounds, 0).len(), 1);

        state.prune("2026-12-04T11:00:00Z".parse().unwrap());
        let batch = live.try_recv().unwrap();
        assert_eq!(
            &batch[..],
            [LiveChange::Forgotten {
                id: VehicleId::from("GVB:2090".to_owned()),
                last: (52.001, 5.0)
            }]
        );
        assert!(state.live_positions(&bounds, 0).is_empty());
    }

    #[test]
    fn tracks_journeys_and_vehicles_and_ignores_older_reports() {
        let state = RealtimeState::new();
        state.apply_kv6([
            event(Kv6Kind::Init, "2026-12-04T10:00:00Z", None, None),
            event(
                Kv6Kind::Departure,
                "2026-12-04T10:05:00Z",
                Some(60),
                Some((52.37, 4.89)),
            ),
            event(
                Kv6Kind::OnRoute,
                "2026-12-04T10:06:00Z",
                Some(90),
                Some((52.371, 4.89)),
            ),
            // Delivered late: must not roll the state back.
            event(
                Kv6Kind::Arrival,
                "2026-12-04T10:04:00Z",
                Some(10),
                Some((52.0, 4.0)),
            ),
        ]);
        let status = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(status.punctuality, Some(90));
        assert_eq!(status.progress, JourneyProgress::Underway);
        let vehicle = state
            .vehicle(&VehicleKey::parse("GVB:2090").unwrap())
            .unwrap();
        assert_eq!(vehicle.position, Some((52.371, 4.89)));
        assert_eq!(vehicle.bearing, Some(0.0));
        assert_eq!(state.vehicles_in_rect((52.0, 4.0), (53.0, 5.0)).len(), 1);
        assert!(state.vehicles_in_rect((51.0, 4.0), (52.0, 5.0)).is_empty());
        assert!(
            state
                .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 5))
                .is_none()
        );
    }

    #[test]
    fn ending_a_journey_releases_the_vehicle() {
        let state = RealtimeState::new();
        state.apply_kv6([
            event(Kv6Kind::Departure, "2026-12-04T10:05:00Z", Some(0), None),
            event(Kv6Kind::End, "2026-12-04T10:30:00Z", None, None),
        ]);
        let vehicle = state
            .vehicle(&VehicleKey::parse("GVB:2090").unwrap())
            .unwrap();
        assert_eq!(vehicle.journey, None);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(journey.progress, JourneyProgress::Finished);
    }

    #[test]
    fn cancellations_apply_and_can_be_recovered() {
        let state = RealtimeState::new();
        let mutation = |change, at: &str| Kv17Mutation {
            journey: journey(31484),
            reinforcement: 0,
            timestamp: at.parse().unwrap(),
            change,
            user_stop_code: None,
            passage_sequence: 0,
        };
        state.apply_kv17([mutation(JourneyChange::Cancel, "2026-12-04T09:00:00Z")]);
        let realtime_id = "GVB:19:31484";
        assert!(
            state
                .journey_by_realtime_id(realtime_id, date(2026, 12, 4))
                .unwrap()
                .cancelled
        );
        state.apply_kv17([mutation(JourneyChange::Recover, "2026-12-04T09:10:00Z")]);
        assert!(
            !state
                .journey_by_realtime_id(realtime_id, date(2026, 12, 4))
                .unwrap()
                .cancelled
        );
    }

    #[test]
    fn early_vehicles_are_not_expected_to_depart_early() {
        let at = |value: &str| value.parse::<Timestamp>().unwrap();
        let mut status = JourneyStatus::new(at("2026-12-04T10:00:00Z"));
        status.punctuality = Some(-120);
        status.progress = JourneyProgress::Underway;
        let scheduled = Some(at("2026-12-04T10:10:00Z"));
        assert_eq!(
            expected_times(&status, scheduled, scheduled),
            (Some(at("2026-12-04T10:08:00Z")), scheduled)
        );
        status.punctuality = Some(300);
        assert_eq!(
            expected_times(&status, scheduled, scheduled),
            (
                Some(at("2026-12-04T10:15:00Z")),
                Some(at("2026-12-04T10:15:00Z"))
            )
        );
    }

    #[test]
    fn realtime_ids_split_on_the_outer_colons() {
        let key = parse_realtime_id("IFF:SPR:5722", date(2026, 12, 4)).unwrap();
        assert_eq!(key.line_planning_number, "SPR");
        assert_eq!(key.journey_number, 5722);
        let key = parse_realtime_id("ARR:a:b:12", date(2026, 12, 4)).unwrap();
        assert_eq!(key.line_planning_number, "a:b");
        assert!(parse_realtime_id("nonsense", date(2026, 12, 4)).is_none());
    }

    fn stop_mutation(change: JourneyChange, code: &str, at: &str) -> Kv17Mutation {
        Kv17Mutation {
            journey: journey(31484),
            reinforcement: 0,
            timestamp: at.parse().unwrap(),
            change,
            user_stop_code: Some(code.to_owned()),
            passage_sequence: 0,
        }
    }

    #[test]
    fn skipped_stops_and_messages_accumulate_per_journey() {
        let state = RealtimeState::new();
        state.apply_kv17([
            stop_mutation(JourneyChange::Cancel, "A", "2026-12-04T09:00:00Z"),
            stop_mutation(JourneyChange::Cancel, "B", "2026-12-04T09:00:00Z"),
            stop_mutation(
                JourneyChange::Message("Halte vervalt".to_owned()),
                "A",
                "2026-12-04T09:00:00Z",
            ),
            stop_mutation(JourneyChange::Recover, "B", "2026-12-04T09:05:00Z"),
        ]);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(journey.skipped, [("A".to_owned(), 0)]);
        assert_eq!(journey.messages.len(), 1);
        assert!(!journey.cancelled);
        assert!(journey.changed());
        // KV17 does not block an earlier KV6 report that arrives later.
        state.apply_kv6([event(
            Kv6Kind::Departure,
            "2026-12-04T08:59:00Z",
            Some(30),
            None,
        )]);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(journey.punctuality, Some(30));
        assert_eq!(journey.last_stop.as_deref(), Some("02174"));
    }

    fn stop_message(number: u32, ends_at: Option<&str>) -> StopMessage {
        StopMessage {
            key: MessageKey {
                data_owner: "RET".to_owned(),
                date: "2026-12-04".to_owned(),
                number,
            },
            user_stop_codes: vec!["HA1039".to_owned()],
            lines: Vec::new(),
            priority: "CALAMITY".to_owned(),
            kind: "GENERAL".to_owned(),
            starts_at: Some("2026-12-04T09:00:00Z".parse().unwrap()),
            ends_at: ends_at.map(|at| at.parse().unwrap()),
            text: "Extra reistijd".to_owned(),
            reason: None,
            effect: None,
            measure: None,
            advice: None,
            published_at: Some("2026-12-04T09:00:00Z".parse().unwrap()),
        }
    }

    #[test]
    fn stop_messages_apply_within_their_window_until_deleted() {
        let state = RealtimeState::new();
        state.apply_kv15([
            Kv15Change::Publish(Box::new(stop_message(1, None))),
            Kv15Change::Publish(Box::new(stop_message(2, Some("2026-12-04T10:00:00Z")))),
        ]);
        let codes = [("RET".to_owned(), "HA1039".to_owned())];
        let at = |value: &str| value.parse::<Timestamp>().unwrap();
        assert!(
            state
                .stop_messages(&codes, at("2026-12-04T08:00:00Z"))
                .is_empty()
        );
        assert_eq!(
            state
                .stop_messages(&codes, at("2026-12-04T09:30:00Z"))
                .len(),
            2
        );
        assert_eq!(
            state
                .stop_messages(&codes, at("2026-12-04T11:00:00Z"))
                .len(),
            1
        );
        let other = [("GVB".to_owned(), "HA1039".to_owned())];
        assert!(
            state
                .stop_messages(&other, at("2026-12-04T09:30:00Z"))
                .is_empty()
        );
        state.apply_kv15([Kv15Change::Delete(stop_message(1, None).key)]);
        assert!(
            state
                .stop_messages(&codes, at("2026-12-04T11:00:00Z"))
                .is_empty()
        );
    }

    #[test]
    fn checkpoints_keep_only_state_sent_on_change() {
        let state = RealtimeState::new();
        state.apply_kv6([event(
            Kv6Kind::Departure,
            "2026-12-04T09:00:00Z",
            Some(30),
            None,
        )]);
        state.apply_kv17([stop_mutation(
            JourneyChange::Cancel,
            "A",
            "2026-12-04T09:00:00Z",
        )]);
        state.apply_kv15([Kv15Change::Publish(Box::new(stop_message(1, None)))]);
        let path =
            std::env::temp_dir().join(format!("rovapi-checkpoint-{}.json", std::process::id()));
        state.save_checkpoint(&path).unwrap();

        let restored = RealtimeState::new();
        let now = "2026-12-04T09:30:00Z".parse().unwrap();
        restored.load_checkpoint(&path, now).unwrap();
        let _ = std::fs::remove_file(&path);
        let journey = restored
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(journey.skipped, [("A".to_owned(), 0)]);
        assert_eq!(restored.active_stop_messages(now).len(), 1);
        // Vehicles are not checkpointed; they report again within seconds.
        assert_eq!(restored.counts().1, 0);
        // A missing checkpoint is not an error.
        RealtimeState::new().load_checkpoint(&path, now).unwrap();
    }
}
