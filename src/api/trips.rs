use axum::{Json, extract::State};
use rovapi_models::{TripDetails, TripQuery, TripShape};

use super::{
    PathParam, QueryParams, path, query, run,
    vehicles::{ScheduledCall, call_codes, call_realtime, train_numbers},
};
use crate::error::ApiError;

pub(crate) async fn details(
    State(state): super::State,
    id: PathParam,
    params: QueryParams<TripQuery>,
) -> Result<Json<TripDetails>, ApiError> {
    let id = path(id)?;
    let params = query(params)?;
    let mut trip = run(&state, move |store, _| store.trip_details(&id, params.date))
        .await?
        .ok_or_else(|| ApiError::not_found("trip does not exist"))?;
    if let Some(date) = trip.service_date {
        let codes = call_codes(
            &state,
            vec![(
                trip.trip.id.to_string(),
                trip.trip.realtime_id.clone(),
                date,
            )],
        )
        .await?;
        let calls = codes.get(trip.trip.id.as_str());
        let parts = train_numbers(
            &state,
            vec![(trip.trip.id.to_string(), trip.trip.realtime_id.clone())],
        )
        .await?;
        let parts = parts.get(trip.trip.id.as_str());
        for call in &mut trip.calls {
            call.realtime = call_realtime(
                &state,
                ScheduledCall {
                    realtime_id: trip.trip.realtime_id.as_deref(),
                    service_date: date,
                    stop_id: Some(call.stop.id.as_str()),
                    arrival: call.arrival,
                    departure: call.departure,
                    placement: calls.map(|calls| (calls, call.stop_sequence)),
                    train_numbers: parts.map(|parts| (parts.as_slice(), call.stop_sequence)),
                },
            );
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
