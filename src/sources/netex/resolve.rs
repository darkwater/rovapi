//! Joins the raw tables into journeys with operating days and stop times.

use std::{collections::HashMap, rc::Rc};

use jiff::civil::Date;

use super::{
    Call, Journey, NetexTimetable, ParseError, Shape,
    scan::{Collected, Pattern, RawJourney, Route, TimeDemand},
};
use crate::realtime::rd;

/// A call relative to the departure of the first pattern point.
struct RelativeCall {
    stop: String,
    /// Seconds after the first departure.
    arrival: Option<f64>,
    departure: Option<f64>,
    boarding: bool,
    alighting: bool,
    distance: Option<f64>,
}

/// A route's geometry and the distance at each of its route points.
struct ShapeInfo {
    points: Vec<(f64, f64, f64)>,
    cumulative: Vec<f64>,
}

#[derive(Default)]
struct Dropped {
    no_pattern: usize,
    no_line: usize,
    no_times: usize,
    no_dates: usize,
    few_calls: usize,
}

pub(super) fn resolve(mut raw: Collected) -> Result<NetexTimetable, ParseError> {
    let header = raw.header.finish()?;
    let mut stop_points = std::mem::take(&mut raw.stops);
    for stop in &mut stop_points {
        stop.quay_code = raw.quays.get(&stop.id).cloned();
    }

    let mut shapes_cache: HashMap<&str, Option<ShapeInfo>> = HashMap::new();
    let mut relative_cache: HashMap<(&str, &str), Option<Rc<Vec<RelativeCall>>>> = HashMap::new();
    let mut dates_cache: HashMap<String, Rc<Vec<Date>>> = HashMap::new();
    let mut used_routes: Vec<&str> = Vec::new();
    let mut dropped = Dropped::default();
    let mut journeys = Vec::with_capacity(raw.journeys.len());

    for j in &raw.journeys {
        let Some(pattern) = raw.patterns.get(&j.pattern) else {
            tracing::debug!(id = j.id, pattern = j.pattern, "journey pattern not found");
            dropped.no_pattern += 1;
            continue;
        };
        let route_id = pattern.route.as_deref();
        let route = route_id.and_then(|r| raw.routes.get(r));
        let Some(line) = route.and_then(|r| r.line.clone()) else {
            tracing::debug!(id = j.id, "journey without a line");
            dropped.no_line += 1;
            continue;
        };

        let key = format!("{}#{}", j.conditions.join("|"), j.day_types.join("|"));
        let dates = dates_cache
            .entry(key)
            .or_insert_with(|| {
                Rc::new(operating_dates(&raw, j, header.valid_from, header.valid_to))
            })
            .clone();
        if dates.is_empty() {
            dropped.no_dates += 1;
            continue;
        }

        let shape_info = route_id.and_then(|r| {
            shapes_cache
                .entry(r)
                .or_insert_with(|| route.and_then(|route| build_shape(&raw, route)))
                .as_ref()
        });

        let calls = if j.passing.is_empty() {
            let Some(tdt) = j.time_demand.as_deref() else {
                dropped.no_times += 1;
                continue;
            };
            let relative = relative_cache
                .entry((j.pattern.as_str(), tdt))
                .or_insert_with(|| {
                    let demand = raw.time_demands.get(tdt)?;
                    relative_calls(&raw, pattern, demand, shape_info)
                })
                .clone();
            let Some(relative) = relative else {
                tracing::debug!(id = j.id, tdt, "no usable time demand type");
                dropped.no_times += 1;
                continue;
            };
            let base = f64::from(j.departure);
            relative
                .iter()
                .map(|c| Call {
                    stop_point: c.stop.clone(),
                    arrival: c.arrival.map(|t| (base + t).round() as u32),
                    departure: c.departure.map(|t| (base + t).round() as u32),
                    boarding: c.boarding,
                    alighting: c.alighting,
                    distance: c.distance,
                })
                .collect()
        } else {
            passing_calls(&raw, pattern, j, shape_info)
        };
        if calls.len() < 2 {
            tracing::debug!(id = j.id, "journey with fewer than two stops");
            dropped.few_calls += 1;
            continue;
        }

        if shape_info.is_some()
            && let Some(r) = route_id
        {
            used_routes.push(r);
        }
        let headsign = j
            .destination
            .as_ref()
            .or(pattern.destination.as_ref())
            .and_then(|d| raw.destinations.get(d))
            .cloned();
        let wheelchair_accessible = j
            .vehicle_type
            .as_ref()
            .and_then(|v| raw.vehicle_access.get(v).copied().flatten())
            .or_else(|| raw.line_access.get(&line).copied().flatten());
        journeys.push(Journey {
            id: j.id.clone(),
            line,
            journey_number: j.number,
            direction: j
                .direction
                .or(pattern.direction)
                .or(route.and_then(|r| r.direction)),
            headsign,
            dates: (*dates).clone(),
            calls,
            shape: shape_info.and(route_id).map(ToString::to_string),
            block: raw.blocks.get(&j.id).cloned(),
            wheelchair_accessible,
        });
    }

    tracing::debug!(
        no_pattern = dropped.no_pattern,
        no_line = dropped.no_line,
        no_times = dropped.no_times,
        no_dates = dropped.no_dates,
        few_calls = dropped.few_calls,
        kept = journeys.len(),
        "resolved NeTEx journeys"
    );

    used_routes.sort_unstable();
    used_routes.dedup();
    let shapes = used_routes
        .into_iter()
        .filter_map(|id| {
            let info = shapes_cache.remove(id)??;
            Some(Shape {
                id: id.to_string(),
                points: info.points,
            })
        })
        .collect();

    Ok(NetexTimetable {
        header,
        operators: raw.operators,
        brands: raw.brands,
        lines: raw.lines,
        stop_points,
        shapes,
        journeys,
    })
}

/// The days a journey runs: the union of its available conditions minus the
/// unavailable ones; without conditions, what its day types say.
fn operating_dates(raw: &Collected, j: &RawJourney, from: Date, to: Date) -> Vec<Date> {
    let mut yes: Vec<Date> = Vec::new();
    let mut no: Vec<Date> = Vec::new();
    let mut any = false;
    for id in &j.conditions {
        if let Some(c) = raw.conditions.get(id) {
            any = true;
            if c.available {
                yes.extend_from_slice(&c.dates);
            } else {
                no.extend_from_slice(&c.dates);
            }
        }
    }
    if any {
        yes.sort_unstable();
        yes.dedup();
        no.sort_unstable();
        yes.retain(|d| no.binary_search(d).is_err());
        return yes;
    }

    // Day types: every referenced type must hold (explicit dates and days of
    // the week combine as an intersection).
    let mut result: Option<Vec<Date>> = None;
    let mut mask: Option<u8> = None;
    for id in &j.day_types {
        let Some(dt) = raw.day_types.get(id) else {
            continue;
        };
        if let Some(m) = dt.days_of_week {
            mask = Some(mask.map_or(m, |old| old & m));
        }
        if !dt.dates.is_empty() {
            let mut set: Vec<Date> = dt
                .dates
                .iter()
                .filter(|(_, available)| *available)
                .map(|(d, _)| *d)
                .collect();
            set.sort_unstable();
            set.dedup();
            result = Some(match result {
                None => set,
                Some(prev) => prev
                    .into_iter()
                    .filter(|d| set.binary_search(d).is_ok())
                    .collect(),
            });
        }
    }
    let mut dates = result.unwrap_or_else(|| {
        if mask.is_none() {
            return Vec::new();
        }
        let mut all = Vec::new();
        let mut day = from;
        while day <= to {
            all.push(day);
            match day.tomorrow() {
                Ok(next) => day = next,
                Err(_) => break,
            }
        }
        all
    });
    if let Some(m) = mask {
        dates.retain(|d| m & (1 << d.weekday().to_monday_zero_offset()) != 0);
    }
    dates
}

/// Accumulates run and wait times along a pattern.
///
/// Returns `None` when a timing link has no run time.
fn relative_calls(
    raw: &Collected,
    pattern: &Pattern,
    demand: &TimeDemand,
    shape: Option<&ShapeInfo>,
) -> Option<Rc<Vec<RelativeCall>>> {
    let last = pattern.points.len().checked_sub(1)?;
    let distances = point_distances(pattern, shape);
    // A wait time names a point, not a position. Where a pattern visits the
    // same point twice (a loop, or a layover ending the trip) it belongs to
    // the last visit.
    let last_visit: HashMap<&str, usize> = pattern
        .points
        .iter()
        .enumerate()
        .map(|(k, p)| (p.point_ref.as_str(), k))
        .collect();
    let mut calls = Vec::new();
    let mut t = 0.0;
    for (k, p) in pattern.points.iter().enumerate() {
        let arrival = t;
        let wait = if k == 0 || last_visit[p.point_ref.as_str()] != k {
            0.0
        } else {
            demand.waits.get(&p.point_ref).copied().unwrap_or(0.0)
        };
        let departure = arrival + wait;
        if k < last {
            t = departure + demand.runs.get(p.link.as_ref()?)?;
        }
        if p.is_stop {
            let access = raw
                .stop_access
                .get(&p.point_ref)
                .copied()
                .unwrap_or_default();
            calls.push(RelativeCall {
                stop: p.point_ref.clone(),
                arrival: (k > 0).then_some(arrival),
                departure: (k < last).then_some(departure),
                boarding: p.boarding.or(access.0).unwrap_or(true),
                alighting: p.alighting.or(access.1).unwrap_or(true),
                distance: distances.as_ref().map(|d| d[k]),
            });
        }
    }
    trim(&mut calls, |c| c.boarding, |c| c.alighting);
    Some(Rc::new(calls))
}

/// Removes leading calls where nobody can board and trailing calls where
/// nobody can alight: those are positions the vehicle passes or waits at, not
/// stops of the trip.
fn trim<T>(calls: &mut Vec<T>, boarding: impl Fn(&T) -> bool, alighting: impl Fn(&T) -> bool) {
    while calls.last().is_some_and(|c| !alighting(c)) {
        calls.pop();
    }
    let skip = calls.iter().take_while(|c| !boarding(c)).count();
    calls.drain(..skip);
}

/// Calls from explicit `passingTimes`.
fn passing_calls(
    raw: &Collected,
    pattern: &Pattern,
    j: &RawJourney,
    shape: Option<&ShapeInfo>,
) -> Vec<Call> {
    let distances = point_distances(pattern, shape);
    let last = pattern.points.len().saturating_sub(1);
    let by_id = |id: &str| pattern.points.iter().position(|p| p.id == id);
    let mut calls = Vec::new();
    for (i, passing) in j.passing.iter().enumerate() {
        let k = match passing.pattern_point.as_deref() {
            Some(id) => by_id(id),
            None => (j.passing.len() == pattern.points.len()).then_some(i),
        };
        let Some(k) = k else { continue };
        let p = &pattern.points[k];
        if !p.is_stop {
            continue;
        }
        let access = raw
            .stop_access
            .get(&p.point_ref)
            .copied()
            .unwrap_or_default();
        calls.push(Call {
            stop_point: p.point_ref.clone(),
            arrival: if k == 0 {
                None
            } else {
                passing.arrival.or(passing.departure)
            },
            departure: if k == last {
                None
            } else {
                passing.departure.or(passing.arrival)
            },
            boarding: p.boarding.or(access.0).unwrap_or(true),
            alighting: p.alighting.or(access.1).unwrap_or(true),
            distance: distances.as_ref().map(|d| d[k]),
        });
    }
    trim(&mut calls, |c| c.boarding, |c| c.alighting);
    calls
}

/// The distance along the shape at each pattern point, if the route has one
/// route point per pattern point.
fn point_distances(pattern: &Pattern, shape: Option<&ShapeInfo>) -> Option<Vec<f64>> {
    let shape = shape?;
    (shape.cumulative.len() == pattern.points.len()).then(|| shape.cumulative.clone())
}

fn segment_length(points: &[(f64, f64)]) -> f64 {
    points
        .windows(2)
        .map(|w| (w[1].0 - w[0].0).hypot(w[1].1 - w[0].1))
        .sum()
}

/// Concatenates a route's links into one polyline in WGS84. Distances use
/// each link's declared length when it agrees with its geometry.
fn build_shape(raw: &Collected, route: &Route) -> Option<ShapeInfo> {
    let mut rd_points: Vec<(f64, f64, f64)> = Vec::new();
    let mut cumulative = Vec::with_capacity(route.points.len());
    let mut offset = 0.0;
    for (i, (point, link)) in route.points.iter().enumerate() {
        cumulative.push(offset);
        let Some(link) = link.as_ref().and_then(|l| raw.route_links.get(l)) else {
            continue;
        };
        let mut geometry = link.geometry.clone();
        if geometry.len() < 2 {
            // No line string: connect the two route points directly.
            let from = link.from.as_ref().unwrap_or(point);
            let next = route.points.get(i + 1).map(|(p, _)| p);
            let to = link.to.as_ref().or(next);
            geometry = [from, to?]
                .iter()
                .filter_map(|p| raw.route_points.get(*p).copied())
                .collect();
            if geometry.len() < 2 {
                continue;
            }
        }
        let geometric = segment_length(&geometry);
        let declared = link.distance.filter(|d| *d > 0.0);
        let (scale, length) = match declared {
            Some(d) if geometric > 0.0 && (0.5..=2.0).contains(&(d / geometric)) => {
                (d / geometric, d)
            }
            Some(d) if geometric == 0.0 => (1.0, d),
            _ => (1.0, geometric),
        };
        let mut run = 0.0;
        for (n, &(x, y)) in geometry.iter().enumerate() {
            if n > 0 {
                let (px, py) = geometry[n - 1];
                run += (x - px).hypot(y - py) * scale;
            }
            if n == 0
                && rd_points
                    .last()
                    .is_some_and(|&(lx, ly, _)| (lx - x).hypot(ly - y) < 1.0)
            {
                continue;
            }
            rd_points.push((x, y, offset + run));
        }
        offset += length;
    }
    if rd_points.len() < 2 || cumulative.is_empty() {
        return None;
    }
    let points = rd_points
        .into_iter()
        .map(|(x, y, d)| {
            let (lat, lon) = rd::to_wgs84(x, y);
            (lat, lon, d)
        })
        .collect();
    Some(ShapeInfo { points, cumulative })
}
