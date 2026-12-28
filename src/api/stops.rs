use axum::{Json, extract::State};
use jiff::{SignedDuration, Timestamp};
use rovapi_models::{
    DEFAULT_LIMIT, DEFAULT_LINES_HOURS, DeparturesPage, DeparturesQuery, MAX_LIMIT,
    MAX_LINES_HOURS, MAX_NEARBY_RADIUS_METRES, MAX_RECT_LIMIT, MAX_RECT_LIMIT_WITH_LINES,
    NearbyStop, NearbyStopsQuery, RectQuery, StopDetails, StopQuery, StopSearchQuery,
    StopWithLines, StopsInRect,
};

use super::{
    PathParam, QueryParams,
    alerts::stop_alerts,
    bounds, coordinate, limit, list_limit, path, query,
    realtime::{CallRef, RealtimeLookup, TripRun},
    run,
};
use crate::{
    error::ApiError,
    gtfs::service_day::OperatingDay,
    realtime::progress::CallTimes,
    storage::{DepartureFilter, DepartureWindow, LinesWindow, decode_departure_cursor},
};

/// The window for lines listed with stops.
fn lines_window(from: Option<Timestamp>, hours: Option<u32>) -> Result<LinesWindow, ApiError> {
    let hours = hours.unwrap_or(DEFAULT_LINES_HOURS);
    if !(1..=MAX_LINES_HOURS).contains(&hours) {
        return Err(ApiError::bad_request(format!(
            "hours must be between 1 and {MAX_LINES_HOURS}"
        )));
    }
    let from = from.unwrap_or_else(Timestamp::now);
    Ok(LinesWindow {
        from,
        until: from + SignedDuration::from_hours(i64::from(hours)),
    })
}

pub(crate) async fn details(
    State(state): super::State,
    id: PathParam,
    params: QueryParams<StopQuery>,
) -> Result<Json<StopDetails>, ApiError> {
    let id = path(id)?;
    let params = query(params)?;
    let window = lines_window(params.from, params.hours)?;
    let stop = id.clone();
    let mut details = run(&state, move |store, _| store.stop_details(&id, window))
        .await?
        .ok_or_else(|| ApiError::not_found("stop does not exist"))?;
    details.alerts = stop_alerts(&state, stop).await?;
    Ok(Json(details))
}

pub(crate) async fn search(
    State(state): super::State,
    params: QueryParams<StopSearchQuery>,
) -> Result<Json<Vec<StopWithLines>>, ApiError> {
    let params = query(params)?;
    let limit = list_limit(params.limit)?;
    let window = lines_window(params.from, params.hours)?;
    Ok(Json(
        run(&state, move |store, _| {
            store.search_places(&params.q, limit, window)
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
    let centre = coordinate(params.lat, params.lon)?;
    let window = lines_window(params.from, params.hours)?;
    if !(0.0..=MAX_NEARBY_RADIUS_METRES).contains(&params.radius) {
        return Err(ApiError::bad_request(format!(
            "radius must be between 0 and {MAX_NEARBY_RADIUS_METRES} metres"
        )));
    }
    Ok(Json(
        run(&state, move |store, _| {
            store.nearby_stops(centre, params.radius, limit, window)
        })
        .await?,
    ))
}

pub(crate) async fn in_rect(
    State(state): super::State,
    params: QueryParams<RectQuery>,
) -> Result<Json<StopsInRect>, ApiError> {
    let params = query(params)?;
    let max = if params.lines {
        MAX_RECT_LIMIT_WITH_LINES
    } else {
        MAX_RECT_LIMIT
    };
    let limit = limit(Some(params.limit.min(max)), params.limit, max)?;
    let window = params
        .lines
        .then(|| lines_window(params.from, params.hours))
        .transpose()?;
    let bounds = bounds(params.bounds())?;
    Ok(Json(
        run(&state, move |store, _| {
            store.stops_in_rect(&bounds, limit, window, params.detail)
        })
        .await?,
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
        (Some(date), None) => DepartureWindow::OperatingDay(OperatingDay::new(date)),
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
    let stop = id.clone();
    let realtime = state.realtime.clone();
    let (mut page, lookup) = run(&state, move |store, _| {
        let page = match store.departures(&id, &filter)? {
            Ok(page) => page,
            Err(missing) => return Ok(Err(missing)),
        };
        let runs = page.departures.iter().map(|departure| TripRun {
            trip_id: departure.trip.id.as_str(),
            realtime_id: departure.trip.realtime_id.as_deref(),
            service_date: departure.service_date,
        });
        let lookup = RealtimeLookup::build(store, realtime.as_ref(), runs, true)?;
        Ok(Ok((page, lookup)))
    })
    .await?
    .map_err(|missing| ApiError::not_found(format!("{} does not exist", missing.0)))?;
    merge_train_parts(&mut page.departures, &lookup);
    for departure in &mut page.departures {
        departure.realtime = lookup.call(&CallRef {
            trip_id: departure.trip.id.as_str(),
            service_date: departure.service_date,
            stop_sequence: Some(departure.stop_sequence),
            stop_id: Some(departure.stop.id.as_str()),
            scheduled: CallTimes::new(departure.arrival, departure.departure),
        });
    }
    page.alerts = stop_alerts(&state, stop).await?;
    Ok(Json(page))
}

/// The train number of a rail departure at its stop; `None` for other modes.
fn train_number(departure: &rovapi_models::Departure, lookup: &RealtimeLookup) -> Option<u32> {
    lookup.train_number(
        departure.trip.id.as_str(),
        departure.service_date,
        departure.stop_sequence,
    )
}

/// Trains that couple or split appear in the rail timetable once per part,
/// so the joint section would be listed twice. Rows with the same train
/// number, platform and departure time are one train: keep the first and
/// name both destinations ("Maastricht / Heerlen").
fn merge_train_parts(departures: &mut Vec<rovapi_models::Departure>, lookup: &RealtimeLookup) {
    let mut kept: Vec<rovapi_models::Departure> = Vec::with_capacity(departures.len());
    for departure in departures.drain(..) {
        let key = train_number(&departure, lookup)
            .map(|number| (number, departure.stop.id.clone(), departure.departure));
        let twin = key.as_ref().and_then(|key| {
            kept.iter_mut().find(|other| {
                train_number(other, lookup)
                    .map(|number| (number, other.stop.id.clone(), other.departure))
                    .as_ref()
                    == Some(key)
            })
        });
        match twin {
            Some(twin) => {
                if let Some(headsign) = &departure.headsign
                    && !twin
                        .headsign
                        .as_deref()
                        .unwrap_or("")
                        .split(" / ")
                        .any(|existing| existing == headsign)
                {
                    twin.headsign = Some(match &twin.headsign {
                        Some(existing) => format!("{existing} / {headsign}"),
                        None => headsign.clone(),
                    });
                }
            }
            None => kept.push(departure),
        }
    }
    *departures = kept;
}
