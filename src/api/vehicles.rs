//! Live vehicles and trains, with the trips they are on.

use std::{collections::HashSet, sync::Arc};

use axum::{Json, extract::State};
use jiff::{Timestamp, civil::Date};
use rovapi_models::{
    RealtimeSource, RealtimeStatus, RectQuery, Vehicle, VehicleActivity, VehicleTrip,
};

use super::{PathParam, QueryParams, bounds, path, query, run};
use crate::{
    AppState,
    error::ApiError,
    gtfs::service_day,
    realtime::{
        Kv6Kind, RealtimeTripId, VehicleKey, VehicleRef,
        ids::TRAIN_OPERATOR,
        infoplus::TrainPosition,
        progress::delay_seconds,
        state::{LiveRun, RealtimeState, STALE_AFTER, VehicleStatus},
    },
    storage::ScheduledRun,
};

/// The realtime state, or the error for a server running without it.
pub(crate) fn realtime(state: &AppState) -> Result<&Arc<RealtimeState>, ApiError> {
    state
        .realtime
        .as_ref()
        .ok_or_else(|| ApiError::unavailable("realtime_unavailable", "realtime data is disabled"))
}

/// The trip a vehicle is on, with its scheduled trip where known.
fn vehicle_trip(
    realtime_id: String,
    service_date: Date,
    scheduled: Option<ScheduledRun>,
) -> VehicleTrip {
    let (trip, route, destination) = match scheduled {
        Some((trip, route, destination)) => (Some(trip), Some(route), destination),
        None => (None, None, None),
    };
    VehicleTrip {
        realtime_id,
        service_date,
        trip,
        route,
        destination,
    }
}

pub(crate) async fn in_rect(
    State(state): super::State,
    params: QueryParams<RectQuery>,
) -> Result<Json<Vec<Vehicle>>, ApiError> {
    let params = query(params)?;
    let bounds = bounds(params.bounds())?;
    let realtime = realtime(&state)?;
    let mut vehicles = realtime.vehicles_in(&bounds);
    vehicles.sort_by(|left, right| left.0.cmp(&right.0));
    vehicles.truncate(params.limit);
    let mut trains = realtime.train_positions_in(&bounds);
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
    let key = match vehicle_ref(&id)? {
        VehicleRef::Train(number) => {
            let train = realtime(&state)?
                .train_position(number)
                .ok_or_else(|| ApiError::not_found("train has not reported recently"))?;
            return describe_trains(&state, vec![train])
                .await?
                .pop()
                .map(Json)
                .ok_or_else(|| ApiError::not_found("train has not reported recently"));
        }
        VehicleRef::Bison(key) => key,
    };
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

pub(crate) fn vehicle_ref(id: &str) -> Result<VehicleRef, ApiError> {
    VehicleRef::parse(id).ok_or_else(|| ApiError::bad_request("vehicle IDs look like GVB:2090"))
}

/// Joins train positions with their scheduled trips: the train number on
/// today's or, for trains running past midnight, yesterday's service date.
async fn describe_trains(
    state: &AppState,
    trains: Vec<TrainPosition>,
) -> Result<Vec<Vehicle>, ApiError> {
    let Some(realtime) = state.realtime.clone() else {
        return Ok(Vec::new());
    };
    let timezone = match state.schedule() {
        Ok(schedule) => schedule.timezone().clone(),
        Err(_) => crate::dutch_time::zone(),
    };
    let dates = service_day::dates_running_at(Timestamp::now(), &timezone);
    let today = dates[0];
    let runs: Vec<(String, Date)> = trains
        .iter()
        .flat_map(|train| LiveRun::Train(train.train_number).schedule_keys(dates))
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
            let (service_date, scheduled) = LiveRun::Train(train.train_number)
                .schedule_keys(dates)
                .into_iter()
                .find_map(|key| {
                    let date = key.1;
                    trips.remove(&key).map(|found| (date, Some(found)))
                })
                .unwrap_or((today, None));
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
                        .and_then(|(planned, actual)| delay_seconds(actual, planned))
                });
            let moving = train.speed_kmh.is_some_and(|speed| speed > 2.0);
            let realtime_id = RealtimeTripId::Train(train.train_number).to_string();
            Vehicle {
                id: VehicleRef::Train(train.train_number).id(),
                operator: TRAIN_OPERATOR.to_owned(),
                number: train.train_number,
                latitude: Some(train.position.lat),
                longitude: Some(train.position.lon),
                bearing: train.heading,
                delay_seconds,
                activity: if moving {
                    VehicleActivity::InTransit
                } else {
                    VehicleActivity::Waiting
                },
                observed_at: train.timestamp,
                stale: now.duration_since(train.timestamp) > STALE_AFTER,
                trip: Some(vehicle_trip(realtime_id, service_date, scheduled)),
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
        .filter(|run| run.is_planned())
        .map(|run| {
            (
                run.journey.realtime_id().to_string(),
                run.journey.operating_day,
            )
        })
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
            let trip = vehicle.journey.as_ref().map(|run| {
                let journey = &run.journey;
                let realtime_id = journey.realtime_id().to_string();
                let scheduled = run
                    .is_planned()
                    .then(|| trips.remove(&(realtime_id.clone(), journey.operating_day)))
                    .flatten();
                vehicle_trip(realtime_id, journey.operating_day, scheduled)
            });
            let activity = match (vehicle.last_kind, &vehicle.journey) {
                (_, None) | (Kv6Kind::End, _) => VehicleActivity::Idle,
                (Kv6Kind::Init | Kv6Kind::Delay, _) => VehicleActivity::Waiting,
                (Kv6Kind::Arrival | Kv6Kind::OnStop, _) => VehicleActivity::AtStop,
                (Kv6Kind::Departure | Kv6Kind::OnRoute, _) => VehicleActivity::InTransit,
                (Kv6Kind::OffRoute, _) => VehicleActivity::OffRoute,
            };
            Vehicle {
                id: key.id(),
                operator: key.data_owner,
                number: key.number,
                latitude: vehicle.position.map(|position| position.lat),
                longitude: vehicle.position.map(|position| position.lon),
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
