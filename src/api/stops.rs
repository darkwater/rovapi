use axum::{Json, extract::State};
use jiff::{SignedDuration, Timestamp};
use rovapi_models::{
    DEFAULT_LIMIT, DEFAULT_LINES_HOURS, DeparturesPage, DeparturesQuery, MAX_LIMIT,
    MAX_LINES_HOURS, MAX_NEARBY_RADIUS_METRES, MAX_RECT_LIMIT, MAX_RECT_LIMIT_WITH_LINES,
    NearbyStop, NearbyStopsQuery, RectQuery, StopDetails, StopQuery, StopSearchQuery,
    StopWithLines, StopsInRect,
};

use super::{
    PathParam, QueryParams, coordinate, limit, list_limit, path, query, run,
    vehicles::{ScheduledCall, call_codes, call_realtime, stop_alerts, train_numbers},
};
use crate::{
    error::ApiError,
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
    let (latitude, longitude) = coordinate(params.lat, params.lon)?;
    let window = lines_window(params.from, params.hours)?;
    if !(0.0..=MAX_NEARBY_RADIUS_METRES).contains(&params.radius) {
        return Err(ApiError::bad_request(format!(
            "radius must be between 0 and {MAX_NEARBY_RADIUS_METRES} metres"
        )));
    }
    Ok(Json(
        run(&state, move |store, _| {
            store.nearby_stops(latitude, longitude, params.radius, limit, window)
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
    let min = coordinate(params.min_lat, params.min_lon)?;
    let max = coordinate(params.max_lat, params.max_lon)?;
    if min.0 > max.0 || min.1 > max.1 {
        return Err(ApiError::bad_request(
            "minimum bounds must not exceed maximum bounds",
        ));
    }
    Ok(Json(
        run(&state, move |store, _| {
            store.stops_in_rect(min, max, limit, window)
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
    let stop = id.clone();
    let mut page = run(&state, move |store, _| store.departures(&id, &filter))
        .await?
        .map_err(|missing| ApiError::not_found(format!("{} does not exist", missing.0)))?;
    let codes = call_codes(
        &state,
        page.departures
            .iter()
            .map(|departure| {
                (
                    departure.trip.id.to_string(),
                    departure.trip.realtime_id.clone(),
                    departure.service_date,
                )
            })
            .collect(),
    )
    .await?;
    let numbers = train_numbers(
        &state,
        page.departures
            .iter()
            .map(|departure| {
                (
                    departure.trip.id.to_string(),
                    departure.trip.realtime_id.clone(),
                )
            })
            .collect(),
    )
    .await?;
    merge_train_parts(&mut page.departures, &numbers);
    for departure in &mut page.departures {
        let parts = numbers
            .get(departure.trip.id.as_str())
            .map(|parts| (parts.as_slice(), departure.stop_sequence));
        let placement = codes
            .get(departure.trip.id.as_str())
            .map(|calls| (calls, departure.stop_sequence));
        departure.realtime = call_realtime(
            &state,
            ScheduledCall {
                realtime_id: departure.trip.realtime_id.as_deref(),
                service_date: departure.service_date,
                stop_id: Some(departure.stop.id.as_str()),
                arrival: departure.arrival,
                departure: departure.departure,
                placement,
                train_numbers: parts,
            },
        );
    }
    page.alerts = stop_alerts(&state, stop).await?;
    Ok(Json(page))
}

/// The train number of a rail departure at its stop, accounting for trains
/// that change number on the way; `None` for other modes.
fn train_number(
    departure: &rovapi_models::Departure,
    numbers: &std::collections::HashMap<String, Vec<(u32, u32, u32)>>,
) -> Option<u32> {
    let own: u32 = departure
        .trip
        .realtime_id
        .as_deref()?
        .strip_prefix("IFF:")?
        .parse()
        .ok()?;
    let sequence = departure.stop_sequence;
    Some(
        numbers
            .get(departure.trip.id.as_str())
            .and_then(|parts| {
                parts
                    .iter()
                    .rfind(|(_, first, last)| (*first..=*last).contains(&sequence))
            })
            .map_or(own, |(number, _, _)| *number),
    )
}

/// Trains that couple or split appear in the rail timetable once per part,
/// so the joint section would be listed twice. Rows with the same train
/// number, platform and departure time are one train: keep the first and
/// name both destinations ("Maastricht / Heerlen").
fn merge_train_parts(
    departures: &mut Vec<rovapi_models::Departure>,
    numbers: &std::collections::HashMap<String, Vec<(u32, u32, u32)>>,
) {
    let mut kept: Vec<rovapi_models::Departure> = Vec::with_capacity(departures.len());
    for departure in departures.drain(..) {
        let key = train_number(&departure, numbers)
            .map(|number| (number, departure.stop.id.clone(), departure.departure));
        let twin = key.as_ref().and_then(|key| {
            kept.iter_mut().find(|other| {
                train_number(other, numbers)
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
