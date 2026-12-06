//! Merging realtime data into scheduled responses.
//!
//! A response first lists the trip runs it shows; [`RealtimeLookup::build`]
//! then reads each run's realtime state once, together with what is needed to
//! place it on its trip (the operator's stop codes per call, or a train's
//! numbers per stretch), so every call is answered from the same snapshot.

use std::{collections::HashMap, sync::Arc};

use jiff::{Timestamp, civil::Date};
use rovapi_models::{CallRealtime, CallStatus, TrainUnit, TripProgress, TripRealtime};

use crate::{
    realtime::{
        RealtimeTripId, VehicleKey, VehicleRef,
        infoplus::{TrainDeparture, TrainRun, TrainStop},
        progress::{
            CallTimes, PlacedJourney, TripCalls, delay_seconds as delay_seconds_between, shifted,
        },
        state::RealtimeState,
    },
    storage::{SqliteStore, StorageError, TrainParts},
};

/// A scheduled trip run shown in a response.
pub(crate) struct TripRun<'a> {
    pub trip_id: &'a str,
    pub realtime_id: Option<&'a str>,
    pub service_date: Date,
}

/// One scheduled call to merge realtime data into.
pub(crate) struct CallRef<'a> {
    pub trip_id: &'a str,
    pub service_date: Date,
    /// `None` for a whole trip.
    pub stop_sequence: Option<u32>,
    /// The stop, for trains to find the station.
    pub stop_id: Option<&'a str>,
    pub scheduled: CallTimes,
}

/// The realtime state of the trip runs in one response.
#[derive(Default)]
pub(crate) struct RealtimeLookup {
    realtime: Option<Arc<RealtimeState>>,
    runs: HashMap<(String, Date), Run>,
}

enum Run {
    Journey(Box<PlacedJourney>),
    Train { number: u32, parts: TrainParts },
}

impl RealtimeLookup {
    /// Reads the realtime state of `runs`. With `place_calls`, journeys are
    /// placed on their trips' calls; without, only their delay carries on.
    pub fn build<'a>(
        store: &SqliteStore,
        realtime: Option<&Arc<RealtimeState>>,
        runs: impl IntoIterator<Item = TripRun<'a>>,
        place_calls: bool,
    ) -> Result<Self, StorageError> {
        let Some(realtime) = realtime else {
            return Ok(Self::default());
        };
        let mut lookup = Self {
            realtime: Some(Arc::clone(realtime)),
            runs: HashMap::new(),
        };
        for run in runs {
            let key = (run.trip_id.to_owned(), run.service_date);
            if lookup.runs.contains_key(&key) {
                continue;
            }
            let Some(realtime_id) = run.realtime_id else {
                continue;
            };
            let found = match realtime_id.parse::<RealtimeTripId>() {
                Ok(RealtimeTripId::Train(number)) => Some(Run::Train {
                    number,
                    parts: store.train_parts(run.trip_id)?,
                }),
                Ok(RealtimeTripId::Journey { data_owner, .. }) => {
                    match realtime.journey_by_realtime_id(realtime_id, run.service_date) {
                        Some(journey) => {
                            let calls = place_calls
                                .then(|| store.trip_call_codes(run.trip_id, &data_owner))
                                .transpose()?
                                .map(TripCalls::new);
                            Some(Run::Journey(Box::new(PlacedJourney::new(journey, calls))))
                        }
                        None => None,
                    }
                }
                Err(()) => None,
            };
            if let Some(found) = found {
                lookup.runs.insert(key, found);
            }
        }
        Ok(lookup)
    }

    /// Realtime data for one call, if its run has been reported.
    pub fn call(&self, call: &CallRef<'_>) -> Option<CallRealtime> {
        let realtime = self.realtime.as_deref()?;
        match self
            .runs
            .get(&(call.trip_id.to_owned(), call.service_date))?
        {
            Run::Journey(placed) => Some(journey_call(placed, call)),
            Run::Train { number, parts } => {
                let number = call
                    .stop_sequence
                    .map_or(*number, |sequence| parts.number_at(*number, sequence));
                train_realtime(realtime, number, call)
            }
        }
    }

    /// Realtime data for a whole trip run, if it has been reported, with
    /// its scheduled first departure and last arrival.
    pub fn trip(
        &self,
        trip_id: &str,
        service_date: Date,
        first_departure: Option<Timestamp>,
        last_arrival: Option<Timestamp>,
    ) -> Option<TripRealtime> {
        let whole = self.call(&CallRef {
            trip_id,
            service_date,
            stop_sequence: None,
            stop_id: None,
            scheduled: CallTimes::new(last_arrival, first_departure),
        })?;
        Some(TripRealtime {
            delay_seconds: whole.delay_seconds,
            expected_first_departure: whole.expected_departure,
            expected_last_arrival: whole.expected_arrival,
            cancelled: whole.cancelled,
            progress: whole.progress,
            vehicle_id: whole.vehicle_id,
            observed_at: whole.observed_at,
            messages: whole.messages,
        })
    }

    /// A train's number at one of its calls, accounting for trains that
    /// change number on the way; `None` for other runs.
    pub fn train_number(&self, trip_id: &str, service_date: Date, sequence: u32) -> Option<u32> {
        match self.runs.get(&(trip_id.to_owned(), service_date))? {
            Run::Train { number, parts } => Some(parts.number_at(*number, sequence)),
            Run::Journey(_) => None,
        }
    }
}

fn journey_call(placed: &PlacedJourney, call: &CallRef<'_>) -> CallRealtime {
    let estimate = placed.estimate(call.stop_sequence, call.scheduled);
    let journey = placed.journey();
    CallRealtime {
        delay_seconds: estimate.delay,
        expected_arrival: estimate.times.arrival,
        expected_departure: estimate.times.departure,
        cancelled: journey.cancelled,
        progress: journey.progress,
        vehicle_id: journey.vehicle.as_ref().map(VehicleKey::id),
        observed_at: journey.observed_at,
        status: estimate.status,
        messages: estimate.messages,
        platform: None,
        platform_changed: false,
        composition: Vec::new(),
    }
}

/// Realtime data for a train call from NS InfoPlus: the departure at that
/// station (DVS) and the whole run (RIT).
fn train_realtime(
    realtime: &RealtimeState,
    number: u32,
    call: &CallRef<'_>,
) -> Option<CallRealtime> {
    let station = call.stop_id.and_then(rail_station);
    let departure =
        station.and_then(|station| realtime.train_departure(number, call.service_date, station));
    let run = realtime.train_run(number, call.service_date);
    let stop = station.and_then(|station| {
        run.as_ref()?
            .stops
            .iter()
            .find(|stop| stop.station == station)
            .cloned()
    });
    let observed_at = departure
        .as_ref()
        .map(|departure| departure.timestamp)
        .into_iter()
        .chain(run.as_ref().map(|run| run.timestamp))
        .max()?;
    let skipped = stop.as_ref().is_some_and(|stop| stop.cancelled);
    let (times, delay_seconds) = train_times(departure.as_ref(), stop.as_ref(), call.scheduled);
    let (platform, platform_changed) = train_platform(departure.as_ref(), stop.as_ref());
    Some(CallRealtime {
        delay_seconds,
        expected_arrival: times.arrival.filter(|_| !skipped),
        expected_departure: times.departure.filter(|_| !skipped),
        cancelled: departure
            .as_ref()
            .is_some_and(|departure| departure.cancelled)
            || run.as_ref().is_some_and(|run| run.cancelled),
        progress: run
            .as_ref()
            .map_or(TripProgress::NotStarted, train_progress),
        vehicle_id: realtime
            .train_position(number)
            .map(|_| VehicleRef::Train(number).id()),
        observed_at,
        status: skipped.then_some(CallStatus::Skipped),
        messages: departure.as_ref().map(train_messages).unwrap_or_default(),
        platform,
        platform_changed,
        composition: departure.map(train_composition).unwrap_or_default(),
    })
}

/// A train's expected (or actual) times at a station and its delay there:
/// the departure board's, else the run's, else the scheduled times shifted
/// by the delay.
fn train_times(
    departure: Option<&TrainDeparture>,
    stop: Option<&TrainStop>,
    scheduled: CallTimes,
) -> (CallTimes, Option<i32>) {
    let delay = departure
        .and_then(|departure| departure.delay_seconds)
        .or_else(|| {
            let stop = stop?;
            let (planned, actual) = stop
                .planned_departure
                .zip(stop.actual_departure)
                .or(stop.planned_arrival.zip(stop.actual_arrival))?;
            delay_seconds_between(actual, planned)
        });
    let shift = |time: Option<Timestamp>| Some(shifted(time?, delay?));
    let times = CallTimes::new(
        stop.and_then(|stop| stop.actual_arrival)
            .or_else(|| shift(scheduled.arrival)),
        departure
            .and_then(|departure| departure.actual_departure)
            .or_else(|| stop.and_then(|stop| stop.actual_departure))
            .or_else(|| shift(scheduled.departure)),
    );
    (times, delay)
}

/// The track a train uses, and whether that is not the planned one.
fn train_platform(
    departure: Option<&TrainDeparture>,
    stop: Option<&TrainStop>,
) -> (Option<String>, bool) {
    let (planned, actual) = match (departure, stop) {
        (Some(departure), _) => (
            departure.planned_track.clone(),
            departure.actual_track.clone(),
        ),
        (None, Some(stop)) => (stop.planned_track.clone(), stop.actual_track.clone()),
        (None, None) => (None, None),
    };
    let changed = actual.is_some() && actual != planned;
    (actual.or(planned), changed)
}

/// Finished once it arrived at its last station, underway once it left
/// (or was due to leave) its first.
fn train_progress(run: &TrainRun) -> TripProgress {
    let now = Timestamp::now();
    let arrived = run.stops.last().and_then(|stop| stop.actual_arrival);
    let left = run
        .stops
        .first()
        .and_then(|stop| stop.actual_departure.or(stop.planned_departure));
    if arrived.is_some_and(|at| at < now) {
        TripProgress::Finished
    } else if left.is_some_and(|at| at < now) {
        TripProgress::Underway
    } else {
        TripProgress::NotStarted
    }
}

/// The departure's change notes and travel tips, each once.
fn train_messages(departure: &TrainDeparture) -> Vec<String> {
    let mut messages: Vec<String> = Vec::new();
    for text in departure
        .changes
        .iter()
        .filter_map(|change| change.text.clone())
        .chain(departure.tips.iter().cloned())
    {
        if !messages.contains(&text) {
            messages.push(text);
        }
    }
    messages
}

fn train_composition(departure: TrainDeparture) -> Vec<TrainUnit> {
    departure
        .units
        .into_iter()
        .map(|unit| TrainUnit {
            kind: unit.kind,
            designation: unit.designation,
            length_metres: unit.length_m,
            destination: unit.destination,
        })
        .collect()
}

/// The lowercase IFF station code of a rail stop ID: `NL:S:ut:5` or
/// `IFF:hgv:1` → `ut`, `hgv`.
fn rail_station(stop_id: &str) -> Option<&str> {
    let rest = stop_id
        .strip_prefix("NL:S:")
        .or_else(|| stop_id.strip_prefix("IFF:"))?;
    rest.split(':').next().filter(|code| !code.is_empty())
}
