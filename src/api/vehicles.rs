//! Live vehicles and trains, with the trips they are on.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use axum::{Json, extract::State};
use jiff::{Timestamp, civil::Date};
use rovapi_models::{
    EstimatedCall, RealtimeSource, RealtimeStatus, RectQuery, Vehicle, VehicleActivity, VehicleId,
    VehicleTrip,
};

use super::{PathParam, QueryParams, bounds, path, query, run};
use crate::{
    AppState,
    error::ApiError,
    gtfs::service_day,
    realtime::{
        Kv6Kind, RealtimeTripId, VehicleKey, VehicleRef,
        estimates::{Estimate, TRIP_VEHICLE_PREFIX},
        infoplus::TrainPosition,
        progress::delay_seconds,
        state::{LiveRun, RealtimeState, STALE_AFTER, VehicleStatus},
    },
    storage::{DayTrip, ScheduledRun},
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
        Some(run) => (Some(run.trip), Some(run.route), run.destination),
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
    let mut estimates = realtime.estimates_in(&bounds);
    // They replace positions reported long ago.
    let estimated: HashSet<_> = estimates.iter().map(|e| e.live.id.clone()).collect();
    described.retain(|vehicle| !estimated.contains(&vehicle.id));
    estimates.sort_by(|left, right| left.live.id.as_str().cmp(right.live.id.as_str()));
    estimates.truncate(params.limit.saturating_sub(described.len()));
    described.extend(describe_estimates(&state, estimates).await?);
    Ok(Json(described))
}

pub(crate) async fn details(
    State(state): super::State,
    id: PathParam,
) -> Result<Json<Vehicle>, ApiError> {
    let id = path(id)?;
    if let Some(estimate) = realtime(&state)?.estimate(&VehicleId::from(id.clone())) {
        return describe_estimates(&state, vec![estimate])
            .await?
            .pop()
            .map(Json)
            .ok_or_else(|| ApiError::not_found("vehicle is not on its way any more"));
    }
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
            let trip = Some(vehicle_trip(realtime_id, service_date, scheduled));
            Vehicle {
                id: VehicleRef::Train(train.train_number).id(),
                operator: trip.as_ref().map(train_operator).unwrap_or_default(),
                number: Some(train.train_number),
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
                trip,
                estimated: None,
            }
        })
        .collect())
}

/// The code of the operator of a train, by its scheduled trip.
fn train_operator(trip: &VehicleTrip) -> String {
    let agency = trip
        .route
        .as_ref()
        .and_then(|route| route.agency_id.as_ref());
    agency.map_or_else(String::new, |agency| agency.brand().to_owned())
}

/// Joins estimated vehicles with their trips.
async fn describe_estimates(
    state: &AppState,
    estimates: Vec<Estimate>,
) -> Result<Vec<Vehicle>, ApiError> {
    if estimates.is_empty() {
        return Ok(Vec::new());
    }
    let trips: Vec<(String, Date)> = estimates
        .iter()
        .map(|estimate| (estimate.trip_id.clone(), estimate.service_date))
        .collect();
    let trips = run(state, move |store, _| store.day_trips(&trips)).await?;
    let mut trips: HashMap<(String, Date), DayTrip> = trips
        .into_iter()
        .map(|trip| ((trip.trip.id.to_string(), trip.service_date), trip))
        .collect();
    let now = Timestamp::now();
    Ok(estimates
        .into_iter()
        .filter_map(|estimate| {
            let live = estimate.live;
            let estimated = live.estimated?;
            let waiting = |call: &EstimatedCall| call.at > now;
            let vehicle = VehicleRef::parse(live.id.as_str())
                .filter(|_| !live.id.as_str().starts_with(TRIP_VEHICLE_PREFIX));
            let trip = trips
                .remove(&(estimate.trip_id, estimate.service_date))
                .map(|day| VehicleTrip {
                    realtime_id: day.trip.realtime_id.clone().unwrap_or_default(),
                    service_date: day.service_date,
                    trip: Some(day.trip),
                    route: Some(day.route),
                    destination: day.destination,
                });
            let (operator, number) = match vehicle {
                Some(VehicleRef::Train(number)) => (
                    trip.as_ref().map(train_operator).unwrap_or_default(),
                    Some(number),
                ),
                Some(VehicleRef::Bison(key)) => (key.data_owner, Some(key.number)),
                None => (String::new(), None),
            };
            Some(Vehicle {
                id: live.id,
                operator,
                number,
                latitude: Some(live.latitude),
                longitude: Some(live.longitude),
                bearing: live.bearing,
                delay_seconds: estimated.delay_seconds,
                activity: if estimated.previous.as_ref().is_some_and(waiting) {
                    VehicleActivity::AtStop
                } else {
                    VehicleActivity::InTransit
                },
                observed_at: live.observed_at,
                stale: false,
                trip,
                estimated: Some(estimated),
            })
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
                number: Some(key.number),
                latitude: vehicle.position.map(|position| position.lat),
                longitude: vehicle.position.map(|position| position.lon),
                bearing: vehicle.bearing,
                delay_seconds: vehicle.punctuality,
                activity,
                observed_at: vehicle.observed_at,
                stale: now.duration_since(vehicle.observed_at) > STALE_AFTER,
                trip,
                estimated: None,
            }
        })
        .collect())
}
