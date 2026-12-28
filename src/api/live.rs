//! `/vehicles/live`: a WebSocket that pushes vehicle positions as soon as
//! they are received.
//!
//! The client sends [`LiveRequest::Subscribe`] with the bounds it shows, and
//! again whenever they change. Each subscribe is answered with a snapshot of
//! the vehicles inside, or with a trail that comes through the bounds; after
//! that the server sends updates when those or new ones move, and removals
//! for those that leave, trail included, or are forgotten. All messages are
//! JSON text frames.
//!
//! Positions carry their route's mode, line and colour, looked up once per
//! run and cached for every connection.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    extract::{
        State,
        ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade},
    },
    response::Response,
};
use jiff::{Timestamp, civil::Date};
use rovapi_models::{
    Bounds, LiveMessage, LivePosition, LiveRequest, MAX_TRAIL_SECONDS, Mode, RouteSummary,
    VehicleId, Waypoint,
};
use tokio::{sync::broadcast::error::RecvError, task::JoinHandle, time::timeout};
use tracing::{debug, warn};

use super::{INVALID_BOUNDS, run};
use crate::{
    AppState,
    error::ApiError,
    geo::{LatLon, Plane, line::needed},
    gtfs::service_day,
    metrics,
    realtime::{
        path::{MAX_STEP_METRES, last_inside},
        state::{LiveBatch, LiveChange, LiveRun, RealtimeState},
    },
};

/// Keeps idle connections alive through proxies, and notices dead peers.
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// A client that does not take a message within this time is disconnected.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// Runs whose route is remembered; older days are dropped beyond this.
const MAX_CACHED_RUNS: usize = 100_000;
/// Runs whose routes are looked up per schedule query.
const ROUTE_LOOKUP_CHUNK: usize = 200;
/// How long a snapshot waits for its vehicles' routes to be looked up.
const SNAPSHOT_ROUTE_WAIT: Duration = Duration::from_secs(2);

/// The steps told apart across the shorter side of the subscribed bounds.
/// Clients ask for twice the area's sides they show, and zoom in to half of
/// that before they ask again: then this is half a pixel on a side of 1000.
const DISTINCT_STEPS: f64 = 8_000.0;

type Located = (LivePosition, Option<LiveRun>);

pub(crate) async fn live(
    State(state): super::State,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    let realtime = Arc::clone(super::vehicles::realtime(&state)?);
    Ok(upgrade.on_upgrade(move |socket| serve(socket, state, realtime)))
}

/// What a connection does next.
enum Step {
    Snapshot,
    Changes(Vec<Located>, Vec<VehicleId>),
    Error(String),
    Idle,
}

async fn serve(socket: WebSocket, state: Arc<AppState>, realtime: Arc<RealtimeState>) {
    metrics::LIVE_CONNECTIONS.add(1);
    follow(socket, state, realtime).await;
    metrics::LIVE_CONNECTIONS.add(-1);
}

async fn follow(mut socket: WebSocket, state: Arc<AppState>, realtime: Arc<RealtimeState>) {
    let mut changes = realtime.subscribe_live();
    let mut view: Option<View> = None;
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.tick().await;
    // Route lookups a snapshot went out without; another follows when done.
    let mut pending: Option<JoinHandle<()>> = None;
    'connection: loop {
        let step = tokio::select! {
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) => match parse(&text) {
                    Ok(LiveRequest::Subscribe { bounds, trail_seconds }) => {
                        // Changes from before the snapshot are in it already.
                        changes = changes.resubscribe();
                        view = Some(View::new(bounds, trail_seconds));
                        Step::Snapshot
                    }
                    Err(message) => Step::Error(message),
                },
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                Some(Ok(_)) => Step::Idle,
            },
            batch = changes.recv() => match (batch, &mut view) {
                (Ok(batch), Some(view)) => {
                    let (updates, removals) = view.filter(&batch);
                    Step::Changes(updates, removals)
                }
                (Ok(_), None) => Step::Idle,
                (Err(RecvError::Lagged(skipped)), _) => {
                    debug!(skipped, "live client fell behind; sending a snapshot");
                    changes = changes.resubscribe();
                    Step::Snapshot
                }
                (Err(RecvError::Closed), _) => break,
            },
            _ = async { pending.as_mut().expect("checked").await }, if pending.is_some() => {
                pending = None;
                Step::Snapshot
            }
            _ = ping.tick() => {
                if !send(&mut socket, Message::Ping(Default::default())).await {
                    break;
                }
                Step::Idle
            }
        };
        let mut replies = Vec::new();
        match step {
            Step::Snapshot => {
                if let Some(view) = &mut view {
                    let (vehicles, lookup) =
                        snapshot(&state, &realtime, &view.bounds, view.trail_seconds).await;
                    view.show(&vehicles);
                    pending = lookup;
                    replies.push(LiveMessage::Snapshot { vehicles });
                }
            }
            Step::Changes(updates, removals) => {
                if !updates.is_empty() {
                    let vehicles = enrich(&state, updates).await;
                    replies.push(LiveMessage::Update { vehicles });
                }
                if !removals.is_empty() {
                    replies.push(LiveMessage::Remove { ids: removals });
                }
            }
            Step::Error(message) => replies.push(LiveMessage::Error { message }),
            Step::Idle => {}
        }
        for reply in replies {
            let text = serde_json::to_string(&reply).expect("live messages serialize");
            if !send(&mut socket, Message::Text(Utf8Bytes::from(text))).await {
                break 'connection;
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
    let LiveRequest::Subscribe {
        bounds,
        trail_seconds,
    } = &request;
    if !bounds.is_valid() {
        return Err(INVALID_BOUNDS.to_owned());
    }
    if *trail_seconds > MAX_TRAIL_SECONDS {
        return Err(format!("trail_seconds must be at most {MAX_TRAIL_SECONDS}"));
    }
    Ok(request)
}

/// What a client is subscribed to, and which vehicles it has.
struct View {
    bounds: Bounds,
    trail_seconds: u32,
    /// When each vehicle was last inside the bounds, in Unix seconds. Its
    /// trail comes through them for `trail_seconds` after that.
    shown: HashMap<VehicleId, i64>,
}

impl View {
    fn new(bounds: Bounds, trail_seconds: u32) -> Self {
        Self {
            bounds,
            trail_seconds,
            shown: HashMap::new(),
        }
    }

    /// Notes which vehicles the client has from now on.
    fn show(&mut self, vehicles: &[LivePosition]) {
        self.shown = vehicles
            .iter()
            .filter_map(|vehicle| {
                let at = if self.bounds.contains(vehicle.latitude, vehicle.longitude) {
                    vehicle.observed_at.as_second()
                } else {
                    last_inside(&vehicle.trail, &self.bounds)?
                };
                Some((vehicle.id.clone(), at))
            })
            .collect();
    }

    /// What the client should hear about a batch: the vehicles that moved
    /// and are inside or have a trail there, and those that no longer do.
    fn filter(&mut self, batch: &LiveBatch) -> (Vec<Located>, Vec<VehicleId>) {
        let mut updates = Vec::new();
        let mut removals = Vec::new();
        for change in batch.iter() {
            match change {
                LiveChange::Moved {
                    previous,
                    position,
                    run,
                } => {
                    if self.follow(*previous, position) {
                        let mut position = (**position).clone();
                        if self.trail_seconds == 0 {
                            position.via.clear();
                        }
                        updates.push((position, run.clone()));
                    } else if self.shown.remove(&position.id).is_some() {
                        removals.push(position.id.clone());
                    }
                }
                LiveChange::Forgotten { id, .. } => {
                    if self.shown.remove(id).is_some() {
                        removals.push(id.clone());
                    }
                }
            }
        }
        (updates, removals)
    }

    /// Whether a vehicle that moved is to be seen, itself or its trail.
    fn follow(&mut self, previous: Option<LatLon>, position: &LivePosition) -> bool {
        let at = position.observed_at.as_second();
        if self.bounds.contains(position.latitude, position.longitude) {
            self.shown.insert(position.id.clone(), at);
            return true;
        }
        let now = LatLon::new(position.latitude, position.longitude);
        // After a jump its trail starts over.
        let jumped = position.via.is_empty()
            && previous.is_none_or(|previous| previous.distance(now) > MAX_STEP_METRES);
        if self.trail_seconds == 0 || jumped {
            return false;
        }
        let start = previous.map(|start| (start.lat, start.lon));
        let steps = start
            .into_iter()
            .chain(position.via.iter().map(|point| (point.0, point.1)))
            .chain([(now.lat, now.lon)])
            .collect::<Vec<_>>();
        let came_through = steps
            .array_windows()
            .any(|&[from, to]| Bounds::spanning(from, to).overlaps(&self.bounds));
        if came_through {
            self.shown.insert(position.id.clone(), at);
            return true;
        }
        self.shown
            .get(&position.id)
            .is_some_and(|last| at - last < i64::from(self.trail_seconds))
    }
}

/// Fills in each position's route details, looking up unknown routes.
async fn enrich(state: &AppState, positions: Vec<Located>) -> Vec<LivePosition> {
    let routes = state
        .live_routes
        .resolve(state, positions.iter().filter_map(|(_, run)| run.as_ref()))
        .await;
    with_routes(positions, &routes)
}

/// A snapshot of the vehicles in `bounds`, or with a trail there. Looking up the routes of a whole
/// viewport can be slow when the schedule's pages are out of memory, so the
/// snapshot waits for that only briefly: past [`SNAPSHOT_ROUTE_WAIT`] it goes
/// out with the routes known, and the returned task finishes the lookup, after
/// which the caller sends a fresh snapshot.
async fn snapshot(
    state: &Arc<AppState>,
    realtime: &RealtimeState,
    bounds: &Bounds,
    trail_seconds: u32,
) -> (Vec<LivePosition>, Option<JoinHandle<()>>) {
    let mut positions = realtime.live_positions(bounds, trail_seconds, Timestamp::now());
    let tolerance = visible_metres(bounds);
    for (vehicle, _) in &mut positions {
        thin(&mut vehicle.trail, tolerance);
    }
    let runs: Vec<LiveRun> = positions
        .iter()
        .filter_map(|(_, run)| run.clone())
        .collect();
    let mut lookup = {
        let state = Arc::clone(state);
        tokio::spawn(async move { state.live_routes.look_up(&state, runs.iter()).await })
    };
    let finished = timeout(SNAPSHOT_ROUTE_WAIT, &mut lookup).await.is_ok();
    if !finished {
        metrics::LIVE_EARLY_SNAPSHOTS.increment();
    }
    let routes = state
        .live_routes
        .known(state, positions.iter().filter_map(|(_, run)| run.as_ref()));
    (
        with_routes(positions, &routes),
        (!finished).then_some(lookup),
    )
}

/// The least distance that can be told apart on a map of `bounds`.
fn visible_metres(bounds: &Bounds) -> f64 {
    let south_west = LatLon::new(bounds.min_lat, bounds.min_lon);
    let height = south_west.distance(LatLon::new(bounds.max_lat, bounds.min_lon));
    let width = south_west.distance(LatLon::new(bounds.min_lat, bounds.max_lon));
    height.min(width) / DISTINCT_STEPS
}

/// Leaves out the points of a trail that move it by less than `tolerance`
/// metres.
fn thin(trail: &mut Vec<Waypoint>, tolerance: f64) {
    let Some(first) = trail.first() else {
        return;
    };
    let plane = Plane::at(LatLon::new(first.0, first.1));
    let points: Vec<_> = trail
        .iter()
        .map(|point| plane.project(LatLon::new(point.0, point.1)))
        .collect();
    let mut needed = needed(&points, tolerance).into_iter();
    trail.retain(|_| needed.next() == Some(true));
}

fn with_routes(positions: Vec<Located>, routes: &HashMap<LiveRun, LiveRoute>) -> Vec<LivePosition> {
    positions
        .into_iter()
        .map(|(mut position, run)| {
            match run.as_ref().and_then(|run| routes.get(run)) {
                Some(route) => {
                    position.mode = Some(route.mode);
                    position.line.clone_from(&route.line);
                    position.color.clone_from(&route.color);
                    position.operator.clone_from(&route.operator);
                }
                None if matches!(run, Some(LiveRun::Train(_))) => position.mode = Some(Mode::Rail),
                None => {}
            }
            position
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
struct LiveRoute {
    mode: Mode,
    line: Option<String>,
    color: Option<String>,
    operator: Option<String>,
}

impl From<RouteSummary> for LiveRoute {
    fn from(route: RouteSummary) -> Self {
        Self {
            mode: route.mode,
            line: route.short_name,
            color: route.color,
            operator: route.agency_id.map(|agency| agency.brand().to_owned()),
        }
    }
}

/// Runs to look up, each with the scheduled (realtime ID, service date)
/// keys it may be, for one schedule generation.
struct Candidates<'a> {
    generation: u64,
    today: Date,
    runs: Vec<(&'a LiveRun, Vec<(String, Date)>)>,
}

/// The route of each run seen on the live stream, shared by all
/// connections and forgotten when the schedule changes.
#[derive(Debug, Default)]
pub(crate) struct LiveRoutes {
    inner: Mutex<RouteCache>,
}

#[derive(Debug, Default)]
struct RouteCache {
    generation: u64,
    /// `None` for runs that are not in the schedule.
    routes: HashMap<(String, Date), Option<LiveRoute>>,
}

impl LiveRoutes {
    /// How many runs' routes are remembered.
    pub(crate) fn len(&self) -> usize {
        self.lock().routes.len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RouteCache> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The routes of `runs` that are known, looking up those that are not.
    async fn resolve<'a>(
        &self,
        state: &AppState,
        runs: impl Iterator<Item = &'a LiveRun> + Clone,
    ) -> HashMap<LiveRun, LiveRoute> {
        self.look_up(state, runs.clone()).await;
        self.known(state, runs)
    }

    /// What to look `runs` up by; `None` without a schedule.
    fn candidates<'a>(
        &self,
        state: &AppState,
        runs: impl Iterator<Item = &'a LiveRun>,
    ) -> Option<Candidates<'a>> {
        let schedule = state.schedule().ok()?;
        let generation = state.schedule_generation();
        let running = service_day::dates_running_at(Timestamp::now(), schedule.timezone());
        let runs: HashSet<&LiveRun> = runs.collect();
        let candidates = runs
            .into_iter()
            .map(|run| (run, run.schedule_keys(running)))
            .collect();
        Some(Candidates {
            generation,
            today: running[0],
            runs: candidates,
        })
    }

    /// Looks up the routes of the runs not yet known.
    async fn look_up<'a>(&self, state: &AppState, runs: impl Iterator<Item = &'a LiveRun>) {
        let Some(Candidates {
            generation,
            today,
            runs: candidates,
        }) = self.candidates(state, runs)
        else {
            return;
        };
        let missing: Vec<(String, Date)> = {
            let mut cache = self.lock();
            if cache.generation != generation {
                cache.routes.clear();
                cache.generation = generation;
            }
            let missing: HashSet<&(String, Date)> = candidates
                .iter()
                .flat_map(|(_, keys)| keys)
                .filter(|key| !cache.routes.contains_key(*key))
                .collect();
            missing.into_iter().cloned().collect()
        };
        // In chunks, each cached as it comes: when the schedule is slow (its
        // pages pushed out of memory), what was found is kept, and a failed
        // chunk stops the rest rather than retrying them all on every batch.
        for chunk in missing.chunks(ROUTE_LOOKUP_CHUNK) {
            let query = chunk.to_vec();
            match run(state, move |store, _| store.routes_by_realtime_id(&query)).await {
                Ok(mut found) => {
                    let mut cache = self.lock();
                    if cache.generation != generation {
                        break;
                    }
                    if cache.routes.len() > MAX_CACHED_RUNS {
                        let oldest = today.yesterday().unwrap_or(today);
                        cache.routes.retain(|(_, date), _| *date >= oldest);
                    }
                    for key in chunk {
                        let route = found.remove(key).map(Into::into);
                        cache.routes.insert(key.clone(), route);
                    }
                }
                Err(error) => {
                    warn!(?error, "could not look up the routes of live vehicles");
                    break;
                }
            }
        }
    }

    /// The routes of `runs` known so far, without looking any up.
    fn known<'a>(
        &self,
        state: &AppState,
        runs: impl Iterator<Item = &'a LiveRun>,
    ) -> HashMap<LiveRun, LiveRoute> {
        let Some(Candidates {
            generation,
            runs: candidates,
            ..
        }) = self.candidates(state, runs)
        else {
            return HashMap::new();
        };
        let cache = self.lock();
        if cache.generation != generation {
            return HashMap::new();
        }
        candidates
            .into_iter()
            .filter_map(|(run, keys)| {
                let route = keys
                    .iter()
                    .find_map(|key| cache.routes.get(key).cloned().flatten())?;
                Some((run.clone(), route))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(id: &str, previous: Option<(f64, f64)>, now: (f64, f64)) -> LiveChange {
        LiveChange::Moved {
            previous: previous.map(|(lat, lon)| LatLon::new(lat, lon)),
            position: Box::new(LivePosition {
                id: VehicleId::from(id.to_owned()),
                latitude: now.0,
                longitude: now.1,
                bearing: None,
                observed_at: "2026-12-04T10:00:00Z".parse().unwrap(),
                mode: None,
                line: None,
                color: None,
                operator: None,
                trail: Vec::new(),
                via: Vec::new(),
                estimated: None,
            }),
            run: None,
        }
    }

    #[test]
    fn subscribers_hear_about_vehicles_inside_and_leaving_their_bounds() {
        let mut view = view(0);
        let batch: LiveBatch = vec![
            moved("A:1", None, (52.1, 5.1)),
            moved("A:2", Some((52.1, 5.1)), (52.3, 5.1)),
            moved("A:3", Some((52.3, 5.3)), (52.4, 5.3)),
            moved("A:4", Some((52.3, 5.1)), (52.19, 5.1)),
            LiveChange::Forgotten {
                id: VehicleId::from("A:5".to_owned()),
                last: LatLon::new(52.1, 5.1),
            },
            LiveChange::Forgotten {
                id: VehicleId::from("A:6".to_owned()),
                last: LatLon::new(50.0, 5.1),
            },
        ]
        .into();
        for id in ["A:2", "A:5"] {
            view.shown.insert(VehicleId::from(id.to_owned()), 0);
        }
        let (updates, removals) = view.filter(&batch);
        let updated: Vec<_> = updates
            .iter()
            .map(|(vehicle, _)| vehicle.id.as_str())
            .collect();
        assert_eq!(updated, ["A:1", "A:4"]);
        assert_eq!(removals, ["A:2", "A:5"]);
        let (updates, removals) = view.filter(&vec![moved("A:3", None, (40.0, 5.0))].into());
        assert!(updates.is_empty() && removals.is_empty());
    }

    /// Of 52 to 52.2 degrees north and 5 to 5.2 east.
    fn view(trail_seconds: u32) -> View {
        View::new(Bounds::spanning((52.0, 5.0), (52.2, 5.2)), trail_seconds)
    }

    #[test]
    fn vehicles_stay_until_their_trail_has_left() {
        let mut view = view(60);
        // Whether an update, a removal or nothing follows from a step.
        let mut step = |second: i64, previous: (f64, f64), now: (f64, f64)| {
            let mut change = moved("A:1", Some(previous), now);
            if let LiveChange::Moved { position, .. } = &mut change {
                position.observed_at = Timestamp::from_second(1_796_378_400 + second).unwrap();
            }
            let (updates, removals) = view.filter(&vec![change].into());
            (updates.len(), removals.len())
        };
        // Passing by.
        assert_eq!(step(0, (52.21, 4.99), (52.205, 4.99)), (0, 0));
        // Through a corner, from outside to outside.
        assert_eq!(step(10, (52.205, 5.195), (52.195, 5.205)), (1, 0));
        assert_eq!(step(40, (52.195, 5.205), (52.195, 5.21)), (1, 0));
        assert_eq!(step(69, (52.195, 5.21), (52.195, 5.22)), (1, 0));
        assert_eq!(step(70, (52.195, 5.22), (52.195, 5.23)), (0, 1));
        assert_eq!(step(80, (52.195, 5.23), (52.195, 5.24)), (0, 0));
        // A jump leaves no trail.
        assert_eq!(step(90, (52.1, 5.1), (52.1, 5.1)), (1, 0));
        assert_eq!(step(95, (52.1, 5.1), (52.1, 5.3)), (0, 1));
    }

    #[test]
    fn trails_lose_only_what_cannot_be_seen() {
        let bounds = Bounds {
            min_lat: 52.0,
            min_lon: 5.0,
            max_lat: 52.72,
            max_lon: 7.0,
        };
        let tolerance = visible_metres(&bounds);
        assert!((tolerance - 10.0).abs() < 0.1, "{tolerance}");
        let at = "2026-12-04T10:00:00Z".parse().unwrap();
        // A wobble of 7 m, then a corner of 700 m.
        let mut trail = [(52.1, 5.1), (52.11, 5.1001), (52.12, 5.1), (52.12, 5.11)]
            .map(|(latitude, longitude)| Waypoint(latitude, longitude, at))
            .to_vec();
        let whole = trail.clone();
        thin(&mut trail, tolerance);
        assert_eq!(trail, [whole[0], whole[2], whole[3]]);
        thin(&mut trail, 1.0e6);
        assert_eq!(trail, [whole[0], whole[3]]);
        thin(&mut Vec::new(), tolerance);
    }

    #[test]
    fn requests_need_sensible_bounds() {
        let request = r#"{"type":"subscribe","bounds":{"min_lat":52.0,"min_lon":5.0,"max_lat":52.2,"max_lon":5.2}}"#;
        assert!(parse(request).is_ok());
        assert!(parse(&request.replace("52.2", "51.0")).is_err());
        assert!(parse(&request.replace("5.2", "500.0")).is_err());
        assert!(parse(r#"{"type":"teleport"}"#).is_err());
    }

    #[test]
    fn trains_may_be_on_yesterdays_run() {
        let today = jiff::civil::date(2026, 12, 5);
        assert_eq!(
            LiveRun::Train(3052).schedule_keys([today, jiff::civil::date(2026, 12, 4)]),
            [
                ("IFF:3052".to_owned(), today),
                ("IFF:3052".to_owned(), jiff::civil::date(2026, 12, 4)),
            ]
        );
    }
}
