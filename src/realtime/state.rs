//! In-memory realtime state, fed by KV6 and KV17 and read by the API.
//!
//! Journeys are keyed by their BISON identity; reinforcements (extra
//! vehicles on a planned journey) are tracked but never matched to a
//! scheduled trip. Older reports never overwrite newer ones.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt,
    hash::Hash,
    sync::{Arc, PoisonError, RwLock},
};

use jiff::{SignedDuration, Timestamp, civil::Date};

use rovapi_models::{Bounds, EstimateBasis, LivePosition, TripProgress, VehicleId, Waypoint};

use crate::{
    geo::{LatLon, Line},
    gtfs::service_day,
};
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, mpsc};

use super::{
    JourneyChange, JourneyKey, Kv6Event, Kv6Kind, Kv17Mutation, RealtimeTripId, RunKey, StopVisit,
    VehicleKey, VehicleRef,
    estimates::Estimate,
    infoplus::{TrainDeparture, TrainPosition, TrainRun},
    kv8::{Kv8Pass, PassStatus},
    kv15::{Kv15Change, MessageKey, StopMessage},
    lines::LineReports,
    path::{Path, PathSize, Point},
    progress::delay_seconds,
    successors::Successors,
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
/// How far from its trip's shape a road vehicle or tram can be and still be
/// on it (measured: 95% are within 12 m).
const ROAD_REACH_METRES: f64 = 20.0;
/// The same for trains, whose shapes do not know which track they take
/// through a station (measured: 95% are within 58 m).
const RAIL_REACH_METRES: f64 = 75.0;
/// How far a vehicle on the road may seem to go back along its shape.
const ROAD_JITTER_METRES: f64 = 50.0;
/// The same for trains, whose positions jump back up to some 200 metres now
/// and then, mostly around stations.
const RAIL_JITTER_METRES: f64 = 200.0;
/// Reported positions remembered per vehicle, at least.
pub(super) const HISTORY_POINTS: usize = 1024;
/// Runs remembered per vehicle.
const HISTORY_RUNS: usize = 256;
/// Stop passages (and predictions) remembered per journey; far more than
/// any trip has.
const MAX_PASSAGES: usize = 300;
/// Predictions of journeys not heard of for this long are dropped.
const FORGET_PREDICTIONS_AFTER: SignedDuration = SignedDuration::from_mins(30);
/// Positions older than this are forgotten, even for vehicles still seen.
const HISTORY_AGE: SignedDuration = SignedDuration::from_hours(6);
/// A vehicle that starts a journey within this long after its last report
/// on another one ran them in turn.
const MAX_GAP_BETWEEN_JOURNEYS: SignedDuration = SignedDuration::from_mins(90);
/// Batches of live changes a subscriber may fall behind by before it is
/// told it lagged (and then gets a fresh snapshot).
const LIVE_CHANNEL_CAPACITY: usize = 1024;

/// The run a live vehicle is on, to look up its route with.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum LiveRun {
    Journey(JourneyKey),
    /// A train, by train number; the date is not reported.
    Train(u32),
}

impl LiveRun {
    /// How far from its shape a vehicle on this run can be, in metres.
    fn reach(&self) -> f64 {
        match self {
            Self::Journey(_) => ROAD_REACH_METRES,
            Self::Train(_) => RAIL_REACH_METRES,
        }
    }

    /// How far a vehicle on this run may seem to go back, in metres.
    fn jitter(&self) -> f64 {
        match self {
            Self::Journey(_) => ROAD_JITTER_METRES,
            Self::Train(_) => RAIL_JITTER_METRES,
        }
    }

    /// The scheduled runs, as (`realtime_trip_id`, service date), that may
    /// be this run, most likely first. A train's date is not reported, so
    /// it is one of the service dates `running` now.
    pub fn schedule_keys(&self, running: [Date; 2]) -> Vec<(String, Date)> {
        match self {
            Self::Journey(journey) => {
                vec![(journey.realtime_id().to_string(), journey.operating_day)]
            }
            Self::Train(number) => {
                let realtime_id = RealtimeTripId::Train(*number).to_string();
                running
                    .into_iter()
                    .map(|date| (realtime_id.clone(), date))
                    .collect()
            }
        }
    }
}

/// A change to a vehicle's position, published to live subscribers.
#[derive(Clone, Debug, PartialEq)]
pub enum LiveChange {
    /// The vehicle moved or turned; `previous` is where it was before.
    /// The position's route fields are left empty.
    Moved {
        previous: Option<LatLon>,
        position: Box<LivePosition>,
        run: Option<LiveRun>,
    },
    /// The vehicle is no longer tracked; `last` is its last position.
    Forgotten { id: VehicleId, last: LatLon },
}

/// The changes from one received message, in order.
pub type LiveBatch = Arc<[LiveChange]>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JourneyStatus {
    /// Seconds behind schedule at the last report; negative when early.
    pub punctuality: Option<i32>,
    pub vehicle: Option<VehicleKey>,
    pub progress: TripProgress,
    pub last_kind: Option<Kv6Kind>,
    /// The last stop reported.
    pub last_stop: Option<StopVisit>,
    /// Metres driven since `last_stop`, as of the last report that named
    /// that stop. Reports at a stop usually leave it out.
    #[serde(default)]
    pub distance_since_last_stop: Option<u32>,
    pub cancelled: bool,
    /// Stops the journey no longer calls at.
    pub skipped: Vec<StopVisit>,
    /// Explanations from KV17, for the journey or for one of its stops.
    pub messages: Vec<JourneyMessage>,
    /// Time of the newest report about this journey.
    pub observed_at: Timestamp,
    /// Time of the newest KV17 cancellation or recovery.
    pub cancellation_at: Option<Timestamp>,
    /// Time of the newest KV6 report; older KV6 reports are ignored.
    pub kv6_at: Option<Timestamp>,
    /// What was reported at each stop passed.
    #[serde(default)]
    pub passages: Vec<(StopVisit, StopPassage)>,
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
            delay_seconds(expected?, target?)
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
    /// The stop it is about, if any.
    pub stop: Option<StopVisit>,
    pub text: String,
}

impl JourneyStatus {
    pub(crate) fn new(observed_at: Timestamp) -> Self {
        Self {
            punctuality: None,
            vehicle: None,
            progress: TripProgress::NotStarted,
            last_kind: None,
            last_stop: None,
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
    pub fn passage(&self, stop: &StopVisit) -> Option<&StopPassage> {
        self.passages
            .iter()
            .find(|(at, _)| at == stop)
            .map(|(_, passage)| passage)
    }

    /// Records an arrival or departure report at a stop.
    fn record_passage(
        &mut self,
        stop: StopVisit,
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
    pub journey: Option<RunKey>,
    pub position: Option<LatLon>,
    /// When it last reported a position.
    pub positioned_at: Option<Timestamp>,
    /// Heading in degrees clockwise from north, from the vehicle's movement.
    pub bearing: Option<f64>,
    pub punctuality: Option<i32>,
    pub last_kind: Kv6Kind,
    pub observed_at: Timestamp,
}

/// Per data owner: when its last message was received, and counts.
/// Sizes of the realtime state.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RealtimeStats {
    pub journeys: usize,
    /// Journeys with KV17 changes, kept longer and checkpointed.
    pub changed_journeys: usize,
    pub predictions: usize,
    pub passages: usize,
    pub vehicles: usize,
    pub train_positions: usize,
    /// Estimated positions, from live times and from the timetable alone.
    pub estimates: [usize; 2],
    pub train_departures: usize,
    pub train_runs: usize,
    pub stop_messages: usize,
    pub history_vehicles: usize,
    pub history_points: usize,
    pub history_corners: usize,
    pub history_bytes: usize,
    pub history_runs: usize,
    pub shapes: usize,
    pub shape_vertices: usize,
}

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
pub(super) struct Inner {
    pub(super) journeys: HashMap<RunKey, JourneyStatus>,
    pub(super) vehicles: HashMap<VehicleKey, VehicleStatus>,
    sources: HashMap<String, SourceStatus>,
    messages: HashMap<MessageKey, StopMessage>,
    /// NS InfoPlus departures by (train or run number, date, station code).
    train_departures: HashMap<(u32, Date, String), TrainDeparture>,
    /// NS InfoPlus runs by (train number, date).
    train_runs: HashMap<(u32, Date), TrainRun>,
    /// Latest position per train number.
    pub(super) train_positions: HashMap<u32, TrainPosition>,
    /// Where vehicles that do not report their position probably are.
    pub(super) estimates: HashMap<VehicleId, Estimate>,
    /// Recent positions and runs per vehicle and train; kept after the
    /// vehicle itself is forgotten, until they age out.
    pub(super) history: HashMap<VehicleId, History>,
    /// The journey vehicles started after each journey, on earlier days.
    successors: Successors,
    /// When each line last reported.
    pub(super) lines: LineReports,
    /// The shapes of the runs being driven; `None` for those asked for that
    /// did not come (yet).
    shapes: HashMap<LiveRun, Option<Arc<Line>>>,
    /// Where to ask for the shapes of new runs, when somebody provides them.
    wanted_shapes: Option<mpsc::UnboundedSender<LiveRun>>,
}

/// What is remembered about a vehicle across its trips, oldest first.
#[derive(Debug, Default)]
pub(super) struct History {
    /// Along the shapes of the trips it was on, where it followed them.
    pub(super) path: Path,
    /// The run the vehicle was on at the last position; `None` when that
    /// was estimated.
    pub(super) path_run: Option<LiveRun>,
    runs: VecDeque<RunSpan>,
}

/// A run a vehicle was on, from its first to its last report on it.
#[derive(Clone, Debug, PartialEq)]
pub struct RunSpan {
    pub run: LiveRun,
    pub from: Timestamp,
    pub until: Timestamp,
}

/// A vehicle's remembered path and runs, oldest first. The path has the
/// corners the vehicle took as well as the positions it reported.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VehicleHistory {
    pub positions: Vec<Waypoint>,
    pub runs: Vec<RunSpan>,
}

/// What a report changed about where a vehicle is on live maps.
struct Movement {
    /// Where it was before.
    previous: Option<LatLon>,
    position: LatLon,
    /// What extends its trail; see [`LivePosition::via`].
    via: Vec<Waypoint>,
}

impl Movement {
    /// The change to publish; `live` has the rest of the vehicle's state.
    fn publish(self, live: LivePosition, run: Option<LiveRun>) -> LiveChange {
        LiveChange::Moved {
            previous: self.previous,
            position: Box::new(LivePosition {
                latitude: self.position.lat,
                longitude: self.position.lon,
                via: self.via,
                ..live
            }),
            run,
        }
    }
}

impl History {
    /// Where the vehicle is on live maps: on its trip's shape when near it.
    fn place(&self) -> Option<LatLon> {
        self.path.last().map(Point::position)
    }

    /// Remembers where the vehicle went, along `shape` (the shape of `run`)
    /// if it was following it. Returns what its trail is to be extended
    /// with, or nothing when that is just the position itself.
    fn remember(
        &mut self,
        run: &LiveRun,
        shape: Option<&Line>,
        position: LatLon,
        at: Timestamp,
    ) -> Vec<Waypoint> {
        let at = at.as_second();
        let reach = run.reach();
        let same_run = self.path_run.as_ref() == Some(run);
        if !same_run {
            self.path_run = Some(run.clone());
        }
        let previous = self.path.last().filter(|_| same_run);
        let followed = shape.zip(previous).and_then(|(shape, previous)| {
            let stretch = shape.follow(previous.position(), position, reach, run.jitter())?;
            Some((shape, previous, stretch))
        });
        let outcome = match (shape, previous, followed) {
            (_, _, Some(_)) => "followed",
            (None, ..) => "no_shape",
            (_, None, _) => "new_run",
            _ => "off_shape",
        };
        crate::metrics::TRAIL_STEPS.get(outcome).increment();

        let (corners, on_shape) = match followed {
            Some((shape, previous, stretch)) => {
                let duration = (at - previous.at) as f64;
                let corners: Vec<Point> = shape
                    .vertices_in(stretch)
                    .map(|(corner, fraction)| {
                        Point::new(corner, previous.at + (duration * fraction).round() as i64)
                    })
                    .collect();
                (corners, Some(shape.position_at(stretch.end)))
            }
            None => {
                let on_shape = shape
                    .and_then(|shape| Some(shape.position_at(shape.nearest(position, reach)?)));
                (Vec::new(), on_shape)
            }
        };
        let end = Point::new(on_shape.unwrap_or(position), at);
        self.path.push(&corners, end, HISTORY_POINTS);
        if on_shape.is_none() {
            return Vec::new();
        }
        corners
            .into_iter()
            .chain([end])
            .map(Point::waypoint)
            .collect()
    }

    /// Moves the vehicle onto the shape of the run it is on, which came
    /// after its last position did. Returns whether that moved it.
    fn settle(&mut self, run: &LiveRun, shape: &Line) -> bool {
        let Some(place) = self.place() else {
            return false;
        };
        let Some(along) = shape.nearest(place, run.reach()) else {
            return false;
        };
        self.path.move_last(shape.position_at(along));
        self.place() != Some(place)
    }

    /// The journey the vehicle was on before it started `run` at `at`,
    /// when `run` is new and follows it closely. A vehicle that goes back
    /// to a journey it already reported (a late report, or a corrected
    /// login) did not run them in turn.
    fn previous_journey(&self, run: &LiveRun, at: Timestamp) -> Option<&JourneyKey> {
        let LiveRun::Journey(next) = run else {
            return None;
        };
        let last = self.runs.back()?;
        let LiveRun::Journey(previous) = &last.run else {
            return None;
        };
        let new = previous != next && !self.runs.iter().any(|span| &span.run == run);
        (new && at >= last.until && at.duration_since(last.until) <= MAX_GAP_BETWEEN_JOURNEYS)
            .then_some(previous)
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
        self.path.prune(oldest.as_second());
        while self.runs.front().is_some_and(|span| span.until < oldest) {
            self.runs.pop_front();
        }
        !self.path.is_empty() || !self.runs.is_empty()
    }
}

/// What survives a restart: state that is only sent when it changes.
#[derive(Default, Serialize, Deserialize)]
struct Checkpoint {
    journeys: Vec<(RunKey, JourneyStatus)>,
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

    pub(super) fn read(&self) -> std::sync::RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn write(&self) -> std::sync::RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Position changes from now on, one batch per received message.
    pub fn subscribe_live(&self) -> broadcast::Receiver<LiveBatch> {
        self.live.subscribe()
    }

    /// The runs vehicles start on from now on, for whoever receives them to
    /// provide their shapes with [`set_shapes`](Self::set_shapes). A run
    /// without one is asked for again after a while.
    pub fn wanted_shapes(&self) -> mpsc::UnboundedReceiver<LiveRun> {
        let (sender, receiver) = mpsc::unbounded_channel();
        self.write().wanted_shapes = Some(sender);
        receiver
    }

    /// Provides the shapes of runs, for vehicles' trails to follow, and
    /// moves the vehicles already on them there.
    pub fn set_shapes(&self, shapes: impl IntoIterator<Item = (LiveRun, Arc<Line>)>) {
        let shapes: HashMap<LiveRun, Arc<Line>> = shapes.into_iter().collect();
        let changes = {
            let mut inner = self.write();
            let changes = inner.settle(&shapes);
            let shapes = shapes.into_iter().map(|(run, shape)| (run, Some(shape)));
            inner.shapes.extend(shapes);
            changes
        };
        self.publish(changes);
    }

    /// The runs shapes were provided for, to provide them anew from another
    /// schedule.
    pub fn runs_with_shapes(&self) -> Vec<LiveRun> {
        let inner = self.read();
        let shapes = inner.shapes.iter();
        shapes
            .filter(|(_, shape)| shape.is_some())
            .map(|(run, _)| run.clone())
            .collect()
    }

    pub(super) fn publish(&self, changes: Vec<LiveChange>) {
        if !changes.is_empty() {
            // Fails only when nobody is subscribed.
            let _ = self.live.send(changes.into());
        }
    }

    /// Every tracked vehicle and train that is inside the bounds, or was in
    /// the `trail_seconds` before `now`, with the run it is on and, when not
    /// zero, its path in the `trail_seconds` before its position.
    pub fn live_positions(
        &self,
        bounds: &rovapi_models::Bounds,
        trail_seconds: u32,
        now: Timestamp,
    ) -> Vec<(LivePosition, Option<LiveRun>)> {
        let visible_since = now.as_second() - i64::from(trail_seconds);
        let inner = self.read();
        let vehicles = inner.vehicles.iter().filter_map(|(key, vehicle)| {
            let position = vehicle.position?;
            Some((
                vehicle_position(key, vehicle, position),
                vehicle_run(vehicle),
            ))
        });
        let estimates = inner.estimates.values();
        let estimates = estimates.map(|estimate| (estimate.live.clone(), None));
        let trains = inner.train_positions.values().map(|train| {
            (
                train_position(train),
                Some(LiveRun::Train(train.train_number)),
            )
        });
        vehicles
            .chain(trains)
            .filter(|(live, _)| !inner.estimates.contains_key(&live.id))
            .chain(estimates)
            .filter_map(|(mut live, run)| {
                let history = inner.history.get(&live.id);
                if let Some(at) = history.and_then(History::place) {
                    (live.latitude, live.longitude) = (at.lat, at.lon);
                }
                if !bounds.contains(live.latitude, live.longitude)
                    && !(trail_seconds > 0
                        && history
                            .is_some_and(|history| history.path.crosses(bounds, visible_since)))
                {
                    return None;
                }
                if trail_seconds > 0
                    && let Some(path) = history.map(|history| &history.path)
                    && let Some(last) = path.last()
                {
                    live.trail = path.since(last.at - i64::from(trail_seconds));
                }
                Some((live, run))
            })
            .collect()
    }

    /// The journey (`realtime_trip_id`) vehicles ran after `realtime_id`
    /// on earlier days like `date`, for operators without blocks.
    pub fn learned_successor(&self, realtime_id: &str, date: Date) -> Option<String> {
        self.read()
            .successors
            .next(realtime_id, date)
            .map(str::to_owned)
    }

    /// Writes the learned successors to `path`.
    pub fn save_successors(&self, path: &std::path::Path) -> std::io::Result<()> {
        // Copied out so that reports are not held up while it is written.
        let successors = self.read().successors.clone();
        let json = serde_json::to_vec(&successors).map_err(std::io::Error::other)?;
        crate::fs_util::write_atomic(path, &json)
    }

    /// Restores successors written by [`save_successors`](Self::save_successors).
    pub fn load_successors(&self, path: &std::path::Path) -> std::io::Result<()> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        let successors: Successors =
            serde_json::from_slice(&bytes).map_err(std::io::Error::other)?;
        self.write().successors = successors;
        Ok(())
    }

    /// Writes when each line last reported to `path`.
    pub fn save_lines(&self, path: &std::path::Path) -> std::io::Result<()> {
        let lines = self.read().lines.clone();
        crate::fs_util::write_json_atomic(path, &lines)
    }

    /// Restores what [`save_lines`](Self::save_lines) wrote; without it,
    /// what the learned successors tell.
    pub fn load_lines(&self, path: &std::path::Path) -> std::io::Result<()> {
        let lines = match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                LineReports::from_successors(&self.read().successors)
            }
            Err(error) => return Err(error),
        };
        self.write().lines = lines;
        Ok(())
    }

    /// Where a vehicle or train has been and on which runs, across trips
    /// and also after it is no longer tracked, for up to six hours.
    pub fn vehicle_history(&self, id: &VehicleId) -> Option<VehicleHistory> {
        let inner = self.read();
        let history = inner.history.get(id)?;
        Some(VehicleHistory {
            positions: history.path.since(i64::MIN),
            runs: history.runs.iter().cloned().collect(),
        })
    }

    /// Records that a message from `source` (a data owner, or a feed name
    /// such as `NS`) was received at `now`.
    pub fn note_message(&self, source: &str, now: Timestamp) {
        let mut inner = self.write();
        let source = inner.sources.entry(source.to_owned()).or_default();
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
                insert_if_newer(
                    &mut inner.train_departures,
                    key,
                    departure.clone(),
                    |known| known.timestamp,
                );
            }
        }
    }

    pub fn apply_train_runs(&self, runs: impl IntoIterator<Item = TrainRun>) {
        let mut inner = self.write();
        for run in runs {
            let key = (run.train_number, run.date);
            insert_if_newer(&mut inner.train_runs, key, run, |known| known.timestamp);
        }
    }

    pub fn apply_train_positions(&self, positions: impl IntoIterator<Item = TrainPosition>) {
        let mut changes = Vec::new();
        {
            let mut inner = self.write();
            for position in positions {
                let number = position.train_number;
                let before = inner.train_positions.get(&number).map(Fix::of_train);
                let after = Fix::of_train(&position);
                let live = train_position(&position);
                if !insert_if_newer(&mut inner.train_positions, number, position, |known| {
                    known.timestamp
                }) {
                    continue;
                }
                let run = LiveRun::Train(number);
                let at = live.observed_at;
                if let Some(estimate) = inner.estimates.get(&live.id)
                    && estimate.live.observed_at.duration_since(at) >= STALE_AFTER
                {
                    // An old position sent again: the estimate stands.
                    continue;
                }
                let estimated = inner.estimates.remove(&live.id);
                let before = before.filter(|_| estimated.is_none());
                if let Some(mut movement) =
                    inner.track(live.id.clone(), run.clone(), at, before, Some(after))
                {
                    if let Some(estimate) = estimated {
                        movement.previous = Some(estimate.position());
                    }
                    changes.push(movement.publish(live, Some(run)));
                }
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

    /// Trains with a position inside the bounds.
    pub fn train_positions_in(&self, bounds: &Bounds) -> Vec<TrainPosition> {
        self.read()
            .train_positions
            .values()
            .filter(|train| contains(bounds, train.position))
            .cloned()
            .collect()
    }

    /// GOVI's per-stop predictions (KV8). They may arrive before the
    /// vehicle reports anything.
    pub fn apply_kv8(&self, passes: impl IntoIterator<Item = Kv8Pass>) {
        let mut inner = self.write();
        for pass in passes {
            let key = RunKey {
                journey: pass.journey.clone(),
                reinforcement: pass.reinforcement,
            };
            let journey = inner
                .journeys
                .entry(key)
                .or_insert_with(|| JourneyStatus::new(pass.updated_at));
            journey.observed_at = journey.observed_at.max(pass.updated_at);
            let driven = matches!(
                pass.status,
                PassStatus::Driving | PassStatus::Arrived | PassStatus::Passed
            )
            .then(|| pass.journey.clone());
            journey.apply_prediction(pass);
            if let Some(journey) = driven {
                inner.lines.record(&journey);
            }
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
                    .map(|(key, journey)| (key.clone(), journey.clone()))
                    .collect(),
                messages: inner.messages.values().cloned().collect(),
            }
        };
        crate::fs_util::write_json_atomic(path, &checkpoint)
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
            for (key, journey) in checkpoint.journeys {
                inner.journeys.entry(key).or_insert(journey);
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
        let key = realtime_id.parse::<RealtimeTripId>().ok()?.on(date)?;
        self.read().journeys.get(&RunKey::planned(key)).cloned()
    }

    pub fn vehicle(&self, key: &VehicleKey) -> Option<VehicleStatus> {
        self.read().vehicles.get(key).cloned()
    }

    /// Vehicles with a known position inside the bounds.
    pub fn vehicles_in(&self, bounds: &Bounds) -> Vec<(VehicleKey, VehicleStatus)> {
        self.read()
            .vehicles
            .iter()
            .filter(|(_, vehicle)| {
                vehicle
                    .position
                    .is_some_and(|position| contains(bounds, position))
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

    /// How much is held in memory, for metrics.
    pub fn stats(&self) -> RealtimeStats {
        let inner = self.read();
        let mut paths = PathSize::default();
        for history in inner.history.values() {
            let path = history.path.size();
            paths.positions += path.positions;
            paths.corners += path.corners;
            paths.bytes += path.bytes;
        }
        // Trips share shapes.
        let shapes: HashMap<*const Line, usize> = inner
            .shapes
            .values()
            .flatten()
            .map(|shape| (Arc::as_ptr(shape), shape.vertex_count()))
            .collect();
        RealtimeStats {
            journeys: inner.journeys.len(),
            changed_journeys: inner.journeys.values().filter(|j| j.changed()).count(),
            predictions: inner.journeys.values().map(|j| j.predictions.len()).sum(),
            passages: inner.journeys.values().map(|j| j.passages.len()).sum(),
            vehicles: inner.vehicles.len(),
            train_positions: inner.train_positions.len(),
            estimates: [EstimateBasis::Live, EstimateBasis::Timetable].map(|basis| {
                let estimates = inner.estimates.values();
                estimates
                    .filter(|estimate| {
                        let estimated = estimate.live.estimated.as_ref();
                        estimated.is_some_and(|estimated| estimated.basis == basis)
                    })
                    .count()
            }),
            train_departures: inner.train_departures.len(),
            train_runs: inner.train_runs.len(),
            stop_messages: inner.messages.len(),
            history_vehicles: inner.history.len(),
            history_points: paths.positions,
            history_corners: paths.corners,
            history_bytes: paths.bytes,
            history_runs: inner.history.values().map(|h| h.runs.len()).sum(),
            shapes: shapes.len(),
            shape_vertices: shapes.values().sum(),
        }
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
        let mut guard = self.write();
        let inner = &mut *guard;
        let history = &inner.history;
        let place = |id: &VehicleId, reported: LatLon| {
            let history = history.get(id);
            history.and_then(History::place).unwrap_or(reported)
        };
        inner.vehicles.retain(|key, vehicle| {
            let keep = now.duration_since(vehicle.observed_at) < FORGET_VEHICLE_AFTER;
            let id = key.id();
            if !keep
                && let Some(last) = vehicle.position
                && !inner.estimates.contains_key(&id)
            {
                let last = place(&id, last);
                forgotten.push(LiveChange::Forgotten { id, last });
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
            let id = VehicleRef::Train(train.train_number).id();
            if !keep && !inner.estimates.contains_key(&id) {
                let last = place(&id, train.position);
                forgotten.push(LiveChange::Forgotten { id, last });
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
        inner.successors.prune(now);
        inner
            .lines
            .prune(service_day::local_date(now, &crate::dutch_time::zone()));
        inner.prune_shapes();
        // Predictions are for what is still to come; drop them from journeys
        // that went quiet.
        for journey in inner.journeys.values_mut() {
            if !journey.predictions.is_empty()
                && now.duration_since(journey.observed_at) > FORGET_PREDICTIONS_AFTER
            {
                journey.predictions = Vec::new();
            }
        }
        drop(guard);
        self.publish(forgotten);
    }
}

fn vehicle_position(key: &VehicleKey, vehicle: &VehicleStatus, position: LatLon) -> LivePosition {
    LivePosition {
        id: key.id(),
        latitude: position.lat,
        longitude: position.lon,
        bearing: vehicle.bearing,
        observed_at: vehicle.observed_at,
        mode: None,
        line: None,
        color: None,
        operator: None,
        trail: Vec::new(),
        via: Vec::new(),
        estimated: None,
    }
}

fn vehicle_run(vehicle: &VehicleStatus) -> Option<LiveRun> {
    // Reinforcements share their journey's route.
    vehicle
        .journey
        .as_ref()
        .map(|run| LiveRun::Journey(run.journey.clone()))
}

fn train_position(train: &TrainPosition) -> LivePosition {
    LivePosition {
        id: VehicleRef::Train(train.train_number).id(),
        latitude: train.position.lat,
        longitude: train.position.lon,
        bearing: train.heading,
        observed_at: train.timestamp,
        mode: None,
        line: None,
        color: None,
        operator: None,
        trail: Vec::new(),
        via: Vec::new(),
        estimated: None,
    }
}

impl Inner {
    /// Applies one report; returns the position change it caused, if any.
    fn apply_kv6(&mut self, event: Kv6Event) -> Option<LiveChange> {
        let key = RunKey {
            journey: event.journey.clone(),
            reinforcement: event.reinforcement,
        };
        let vehicle_key = event.vehicle_number.map(|number| VehicleKey {
            data_owner: event.journey.data_owner.clone(),
            number,
        });
        let outcome = |name: &str| {
            crate::metrics::KV6_REPORTS
                .get(&event.journey.data_owner)
                .get(name)
                .increment();
        };

        self.lines.record(&event.journey);
        let journey = self
            .journeys
            .entry(key.clone())
            .or_insert_with(|| JourneyStatus::new(event.timestamp));
        if journey.kv6_at.is_some_and(|at| event.timestamp < at) {
            outcome("older_than_journey");
            return None;
        }
        journey.kv6_at = Some(event.timestamp);
        journey.observed_at = journey.observed_at.max(event.timestamp);
        journey.last_kind = Some(event.kind);
        if event.punctuality.is_some() {
            journey.punctuality = event.punctuality;
        }
        if let Some(code) = &event.user_stop_code {
            let stop = StopVisit {
                code: code.clone(),
                visit: event.passage_sequence.unwrap_or(0),
            };
            journey.distance_since_last_stop = event.distance_since_last_stop;
            if matches!(
                event.kind,
                Kv6Kind::Arrival | Kv6Kind::OnStop | Kv6Kind::Departure
            ) {
                journey.record_passage(
                    stop.clone(),
                    event.kind,
                    event.timestamp,
                    event.punctuality,
                );
            }
            journey.last_stop = Some(stop);
        }
        if vehicle_key.is_some() {
            journey.vehicle.clone_from(&vehicle_key);
        }
        journey.progress = match event.kind {
            Kv6Kind::Init | Kv6Kind::Delay => journey.progress,
            Kv6Kind::End => TripProgress::Finished,
            // Arriving at or waiting at the first stop is not yet underway.
            Kv6Kind::Arrival | Kv6Kind::OnStop if journey.progress == TripProgress::NotStarted => {
                TripProgress::NotStarted
            }
            _ => TripProgress::Underway,
        };
        let punctuality = journey.punctuality;

        let Some(vehicle_key) = vehicle_key else {
            outcome("no_vehicle");
            return None;
        };
        let vehicle = self
            .vehicles
            .entry(vehicle_key.clone())
            .or_insert_with(|| VehicleStatus {
                journey: None,
                position: None,
                positioned_at: None,
                bearing: None,
                punctuality: None,
                last_kind: event.kind,
                observed_at: event.timestamp,
            });
        if event.timestamp < vehicle.observed_at {
            outcome("older_than_vehicle");
            return None;
        }
        outcome(if event.position.is_some() {
            "position"
        } else {
            "no_position"
        });
        let before = Fix::of_vehicle(vehicle);
        vehicle.observed_at = event.timestamp;
        vehicle.last_kind = event.kind;
        vehicle.punctuality = punctuality;
        vehicle.journey = (event.kind != Kv6Kind::End).then_some(key);
        if let Some(position) = event.position {
            vehicle.positioned_at = Some(event.timestamp);
            if let Some(previous) = vehicle.position
                && previous.distance(position) >= MIN_HEADING_DISTANCE_METRES
            {
                vehicle.bearing = Some(previous.heading(position));
            }
            if vehicle
                .position
                .is_none_or(|previous| previous.distance(position) >= MIN_HEADING_DISTANCE_METRES)
            {
                vehicle.position = Some(position);
            }
        }
        let after = Fix::of_vehicle(vehicle);
        let live = after.map(|fix| vehicle_position(&vehicle_key, vehicle, fix.position));
        let run = vehicle_run(vehicle);
        // Every report names its run, the last one (END) included.
        let ran = LiveRun::Journey(event.journey.clone());
        let id = vehicle_key.id();
        let estimated = event.position.and_then(|_| self.estimates.remove(&id));
        if self.estimates.contains_key(&id) {
            // The position is an old one: the estimate stands.
            self.history
                .entry(id)
                .or_default()
                .note_run(ran, event.timestamp);
            return None;
        }
        let before = before.filter(|_| estimated.is_none());
        let mut movement = self.track(id, ran, event.timestamp, before, after)?;
        if let Some(estimate) = estimated {
            movement.previous = Some(estimate.position());
        }
        Some(movement.publish(live?, run))
    }

    /// Notes a vehicle's report in its history: the run it names, and where
    /// it went if it moved. Returns `None` when subscribers need not hear of
    /// it, as it did not move or turn.
    fn track(
        &mut self,
        id: VehicleId,
        run: LiveRun,
        at: Timestamp,
        before: Option<Fix>,
        after: Option<Fix>,
    ) -> Option<Movement> {
        let shape = match self.shapes.get(&run) {
            Some(shape) => shape.clone(),
            None => {
                if let Some(wanted) = &self.wanted_shapes
                    && wanted.send(run.clone()).is_ok()
                {
                    self.shapes.insert(run.clone(), None);
                }
                None
            }
        };
        let history = self.history.entry(id).or_default();
        if let (Some(previous), LiveRun::Journey(next)) = (history.previous_journey(&run, at), &run)
        {
            self.successors.record(previous, next);
        }
        let previous = before.map(|before| history.place().unwrap_or(before.position));
        let mut via = Vec::new();
        if let Some(after) = after
            && before.is_none_or(|before| before.position != after.position)
        {
            via = history.remember(&run, shape.as_deref(), after.position, at);
        }
        history.note_run(run, at);
        let after = after.filter(|_| before != after)?;
        Some(Movement {
            previous,
            position: history.place().unwrap_or(after.position),
            via,
        })
    }

    /// Moves vehicles onto the new shapes of the runs they are on; returns
    /// the changes that makes.
    fn settle(&mut self, shapes: &HashMap<LiveRun, Arc<Line>>) -> Vec<LiveChange> {
        let vehicles = self.vehicles.iter().filter_map(|(key, vehicle)| {
            let live = vehicle_position(key, vehicle, vehicle.position?);
            Some((live, vehicle_run(vehicle)?))
        });
        let trains = self
            .train_positions
            .values()
            .map(|train| (train_position(train), LiveRun::Train(train.train_number)));
        let mut changes = Vec::new();
        for (live, run) in vehicles.chain(trains) {
            let Some(shape) = shapes.get(&run) else {
                continue;
            };
            let Some(history) = self.history.get_mut(&live.id) else {
                continue;
            };
            let previous = history.place();
            if history.path_run.as_ref() == Some(&run)
                && history.settle(&run, shape)
                && let Some(position) = history.place()
            {
                let movement = Movement {
                    previous,
                    position,
                    via: Vec::new(),
                };
                changes.push(movement.publish(live, Some(run)));
            }
        }
        changes
    }

    /// Lets go of the shapes of runs no vehicle is on any more, and of the
    /// runs without one, to ask again: the schedule may know them by now.
    fn prune_shapes(&mut self) {
        let journeys = self.vehicles.values().filter_map(vehicle_run);
        let trains = self.train_positions.keys().copied().map(LiveRun::Train);
        let driven: HashSet<LiveRun> = journeys.chain(trains).collect();
        self.shapes
            .retain(|run, shape| shape.is_some() && driven.contains(run));
    }

    fn apply_kv17(&mut self, mutation: Kv17Mutation) {
        let journey = self
            .journeys
            .entry(RunKey {
                journey: mutation.journey,
                reinforcement: mutation.reinforcement,
            })
            .or_insert_with(|| JourneyStatus::new(mutation.timestamp));
        journey.observed_at = journey.observed_at.max(mutation.timestamp);
        let stop = mutation.user_stop_code.map(|code| StopVisit {
            code,
            visit: mutation.passage_sequence,
        });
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

/// Where a vehicle is and which way it faces.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Fix {
    position: LatLon,
    bearing: Option<f64>,
}

impl Fix {
    fn of_vehicle(vehicle: &VehicleStatus) -> Option<Self> {
        Some(Self {
            position: vehicle.position?,
            bearing: vehicle.bearing,
        })
    }

    fn of_train(train: &TrainPosition) -> Self {
        Self {
            position: train.position,
            bearing: train.heading,
        }
    }
}

/// Stores `value` unless what is stored under `key` is newer; returns
/// whether it was stored. Reports can arrive out of order.
fn insert_if_newer<K: Eq + Hash, V>(
    map: &mut HashMap<K, V>,
    key: K,
    value: V,
    at: impl Fn(&V) -> Timestamp,
) -> bool {
    if map.get(&key).is_some_and(|known| at(known) > at(&value)) {
        return false;
    }
    map.insert(key, value);
    true
}

fn contains(bounds: &Bounds, position: LatLon) -> bool {
    bounds.contains(position.lat, position.lon)
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn rect(min_lat: f64, min_lon: f64, max_lat: f64, max_lon: f64) -> Bounds {
        Bounds {
            min_lat,
            min_lon,
            max_lat,
            max_lon,
        }
    }

    fn visit(code: &str, visit: u32) -> StopVisit {
        StopVisit {
            code: code.to_owned(),
            visit,
        }
    }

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
        position: Option<LatLon>,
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
    fn learns_which_journey_a_vehicle_runs_next() {
        let state = RealtimeState::new();
        let on = |number, kind, at: &str| Kv6Event {
            journey: journey(number),
            ..event(kind, at, None, Some(LatLon::new(52.37, 4.89)))
        };
        state.apply_kv6([
            on(31484, Kv6Kind::Departure, "2026-12-04T10:00:00Z"),
            on(31484, Kv6Kind::End, "2026-12-04T10:40:00Z"),
            on(31486, Kv6Kind::Init, "2026-12-04T10:45:00Z"),
            // A late report from the earlier journey, then the next one again:
            // neither makes the earlier journey follow the later one.
            on(31484, Kv6Kind::OnRoute, "2026-12-04T10:46:00Z"),
            on(31486, Kv6Kind::Departure, "2026-12-04T10:50:00Z"),
            // After a long break it is no longer the same stint of work.
            on(31490, Kv6Kind::Init, "2026-12-04T14:00:00Z"),
        ]);
        // The same weekday a week later.
        let friday = date(2026, 12, 11);
        assert_eq!(
            state.learned_successor("GVB:19:31484", friday).as_deref(),
            Some("GVB:19:31486")
        );
        assert_eq!(state.learned_successor("GVB:19:31486", friday), None);

        let path = std::env::temp_dir().join(format!("rovapi-successors-{}", std::process::id()));
        state.save_successors(&path).unwrap();
        let restored = RealtimeState::new();
        restored.load_successors(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            restored
                .learned_successor("GVB:19:31484", friday)
                .as_deref(),
            Some("GVB:19:31486")
        );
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
        let mut kept: Vec<_> = journey
            .predictions
            .iter()
            .map(|prediction| {
                (
                    prediction.order,
                    prediction.expected_arrival.unwrap().to_string(),
                )
            })
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [
                (1, "2026-12-04T10:10:00Z".to_owned()),
                (2, "2026-12-04T10:15:00Z".to_owned()),
                (3, "2026-12-04T10:20:00Z".to_owned()),
            ]
        );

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
        let first = journey.passage(&visit("A", 0)).unwrap();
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
        let next = journey.passage(&visit("B", 0)).unwrap();
        assert_eq!((next.arrival_delay, next.departed_at), (Some(60), None));
        let again = journey.passage(&visit("A", 1)).unwrap();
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
        assert_eq!(
            journey.last_stop.as_ref().map(|stop| stop.code.as_str()),
            Some("02174")
        );
        assert_eq!(journey.distance_since_last_stop, Some(240));

        // Arriving at the next stop names it without a distance.
        let mut arrival = event(Kv6Kind::Arrival, "2026-12-04T10:01:00Z", None, None);
        arrival.user_stop_code = Some("02175".to_owned());
        state.apply_kv6([arrival]);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(
            journey.last_stop.as_ref().map(|stop| stop.code.as_str()),
            Some("02175")
        );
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
                Some(LatLon::new(latitude, 5.0)),
            )]);
        }
        let history = state.vehicle_history(&id).unwrap();
        assert_eq!(history.positions.len(), HISTORY_POINTS + 10);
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
    fn trails_follow_the_shape_of_the_trip() {
        let state = RealtimeState::new();
        let mut wanted = state.wanted_shapes();
        let report = |at: &str, journey: u32, position: (f64, f64)| {
            let mut event = event(
                Kv6Kind::OnRoute,
                at,
                None,
                Some(LatLon::new(position.0, position.1)),
            );
            event.journey.journey_number = journey;
            let mut live = state.subscribe_live();
            state.apply_kv6([event]);
            let batch = live.try_recv().unwrap();
            let LiveChange::Moved { position, .. } = &batch[0] else {
                panic!("expected a move, got {batch:?}");
            };
            // The vehicle is where its trail ends.
            if let Some(end) = position.via.last() {
                assert_eq!((position.latitude, position.longitude), (end.0, end.1));
            }
            let via = position.via.iter();
            via.map(|point| (point.0, point.1, point.2.to_string()))
                .collect::<Vec<_>>()
        };
        // No shape is known at the first position; it is asked for once.
        assert_eq!(report("2026-12-04T10:00:00Z", 31484, (52.0, 5.0001)), []);
        let run = wanted.try_recv().unwrap();
        assert!(wanted.try_recv().is_err());
        // North, then east.
        let corners = [(52.0, 5.0), (52.002, 5.0), (52.002, 5.01)];
        let shape = Line::new(&corners.map(|(lat, lon)| LatLon::new(lat, lon))).unwrap();
        let mut live = state.subscribe_live();
        state.set_shapes([(run.clone(), Arc::new(shape))]);
        assert_eq!(state.runs_with_shapes(), std::slice::from_ref(&run));
        // The vehicle is moved onto it where it stands.
        let batch = live.try_recv().unwrap();
        let [LiveChange::Moved { position, .. }] = &batch[..] else {
            panic!("expected a move, got {batch:?}");
        };
        assert_eq!((position.latitude, position.longitude), (52.0, 5.0));

        let corner = |at: &str| (52.002, 5.0, at.to_owned());
        assert_eq!(
            report("2026-12-04T10:00:40Z", 31484, (52.0021, 5.00325)),
            [
                corner("2026-12-04T10:00:20Z"),
                (52.002, 5.00325, "2026-12-04T10:00:40Z".to_owned())
            ]
        );
        // On a detour, and on another trip, there is nothing to follow.
        assert_eq!(report("2026-12-04T10:00:50Z", 31484, (52.004, 5.004)), []);
        assert_eq!(report("2026-12-04T10:01:00Z", 31486, (52.002, 5.005)), []);

        let id = VehicleId::from("GVB:2090".to_owned());
        let path = state.vehicle_history(&id).unwrap().positions;
        let path: Vec<_> = path.iter().map(|point| (point.0, point.1)).collect();
        assert_eq!(
            path,
            [
                (52.0, 5.0),
                (52.002, 5.0),
                (52.002, 5.00325),
                (52.004, 5.004),
                (52.002, 5.005)
            ]
        );

        // Shapes go when their trip is over.
        assert_eq!(state.stats().shapes, 1);
        state.prune("2026-12-04T10:02:00Z".parse().unwrap());
        assert_eq!(state.stats().shapes, 0);
    }

    #[test]
    fn history_follows_the_vehicle_across_its_trips() {
        let state = RealtimeState::new();
        let mut first = event(
            Kv6Kind::OnRoute,
            "2026-12-04T10:00:00Z",
            None,
            Some(LatLon::new(52.0, 5.0)),
        );
        let mut end = event(
            Kv6Kind::End,
            "2026-12-04T10:30:00Z",
            None,
            Some(LatLon::new(52.01, 5.0)),
        );
        let mut next = event(
            Kv6Kind::Departure,
            "2026-12-04T10:40:00Z",
            None,
            Some(LatLon::new(52.01, 5.001)),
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
                LiveRun::Journey(journey) => (
                    journey.realtime_id().to_string(),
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
                    "GVB:19:31484".to_owned(),
                    "2026-12-04T10:00:00Z".to_owned(),
                    "2026-12-04T10:30:00Z".to_owned()
                ),
                (
                    "GVB:19:31486".to_owned(),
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
            Some(LatLon::new(52.0, 5.0)),
        )]);
        let batch = live.try_recv().unwrap();
        let [
            LiveChange::Moved {
                previous: None,
                position,
                run: Some(LiveRun::Journey(journey)),
            },
        ] = &batch[..]
        else {
            panic!("expected one move, got {batch:?}");
        };
        assert_eq!(position.id, "GVB:2090");
        assert_eq!((position.latitude, position.longitude), (52.0, 5.0));
        assert_eq!(
            (
                journey.realtime_id().to_string().as_str(),
                journey.operating_day
            ),
            ("GVB:19:31484", date(2026, 12, 4))
        );

        // Standing still is not news; moving is, with where it came from.
        state.apply_kv6([event(
            Kv6Kind::OnRoute,
            "2026-12-04T10:00:10Z",
            None,
            Some(LatLon::new(52.0, 5.0)),
        )]);
        assert!(live.try_recv().is_err());
        state.apply_kv6([event(
            Kv6Kind::OnRoute,
            "2026-12-04T10:00:20Z",
            None,
            Some(LatLon::new(52.001, 5.0)),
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
        assert_eq!(*previous, LatLon::new(52.0, 5.0));
        assert_eq!(position.bearing, Some(0.0));

        let bounds = rovapi_models::Bounds {
            min_lat: 51.9,
            min_lon: 4.9,
            max_lat: 52.1,
            max_lon: 5.1,
        };
        assert_eq!(state.live_positions(&bounds, 0, Timestamp::now()).len(), 1);

        state.prune("2026-12-04T11:00:00Z".parse().unwrap());
        let batch = live.try_recv().unwrap();
        assert_eq!(
            &batch[..],
            [LiveChange::Forgotten {
                id: VehicleId::from("GVB:2090".to_owned()),
                last: LatLon::new(52.001, 5.0)
            }]
        );
        assert!(
            state
                .live_positions(&bounds, 0, Timestamp::now())
                .is_empty()
        );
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
                Some(LatLon::new(52.37, 4.89)),
            ),
            event(
                Kv6Kind::OnRoute,
                "2026-12-04T10:06:00Z",
                Some(90),
                Some(LatLon::new(52.371, 4.89)),
            ),
            // Delivered late: must not roll the state back.
            event(
                Kv6Kind::Arrival,
                "2026-12-04T10:04:00Z",
                Some(10),
                Some(LatLon::new(52.0, 4.0)),
            ),
        ]);
        let status = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(status.punctuality, Some(90));
        assert_eq!(status.progress, TripProgress::Underway);
        let vehicle = state
            .vehicle(&VehicleKey {
                data_owner: "GVB".to_owned(),
                number: 2090,
            })
            .unwrap();
        assert_eq!(vehicle.position, Some(LatLon::new(52.371, 4.89)));
        assert_eq!(vehicle.bearing, Some(0.0));
        assert_eq!(state.vehicles_in(&rect(52.0, 4.0, 53.0, 5.0)).len(), 1);
        assert!(state.vehicles_in(&rect(51.0, 4.0, 52.0, 5.0)).is_empty());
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
            .vehicle(&VehicleKey {
                data_owner: "GVB".to_owned(),
                number: 2090,
            })
            .unwrap();
        assert_eq!(vehicle.journey, None);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(journey.progress, TripProgress::Finished);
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
        assert_eq!(journey.skipped, [visit("A", 0)]);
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
        assert_eq!(
            journey.last_stop.as_ref().map(|stop| stop.code.as_str()),
            Some("02174")
        );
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
        assert_eq!(journey.skipped, [visit("A", 0)]);
        assert_eq!(restored.active_stop_messages(now).len(), 1);
        // Vehicles are not checkpointed; they report again within seconds.
        assert_eq!(restored.counts().1, 0);
        // A missing checkpoint is not an error.
        RealtimeState::new().load_checkpoint(&path, now).unwrap();
    }
}
