use axum::{Json, extract::State};
use rovapi_models::{TripDetails, TripQuery, TripShape};

use super::{
    PathParam, QueryParams, path, query,
    realtime::{CallRef, RealtimeLookup, TripRun},
    run,
};
use crate::{error::ApiError, realtime::progress::CallTimes};

pub(crate) async fn details(
    State(state): super::State,
    id: PathParam,
    params: QueryParams<TripQuery>,
) -> Result<Json<TripDetails>, ApiError> {
    let id = path(id)?;
    let params = query(params)?;
    let realtime = state.realtime.clone();
    let (mut trip, lookup) = run(&state, move |store, _| {
        let Some(trip) = store.trip_details(&id, params.date)? else {
            return Ok(None);
        };
        let runs = trip.service_date.map(|service_date| TripRun {
            trip_id: trip.trip.id.as_str(),
            realtime_id: trip.trip.realtime_id.as_deref(),
            service_date,
        });
        let lookup = RealtimeLookup::build(store, realtime.as_ref(), runs, true)?;
        Ok(Some((trip, lookup)))
    })
    .await?
    .ok_or_else(|| ApiError::not_found("trip does not exist"))?;
    if let Some(service_date) = trip.service_date {
        for call in &mut trip.calls {
            call.realtime = lookup.call(&CallRef {
                trip_id: trip.trip.id.as_str(),
                service_date,
                stop_sequence: Some(call.stop_sequence),
                stop_id: Some(call.stop.id.as_str()),
                scheduled: CallTimes::new(call.arrival, call.departure),
            });
        }
    }
    Ok(Json(trip))
}

pub(crate) async fn shape(
    State(state): super::State,
    id: PathParam,
) -> Result<Json<TripShape>, ApiError> {
    let id = path(id)?;
    run(&state, move |store, _| store.trip_shape(&id))
        .await?
        .map(Json)
        .map_err(|missing| ApiError::not_found(format!("{} does not exist", missing.0)))
}
