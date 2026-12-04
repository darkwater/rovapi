//! Live vehicles, and merging realtime data into scheduled responses.

use std::collections::HashSet;

use axum::{Json, extract::State};
use jiff::{Timestamp, civil::Date};
use rovapi_models::{
    CallRealtime, RealtimeSource, RealtimeStatus, RectQuery, TripProgress, Vehicle,
    VehicleActivity, VehicleTrip,
};

use super::{PathParam, QueryParams, coordinate, path, query, run};
use crate::{
    AppState,
    error::ApiError,
    realtime::{
        Kv6Kind,
        state::{
            JourneyProgress, RealtimeState, STALE_AFTER, VehicleKey, VehicleStatus, expected_times,
        },
    },
};

/// Realtime data for a scheduled call of the run `realtime_id` on
/// `service_date`, if that run has been reported.
pub(crate) fn call_realtime(
    state: &AppState,
    realtime_id: Option<&str>,
    service_date: Date,
    scheduled_arrival: Option<Timestamp>,
    scheduled_departure: Option<Timestamp>,
) -> Option<CallRealtime> {
    let journey = state
        .realtime
        .as_ref()?
        .journey_by_realtime_id(realtime_id?, service_date)?;
    let (expected_arrival, expected_departure) =
        expected_times(&journey, scheduled_arrival, scheduled_departure);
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
    })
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
