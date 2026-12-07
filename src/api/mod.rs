//! HTTP handlers. Each one validates its input, then runs one storage query on
//! the active schedule.

pub(crate) mod alerts;
pub(crate) mod live;
pub(crate) mod metrics;
pub(crate) mod realtime;
pub(crate) mod routes;
pub(crate) mod schedule;
pub(crate) mod stops;
pub(crate) mod trips;
pub(crate) mod vehicle_day;
pub(crate) mod vehicles;

use std::sync::Arc;

use axum::extract::{
    Query, RawPathParams,
    rejection::{QueryRejection, RawPathParamsRejection},
};
use rovapi_models::{Bounds, MAX_LIMIT};

use crate::{
    AppState,
    error::ApiError,
    geo::LatLon,
    storage::{SqliteReader, SqliteStore, StorageError},
};

pub(crate) type State = axum::extract::State<Arc<AppState>>;
/// An ID in the URL path, still encoded; see [`path`].
pub(crate) type PathParam = Result<RawPathParams, RawPathParamsRejection>;
pub(crate) type QueryParams<T> = Result<Query<T>, QueryRejection>;

/// Runs `query` against the active schedule.
pub(crate) async fn run<T, F>(state: &AppState, query: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&SqliteStore, &SqliteReader) -> Result<T, StorageError> + Send + 'static,
{
    let reader = state.schedule()?;
    let inner = reader.clone();
    reader
        .run(move |store| query(store, &inner))
        .await
        .map_err(ApiError::storage)
}

/// The ID in the path: percent-encoded, or written with the readable
/// stand-ins of [`rovapi_models::encode_path_segment`] (`~` for `#`).
pub(crate) fn path(param: PathParam) -> Result<String, ApiError> {
    let params = param.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;
    let (_, raw) = params
        .iter()
        .next()
        .ok_or_else(|| ApiError::bad_request("missing ID in the path"))?;
    rovapi_models::decode_path_segment(raw)
        .ok_or_else(|| ApiError::bad_request("the ID in the path is not validly encoded"))
}

pub(crate) fn query<T>(params: QueryParams<T>) -> Result<T, ApiError> {
    params.map(|Query(value)| value).map_err(ApiError::query)
}

pub(crate) fn limit(limit: Option<usize>, default: usize, max: usize) -> Result<usize, ApiError> {
    let limit = limit.unwrap_or(default);
    if !(1..=max).contains(&limit) {
        return Err(ApiError::bad_request(format!(
            "limit must be between 1 and {max}"
        )));
    }
    Ok(limit)
}

pub(crate) fn list_limit(value: usize) -> Result<usize, ApiError> {
    limit(Some(value), value, MAX_LIMIT)
}

pub(crate) fn coordinate(latitude: f64, longitude: f64) -> Result<LatLon, ApiError> {
    let position = LatLon::new(latitude, longitude);
    if position.is_valid() {
        Ok(position)
    } else {
        Err(ApiError::bad_request(
            "coordinates must be finite WGS84 latitude and longitude",
        ))
    }
}

pub(crate) const INVALID_BOUNDS: &str =
    "bounds must be WGS84 coordinates with minimums not above maximums";

pub(crate) fn bounds(bounds: Bounds) -> Result<Bounds, ApiError> {
    if bounds.is_valid() {
        Ok(bounds)
    } else {
        Err(ApiError::bad_request(INVALID_BOUNDS))
    }
}
