use axum::{Json, extract::State};
use jiff::Timestamp;
use rovapi_models::{
    DEFAULT_LIMIT, MAX_LIMIT, RouteDetails, RouteSummary, RouteTripsPage, RouteTripsQuery,
    SearchQuery,
};

use super::{
    PathParam, QueryParams, limit, list_limit, path, query,
    realtime::{CallRef, RealtimeLookup, TripRun},
    run,
};
use crate::{
    error::ApiError,
    gtfs::service_day::OperatingDay,
    realtime::progress::CallTimes,
    storage::{RouteTripsFilter, decode_route_trips_cursor},
};

pub(crate) async fn search(
    State(state): super::State,
    params: QueryParams<SearchQuery>,
) -> Result<Json<Vec<RouteSummary>>, ApiError> {
    let params = query(params)?;
    let limit = list_limit(params.limit)?;
    Ok(Json(
        run(&state, move |store, _| {
            store.search_routes(&params.q, limit)
        })
        .await?,
    ))
}

pub(crate) async fn details(
    State(state): super::State,
    id: PathParam,
) -> Result<Json<RouteDetails>, ApiError> {
    let id = path(id)?;
    run(&state, move |store, _| store.route_details(&id))
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found("route does not exist"))
}

pub(crate) async fn trips(
    State(state): super::State,
    id: PathParam,
    params: QueryParams<RouteTripsQuery>,
) -> Result<Json<RouteTripsPage>, ApiError> {
    let id = path(id)?;
    let params = query(params)?;
    let after = params
        .cursor
        .as_deref()
        .map(|cursor| {
            decode_route_trips_cursor(cursor).ok_or_else(|| ApiError::bad_request("invalid cursor"))
        })
        .transpose()?;
    let limit = limit(params.limit, DEFAULT_LIMIT, MAX_LIMIT)?;
    let realtime = state.realtime.clone();
    let (mut page, lookup) = run(&state, move |store, reader| {
        let filter = RouteTripsFilter {
            day: params.date.map_or_else(
                || OperatingDay::containing(Timestamp::now(), reader.timezone()),
                OperatingDay::new,
            ),
            direction: params.direction,
            after,
            limit,
        };
        let Some(page) = store.route_trips(&id, &filter)? else {
            return Ok(None);
        };
        let runs = page.trips.iter().map(|trip| TripRun {
            trip_id: trip.trip.id.as_str(),
            realtime_id: trip.trip.realtime_id.as_deref(),
            service_date: trip.service_date,
        });
        let lookup = RealtimeLookup::build(store, realtime.as_ref(), runs, false)?;
        Ok(Some((page, lookup)))
    })
    .await?
    .ok_or_else(|| ApiError::not_found("route does not exist"))?;
    for trip in &mut page.trips {
        trip.realtime = lookup.call(&CallRef {
            trip_id: trip.trip.id.as_str(),
            service_date: trip.service_date,
            stop_sequence: None,
            stop_id: None,
            scheduled: CallTimes::new(trip.last_arrival, trip.first_departure),
        });
    }
    Ok(Json(page))
}
