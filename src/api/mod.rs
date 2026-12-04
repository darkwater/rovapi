//! HTTP handlers. Each one validates its input, then runs one storage query on
//! the active schedule.

pub(crate) mod live;
pub(crate) mod routes;
pub(crate) mod schedule;
pub(crate) mod stops;
pub(crate) mod trips;
pub(crate) mod vehicles;

use std::sync::Arc;

use axum::extract::{
    Path, Query,
    rejection::{PathRejection, QueryRejection},
};
use rovapi_models::MAX_LIMIT;

use crate::{
    AppState,
    error::ApiError,
    storage::{SqliteReader, SqliteStore, StorageError},
};

pub(crate) type State = axum::extract::State<Arc<AppState>>;
pub(crate) type PathParam = Result<Path<String>, PathRejection>;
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

pub(crate) fn path(param: PathParam) -> Result<String, ApiError> {
    param.map(|Path(value)| value).map_err(ApiError::path)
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

pub(crate) fn coordinate(latitude: f64, longitude: f64) -> Result<(f64, f64), ApiError> {
    if latitude.is_finite()
        && longitude.is_finite()
        && (-90.0..=90.0).contains(&latitude)
        && (-180.0..=180.0).contains(&longitude)
    {
        Ok((latitude, longitude))
    } else {
        Err(ApiError::bad_request(
            "coordinates must be finite WGS84 latitude and longitude",
        ))
    }
}
