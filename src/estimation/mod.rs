//! Estimates where vehicles are that do not report their position, such as
//! Arriva's trains and Rotterdam's metros: on the shape of their trip,
//! between the stops they should be between by their live times, or by the
//! timetable where there are none.
//!
//! Every minute the trips running are read from the schedule, every
//! [`REFRESH`] what is known about those without a position, and every
//! [`TICK`] each moves on from where it was. The estimates go to the realtime
//! state, which publishes them along with reported positions.
//!
//! A trip without any live data may well not run. Left out are those that
//! only run when booked, those of lines that should report but have not for
//! weeks, and those that another operator's vehicle reports to be running.

mod motion;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Weak},
    time::Duration,
};

use jiff::{SignedDuration, Timestamp, civil::Date};
use rovapi_models::{
    CallRealtime, CallStatus, EstimateBasis, Estimated, EstimatedCall, LivePosition, Mode, StopId,
    VehicleId,
};

use self::motion::{Motion, PlannedCall, Profile};
use crate::{
    AppState,
    api::realtime::{CallRef, RealtimeLookup, TripRun},
    geo::{LatLon, Line, line::Stretch},
    gtfs::service_day::{self, ServiceDay},
    realtime::{
        RealtimeTripId, VehicleKey, VehicleRef,
        estimates::{Estimate, EstimatedMove, Tracking, named_run, trip_vehicle_id},
        progress::CallTimes,
        state::{RealtimeState, STALE_AFTER},
    },
    storage::{RunningCall, RunningTrip, SqliteReader, SqliteStore, StorageError},
};

const TICK: Duration = Duration::from_secs(5);
/// How often live times are read again.
const REFRESH: SignedDuration = SignedDuration::from_secs(15);
/// How often the trips running are read again.
const RELOAD: SignedDuration = SignedDuration::from_secs(60);
/// Vehicles are at their first stop this long before they leave it, and at
/// their last one this long after they arrive.
const STAY_SECONDS: f64 = 60.0;
/// Trips are followed when up to this late.
const MAX_DELAY_SECONDS: u32 = 60 * 60;
/// Vehicles of lines that report get this long to do so after they leave.
const REPORT_GRACE_SECONDS: i64 = 120;
/// Vehicles that report, but not where they are, are lost after this long
/// without a word. Trains are not: their times change around stations only.
const LOST_AFTER: SignedDuration = SignedDuration::from_mins(15);
/// Trips read per query, to let other queries in between.
const BATCH: usize = 100;
/// How far from its shape a vehicle's last reported position can be to go
/// on from there.
const RESUME_REACH_METRES: f64 = 75.0;
/// How far apart the platforms can be where two operators have the same trip
/// begin or end.
const TWIN_REACH_METRES: f64 = 300.0;
/// How long a last reported position is of use for that.
const RESUME_WITHIN: SignedDuration = SignedDuration::from_mins(30);

/// A trip and its service date.
type Key = (String, Date);

/// Estimates positions for `realtime` until the process ends.
pub async fn run(state: AppState, realtime: Arc<RealtimeState>) {
    let mut estimator = Estimator::default();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        let now = Timestamp::now();
        if let Ok(schedule) = state.schedule()
            && let Err(error) = estimator.update(&schedule, &realtime, now).await
        {
            tracing::warn!(%error, "could not read the trips to estimate positions for");
        }
        estimator.advance(&realtime, now);
    }
}

#[derive(Default)]
struct Estimator {
    schedule: std::path::PathBuf,
    reloaded_at: Option<Timestamp>,
    refreshed_at: Option<Timestamp>,
    /// In a fixed order: of coupled trains with the same number, the first is
    /// placed.
    trips: BTreeMap<Key, Trip>,
    shapes: HashMap<i64, Weak<Line>>,
    /// The estimates handed over last.
    placed: HashSet<VehicleId>,
}

/// A trip that should be running now.
struct Trip {
    running: RunningTrip,
    day: ServiceDay,
    calls: Arc<Vec<RunningCall>>,
    line: Option<Arc<Line>>,
    /// How its vehicle is to be estimated; `None` when it is not.
    plan: Option<Plan>,
    motion: Option<Motion>,
}

struct Plan {
    calls: Vec<PlannedCall>,
    /// For each of those, the call of the trip it is.
    stops: Vec<usize>,
    /// For each of those, the number the train has there.
    train_numbers: Vec<Option<u32>>,
    vehicle: Option<VehicleKey>,
    /// Where the vehicle last reported being.
    last: Option<(LatLon, Timestamp)>,
    basis: EstimateBasis,
    delay_seconds: Option<i32>,
    reported_at: Option<Timestamp>,
}

/// Trips by what the same one has in common in the timetables of two
/// operators: its line and departure, and about where it begins and ends.
/// The operators each use their own journey numbers and platforms.
#[derive(Default)]
struct Twins(HashMap<TwinKey, Vec<Twin>>);

/// Line, service date and departure.
type TwinKey = (String, Date, u32);
/// Operator, and where it begins and ends.
type Twin = (Option<String>, [LatLon; 2]);

impl Twins {
    fn key(trip: &RunningTrip, date: Date) -> Option<TwinKey> {
        Some((trip.line.clone()?, date, trip.first_departure))
    }

    fn operator(trip: &RunningTrip) -> Option<&str> {
        Some(trip.realtime_id.as_deref()?.split_once(':')?.0)
    }

    fn add(&mut self, trip: &RunningTrip, date: Date) {
        if let (Some(key), Some(ends)) = (Self::key(trip, date), trip.ends) {
            let operator = Self::operator(trip).map(ToOwned::to_owned);
            self.0.entry(key).or_default().push((operator, ends));
        }
    }

    /// Whether another operator's trip in here is the same as `trip`.
    fn contains(&self, trip: &RunningTrip, date: Date) -> bool {
        let Some(ends) = trip.ends else {
            return false;
        };
        Self::key(trip, date)
            .and_then(|key| self.0.get(&key))
            .is_some_and(|twins| {
                twins.iter().any(|(operator, others)| {
                    operator.as_deref() != Self::operator(trip)
                        && ends
                            .iter()
                            .zip(others)
                            .all(|(end, other)| end.distance(*other) < TWIN_REACH_METRES)
                })
            })
    }
}

/// What to read about a trip.
struct Wanted {
    key: Key,
    row: i64,
    realtime_id: Option<String>,
    day: ServiceDay,
    vehicle: Option<VehicleKey>,
    last: Option<(LatLon, Timestamp)>,
    /// The last report, for a followed journey.
    reported_at: Option<Timestamp>,
    /// Absent when still to be read.
    calls: Option<Arc<Vec<RunningCall>>>,
    /// The shape to read.
    shape: Option<i64>,
}

/// What was read about it.
struct Read {
    wanted: Wanted,
    calls: Arc<Vec<RunningCall>>,
    live: Vec<Option<CallRealtime>>,
    train_numbers: Vec<Option<u32>>,
    line: Option<Arc<Line>>,
}

fn due(last: Option<Timestamp>, every: SignedDuration, now: Timestamp) -> bool {
    last.is_none_or(|last| now.duration_since(last) >= every)
}

fn seconds(at: Timestamp) -> f64 {
    at.as_millisecond() as f64 / 1000.0
}

fn timestamp(seconds: f64) -> Timestamp {
    Timestamp::from_second(seconds.round() as i64).unwrap_or(Timestamp::UNIX_EPOCH)
}

impl Estimator {
    async fn update(
        &mut self,
        schedule: &SqliteReader,
        realtime: &Arc<RealtimeState>,
        now: Timestamp,
    ) -> Result<(), StorageError> {
        if self.schedule != schedule.path() {
            schedule.path().clone_into(&mut self.schedule);
            self.trips.clear();
            self.shapes.clear();
            self.reloaded_at = None;
        }
        let reload = due(self.reloaded_at, RELOAD, now);
        if reload {
            self.reload(schedule, now).await?;
            self.reloaded_at = Some(now);
        }
        if reload || due(self.refreshed_at, REFRESH, now) {
            self.refresh(schedule, realtime, now).await?;
            self.refreshed_at = Some(now);
        }
        Ok(())
    }

    /// Reads which trips are running, keeping those already followed.
    async fn reload(
        &mut self,
        schedule: &SqliteReader,
        now: Timestamp,
    ) -> Result<(), StorageError> {
        let timezone = schedule.timezone().clone();
        let mut known = std::mem::take(&mut self.trips);
        for date in service_day::dates_running_at(now, &timezone) {
            let day = ServiceDay::new(date, &timezone);
            let Ok(second) = u32::try_from(day.seconds_until(now)) else {
                continue;
            };
            let from = second.saturating_sub(MAX_DELAY_SECONDS);
            let until = second + STAY_SECONDS as u32 + RELOAD.as_secs() as u32;
            let running = schedule
                .run(move |store| store.running_trips(date, from, until))
                .await?;
            for running in running {
                let key = (running.id.clone(), date);
                let trip = known.remove(&key).unwrap_or_else(|| Trip {
                    running,
                    day,
                    calls: Arc::default(),
                    line: None,
                    plan: None,
                    motion: None,
                });
                self.trips.insert(key, trip);
            }
        }
        self.shapes.retain(|_, shape| shape.strong_count() > 0);
        Ok(())
    }

    /// Reads what is known now about the trips whose vehicles do not report
    /// their position, and plans those.
    async fn refresh(
        &mut self,
        schedule: &SqliteReader,
        realtime: &Arc<RealtimeState>,
        now: Timestamp,
    ) -> Result<(), StorageError> {
        let mut wanted = self.choose(realtime, now);
        while !wanted.is_empty() {
            let batch = wanted.split_off(wanted.len().saturating_sub(BATCH));
            let realtime = Arc::clone(realtime);
            let read = schedule
                .run(move |store| read(store, &realtime, batch))
                .await?;
            for mut read in read {
                if let (Some(shape), Some(line)) = (read.wanted.shape, &mut read.line) {
                    // Trips share shapes.
                    match self.shapes.get(&shape).and_then(Weak::upgrade) {
                        Some(known) => *line = known,
                        None => {
                            self.shapes.insert(shape, Arc::downgrade(line));
                        }
                    }
                }
                if let Some(trip) = self.trips.get_mut(&read.wanted.key) {
                    trip.take(read, now);
                }
            }
        }
        Ok(())
    }

    /// Which trips to estimate; the plans of the others are dropped.
    fn choose(&mut self, realtime: &RealtimeState, now: Timestamp) -> Vec<Wanted> {
        let tracked: Vec<(Key, Tracking)> = self
            .trips
            .iter()
            .map(|(key, trip)| (key.clone(), trip.tracking(realtime, key.1, now)))
            .collect();
        // Trips shown, or known to run or not, that others may be copies of.
        let mut known = Twins::default();
        for (key, tracking) in &tracked {
            if *tracking != Tracking::Silent {
                known.add(&self.trips[key].running, key.1);
            }
        }
        let mut wanted = Vec::new();
        for (key, tracking) in tracked {
            let trip = self.trips.get_mut(&key).expect("listed from it");
            let (vehicle, last, reported_at) = match tracking {
                Tracking::Followed {
                    vehicle,
                    last,
                    reported_at,
                } if now.duration_since(reported_at) < LOST_AFTER => {
                    (vehicle, last, Some(reported_at))
                }
                Tracking::Silent
                    if trip.may_run_silently(realtime, key.1, now)
                        && !known.contains(&trip.running, key.1) =>
                {
                    known.add(&trip.running, key.1);
                    let last = trip.train_fix(realtime);
                    (None, last, None)
                }
                _ => {
                    trip.plan = None;
                    trip.motion = None;
                    continue;
                }
            };
            let new = trip.calls.is_empty();
            let line = trip
                .running
                .shape
                .and_then(|shape| self.shapes.get(&shape)?.upgrade());
            if new && line.is_some() {
                trip.line = line;
            }
            wanted.push(Wanted {
                row: trip.running.row,
                realtime_id: trip.running.realtime_id.clone(),
                day: trip.day,
                vehicle,
                last,
                reported_at,
                calls: (!new).then(|| Arc::clone(&trip.calls)),
                shape: trip.running.shape.filter(|_| trip.line.is_none()),
                key,
            });
        }
        wanted
    }

    /// Moves every estimated vehicle on to `now`, and hands the estimates to
    /// `realtime`.
    fn advance(&mut self, realtime: &RealtimeState, now: Timestamp) {
        let mut moves = Vec::new();
        let mut placed = HashSet::new();
        for ((trip_id, date), trip) in &mut self.trips {
            if let Some(moved) = trip.advance(trip_id, *date, now)
                && placed.insert(moved.estimate.live.id.clone())
            {
                moves.push(moved);
            }
        }
        let ended: Vec<VehicleId> = self.placed.difference(&placed).cloned().collect();
        self.placed = placed;
        realtime.place_estimates(moves, &ended);
    }
}

impl Trip {
    /// The train numbers it runs under, for trains.
    fn numbers(&self) -> Vec<u32> {
        let own = self.running.realtime_id.as_deref().and_then(named_run);
        match own {
            Some(RealtimeTripId::Train(number)) => {
                let mut numbers = self.running.train_numbers.clone();
                numbers.push(number);
                numbers
            }
            _ => Vec::new(),
        }
    }

    /// Where the train was last, when it is one.
    fn train_fix(&self, realtime: &RealtimeState) -> Option<(LatLon, Timestamp)> {
        self.numbers()
            .into_iter()
            .filter_map(|number| realtime.train_fix(number))
            .max_by_key(|(_, at)| *at)
    }

    /// What is known about its vehicle. Whether a train is followed shows
    /// from its calls.
    fn tracking(&self, realtime: &RealtimeState, date: Date, now: Timestamp) -> Tracking {
        match self.running.realtime_id.as_deref().and_then(named_run) {
            Some(id @ RealtimeTripId::Journey { .. }) => match id.on(date) {
                Some(journey) => realtime.tracking(&journey, now),
                None => Tracking::Silent,
            },
            Some(RealtimeTripId::Train(_)) => {
                let fix = self.train_fix(realtime);
                if fix.is_some_and(|(_, at)| now.duration_since(at) < STALE_AFTER) {
                    Tracking::Settled
                } else {
                    Tracking::Silent
                }
            }
            None => Tracking::Silent,
        }
    }

    /// Whether it may be running although nothing was reported about it.
    fn may_run_silently(&self, realtime: &RealtimeState, date: Date, now: Timestamp) -> bool {
        let id = self.running.realtime_id.as_deref().and_then(named_run);
        let is_train = matches!(id, Some(RealtimeTripId::Train(_)));
        // Trains may be late: that shows from their calls.
        let over = self.day.at(self.running.last_arrival);
        if !is_train && now.duration_since(over).as_secs_f64() > STAY_SECONDS {
            return false;
        }
        if is_train || self.running.monitored != Some(true) {
            return true;
        }
        let left = self.day.at(self.running.first_departure);
        if now.duration_since(left).as_secs() < REPORT_GRACE_SECONDS {
            return false;
        }
        !id.and_then(|id| id.on(date))
            .is_some_and(|journey| realtime.line_is_silent(&journey))
    }

    /// Plans the trip by what was read.
    fn take(&mut self, read: Read, now: Timestamp) {
        let Read {
            wanted,
            calls,
            live,
            train_numbers,
            line,
        } = read;
        if self.line.is_none() {
            self.line = line.or_else(|| straight_line(&calls).map(Arc::new));
        }
        self.calls = calls;
        let is_train = wanted.reported_at.is_none();
        let reported_at = wanted
            .reported_at
            .or_else(|| live.iter().flatten().map(|live| live.observed_at).max());
        let cancelled = |live: &Option<CallRealtime>| live.as_ref().is_some_and(|l| l.cancelled);
        if !live.is_empty() && live.iter().all(cancelled) {
            self.plan = None;
            self.motion = None;
            return;
        }
        // While it reports its stops, it has not left one before it says so.
        let hold = !is_train && reported_at.is_some_and(|at| now.duration_since(at) < STALE_AFTER);
        let (calls, stops) = plan(&self.calls, &live, self.day, hold);
        let train_numbers = stops.iter().map(|&stop| train_numbers[stop]).collect();
        // The delay where it goes next, else where it was last.
        let delays = || {
            let live = live.iter().zip(&self.calls[..]);
            live.filter_map(|(live, call)| Some((live.as_ref()?, call)))
        };
        let ahead = delays().find(|(live, call)| {
            let scheduled = call.arrival.or(call.departure).map(|at| self.day.at(at));
            live.expected_arrival
                .or(scheduled)
                .is_some_and(|at| at > now)
        });
        let delay_seconds = ahead.and_then(|(live, _)| live.delay_seconds).or_else(|| {
            delays()
                .filter_map(|(live, _)| live.delay_seconds)
                .next_back()
        });
        self.plan = (calls.len() > 1).then_some(Plan {
            calls,
            stops,
            train_numbers,
            vehicle: wanted.vehicle,
            last: wanted.last,
            basis: if reported_at.is_some() {
                EstimateBasis::Live
            } else {
                EstimateBasis::Timetable
            },
            delay_seconds,
            reported_at,
        });
    }

    fn profile(&self) -> Profile {
        match self.running.mode {
            Mode::Rail => Profile::Train,
            _ => Profile::Even,
        }
    }

    /// Moves its vehicle on to `now`; `None` when it is not estimated, or
    /// not on its way (yet, or any more).
    fn advance(&mut self, trip_id: &str, date: Date, now: Timestamp) -> Option<EstimatedMove> {
        let profile = self.profile();
        let plan = self.plan.as_ref()?;
        let line = self.line.as_ref()?;
        let at = seconds(now);
        let (first, last) = (plan.calls.first()?, plan.calls.last()?);
        if at < first.departure - STAY_SECONDS {
            return None;
        }
        let resumed = || {
            let (position, at) = plan.last?;
            let recent = now.duration_since(at) < RESUME_WITHIN;
            let along = line
                .nearest(position, RESUME_REACH_METRES)
                .filter(|_| recent)?;
            Some(Motion {
                along: along.max(first.along),
                at: seconds(at),
            })
        };
        let new = self.motion.is_none();
        let mut motion = self
            .motion
            .or_else(resumed)
            .or_else(|| Motion::start(&plan.calls))?;
        let before = motion;
        let leg = motion.advance(&plan.calls, profile, at);
        self.motion = Some(motion);
        if leg + 1 == plan.calls.len() && at > last.arrival + STAY_SECONDS {
            return None;
        }

        let position = line.position_at(motion.along);
        let corners = if new {
            Vec::new()
        } else {
            let stretch = Stretch {
                start: before.along,
                end: motion.along,
            };
            line.vertices_in(stretch)
                .map(|(corner, share)| (corner, (before.at + (at - before.at) * share) as i64))
                .collect()
        };
        let id = match (&plan.vehicle, plan.train_numbers[leg]) {
            (Some(vehicle), _) => vehicle.id(),
            (None, Some(number)) => VehicleRef::Train(number).id(),
            (None, None) => trip_vehicle_id(trip_id),
        };
        let call = |index: usize, at: f64| {
            let stop = &self.calls[plan.stops[index]];
            EstimatedCall {
                stop_id: StopId::from(stop.stop_id.clone()),
                name: stop.stop_name.clone(),
                at: timestamp(at),
            }
        };
        let ahead = line.position_at(motion.along + 10.0);
        let behind = line.position_at(motion.along - 10.0);
        Some(EstimatedMove {
            estimate: Estimate {
                live: LivePosition {
                    id,
                    latitude: (position.lat * 1e6).round() / 1e6,
                    longitude: (position.lon * 1e6).round() / 1e6,
                    bearing: (ahead != behind).then(|| behind.heading(ahead)),
                    observed_at: now,
                    mode: Some(self.running.mode),
                    line: self.running.line.clone(),
                    color: self.running.color.clone(),
                    operator: self
                        .running
                        .agency
                        .as_ref()
                        .map(|agency| agency.brand().to_owned()),
                    trail: Vec::new(),
                    via: Vec::new(),
                    estimated: Some(Estimated {
                        basis: plan.basis,
                        monitored: self.running.monitored,
                        delay_seconds: plan.delay_seconds,
                        reported_at: plan.reported_at,
                        previous: Some(call(leg, plan.calls[leg].departure)),
                        next: plan
                            .calls
                            .get(leg + 1)
                            .map(|next| call(leg + 1, next.arrival)),
                    }),
                },
                trip_id: trip_id.to_owned(),
                service_date: date,
            },
            corners,
        })
    }
}

/// The calls the vehicle still makes, with their expected times where there
/// are any and the scheduled ones moved by the last known delay elsewhere;
/// and which of `calls` they are.
fn plan(
    calls: &[RunningCall],
    live: &[Option<CallRealtime>],
    day: ServiceDay,
    hold: bool,
) -> (Vec<PlannedCall>, Vec<usize>) {
    let mut planned: Vec<PlannedCall> = Vec::with_capacity(calls.len());
    let mut stops = Vec::with_capacity(calls.len());
    let mut delay = 0.0;
    let distances = distances(calls);
    for (index, (call, along)) in calls.iter().zip(distances).enumerate() {
        let live = live.get(index).and_then(Option::as_ref);
        let status = live.and_then(|live| live.status);
        if status == Some(CallStatus::Skipped) || live.is_some_and(|live| live.cancelled) {
            continue;
        }
        let Some((arrival, departure)) = call
            .arrival
            .or(call.departure)
            .zip(call.departure.or(call.arrival))
        else {
            continue;
        };
        if let Some(seconds) = live.and_then(|live| live.delay_seconds) {
            delay = f64::from(seconds);
        }
        let expected = |at: Option<Timestamp>| at.map(seconds);
        let arrival = expected(live.and_then(|live| live.expected_arrival))
            .unwrap_or_else(|| seconds(day.at(arrival)) + delay);
        let departure = expected(live.and_then(|live| live.expected_departure))
            .unwrap_or_else(|| seconds(day.at(departure)) + delay);
        let before = planned.last();
        let arrival = before.map_or(arrival, |before| arrival.max(before.departure));
        planned.push(PlannedCall {
            along: before.map_or(along, |before| along.max(before.along)),
            arrival,
            departure: departure.max(arrival),
            held: hold && matches!(status, Some(CallStatus::Upcoming | CallStatus::AtStop)),
        });
        stops.push(index);
    }
    (planned, stops)
}

/// How far along the trip each call is: along its shape, or in straight
/// lines when that is not known for all.
fn distances(calls: &[RunningCall]) -> Vec<f64> {
    if let Some(distances) = calls.iter().map(|call| call.distance).collect() {
        return distances;
    }
    let mut along = 0.0;
    let mut last: Option<LatLon> = None;
    calls
        .iter()
        .map(|call| {
            if let Some(position) = call.position {
                along += last.map_or(0.0, |last| last.distance(position));
                last = Some(position);
            }
            along
        })
        .collect()
}

/// From stop to stop, for trips without a (measured) shape.
fn straight_line(calls: &[RunningCall]) -> Option<Line> {
    let points: Vec<_> = calls
        .iter()
        .zip(distances(calls))
        .filter_map(|(call, along)| Some((call.position?, along)))
        .collect();
    Line::measured(&points)
}

fn read(
    store: &SqliteStore,
    realtime: &Arc<RealtimeState>,
    wanted: Vec<Wanted>,
) -> Result<Vec<Read>, StorageError> {
    let runs = wanted.iter().map(|wanted| TripRun {
        trip_id: &wanted.key.0,
        realtime_id: wanted
            .realtime_id
            .as_deref()
            .filter(|id| named_run(id).is_some()),
        service_date: wanted.key.1,
    });
    let lookup = RealtimeLookup::build(store, Some(realtime), runs, true)?;
    let mut found = Vec::with_capacity(wanted.len());
    for wanted in wanted {
        let calls = match &wanted.calls {
            Some(calls) => Arc::clone(calls),
            None => Arc::new(store.running_calls(wanted.row)?),
        };
        // Only calls with distances can be placed on it.
        let measured = calls.iter().all(|call| call.distance.is_some());
        let line = match wanted.shape.filter(|_| measured) {
            Some(shape) => store
                .measured_shape(shape)?
                .and_then(|points| Line::measured(&points))
                .map(Arc::new),
            None => None,
        };
        let (trip_id, date) = &wanted.key;
        let at = |seconds: Option<u32>| seconds.map(|seconds| wanted.day.at(seconds));
        let live = calls
            .iter()
            .map(|call| {
                lookup.call(&CallRef {
                    trip_id,
                    service_date: *date,
                    stop_sequence: Some(call.sequence),
                    stop_id: Some(&call.stop_id),
                    scheduled: CallTimes::new(at(call.arrival), at(call.departure)),
                })
            })
            .collect::<Vec<_>>();
        // A journey only planned so far has not been heard of itself.
        let is_train = wanted
            .realtime_id
            .as_deref()
            .and_then(named_run)
            .is_some_and(|id| matches!(id, RealtimeTripId::Train(_)));
        let live = if is_train || wanted.reported_at.is_some() {
            live
        } else {
            vec![None; live.len()]
        };
        let train_numbers = calls
            .iter()
            .map(|call| lookup.train_number(trip_id, *date, call.sequence))
            .collect();
        found.push(Read {
            calls,
            live,
            train_numbers,
            line,
            wanted,
        });
    }
    Ok(found)
}

#[cfg(test)]
mod tests;
