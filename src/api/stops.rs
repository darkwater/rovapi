use axum::{Json, extract::State};
use jiff::Timestamp;
use rovapi_models::{
    DEFAULT_LIMIT, DeparturesPage, DeparturesQuery, MAX_LIMIT, MAX_NEARBY_RADIUS_METRES,
    MAX_RECT_LIMIT, NearbyStop, NearbyStopsQuery, RectQuery, SearchQuery, Stop, StopDetails,
    StopsInRect,
};

use super::{PathParam, QueryParams, coordinate, limit, list_limit, path, query, run};
use crate::{
    error::ApiError,
    storage::{DepartureFilter, DepartureWindow, decode_departure_cursor},
};

pub(crate) async fn details(
    State(state): super::State,
    id: PathParam,
) -> Result<Json<StopDetails>, ApiError> {
    let id = path(id)?;
    run(&state, move |store, _| store.stop_details(&id))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("stop does not exist"))
}

pub(crate) async fn search(
    State(state): super::State,
    params: QueryParams<SearchQuery>,
) -> Result<Json<Vec<Stop>>, ApiError> {
    let params = query(params)?;
    let limit = list_limit(params.limit)?;
    Ok(Json(
        run(&state, move |store, _| {
            store.search_places(&params.q, limit)
        })
        .await?,
    ))
}

pub(crate) async fn nearby(
    State(state): super::State,
    params: QueryParams<NearbyStopsQuery>,
) -> Result<Json<Vec<NearbyStop>>, ApiError> {
    let params = query(params)?;
    let limit = list_limit(params.limit)?;
    let (latitude, longitude) = coordinate(params.lat, params.lon)?;
    if !(0.0..=MAX_NEARBY_RADIUS_METRES).contains(&params.radius) {
        return Err(ApiError::bad_request(format!(
            "radius must be between 0 and {MAX_NEARBY_RADIUS_METRES} metres"
        )));
    }
    Ok(Json(
        run(&state, move |store, _| {
            store.nearby_stops(latitude, longitude, params.radius, limit)
        })
        .await?,
    ))
}

pub(crate) async fn in_rect(
    State(state): super::State,
    params: QueryParams<RectQuery>,
) -> Result<Json<StopsInRect>, ApiError> {
    let params = query(params)?;
    let limit = limit(Some(params.limit), params.limit, MAX_RECT_LIMIT)?;
    let min = coordinate(params.min_lat, params.min_lon)?;
    let max = coordinate(params.max_lat, params.max_lon)?;
    if min.0 > max.0 || min.1 > max.1 {
        return Err(ApiError::bad_request(
            "minimum bounds must not exceed maximum bounds",
        ));
    }
    Ok(Json(
        run(&state, move |store, _| store.stops_in_rect(min, max, limit)).await?,
    ))
}

pub(crate) async fn departures(
    State(state): super::State,
    id: PathParam,
    params: QueryParams<DeparturesQuery>,
) -> Result<Json<DeparturesPage>, ApiError> {
    let id = path(id)?;
    let params = query(params)?;
    let after = params
        .cursor
        .as_deref()
        .map(|cursor| {
            decode_departure_cursor(cursor).ok_or_else(|| ApiError::bad_request("invalid cursor"))
        })
        .transpose()?;
    let window = match (params.date, params.from) {
        (Some(_), Some(_)) => {
            return Err(ApiError::bad_request("use either from or date, not both"));
        }
        (Some(date), None) => DepartureWindow::OperatingDay(date),
        (None, from) => DepartureWindow::From(from.unwrap_or_else(Timestamp::now)),
    };
    let routes = params.routes.as_deref().map(|routes| {
        routes
            .split(',')
            .map(str::trim)
            .filter(|route| !route.is_empty())
            .map(str::to_owned)
            .collect()
    });
    let filter = DepartureFilter {
        window,
        after,
        limit: limit(params.limit, DEFAULT_LIMIT, MAX_LIMIT)?,
        routes,
        direction: params.direction,
        to: params.to.map(|stop| stop.into_inner()),
        include_terminating: params.include_terminating,
    };
    run(&state, move |store, _| store.departures(&id, &filter))
        .await?
        .map(Json)
        .map_err(|missing| ApiError::not_found(format!("{} does not exist", missing.0)))
}
