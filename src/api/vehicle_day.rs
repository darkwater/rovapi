//! A vehicle's day: the trips it ran and those planned for it.

use std::{collections::HashSet, sync::Arc};

use axum::{Json, extract::State};

use jiff::{Timestamp, civil::Date};
use rovapi_models::{DrivenSpan, VehicleDay, VehicleDayTrip, VehicleId};

use super::{
    PathParam, path, run,
    vehicles::{realtime, vehicle_ref},
};
use crate::{
    error::ApiError,
    gtfs::service_day,
    realtime::{
        VehicleRef,
        state::{LiveRun, RealtimeState, RunSpan},
    },
    storage::{DayTrip, SqliteStore, StorageError},
};

/// Learned trips planned ahead at most, against a loop in what was learned.
const MAX_LEARNED_TRIPS: usize = 40;
/// A learned next trip may depart this long before the trip before it
/// arrives (a timetable that leaves no slack)...
const LEARNED_OVERLAP_SECONDS: u32 = 5 * 60;
/// ...and at most this long after it; a longer break means the vehicle
/// probably went elsewhere in between.
const LEARNED_MAX_BREAK_SECONDS: u32 = 3 * 60 * 60;

/// `/vehicles/{id}/trips`: the trips the vehicle ran (from its reports,
/// for six hours) and those its operator plans for it (from the block of
/// its latest trip), merged and by time. When the operator publishes no
/// blocks, the plan is what vehicles ran after the latest trip on earlier
/// days.
pub(crate) async fn trips(
    State(state): super::State,
    id: PathParam,
) -> Result<Json<VehicleDay>, ApiError> {
    let id = path(id)?;
    let vehicle = vehicle_ref(&id)?;
    let realtime = realtime(&state)?;
    let vehicle_id = VehicleId::from(id);
    let runs = realtime
        .vehicle_history(&vehicle_id)
        .map(|history| history.runs)
        .unwrap_or_default();
    if runs.is_empty() {
        return Err(ApiError::not_found("no trips known for this vehicle"));
    }
    // The run it is on now: the one it last reported, if still in service.
    let current = match vehicle {
        VehicleRef::Train(number) => realtime
            .train_position(number)
            .and_then(|_| runs.last().map(|span| span.run.clone())),
        VehicleRef::Bison(key) => realtime
            .vehicle(&key)
            .and_then(|vehicle| vehicle.journey)
            .map(|run| LiveRun::Journey(run.journey)),
    };
    let learned = Arc::clone(realtime);
    let trips = run(&state, move |store, _| {
        vehicle_day(store, &learned, &runs, current.as_ref())
    })
    .await?;
    Ok(Json(VehicleDay { vehicle_id, trips }))
}

fn vehicle_day(
    store: &SqliteStore,
    realtime: &RealtimeState,
    runs: &[RunSpan],
    current: Option<&LiveRun>,
) -> Result<Vec<VehicleDayTrip>, StorageError> {
    let running = service_day::dates_running_at(Timestamp::now(), &store.timezone()?);
    let candidates = |run: &LiveRun| run.schedule_keys(running);
    let keys: Vec<(String, Date)> = runs.iter().flat_map(|span| candidates(&span.run)).collect();
    let scheduled = store.trips_by_realtime_id(&keys)?;

    // Each run, with its scheduled trip where there is one.
    struct Ran<'a> {
        span: &'a RunSpan,
        key: (String, Date),
        trip: Option<String>,
    }
    let ran: Vec<Ran> = runs
        .iter()
        .map(|span| {
            let options = candidates(&span.run);
            let found = options
                .iter()
                .find_map(|key| Some((key.clone(), scheduled.get(key)?.trip.id.to_string())));
            match found {
                Some((key, trip)) => Ran {
                    span,
                    key,
                    trip: Some(trip),
                },
                None => Ran {
                    span,
                    key: options[0].clone(),
                    trip: None,
                },
            }
        })
        .collect();
    let is_current = |span: &RunSpan| current == Some(&span.run);

    // The block of the latest scheduled trip: what is planned for the
    // vehicle. Without one, what vehicles ran after it on earlier days.
    let mut learned = false;
    let planned: Vec<(String, Date)> = match ran.iter().rev().find(|ran| ran.trip.is_some()) {
        Some(latest) => {
            let (realtime_id, date) = &latest.key;
            let trip = latest.trip.as_deref().unwrap_or_default();
            let block: Vec<_> = store
                .block_trips(trip, *date)?
                .into_iter()
                .map(|trip| (trip, *date))
                .collect();
            if block.is_empty() {
                let after = learned_trips(store, realtime, realtime_id, trip, *date)?;
                learned = !after.is_empty();
                after
            } else {
                block
            }
        }
        None => Vec::new(),
    };

    // All scheduled trips involved, once each.
    let mut wanted: Vec<(String, Date)> = planned.clone();
    for ran in &ran {
        if let Some(trip) = &ran.trip {
            let key = (trip.clone(), ran.key.1);
            if !wanted.contains(&key) {
                wanted.push(key);
            }
        }
    }
    let mut day: Vec<VehicleDayTrip> = store
        .day_trips(&wanted)?
        .into_iter()
        .map(|found| {
            let key = (found.trip.id.to_string(), found.service_date);
            let driven = ran
                .iter()
                .filter(|ran| ran.trip.as_ref() == Some(&key.0) && ran.key.1 == key.1)
                .map(|ran| ran.span)
                .collect::<Vec<_>>();
            let realtime_id = found.trip.realtime_id.clone();
            let mut trip = day_trip(found.service_date, realtime_id, Some(found));
            trip.driven = span_of(&driven);
            trip.current = driven.iter().any(|span| is_current(span));
            trip.planned = planned.contains(&key);
            trip.learned = trip.planned && learned;
            trip
        })
        .collect();
    // Runs not in the schedule (extra vehicles, for instance).
    for ran in ran.iter().filter(|ran| ran.trip.is_none()) {
        let mut trip = day_trip(ran.key.1, Some(ran.key.0.clone()), None);
        trip.driven = span_of(&[ran.span]);
        trip.current = is_current(ran.span);
        day.push(trip);
    }
    day.sort_by_key(|trip| {
        trip.departure
            .or(trip.driven.map(|driven| driven.first_report))
    });
    Ok(day)
}

/// The trips after `trip` (with `realtime_id`, on `date`) that vehicles
/// ran after it in turn on earlier days, as long as each runs on `date`
/// and departs about when the one before it arrives.
fn learned_trips(
    store: &SqliteStore,
    realtime: &RealtimeState,
    realtime_id: &str,
    trip: &str,
    date: Date,
) -> Result<Vec<(String, Date)>, StorageError> {
    let mut planned = Vec::new();
    let Some(mut arrival) = store
        .day_trips(&[(trip.to_owned(), date)])?
        .pop()
        .and_then(|found| found.arrival_seconds)
    else {
        return Ok(planned);
    };
    let mut seen = HashSet::from([realtime_id.to_owned()]);
    let mut previous = realtime_id.to_owned();
    while planned.len() < MAX_LEARNED_TRIPS {
        let Some(next) = realtime.learned_successor(&previous, date) else {
            break;
        };
        if !seen.insert(next.clone()) {
            break;
        }
        let key = (next.clone(), date);
        let Some(scheduled) = store
            .trips_by_realtime_id(std::slice::from_ref(&key))?
            .remove(&key)
        else {
            break;
        };
        let trip = (scheduled.trip.id.to_string(), date);
        let Some(found) = store.day_trips(std::slice::from_ref(&trip))?.pop() else {
            break;
        };
        let fits = found.departure_seconds.is_some_and(|departure| {
            departure + LEARNED_OVERLAP_SECONDS >= arrival
                && departure <= arrival + LEARNED_MAX_BREAK_SECONDS
        });
        let Some(next_arrival) = found.arrival_seconds.filter(|_| fits) else {
            break;
        };
        planned.push(trip);
        arrival = next_arrival;
        previous = next;
    }
    Ok(planned)
}

/// A trip of the vehicle's day, with its schedule where it has one; not
/// driven, current or planned until the caller says so.
fn day_trip(
    service_date: Date,
    realtime_id: Option<String>,
    scheduled: Option<DayTrip>,
) -> VehicleDayTrip {
    let mut trip = VehicleDayTrip {
        service_date,
        realtime_id,
        trip: None,
        route: None,
        origin: None,
        destination: None,
        departure: None,
        arrival: None,
        departure_seconds: None,
        arrival_seconds: None,
        driven: None,
        planned: false,
        learned: false,
        current: false,
    };
    if let Some(found) = scheduled {
        trip.trip = Some(found.trip);
        trip.route = Some(found.route);
        trip.origin = found.origin;
        trip.destination = found.destination;
        trip.departure = found.departure;
        trip.arrival = found.arrival;
        trip.departure_seconds = found.departure_seconds;
        trip.arrival_seconds = found.arrival_seconds;
    }
    trip
}

/// The first and last report over a trip's runs.
fn span_of(spans: &[&RunSpan]) -> Option<DrivenSpan> {
    Some(DrivenSpan {
        first_report: spans.iter().map(|span| span.from).min()?,
        last_report: spans.iter().map(|span| span.until).max()?,
    })
}
