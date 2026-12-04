//! Live vehicles, and merging realtime data into scheduled responses.

use std::collections::HashSet;

use axum::{Json, extract::State};
use jiff::{Timestamp, civil::Date};
use rovapi_models::{
    Alert, CallRealtime, CallStatus, RealtimeSource, RealtimeStatus, RectQuery, StopId,
    TripProgress, Vehicle, VehicleActivity, VehicleTrip,
};

use super::{PathParam, QueryParams, coordinate, path, query, run};
use crate::{
    AppState,
    error::ApiError,
    realtime::{
        Kv6Kind,
        kv15::StopMessage,
        state::{
            JourneyProgress, JourneyStatus, RealtimeState, STALE_AFTER, VehicleKey, VehicleStatus,
            expected_times,
        },
    },
};

/// A trip's calls with the operator's stop codes: `(stop sequence, codes)`.
pub(crate) type CallCodes = Vec<(u32, Vec<String>)>;

/// Realtime data for a scheduled call of the run `realtime_id` on
/// `service_date`, if that run has been reported. With the trip's calls and
/// this call's stop sequence, it also says where the vehicle is relative to
/// the call.
pub(crate) fn call_realtime(
    state: &AppState,
    realtime_id: Option<&str>,
    service_date: Date,
    scheduled_arrival: Option<Timestamp>,
    scheduled_departure: Option<Timestamp>,
    placement: Option<(&CallCodes, u32)>,
) -> Option<CallRealtime> {
    let journey = state
        .realtime
        .as_ref()?
        .journey_by_realtime_id(realtime_id?, service_date)?;
    let visits = placement.map(|(calls, sequence)| (visits(calls), sequence));
    let this_call = visits.as_ref().and_then(|(visits, sequence)| {
        visits
            .iter()
            .position(|(call, _)| call == sequence)
            .map(|index| (visits, index))
    });
    let status = this_call.and_then(|(visits, index)| call_status(&journey, visits, index));
    let skipped = status == Some(CallStatus::Skipped);
    let (expected_arrival, expected_departure) = if skipped {
        (None, None)
    } else {
        expected_times(&journey, scheduled_arrival, scheduled_departure)
    };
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
        delay_seconds: journey.punctuality,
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
    })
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
    let mut vehicles = realtime(&state)?.vehicles_in_rect(min, max);
    vehicles.sort_by(|left, right| left.0.cmp(&right.0));
    vehicles.truncate(params.limit);
    Ok(Json(describe(&state, vehicles).await?))
}

pub(crate) async fn details(
    State(state): super::State,
    id: PathParam,
) -> Result<Json<Vehicle>, ApiError> {
    let id = path(id)?;
    let key = VehicleKey::parse(&id)
        .ok_or_else(|| ApiError::bad_request("vehicle IDs look like GVB:2090"))?;
    let vehicle = realtime(&state)?
        .vehicle(&key)
        .ok_or_else(|| ApiError::not_found("vehicle has not reported recently"))?;
    describe(&state, vec![(key, vehicle)])
        .await?
        .pop()
        .map(Json)
        .ok_or_else(|| ApiError::not_found("vehicle has not reported recently"))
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
    fn skipped_calls_override_the_position() {
        let mut skipping = journey(Some(("A", 0)), Kv6Kind::Departure);
        skipping.skipped = vec![("B".to_owned(), 1)];
        let result = statuses(&skipping);
        assert_eq!(result[1], Some(CallStatus::Upcoming));
        assert_eq!(result[3], Some(CallStatus::Skipped));
    }
}
