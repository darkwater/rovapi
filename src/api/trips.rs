use axum::{Json, extract::State};
use rovapi_models::{TripDetails, TripQuery, TripShape};

use super::{PathParam, QueryParams, path, query, run};
use crate::error::ApiError;

pub(crate) async fn details(
    State(state): super::State,
    id: PathParam,
    params: QueryParams<TripQuery>,
) -> Result<Json<TripDetails>, ApiError> {
    let id = path(id)?;
    let params = query(params)?;
    run(&state, move |store, _| store.trip_details(&id, params.date))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("trip does not exist"))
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
