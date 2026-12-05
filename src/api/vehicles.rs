//! Live vehicles, and merging realtime data into scheduled responses.

use std::collections::HashSet;

use axum::{Json, extract::State};
use jiff::{Timestamp, civil::Date};
use rovapi_models::{
    Alert, CallRealtime, CallStatus, DrivenSpan, RealtimeSource, RealtimeStatus, RectQuery, StopId,
    TrainUnit, TripProgress, Vehicle, VehicleActivity, VehicleDay, VehicleDayTrip, VehicleId,
    VehicleTrip,
};

use super::{PathParam, QueryParams, coordinate, path, query, run};
use crate::{
    AppState,
    error::ApiError,
    realtime::{
        Kv6Kind,
        kv8::PassStatus,
        kv15::StopMessage,
        state::{
            JourneyProgress, JourneyStatus, LiveRun, RealtimeState, RunSpan, STALE_AFTER,
            StopPassage, StopPrediction, VehicleKey, VehicleStatus, expected_times,
        },
    },
};

/// A trip's calls with the operator's stop codes: `(stop sequence, codes)`.
pub(crate) type CallCodes = Vec<(u32, Vec<String>)>;

/// A train's number per stop range: `(train number, first sequence, last sequence)`.
pub(crate) type TrainParts = [(u32, u32, u32)];

/// Realtime data for a scheduled call of the run `realtime_id` on
/// `service_date`, if that run has been reported. With the trip's calls and
/// this call's stop sequence, it also says where the vehicle is relative to
/// the call.
/// One scheduled call to merge realtime data into.
pub(crate) struct ScheduledCall<'a> {
    pub realtime_id: Option<&'a str>,
    pub service_date: Date,
    /// The stop, for trains to find the station; `None` for a whole trip.
    pub stop_id: Option<&'a str>,
    pub arrival: Option<Timestamp>,
    pub departure: Option<Timestamp>,
    /// The trip's calls with operator stop codes, and this call's sequence.
    pub placement: Option<(&'a CallCodes, u32)>,
    /// For trains that change number on the way: the numbers per stop range,
    /// and this call's sequence.
    pub train_numbers: Option<(&'a TrainParts, u32)>,
}

pub(crate) fn call_realtime(state: &AppState, call: ScheduledCall<'_>) -> Option<CallRealtime> {
    let realtime = state.realtime.as_ref()?;
    let realtime_id = call.realtime_id?;
    if let Some(number) = realtime_id.strip_prefix("IFF:") {
        let mut number: u32 = number.parse().ok()?;
        if let Some((parts, sequence)) = call.train_numbers {
            // The last part wins where parts overlap at the change station:
            // that is the number departing from there.
            if let Some((part, _, _)) = parts
                .iter()
                .rfind(|(_, first, last)| (*first..=*last).contains(&sequence))
            {
                number = *part;
            }
        }
        return train_realtime(realtime, number, &call);
    }
    let ScheduledCall {
        service_date,
        arrival: scheduled_arrival,
        departure: scheduled_departure,
        placement,
        ..
    } = call;
    let journey = realtime.journey_by_realtime_id(realtime_id, service_date)?;
    let visits = placement.map(|(calls, sequence)| (visits(calls), sequence));
    let this_call = visits.as_ref().and_then(|(visits, sequence)| {
        visits
            .iter()
            .position(|(call, _)| call == sequence)
            .map(|index| (visits, index))
    });
    let stops = this_call.map(|(visits, index)| visits[index].1.as_slice());
    let passage = stops.and_then(|stops| stops.iter().find_map(|stop| journey.passage(stop)));
    let prediction = stops.and_then(|stops| stops.iter().find_map(|stop| journey.prediction(stop)));
    // KV8 only sends what changes, so a stop whose forecast never moved (or
    // moved before we listened) has none: the nearest earlier forecast is the
    // best guess for it.
    let carried = this_call.and_then(|(visits, index)| {
        let earlier: Vec<(i32, Timestamp)> = visits[..index]
            .iter()
            .rev()
            .filter_map(|(_, stops)| {
                stops.iter().find_map(|stop| {
                    let prediction = journey.prediction(stop)?;
                    let target = prediction.target_departure.or(prediction.target_arrival)?;
                    Some((prediction.delay()?, target))
                })
            })
            .take(2)
            .collect();
        carried_delay(&earlier, scheduled_departure.or(scheduled_arrival))
    });
    // KV6 places the vehicle; GOVI's view fills in before it reports.
    let status = this_call
        .and_then(|(visits, index)| call_status(&journey, visits, index))
        .or_else(|| prediction.and_then(|prediction| pass_status(prediction.status)));
    let (expected_arrival, expected_departure, delay_seconds) = call_times(
        &journey,
        status,
        passage,
        prediction,
        carried,
        scheduled_arrival,
        scheduled_departure,
    );
    let messages = journey
        .messages
        .iter()
        .filter(|message| match &message.stop {
            None => true,
            Some(stop) => this_call.is_some_and(|(visits, index)| visits[index].1.contains(stop)),
        })
        .map(|message| message.text.clone())
        .collect();
    Some(CallRealtime {
        delay_seconds,
        expected_arrival,
        expected_departure,
        cancelled: journey.cancelled,
        progress: match journey.progress {
            JourneyProgress::NotStarted => TripProgress::NotStarted,
            JourneyProgress::Underway => TripProgress::Underway,
            JourneyProgress::Finished => TripProgress::Finished,
        },
        vehicle_id: journey.vehicle.map(|vehicle| vehicle.to_string().into()),
        observed_at: journey.observed_at,
        status,
        messages,
        platform: None,
        platform_changed: false,
        composition: Vec::new(),
    })
}

/// A call's expected (or, once passed, actual) arrival and departure, and
/// its delay. For calls passed: what the vehicle reported there (KV6),
/// else what GOVI recorded, else nothing, as the current delay says nothing
/// about them. For calls ahead: GOVI's prediction (KV8), which has vehicles
/// make up time; else the delay GOVI predicts for the nearest earlier stop
/// (`carried`); else the current delay carried on.
#[allow(clippy::too_many_arguments)]
fn call_times(
    journey: &JourneyStatus,
    status: Option<CallStatus>,
    passage: Option<&StopPassage>,
    prediction: Option<&StopPrediction>,
    carried: Option<i32>,
    scheduled_arrival: Option<Timestamp>,
    scheduled_departure: Option<Timestamp>,
) -> (Option<Timestamp>, Option<Timestamp>, Option<i32>) {
    if status == Some(CallStatus::Skipped) {
        return (None, None, journey.punctuality);
    }
    // Without a forecast here, an earlier stop's forecast delay carries on;
    // like the current delay, an early vehicle is expected to wait.
    let (projected_arrival, projected_departure, projected_delay) = match carried {
        Some(delay) => {
            let shift = |at: Option<Timestamp>, seconds: i32| {
                at.map(|at| at + jiff::SignedDuration::from_secs(seconds.into()))
            };
            (
                shift(scheduled_arrival, delay),
                shift(scheduled_departure, delay.max(0)),
                Some(delay),
            )
        }
        None => {
            let (arrival, departure) =
                expected_times(journey, scheduled_arrival, scheduled_departure);
            (arrival, departure, journey.punctuality)
        }
    };
    let observed_arrival = passage.and_then(|passage| passage.arrived_at);
    let observed_departure = passage.and_then(|passage| passage.departed_at);
    let recorded_arrival = prediction.and_then(|prediction| prediction.recorded_arrival);
    let recorded_departure = prediction.and_then(|prediction| prediction.recorded_departure);
    let predicted_arrival = prediction.and_then(|prediction| prediction.expected_arrival);
    let predicted_departure = prediction.and_then(|prediction| prediction.expected_departure);
    let delay = |arrival: Option<Timestamp>, departure: Option<Timestamp>| {
        let late = |actual: Option<Timestamp>, scheduled: Option<Timestamp>| {
            i32::try_from(actual?.duration_since(scheduled?).as_secs()).ok()
        };
        late(departure, scheduled_departure).or_else(|| late(arrival, scheduled_arrival))
    };
    match status {
        Some(CallStatus::Departed) => {
            // KV6's own report wins, with its delay as reported there.
            if let Some(passage) = passage {
                let reported = passage.departure_delay.or(passage.arrival_delay);
                let arrival = observed_arrival.or(recorded_arrival);
                let departure = observed_departure.or(recorded_departure);
                return (
                    arrival,
                    departure,
                    reported.or_else(|| delay(arrival, departure)),
                );
            }
            let arrival = recorded_arrival;
            let departure = recorded_departure;
            (arrival, departure, delay(arrival, departure))
        }
        Some(CallStatus::AtStop) => {
            let arrival = observed_arrival
                .or(recorded_arrival)
                .or(predicted_arrival)
                .or(projected_arrival);
            let departure = predicted_departure.or(projected_departure);
            let delay = match predicted_departure {
                Some(_) => delay(None, departure),
                None => projected_delay,
            };
            (arrival, departure, delay)
        }
        _ => match prediction {
            Some(_) if predicted_arrival.is_some() || predicted_departure.is_some() => (
                predicted_arrival,
                predicted_departure,
                delay(predicted_arrival, predicted_departure),
            ),
            _ => (projected_arrival, projected_departure, projected_delay),
        },
    }
}

/// The delay for a stop GOVI sent no forecast for, from the forecasts of
/// the nearest earlier stops (`earlier`: delay and scheduled time, nearest
/// first) and this stop's scheduled time. GOVI has late vehicles make up
/// time at a steady rate, so that carries on, down to on time and no
/// further; otherwise the nearest forecast holds.
fn carried_delay(earlier: &[(i32, Timestamp)], here: Option<Timestamp>) -> Option<i32> {
    let &(delay, at) = earlier.first()?;
    let Some(&(before_delay, before_at)) = earlier.get(1) else {
        return Some(delay);
    };
    let (Some(here), true) = (here, delay > 0 && before_delay > delay) else {
        return Some(delay);
    };
    let span = at.duration_since(before_at).as_secs_f64();
    let ahead = here.duration_since(at).as_secs_f64();
    if span <= 0.0 || ahead <= 0.0 {
        return Some(delay);
    }
    let rate = f64::from(before_delay - delay) / span;
    Some((f64::from(delay) - rate * ahead).max(0.0).round() as i32)
}

/// A call's status as GOVI sees it.
fn pass_status(status: PassStatus) -> Option<CallStatus> {
    match status {
        PassStatus::Passed => Some(CallStatus::Departed),
        PassStatus::Arrived => Some(CallStatus::AtStop),
        PassStatus::Driving | PassStatus::Planned => Some(CallStatus::Upcoming),
        PassStatus::Cancelled => Some(CallStatus::Skipped),
        PassStatus::Unknown => None,
    }
}

/// Realtime data for a train call from NS InfoPlus: the departure at that
/// station (DVS) and the whole run (RIT).
fn train_realtime(
    realtime: &RealtimeState,
    number: u32,
    call: &ScheduledCall<'_>,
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
    if departure.is_none() && run.is_none() {
        return None;
    }
    let now = Timestamp::now();
    let delay_seconds = departure
        .as_ref()
        .and_then(|departure| departure.delay_seconds)
        .or_else(|| {
            let stop = stop.as_ref()?;
            let (planned, actual) = stop
                .planned_departure
                .zip(stop.actual_departure)
                .or(stop.planned_arrival.zip(stop.actual_arrival))?;
            i32::try_from(actual.duration_since(planned).as_secs()).ok()
        });
    let shift = |time: Option<Timestamp>| {
        Some(time? + jiff::SignedDuration::from_secs(i64::from(delay_seconds?)))
    };
    let skipped = stop.as_ref().is_some_and(|stop| stop.cancelled);
    let expected_departure = departure
        .as_ref()
        .and_then(|departure| departure.actual_departure)
        .or_else(|| stop.as_ref().and_then(|stop| stop.actual_departure))
        .or_else(|| shift(call.departure));
    let expected_arrival = stop
        .as_ref()
        .and_then(|stop| stop.actual_arrival)
        .or_else(|| shift(call.arrival));
    let (planned_track, actual_track) = match (&departure, &stop) {
        (Some(departure), _) => (
            departure.planned_track.clone(),
            departure.actual_track.clone(),
        ),
        (None, Some(stop)) => (stop.planned_track.clone(), stop.actual_track.clone()),
        (None, None) => (None, None),
    };
    let progress = match &run {
        Some(run)
            if run
                .stops
                .last()
                .and_then(|stop| stop.actual_arrival)
                .is_some_and(|at| at < now) =>
        {
            TripProgress::Finished
        }
        Some(run)
            if run
                .stops
                .first()
                .and_then(|stop| stop.actual_departure.or(stop.planned_departure))
                .is_some_and(|at| at < now) =>
        {
            TripProgress::Underway
        }
        _ => TripProgress::NotStarted,
    };
    let mut messages: Vec<String> = Vec::new();
    if let Some(departure) = &departure {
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
    }
    let observed_at = departure
        .as_ref()
        .map(|departure| departure.timestamp)
        .into_iter()
        .chain(run.as_ref().map(|run| run.timestamp))
        .max()?;
    Some(CallRealtime {
        delay_seconds,
        expected_arrival: (!skipped).then_some(expected_arrival).flatten(),
        expected_departure: (!skipped).then_some(expected_departure).flatten(),
        cancelled: departure
            .as_ref()
            .is_some_and(|departure| departure.cancelled)
            || run.as_ref().is_some_and(|run| run.cancelled),
        progress,
        vehicle_id: realtime
            .train_position(number)
            .map(|_| format!("NS:{number}").into()),
        observed_at,
        status: skipped.then_some(CallStatus::Skipped),
        messages,
        platform_changed: actual_track.is_some() && actual_track != planned_track,
        platform: actual_track.or(planned_track),
        composition: departure
            .map(|departure| {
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
            })
            .unwrap_or_default(),
    })
}

/// The lowercase IFF station code of a rail stop ID: `NL:S:ut:5` or
/// `IFF:hgv:1` → `ut`, `hgv`.
fn rail_station(stop_id: &str) -> Option<&str> {
    let rest = stop_id
        .strip_prefix("NL:S:")
        .or_else(|| stop_id.strip_prefix("IFF:"))?;
    rest.split(':').next().filter(|code| !code.is_empty())
}

/// Each call with the `(stop code, visit number)` pairs that identify it in
/// KV6 and KV17, where a journey can visit one stop more than once.
fn visits(calls: &CallCodes) -> Vec<(u32, Vec<(String, u32)>)> {
    let mut seen: std::collections::HashMap<&str, u32> = std::collections::HashMap::new();
    calls
        .iter()
        .map(|(sequence, codes)| {
            let pairs = codes
                .iter()
                .map(|code| {
                    let visit = seen.entry(code.as_str()).or_default();
                    let pair = (code.clone(), *visit);
                    *visit += 1;
                    pair
                })
                .collect();
            (*sequence, pairs)
        })
        .collect()
}

fn call_status(
    journey: &JourneyStatus,
    visits: &[(u32, Vec<(String, u32)>)],
    index: usize,
) -> Option<CallStatus> {
    if visits[index]
        .1
        .iter()
        .any(|pair| journey.skipped.contains(pair))
    {
        return Some(CallStatus::Skipped);
    }
    if journey.progress == JourneyProgress::Finished {
        return Some(CallStatus::Departed);
    }
    let reported = journey
        .last_stop
        .clone()
        .map(|code| (code, journey.last_passage))?;
    let position = visits
        .iter()
        .position(|(_, pairs)| pairs.contains(&reported))?;
    Some(match index.cmp(&position) {
        std::cmp::Ordering::Less => CallStatus::Departed,
        std::cmp::Ordering::Greater => CallStatus::Upcoming,
        std::cmp::Ordering::Equal => match journey.last_kind {
            Some(Kv6Kind::Arrival | Kv6Kind::OnStop) => CallStatus::AtStop,
            Some(Kv6Kind::Init | Kv6Kind::Delay) | None => CallStatus::Upcoming,
            Some(_) => CallStatus::Departed,
        },
    })
}

/// Operator messages in effect for a stop or station, with the stops each
/// applies to.
pub(crate) async fn stop_alerts(
    state: &AppState,
    stop_source_id: String,
) -> Result<Vec<Alert>, ApiError> {
    let Some(realtime) = state.realtime.clone() else {
        return Ok(Vec::new());
    };
    run(state, move |store, _| {
        let codes = store.stop_codes(&stop_source_id)?;
        let messages = realtime.stop_messages(&codes, Timestamp::now());
        alerts(store, messages)
    })
    .await
}

fn alerts(
    store: &crate::storage::SqliteStore,
    messages: Vec<StopMessage>,
) -> Result<Vec<Alert>, crate::storage::StorageError> {
    let codes: Vec<(String, String)> = messages
        .iter()
        .flat_map(|message| {
            message
                .user_stop_codes
                .iter()
                .map(|code| (message.key.data_owner.clone(), code.clone()))
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let stops = store.stops_for_codes(&codes)?;
    Ok(messages
        .into_iter()
        .map(|message| {
            let mut stop_ids: Vec<StopId> = message
                .user_stop_codes
                .iter()
                .filter_map(|code| stops.get(&(message.key.data_owner.clone(), code.clone())))
                .flatten()
                .map(|id| id.clone().into())
                .collect();
            stop_ids.sort();
            stop_ids.dedup();
            Alert {
                id: message.key.id(),
                operator: message.key.data_owner,
                priority: message.priority,
                text: message.text,
                reason: message.reason,
                effect: message.effect,
                measure: message.measure,
                advice: message.advice,
                starts_at: message.starts_at,
                ends_at: message.ends_at,
                stop_ids,
                lines: message.lines,
            }
        })
        .collect())
}

/// `GET /alerts`: every operator message in effect.
pub(crate) async fn all_alerts(State(state): super::State) -> Result<Json<Vec<Alert>>, ApiError> {
    let realtime = realtime(&state)?.active_stop_messages(Timestamp::now());
    if state.schedule().is_err() {
        return Ok(Json(Vec::new()));
    }
    Ok(Json(
        run(&state, move |store, _| alerts(store, realtime)).await?,
    ))
}

/// Train number ranges of trains that change number on the way, keyed by
/// trip ID. Only trains (`IFF:` realtime IDs) are looked up.
pub(crate) async fn train_numbers(
    state: &AppState,
    trips: Vec<(String, Option<String>)>,
) -> Result<std::collections::HashMap<String, Vec<(u32, u32, u32)>>, ApiError> {
    if state.realtime.is_none() {
        return Ok(Default::default());
    }
    let wanted: Vec<String> = trips
        .into_iter()
        .filter(|(_, realtime_id)| {
            realtime_id
                .as_deref()
                .is_some_and(|id| id.starts_with("IFF:"))
        })
        .map(|(trip, _)| trip)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if wanted.is_empty() {
        return Ok(Default::default());
    }
    run(state, move |store, _| {
        let mut found = std::collections::HashMap::new();
        for trip in wanted {
            let parts = store.train_numbers(&trip)?;
            if !parts.is_empty() {
                found.insert(trip, parts);
            }
        }
        Ok(found)
    })
    .await
}

/// Fetches the call codes of reported trips, keyed by trip ID.
pub(crate) async fn call_codes(
    state: &AppState,
    trips: Vec<(String, Option<String>, Date)>,
) -> Result<std::collections::HashMap<String, CallCodes>, ApiError> {
    let Some(realtime) = state.realtime.clone() else {
        return Ok(Default::default());
    };
    // Only trips with a realtime report need their calls placed.
    let wanted: Vec<(String, String)> = trips
        .into_iter()
        .filter_map(|(trip, realtime_id, date)| {
            let realtime_id = realtime_id?;
            realtime.journey_by_realtime_id(&realtime_id, date)?;
            let owner = realtime_id.split(':').next()?.to_owned();
            Some((trip, owner))
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if wanted.is_empty() {
        return Ok(Default::default());
    }
    run(state, move |store, _| {
        wanted
            .into_iter()
            .map(|(trip, owner)| Ok((trip.clone(), store.trip_call_codes(&trip, &owner)?)))
            .collect()
    })
    .await
}

fn realtime(state: &AppState) -> Result<&RealtimeState, ApiError> {
    state
        .realtime
        .as_deref()
        .ok_or_else(|| ApiError::unavailable("realtime_unavailable", "realtime data is disabled"))
}

pub(crate) async fn in_rect(
    State(state): super::State,
    params: QueryParams<RectQuery>,
) -> Result<Json<Vec<Vehicle>>, ApiError> {
    let params = query(params)?;
    let min = coordinate(params.min_lat, params.min_lon)?;
    let max = coordinate(params.max_lat, params.max_lon)?;
    if min.0 > max.0 || min.1 > max.1 {
        return Err(ApiError::bad_request(
            "minimum bounds must not exceed maximum bounds",
        ));
    }
    let realtime = realtime(&state)?;
    let mut vehicles = realtime.vehicles_in_rect(min, max);
    vehicles.sort_by(|left, right| left.0.cmp(&right.0));
    vehicles.truncate(params.limit);
    let mut trains = realtime.train_positions_in_rect(min, max);
    trains.sort_by_key(|train| train.train_number);
    trains.truncate(params.limit.saturating_sub(vehicles.len()));
    let mut described = describe(&state, vehicles).await?;
    described.extend(describe_trains(&state, trains).await?);
    Ok(Json(described))
}

pub(crate) async fn details(
    State(state): super::State,
    id: PathParam,
) -> Result<Json<Vehicle>, ApiError> {
    let id = path(id)?;
    let key = VehicleKey::parse(&id)
        .ok_or_else(|| ApiError::bad_request("vehicle IDs look like GVB:2090"))?;
    if key.data_owner == TRAIN_OPERATOR {
        let train = realtime(&state)?
            .train_position(key.number)
            .ok_or_else(|| ApiError::not_found("train has not reported recently"))?;
        return describe_trains(&state, vec![train])
            .await?
            .pop()
            .map(Json)
            .ok_or_else(|| ApiError::not_found("train has not reported recently"));
    }
    let vehicle = realtime(&state)?
        .vehicle(&key)
        .ok_or_else(|| ApiError::not_found("vehicle has not reported recently"))?;
    describe(&state, vec![(key, vehicle)])
        .await?
        .pop()
        .map(Json)
        .ok_or_else(|| ApiError::not_found("vehicle has not reported recently"))
}

/// `/vehicles/{id}/trips`: the trips the vehicle ran (from its reports,
/// for six hours) and those its operator plans for it (from the block of
/// its latest trip), merged and by time.
pub(crate) async fn trips(
    State(state): super::State,
    id: PathParam,
) -> Result<Json<VehicleDay>, ApiError> {
    let id = path(id)?;
    let key = VehicleKey::parse(&id)
        .ok_or_else(|| ApiError::bad_request("vehicle IDs look like GVB:2090"))?;
    let realtime = realtime(&state)?;
    let vehicle_id = VehicleId::from(id);
    let runs = realtime
        .vehicle_history(&vehicle_id)
        .map(|history| history.runs)
        .unwrap_or_default();
    if runs.is_empty() {
        return Err(ApiError::not_found("no trips known for this vehicle"));
    }
    // The run it is on now: the one it last reported, if still in service.
    let current = if key.data_owner == TRAIN_OPERATOR {
        realtime
            .train_position(key.number)
            .and_then(|_| runs.last().map(|span| span.run.clone()))
    } else {
        realtime
            .vehicle(&key)
            .and_then(|vehicle| vehicle.journey)
            .map(|(journey, _)| LiveRun::Journey {
                realtime_id: journey.realtime_id(),
                date: journey.operating_day,
            })
    };
    let trips = run(&state, move |store, _| {
        vehicle_day(store, &runs, current.as_ref())
    })
    .await?;
    Ok(Json(VehicleDay { vehicle_id, trips }))
}

fn vehicle_day(
    store: &crate::storage::SqliteStore,
    runs: &[RunSpan],
    current: Option<&LiveRun>,
) -> Result<Vec<VehicleDayTrip>, crate::storage::StorageError> {
    let today = Timestamp::now().to_zoned(store.timezone()?).date();
    // A train's run is its number; its date is today's, or yesterday's
    // after midnight.
    let candidates = |run: &LiveRun| match run {
        LiveRun::Journey { realtime_id, date } => vec![(realtime_id.clone(), *date)],
        LiveRun::Train(number) => {
            let realtime_id = format!("IFF:{number}");
            let yesterday = today.yesterday().unwrap_or(today);
            vec![(realtime_id.clone(), today), (realtime_id, yesterday)]
        }
    };
    let keys: Vec<(String, Date)> = runs.iter().flat_map(|span| candidates(&span.run)).collect();
    let scheduled = store.trips_by_realtime_id(&keys)?;

    // Each run, with its scheduled trip where there is one.
    struct Ran<'a> {
        span: &'a RunSpan,
        key: (String, Date),
        trip: Option<String>,
    }
    let ran: Vec<Ran> = runs
        .iter()
        .map(|span| {
            let options = candidates(&span.run);
            let found = options
                .iter()
                .find_map(|key| Some((key.clone(), scheduled.get(key)?.0.id.to_string())));
            match found {
                Some((key, trip)) => Ran {
                    span,
                    key,
                    trip: Some(trip),
                },
                None => Ran {
                    span,
                    key: options[0].clone(),
                    trip: None,
                },
            }
        })
        .collect();
    let is_current = |span: &RunSpan| current == Some(&span.run);

    // The block of the latest scheduled trip: what is planned for the vehicle.
    let planned: Vec<(String, Date)> = match ran.iter().rev().find(|ran| ran.trip.is_some()) {
        Some(latest) => {
            let date = latest.key.1;
            let trip = latest.trip.as_deref().unwrap_or_default();
            store
                .block_trips(trip, date)?
                .into_iter()
                .map(|trip| (trip, date))
                .collect()
        }
        None => Vec::new(),
    };

    // All scheduled trips involved, once each.
    let mut wanted: Vec<(String, Date)> = planned.clone();
    for ran in &ran {
        if let Some(trip) = &ran.trip {
            let key = (trip.clone(), ran.key.1);
            if !wanted.contains(&key) {
                wanted.push(key);
            }
        }
    }
    let mut day: Vec<VehicleDayTrip> = store
        .day_trips(&wanted)?
        .into_iter()
        .map(|found| {
            let key = (found.trip.id.to_string(), found.service_date);
            let driven = ran
                .iter()
                .filter(|ran| ran.trip.as_ref() == Some(&key.0) && ran.key.1 == key.1)
                .map(|ran| ran.span)
                .collect::<Vec<_>>();
            VehicleDayTrip {
                service_date: found.service_date,
                realtime_id: found.trip.realtime_id.clone(),
                driven: span_of(&driven),
                current: driven.iter().any(|span| is_current(span)),
                planned: planned.contains(&key),
                trip: Some(found.trip),
                route: Some(found.route),
                origin: found.origin,
                destination: found.destination,
                departure: found.departure,
                arrival: found.arrival,
                departure_seconds: found.departure_seconds,
                arrival_seconds: found.arrival_seconds,
            }
        })
        .collect();
    // Runs not in the schedule (extra vehicles, for instance).
    for ran in ran.iter().filter(|ran| ran.trip.is_none()) {
        day.push(VehicleDayTrip {
            service_date: ran.key.1,
            realtime_id: Some(ran.key.0.clone()),
            trip: None,
            route: None,
            origin: None,
            destination: None,
            departure: None,
            arrival: None,
            departure_seconds: None,
            arrival_seconds: None,
            driven: span_of(&[ran.span]),
            planned: false,
            current: is_current(ran.span),
        });
    }
    day.sort_by_key(|trip| {
        trip.departure
            .or(trip.driven.map(|driven| driven.first_report))
    });
    Ok(day)
}

/// The first and last report over a trip's runs.
fn span_of(spans: &[&RunSpan]) -> Option<DrivenSpan> {
    Some(DrivenSpan {
        first_report: spans.iter().map(|span| span.from).min()?,
        last_report: spans.iter().map(|span| span.until).max()?,
    })
}

pub(crate) async fn status(State(state): super::State) -> Json<RealtimeStatus> {
    let Some(realtime) = state.realtime.as_deref() else {
        return Json(RealtimeStatus {
            enabled: false,
            tracked_trips: 0,
            tracked_vehicles: 0,
            sources: Vec::new(),
        });
    };
    let (tracked_trips, tracked_vehicles) = realtime.counts();
    Json(RealtimeStatus {
        enabled: true,
        tracked_trips,
        tracked_vehicles,
        sources: realtime
            .sources()
            .into_iter()
            .map(|(operator, source)| RealtimeSource {
                operator,
                last_received_at: source.last_received_at,
                messages: source.messages,
            })
            .collect(),
    })
}

/// Train positions are listed as vehicles of this pseudo-operator, numbered by
/// train number (`NS:4350`).
const TRAIN_OPERATOR: &str = "NS";

/// Joins train positions with their scheduled trips: the train number on
/// today's or, for trains running past midnight, yesterday's service date.
async fn describe_trains(
    state: &AppState,
    trains: Vec<crate::realtime::infoplus::TrainPosition>,
) -> Result<Vec<Vehicle>, ApiError> {
    let Some(realtime) = state.realtime.clone() else {
        return Ok(Vec::new());
    };
    let today = jiff::Zoned::now()
        .with_time_zone(jiff::tz::TimeZone::get("Europe/Amsterdam").map_err(|_| {
            ApiError::unavailable("realtime_unavailable", "timezone data is missing")
        })?)
        .date();
    let dates = [today, today.yesterday().unwrap_or(today)];
    let runs: Vec<(String, Date)> = trains
        .iter()
        .flat_map(|train| dates.map(|date| (format!("IFF:{}", train.train_number), date)))
        .collect();
    let mut trips = if runs.is_empty() || state.schedule().is_err() {
        Default::default()
    } else {
        run(state, move |store, _| store.trips_by_realtime_id(&runs)).await?
    };
    let now = Timestamp::now();
    Ok(trains
        .into_iter()
        .map(|train| {
            let realtime_id = format!("IFF:{}", train.train_number);
            let scheduled = dates.iter().find_map(|date| {
                trips
                    .remove(&(realtime_id.clone(), *date))
                    .map(|found| (*date, found))
            });
            let service_date = scheduled.as_ref().map_or(today, |(date, _)| *date);
            // The delay at the last station the train has left.
            let delay_seconds = realtime
                .train_run(train.train_number, service_date)
                .and_then(|run| {
                    run.stops
                        .iter()
                        .rev()
                        .find_map(|stop| {
                            let actual = stop.actual_departure?;
                            (actual <= now).then_some((stop.planned_departure?, actual))
                        })
                        .and_then(|(planned, actual)| {
                            i32::try_from(actual.duration_since(planned).as_secs()).ok()
                        })
                });
            let moving = train.speed_kmh.is_some_and(|speed| speed > 2.0);
            Vehicle {
                id: format!("{TRAIN_OPERATOR}:{}", train.train_number).into(),
                operator: TRAIN_OPERATOR.to_owned(),
                number: train.train_number,
                latitude: Some(train.position.0),
                longitude: Some(train.position.1),
                bearing: train.heading,
                delay_seconds,
                activity: if moving {
                    VehicleActivity::InTransit
                } else {
                    VehicleActivity::Waiting
                },
                observed_at: train.timestamp,
                stale: now.duration_since(train.timestamp) > STALE_AFTER,
                trip: Some(match scheduled {
                    Some((date, (trip, route, destination))) => VehicleTrip {
                        realtime_id,
                        service_date: date,
                        trip: Some(trip),
                        route: Some(route),
                        destination,
                    },
                    None => VehicleTrip {
                        realtime_id,
                        service_date,
                        trip: None,
                        route: None,
                        destination: None,
                    },
                }),
            }
        })
        .collect())
}

/// Joins vehicles with their scheduled trips. Works without a schedule too.
async fn describe(
    state: &AppState,
    vehicles: Vec<(VehicleKey, VehicleStatus)>,
) -> Result<Vec<Vehicle>, ApiError> {
    let runs: Vec<(String, Date)> = vehicles
        .iter()
        .filter_map(|(_, vehicle)| vehicle.journey.as_ref())
        .filter(|(_, reinforcement)| *reinforcement == 0)
        .map(|(journey, _)| (journey.realtime_id(), journey.operating_day))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut trips = if runs.is_empty() || state.schedule().is_err() {
        Default::default()
    } else {
        run(state, move |store, _| store.trips_by_realtime_id(&runs)).await?
    };
    let now = Timestamp::now();
    Ok(vehicles
        .into_iter()
        .map(|(key, vehicle)| {
            let trip = vehicle.journey.as_ref().map(|(journey, reinforcement)| {
                let realtime_id = journey.realtime_id();
                let scheduled = (*reinforcement == 0)
                    .then(|| trips.remove(&(realtime_id.clone(), journey.operating_day)))
                    .flatten();
                let (trip, route, destination) = match scheduled {
                    Some((trip, route, destination)) => (Some(trip), Some(route), destination),
                    None => (None, None, None),
                };
                VehicleTrip {
                    realtime_id,
                    service_date: journey.operating_day,
                    trip,
                    route,
                    destination,
                }
            });
            let activity = match (vehicle.last_kind, &vehicle.journey) {
                (_, None) | (Kv6Kind::End, _) => VehicleActivity::Idle,
                (Kv6Kind::Init | Kv6Kind::Delay, _) => VehicleActivity::Waiting,
                (Kv6Kind::Arrival | Kv6Kind::OnStop, _) => VehicleActivity::AtStop,
                (Kv6Kind::Departure | Kv6Kind::OnRoute, _) => VehicleActivity::InTransit,
                (Kv6Kind::OffRoute, _) => VehicleActivity::OffRoute,
            };
            Vehicle {
                id: key.to_string().into(),
                operator: key.data_owner,
                number: key.number,
                latitude: vehicle.position.map(|position| position.0),
                longitude: vehicle.position.map(|position| position.1),
                bearing: vehicle.bearing,
                delay_seconds: vehicle.punctuality,
                activity,
                observed_at: vehicle.observed_at,
                stale: now.duration_since(vehicle.observed_at) > STALE_AFTER,
                trip,
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn journey(last: Option<(&str, u32)>, kind: Kv6Kind) -> JourneyStatus {
        let mut journey: JourneyStatus = serde_json::from_value(serde_json::json!({
            "punctuality": 60, "vehicle": null, "progress": "Underway", "last_kind": null,
            "last_stop": null, "last_passage": 0, "cancelled": false, "skipped": [],
            "messages": [], "observed_at": "2026-12-04T10:00:00Z",
            "cancellation_at": null, "kv6_at": null
        }))
        .unwrap();
        journey.last_kind = Some(kind);
        if let Some((code, passage)) = last {
            journey.last_stop = Some(code.to_owned());
            journey.last_passage = passage;
        }
        journey
    }

    /// A loop: A, B, C, B, D.
    fn loop_calls() -> CallCodes {
        ["A", "B", "C", "B", "D"]
            .iter()
            .enumerate()
            .map(|(index, code)| (index as u32 + 1, vec![(*code).to_owned()]))
            .collect()
    }

    fn statuses(journey: &JourneyStatus) -> Vec<Option<CallStatus>> {
        let visits = visits(&loop_calls());
        (0..visits.len())
            .map(|index| call_status(journey, &visits, index))
            .collect()
    }

    #[test]
    fn places_calls_relative_to_the_reported_visit() {
        use CallStatus::*;
        // Departed from the second visit to B.
        assert_eq!(
            statuses(&journey(Some(("B", 1)), Kv6Kind::Departure)),
            [
                Some(Departed),
                Some(Departed),
                Some(Departed),
                Some(Departed),
                Some(Upcoming)
            ]
        );
        // Standing at the first visit to B.
        assert_eq!(
            statuses(&journey(Some(("B", 0)), Kv6Kind::OnStop)),
            [
                Some(Departed),
                Some(AtStop),
                Some(Upcoming),
                Some(Upcoming),
                Some(Upcoming)
            ]
        );
        // Not placed yet.
        assert_eq!(statuses(&journey(None, Kv6Kind::Init)), [None; 5]);
    }

    #[test]
    fn passed_calls_show_what_happened_there() {
        let at = |value: &str| -> Timestamp { value.parse().unwrap() };
        let mut journey = journey(Some(("B", 0)), Kv6Kind::Departure);
        journey.punctuality = Some(120);
        let scheduled = (
            Some(at("2026-12-04T10:00:00Z")),
            Some(at("2026-12-04T10:01:00Z")),
        );
        let passage = StopPassage {
            arrived_at: Some(at("2026-12-04T10:00:30Z")),
            arrival_delay: Some(30),
            departed_at: Some(at("2026-12-04T10:01:40Z")),
            departure_delay: Some(40),
        };
        let times = |status, passage| {
            call_times(
                &journey,
                Some(status),
                passage,
                None,
                None,
                scheduled.0,
                scheduled.1,
            )
        };

        // Passed and reported: what happened there.
        assert_eq!(
            times(CallStatus::Departed, Some(&passage)),
            (passage.arrived_at, passage.departed_at, Some(40))
        );
        // Passed without a report there: unknown, not the current delay.
        assert_eq!(times(CallStatus::Departed, None), (None, None, None));
        // Ahead: the current delay carries on.
        assert_eq!(
            times(CallStatus::Upcoming, None),
            (
                Some(at("2026-12-04T10:02:00Z")),
                Some(at("2026-12-04T10:03:00Z")),
                Some(120)
            )
        );
        // At the stop: arrived as reported, leaving as expected.
        assert_eq!(
            times(CallStatus::AtStop, Some(&passage)),
            (
                passage.arrived_at,
                Some(at("2026-12-04T10:03:00Z")),
                Some(120)
            )
        );
    }

    #[test]
    fn calls_ahead_follow_govi_and_passed_ones_prefer_kv6() {
        let at = |value: &str| -> Timestamp { value.parse().unwrap() };
        let mut journey = journey(Some(("B", 0)), Kv6Kind::Departure);
        journey.punctuality = Some(240);
        let scheduled = (
            Some(at("2026-12-04T10:10:00Z")),
            Some(at("2026-12-04T10:10:00Z")),
        );
        // GOVI has it making up time: three minutes late here, not four.
        let prediction = StopPrediction {
            user_stop_code: "C".to_owned(),
            order: 3,
            status: PassStatus::Driving,
            expected_arrival: Some(at("2026-12-04T10:13:00Z")),
            expected_departure: Some(at("2026-12-04T10:13:00Z")),
            recorded_arrival: None,
            recorded_departure: None,
            target_arrival: Some(at("2026-12-04T10:10:00Z")),
            target_departure: Some(at("2026-12-04T10:10:00Z")),
            updated_at: at("2026-12-04T10:05:00Z"),
        };
        let times = |status, passage, prediction| {
            call_times(
                &journey,
                Some(status),
                passage,
                prediction,
                None,
                scheduled.0,
                scheduled.1,
            )
        };
        assert_eq!(
            times(CallStatus::Upcoming, None, Some(&prediction)),
            (
                prediction.expected_arrival,
                prediction.expected_departure,
                Some(180)
            )
        );
        // Without a prediction, the current delay carries on.
        assert_eq!(times(CallStatus::Upcoming, None, None).2, Some(240));

        // Passed: KV6's report wins over GOVI's record, which fills in.
        let recorded = StopPrediction {
            status: PassStatus::Passed,
            recorded_arrival: Some(at("2026-12-04T10:12:00Z")),
            recorded_departure: Some(at("2026-12-04T10:12:30Z")),
            ..prediction.clone()
        };
        assert_eq!(
            times(CallStatus::Departed, None, Some(&recorded)),
            (
                recorded.recorded_arrival,
                recorded.recorded_departure,
                Some(150)
            )
        );
        let passage = StopPassage {
            arrived_at: Some(at("2026-12-04T10:12:10Z")),
            arrival_delay: Some(130),
            departed_at: Some(at("2026-12-04T10:12:20Z")),
            departure_delay: Some(140),
        };
        assert_eq!(
            times(CallStatus::Departed, Some(&passage), Some(&recorded)),
            (passage.arrived_at, passage.departed_at, Some(140))
        );
        // GOVI's own statuses map onto calls.
        assert_eq!(
            pass_status(PassStatus::Cancelled),
            Some(CallStatus::Skipped)
        );
        assert_eq!(pass_status(PassStatus::Arrived), Some(CallStatus::AtStop));
    }

    #[test]
    fn stops_without_a_forecast_take_the_nearest_earlier_one() {
        let at = |value: &str| -> Timestamp { value.parse().unwrap() };
        let mut journey = journey(Some(("B", 0)), Kv6Kind::Departure);
        journey.punctuality = Some(87);
        let scheduled = Some(at("2026-12-04T10:30:00Z"));
        // GOVI has it caught up (+3 s) a few stops earlier, and never sent
        // this stop: not the current +87.
        let times = call_times(
            &journey,
            Some(CallStatus::Upcoming),
            None,
            None,
            Some(3),
            scheduled,
            scheduled,
        );
        assert_eq!(
            times,
            (
                Some(at("2026-12-04T10:30:03Z")),
                Some(at("2026-12-04T10:30:03Z")),
                Some(3)
            )
        );
        // Ahead of schedule, it is expected to wait before leaving.
        let times = call_times(
            &journey,
            Some(CallStatus::Upcoming),
            None,
            None,
            Some(-20),
            scheduled,
            scheduled,
        );
        assert_eq!(times.1, scheduled);
    }

    #[test]
    fn catching_up_carries_on_past_the_last_forecast() {
        let at = |value: &str| -> Timestamp { value.parse().unwrap() };
        // +18 at 20:27 and +12 at 20:28: six seconds a minute.
        let earlier = [
            (12, at("2026-12-05T20:28:00Z")),
            (18, at("2026-12-05T20:27:00Z")),
        ];
        assert_eq!(
            carried_delay(&earlier, Some(at("2026-12-05T20:30:00Z"))),
            Some(0)
        );
        assert_eq!(
            carried_delay(&earlier, Some(at("2026-12-05T20:29:00Z"))),
            Some(6)
        );
        // One forecast, or a delay not shrinking, holds.
        assert_eq!(
            carried_delay(&earlier[..1], Some(at("2026-12-05T20:40:00Z"))),
            Some(12)
        );
        let growing = [
            (30, at("2026-12-05T20:28:00Z")),
            (20, at("2026-12-05T20:27:00Z")),
        ];
        assert_eq!(
            carried_delay(&growing, Some(at("2026-12-05T20:40:00Z"))),
            Some(30)
        );
        assert_eq!(carried_delay(&[], None), None);
    }

    #[test]
    fn skipped_calls_override_the_position() {
        let mut skipping = journey(Some(("A", 0)), Kv6Kind::Departure);
        skipping.skipped = vec![("B".to_owned(), 1)];
        let result = statuses(&skipping);
        assert_eq!(result[1], Some(CallStatus::Upcoming));
        assert_eq!(result[3], Some(CallStatus::Skipped));
    }
}
