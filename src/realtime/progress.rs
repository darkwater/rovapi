//! Where a journey is along its trip, and what to expect at each call.
//!
//! Realtime sources name a trip's calls in their own ways: KV6 and KV17 by
//! operator stop code and visit number, KV8 by the stop's order in the
//! journey. [`PlacedJourney`] reads a journey's state against its scheduled
//! calls once, then answers per call where the vehicle is relative to it and
//! when it is expected there, in one order of precedence: what the vehicle
//! reported at the stop (KV6), what GOVI recorded or predicts there (KV8),
//! the nearest earlier prediction carried on, and finally the vehicle's
//! current delay carried on.

use std::collections::HashMap;

use jiff::{SignedDuration, Timestamp};
use rovapi_models::{CallStatus, TripProgress};

use super::{
    Kv6Kind,
    ids::StopVisit,
    kv8::PassStatus,
    state::{JourneyStatus, StopPassage, StopPrediction},
};

/// Seconds `actual` is behind `scheduled`; negative when early.
pub fn delay_seconds(actual: Timestamp, scheduled: Timestamp) -> Option<i32> {
    i32::try_from(actual.duration_since(scheduled).as_secs()).ok()
}

/// `at` moved `seconds` later (earlier when negative).
pub fn shifted(at: Timestamp, seconds: i32) -> Timestamp {
    at + SignedDuration::from_secs(seconds.into())
}

/// A call's arrival and departure: scheduled, expected or actual.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CallTimes {
    pub arrival: Option<Timestamp>,
    pub departure: Option<Timestamp>,
}

impl CallTimes {
    pub fn new(arrival: Option<Timestamp>, departure: Option<Timestamp>) -> Self {
        Self { arrival, departure }
    }

    /// The delay of these times against `scheduled`: at departure where
    /// both have one, else at arrival.
    fn delay_against(self, scheduled: Self) -> Option<i32> {
        let late = |actual: Option<Timestamp>, planned: Option<Timestamp>| {
            delay_seconds(actual?, planned?)
        };
        late(self.departure, scheduled.departure).or_else(|| late(self.arrival, scheduled.arrival))
    }
}

/// What realtime data says about one scheduled call.
#[derive(Clone, Debug, PartialEq)]
pub struct CallEstimate {
    /// Known once the vehicle has reported a stop of the trip, or when the
    /// call is skipped.
    pub status: Option<CallStatus>,
    /// Expected times; for calls passed, the actual times reported there.
    pub times: CallTimes,
    /// Seconds behind schedule here; negative when early.
    pub delay: Option<i32>,
    /// Operator explanations for the journey or for this call.
    pub messages: Vec<String>,
}

/// A trip's calls as realtime sources identify them, in order.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TripCalls(Vec<TripCall>);

#[derive(Clone, Debug, PartialEq)]
struct TripCall {
    sequence: u32,
    /// The stop visits naming this call: one per operator stop code of its
    /// stop, the visit counting earlier calls at the same code.
    visits: Vec<StopVisit>,
}

impl TripCalls {
    /// From each call's stop sequence and the operator's stop codes for it.
    pub fn new(codes: impl IntoIterator<Item = (u32, Vec<String>)>) -> Self {
        let mut seen: HashMap<String, u32> = HashMap::new();
        Self(
            codes
                .into_iter()
                .map(|(sequence, codes)| TripCall {
                    sequence,
                    visits: codes
                        .into_iter()
                        .map(|code| {
                            let count = seen.entry(code.clone()).or_default();
                            let visit = StopVisit {
                                code,
                                visit: *count,
                            };
                            *count += 1;
                            visit
                        })
                        .collect(),
                })
                .collect(),
        )
    }

    fn index_of(&self, sequence: u32) -> Option<usize> {
        self.0.iter().position(|call| call.sequence == sequence)
    }

    fn index_of_visit(&self, visit: &StopVisit) -> Option<usize> {
        self.0.iter().position(|call| call.visits.contains(visit))
    }

    /// How often the trip calls at each stop code.
    fn visit_counts(&self) -> HashMap<&str, u32> {
        let mut counts = HashMap::new();
        for visit in self.0.iter().flat_map(|call| &call.visits) {
            *counts.entry(visit.code.as_str()).or_default() += 1;
        }
        counts
    }
}

/// A journey's state read against its trip's calls.
#[derive(Clone, Debug)]
pub struct PlacedJourney {
    journey: JourneyStatus,
    /// `None` when the calls are unknown: then only the delay carries on.
    calls: Option<TripCalls>,
    /// Per call, GOVI's prediction for it (an index into the journey's).
    predictions: Vec<Option<usize>>,
    /// The call the vehicle last reported at, if it is one of the trip's.
    reported: Option<usize>,
}

impl PlacedJourney {
    pub fn new(journey: JourneyStatus, calls: Option<TripCalls>) -> Self {
        let predictions = calls
            .as_ref()
            .map(|calls| match_predictions(&journey.predictions, calls))
            .unwrap_or_default();
        let reported = calls
            .as_ref()
            .zip(journey.last_stop.as_ref())
            .and_then(|(calls, stop)| calls.index_of_visit(stop));
        Self {
            journey,
            calls,
            predictions,
            reported,
        }
    }

    pub fn journey(&self) -> &JourneyStatus {
        &self.journey
    }

    /// What to expect at the call with stop sequence `sequence`, scheduled
    /// at `scheduled`; without a sequence (or known calls), only the
    /// journey's delay applies.
    pub fn estimate(&self, sequence: Option<u32>, scheduled: CallTimes) -> CallEstimate {
        let index = self
            .calls
            .as_ref()
            .zip(sequence)
            .and_then(|(calls, sequence)| calls.index_of(sequence));
        let Some(index) = index else {
            return CallEstimate {
                status: None,
                times: self.projected(scheduled),
                delay: self.journey.punctuality,
                messages: self.messages(&[]),
            };
        };
        let visits = &self.calls.as_ref().expect("placed calls are known").0[index].visits;
        let passage = visits.iter().find_map(|visit| self.journey.passage(visit));
        let prediction = self.prediction(index);
        // KV6 places the vehicle; GOVI's view fills in before it reports.
        let status = self
            .status(index, visits)
            .or_else(|| prediction.and_then(|prediction| pass_status(prediction.status)));
        let (times, delay) = self.times(index, status, passage, prediction, scheduled);
        CallEstimate {
            status,
            times,
            delay,
            messages: self.messages(visits),
        }
    }

    fn prediction(&self, index: usize) -> Option<&StopPrediction> {
        self.predictions
            .get(index)
            .copied()
            .flatten()
            .map(|prediction| &self.journey.predictions[prediction])
    }

    /// Where the vehicle is relative to the call at `index`, from KV6 and
    /// KV17.
    fn status(&self, index: usize, visits: &[StopVisit]) -> Option<CallStatus> {
        if visits
            .iter()
            .any(|visit| self.journey.skipped.contains(visit))
        {
            return Some(CallStatus::Skipped);
        }
        if self.journey.progress == TripProgress::Finished {
            return Some(CallStatus::Departed);
        }
        Some(match index.cmp(&self.reported?) {
            std::cmp::Ordering::Less => CallStatus::Departed,
            std::cmp::Ordering::Greater => CallStatus::Upcoming,
            std::cmp::Ordering::Equal => match self.journey.last_kind {
                Some(Kv6Kind::Arrival | Kv6Kind::OnStop) => CallStatus::AtStop,
                Some(Kv6Kind::Init | Kv6Kind::Delay) | None => CallStatus::Upcoming,
                Some(_) => CallStatus::Departed,
            },
        })
    }

    /// The call's expected (or, once passed, actual) times and its delay.
    /// For calls passed: what the vehicle reported there (KV6), else what
    /// GOVI recorded, else nothing, as the current delay says nothing about
    /// them. For calls ahead: GOVI's prediction (KV8), which has vehicles
    /// make up time; else the delay GOVI predicts for the nearest earlier
    /// stop; else the current delay carried on.
    fn times(
        &self,
        index: usize,
        status: Option<CallStatus>,
        passage: Option<&StopPassage>,
        prediction: Option<&StopPrediction>,
        scheduled: CallTimes,
    ) -> (CallTimes, Option<i32>) {
        if status == Some(CallStatus::Skipped) {
            return (CallTimes::default(), self.journey.punctuality);
        }
        let (projected, projected_delay) = match self.carried_delay(index, scheduled) {
            // Like the current delay, an early vehicle is expected to wait.
            Some(delay) => (
                CallTimes::new(
                    scheduled.arrival.map(|at| shifted(at, delay)),
                    scheduled.departure.map(|at| shifted(at, delay.max(0))),
                ),
                Some(delay),
            ),
            None => (self.projected(scheduled), self.journey.punctuality),
        };
        let observed = CallTimes::new(
            passage.and_then(|passage| passage.arrived_at),
            passage.and_then(|passage| passage.departed_at),
        );
        let recorded = CallTimes::new(
            prediction.and_then(|prediction| prediction.recorded_arrival),
            prediction.and_then(|prediction| prediction.recorded_departure),
        );
        let predicted = CallTimes::new(
            prediction.and_then(|prediction| prediction.expected_arrival),
            prediction.and_then(|prediction| prediction.expected_departure),
        );
        match status {
            Some(CallStatus::Departed) => {
                // KV6's own report wins, with its delay as reported there.
                let Some(passage) = passage else {
                    return (recorded, recorded.delay_against(scheduled));
                };
                let times = CallTimes::new(
                    observed.arrival.or(recorded.arrival),
                    observed.departure.or(recorded.departure),
                );
                let reported = passage.departure_delay.or(passage.arrival_delay);
                (times, reported.or_else(|| times.delay_against(scheduled)))
            }
            Some(CallStatus::AtStop) => {
                let times = CallTimes::new(
                    observed
                        .arrival
                        .or(recorded.arrival)
                        .or(predicted.arrival)
                        .or(projected.arrival),
                    predicted.departure.or(projected.departure),
                );
                let delay = match predicted.departure {
                    Some(_) => CallTimes::new(None, times.departure).delay_against(scheduled),
                    None => projected_delay,
                };
                (times, delay)
            }
            _ if predicted.arrival.is_some() || predicted.departure.is_some() => {
                (predicted, predicted.delay_against(scheduled))
            }
            _ => (projected, projected_delay),
        }
    }

    /// The delay for a call GOVI sent no forecast for, from the forecasts
    /// of the nearest earlier calls. KV8 only sends what changes, so a stop
    /// whose forecast never moved (or moved before we listened) has none:
    /// the nearest earlier forecast is the best guess for it.
    fn carried_delay(&self, index: usize, scheduled: CallTimes) -> Option<i32> {
        let earlier: Vec<(i32, Timestamp)> = (0..index)
            .rev()
            .filter_map(|earlier| {
                let prediction = self.prediction(earlier)?;
                let target = prediction.target_departure.or(prediction.target_arrival)?;
                Some((prediction.delay()?, target))
            })
            .take(2)
            .collect();
        carried_delay(&earlier, scheduled.departure.or(scheduled.arrival))
    }

    /// The scheduled times shifted by the journey's current delay.
    ///
    /// The delay is assumed to persist for the rest of the journey, except
    /// that a vehicle running early waits at stops: it is not expected to
    /// depart before its scheduled time. Before the journey is underway, a
    /// vehicle cannot leave earlier than scheduled either.
    fn projected(&self, scheduled: CallTimes) -> CallTimes {
        let Some(delay) = self.journey.punctuality else {
            return CallTimes::default();
        };
        let late_only = delay.max(0);
        let arrival_delay = match self.journey.progress {
            TripProgress::Underway => delay,
            _ => late_only,
        };
        CallTimes::new(
            scheduled.arrival.map(|at| shifted(at, arrival_delay)),
            scheduled.departure.map(|at| shifted(at, late_only)),
        )
    }

    /// Messages about the journey, and about any of `visits`.
    fn messages(&self, visits: &[StopVisit]) -> Vec<String> {
        self.journey
            .messages
            .iter()
            .filter(|message| {
                message
                    .stop
                    .as_ref()
                    .is_none_or(|stop| visits.contains(stop))
            })
            .map(|message| message.text.clone())
            .collect()
    }
}

/// Which of GOVI's predictions is for which call.
///
/// KV8 numbers a journey's stops by their order, which need not match the
/// schedule's stop sequences. A stop code the trip calls at once identifies
/// its call by itself; the orders of those calls tell how KV8's numbering
/// lines up with the calls, which then picks the right visit where the trip
/// calls at a code more than once. KV8 only sends rows that change, so
/// ranking the rows received for a code would misplace a second visit whose
/// first never came.
fn match_predictions(predictions: &[StopPrediction], calls: &TripCalls) -> Vec<Option<usize>> {
    let mut by_code: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, prediction) in predictions.iter().enumerate() {
        by_code
            .entry(prediction.user_stop_code.as_str())
            .or_default()
            .push(index);
    }
    let visit_counts = calls.visit_counts();
    let visited_once = |code: &str| visit_counts.get(code) == Some(&1);

    // The most common offset between KV8 order and call index.
    let mut offsets: HashMap<i64, u32> = HashMap::new();
    for (index, call) in calls.0.iter().enumerate() {
        for visit in call.visits.iter().filter(|visit| visited_once(&visit.code)) {
            for &prediction in by_code.get(visit.code.as_str()).into_iter().flatten() {
                let offset = i64::from(predictions[prediction].order) - index as i64;
                *offsets.entry(offset).or_default() += 1;
            }
        }
    }
    let offset = offsets
        .into_iter()
        .max_by_key(|&(offset, count)| (count, -offset.abs()))
        .map(|(offset, _)| offset);

    calls
        .0
        .iter()
        .enumerate()
        .map(|(index, call)| {
            call.visits.iter().find_map(|visit| {
                let rows = by_code.get(visit.code.as_str())?;
                if visited_once(&visit.code) {
                    return rows
                        .iter()
                        .copied()
                        .max_by_key(|&row| predictions[row].updated_at);
                }
                if let Some(offset) = offset {
                    let order = index as i64 + offset;
                    return rows
                        .iter()
                        .copied()
                        .find(|&row| i64::from(predictions[row].order) == order);
                }
                // Nothing to line up with: rank the rows, but only when every
                // visit has one.
                let visits = visit_counts.get(visit.code.as_str()).copied().unwrap_or(0);
                (rows.len() == visits as usize).then(|| {
                    let mut ranked = rows.clone();
                    ranked.sort_by_key(|&row| predictions[row].order);
                    ranked[visit.visit as usize]
                })
            })
        })
        .collect()
}

/// The delay for a stop GOVI sent no forecast for, from the forecasts of
/// the nearest earlier stops (`earlier`: delay and scheduled time, nearest
/// first) and this stop's scheduled time. GOVI has late vehicles make up
/// time at a steady rate, so that carries on, down to on time and no
/// further; otherwise the nearest forecast holds.
fn carried_delay(earlier: &[(i32, Timestamp)], here: Option<Timestamp>) -> Option<i32> {
    let &(delay, at) = earlier.first()?;
    let Some(&(before_delay, before_at)) = earlier.get(1) else {
        return Some(delay);
    };
    let (Some(here), true) = (here, delay > 0 && before_delay > delay) else {
        return Some(delay);
    };
    let span = at.duration_since(before_at).as_secs_f64();
    let ahead = here.duration_since(at).as_secs_f64();
    if span <= 0.0 || ahead <= 0.0 {
        return Some(delay);
    }
    let rate = f64::from(before_delay - delay) / span;
    Some((f64::from(delay) - rate * ahead).max(0.0).round() as i32)
}

/// A call's status as GOVI sees it.
fn pass_status(status: PassStatus) -> Option<CallStatus> {
    match status {
        PassStatus::Passed => Some(CallStatus::Departed),
        PassStatus::Arrived => Some(CallStatus::AtStop),
        PassStatus::Driving | PassStatus::Planned => Some(CallStatus::Upcoming),
        PassStatus::Cancelled => Some(CallStatus::Skipped),
        PassStatus::Unknown => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(value: &str) -> Timestamp {
        value.parse().unwrap()
    }

    fn visit(code: &str, visit: u32) -> StopVisit {
        StopVisit {
            code: code.to_owned(),
            visit,
        }
    }

    /// A journey last reported at `last` with `kind`, running a minute late.
    fn journey(last: Option<(&str, u32)>, kind: Kv6Kind) -> JourneyStatus {
        let mut journey = JourneyStatus::new(at("2026-12-04T10:00:00Z"));
        journey.punctuality = Some(60);
        journey.progress = TripProgress::Underway;
        journey.last_kind = Some(kind);
        journey.last_stop = last.map(|(code, number)| visit(code, number));
        journey
    }

    /// Calls at `codes`, with stop sequences counting from 1.
    fn calls(codes: &[&str]) -> TripCalls {
        TripCalls::new(
            codes
                .iter()
                .enumerate()
                .map(|(index, code)| (index as u32 + 1, vec![(*code).to_owned()])),
        )
    }

    /// A loop: A, B, C, B, D.
    fn loop_calls() -> TripCalls {
        calls(&["A", "B", "C", "B", "D"])
    }

    fn prediction(code: &str, order: u32, target: &str, expected: &str) -> StopPrediction {
        StopPrediction {
            user_stop_code: code.to_owned(),
            order,
            status: PassStatus::Driving,
            expected_arrival: Some(at(expected)),
            expected_departure: Some(at(expected)),
            recorded_arrival: None,
            recorded_departure: None,
            target_arrival: Some(at(target)),
            target_departure: Some(at(target)),
            updated_at: at("2026-12-04T10:05:00Z"),
        }
    }

    fn statuses(journey: JourneyStatus) -> Vec<Option<CallStatus>> {
        let placed = PlacedJourney::new(journey, Some(loop_calls()));
        (1..=5)
            .map(|sequence| placed.estimate(Some(sequence), CallTimes::default()).status)
            .collect()
    }

    fn estimate(
        placed: &PlacedJourney,
        sequence: u32,
        scheduled: CallTimes,
    ) -> (CallTimes, Option<i32>) {
        let estimate = placed.estimate(Some(sequence), scheduled);
        (estimate.times, estimate.delay)
    }

    #[test]
    fn places_calls_relative_to_the_reported_visit() {
        use CallStatus::*;
        // Departed from the second visit to B.
        assert_eq!(
            statuses(journey(Some(("B", 1)), Kv6Kind::Departure)),
            [
                Some(Departed),
                Some(Departed),
                Some(Departed),
                Some(Departed),
                Some(Upcoming)
            ]
        );
        // Standing at the first visit to B.
        assert_eq!(
            statuses(journey(Some(("B", 0)), Kv6Kind::OnStop)),
            [
                Some(Departed),
                Some(AtStop),
                Some(Upcoming),
                Some(Upcoming),
                Some(Upcoming)
            ]
        );
        // Not placed yet.
        assert_eq!(statuses(journey(None, Kv6Kind::Init)), [None; 5]);
    }

    #[test]
    fn skipped_calls_override_the_position() {
        let mut skipping = journey(Some(("A", 0)), Kv6Kind::Departure);
        skipping.skipped = vec![visit("B", 1)];
        let result = statuses(skipping);
        assert_eq!(result[1], Some(CallStatus::Upcoming));
        assert_eq!(result[3], Some(CallStatus::Skipped));
    }

    #[test]
    fn passed_calls_show_what_happened_there() {
        let scheduled = CallTimes::new(
            Some(at("2026-12-04T10:00:00Z")),
            Some(at("2026-12-04T10:01:00Z")),
        );
        let passage = StopPassage {
            arrived_at: Some(at("2026-12-04T10:00:30Z")),
            arrival_delay: Some(30),
            departed_at: Some(at("2026-12-04T10:01:40Z")),
            departure_delay: Some(40),
        };
        let mut departed = journey(Some(("B", 0)), Kv6Kind::Departure);
        departed.punctuality = Some(120);
        departed.passages = vec![(visit("B", 0), passage.clone())];
        let placed = PlacedJourney::new(departed.clone(), Some(loop_calls()));

        // Passed and reported: what happened there.
        assert_eq!(
            estimate(&placed, 2, scheduled),
            (
                CallTimes::new(passage.arrived_at, passage.departed_at),
                Some(40)
            )
        );
        // Passed without a report there: unknown, not the current delay.
        assert_eq!(
            estimate(&placed, 1, scheduled),
            (CallTimes::default(), None)
        );
        // Ahead: the current delay carries on.
        assert_eq!(
            estimate(&placed, 3, scheduled),
            (
                CallTimes::new(
                    Some(at("2026-12-04T10:02:00Z")),
                    Some(at("2026-12-04T10:03:00Z"))
                ),
                Some(120)
            )
        );
        // At the stop: arrived as reported, leaving as expected.
        let mut waiting = departed;
        waiting.last_kind = Some(Kv6Kind::OnStop);
        let placed = PlacedJourney::new(waiting, Some(loop_calls()));
        assert_eq!(
            estimate(&placed, 2, scheduled),
            (
                CallTimes::new(passage.arrived_at, Some(at("2026-12-04T10:03:00Z"))),
                Some(120)
            )
        );
    }

    #[test]
    fn calls_ahead_follow_govi_and_passed_ones_prefer_kv6() {
        let scheduled = CallTimes::new(
            Some(at("2026-12-04T10:10:00Z")),
            Some(at("2026-12-04T10:10:00Z")),
        );
        let mut running = journey(Some(("B", 0)), Kv6Kind::Departure);
        running.punctuality = Some(240);
        // GOVI has it making up time: three minutes late at C, not four.
        let forecast = prediction("C", 3, "2026-12-04T10:10:00Z", "2026-12-04T10:13:00Z");
        running.predictions = vec![forecast.clone()];
        let placed = PlacedJourney::new(running.clone(), Some(loop_calls()));
        assert_eq!(
            estimate(&placed, 3, scheduled),
            (
                CallTimes::new(forecast.expected_arrival, forecast.expected_departure),
                Some(180)
            )
        );
        // Without a prediction, the current delay carries on (D comes after
        // C's forecast, so that carries on instead).
        let placed = PlacedJourney::new(
            JourneyStatus {
                predictions: Vec::new(),
                ..running.clone()
            },
            Some(loop_calls()),
        );
        assert_eq!(estimate(&placed, 3, scheduled).1, Some(240));

        // Passed: KV6's report wins over GOVI's record, which fills in.
        let recorded = StopPrediction {
            status: PassStatus::Passed,
            recorded_arrival: Some(at("2026-12-04T10:12:00Z")),
            recorded_departure: Some(at("2026-12-04T10:12:30Z")),
            ..forecast
        };
        let mut passed = running;
        passed.last_stop = Some(visit("B", 1));
        passed.predictions = vec![recorded.clone()];
        let placed = PlacedJourney::new(passed.clone(), Some(loop_calls()));
        assert_eq!(
            estimate(&placed, 3, scheduled),
            (
                CallTimes::new(recorded.recorded_arrival, recorded.recorded_departure),
                Some(150)
            )
        );
        let passage = StopPassage {
            arrived_at: Some(at("2026-12-04T10:12:10Z")),
            arrival_delay: Some(130),
            departed_at: Some(at("2026-12-04T10:12:20Z")),
            departure_delay: Some(140),
        };
        passed.passages = vec![(visit("C", 0), passage.clone())];
        let placed = PlacedJourney::new(passed, Some(loop_calls()));
        assert_eq!(
            estimate(&placed, 3, scheduled),
            (
                CallTimes::new(passage.arrived_at, passage.departed_at),
                Some(140)
            )
        );
        // GOVI's own statuses map onto calls.
        assert_eq!(
            pass_status(PassStatus::Cancelled),
            Some(CallStatus::Skipped)
        );
        assert_eq!(pass_status(PassStatus::Arrived), Some(CallStatus::AtStop));
    }

    #[test]
    fn stops_without_a_forecast_take_the_nearest_earlier_one() {
        let scheduled = CallTimes::new(
            Some(at("2026-12-04T10:30:00Z")),
            Some(at("2026-12-04T10:30:00Z")),
        );
        // GOVI has it caught up (+3 s) at C, and never sent D: not the
        // current +87.
        let mut running = journey(Some(("A", 0)), Kv6Kind::Departure);
        running.punctuality = Some(87);
        running.predictions = vec![prediction(
            "C",
            3,
            "2026-12-04T10:20:00Z",
            "2026-12-04T10:20:03Z",
        )];
        let route = || Some(calls(&["A", "B", "C", "D"]));
        let placed = PlacedJourney::new(running.clone(), route());
        assert_eq!(
            estimate(&placed, 4, scheduled),
            (
                CallTimes::new(
                    Some(at("2026-12-04T10:30:03Z")),
                    Some(at("2026-12-04T10:30:03Z"))
                ),
                Some(3)
            )
        );
        // Ahead of schedule, it is expected to wait before leaving.
        running.predictions = vec![prediction(
            "C",
            3,
            "2026-12-04T10:20:00Z",
            "2026-12-04T10:19:40Z",
        )];
        let placed = PlacedJourney::new(running, route());
        assert_eq!(
            estimate(&placed, 4, scheduled).0.departure,
            scheduled.departure
        );
    }

    #[test]
    fn predictions_find_their_visit_even_when_an_earlier_one_is_missing() {
        // A loop A, B, A whose first visit to A never got a forecast: KV8's
        // order 3 is the second visit, as B (order 2, the second call) shows.
        let scheduled = CallTimes::new(
            Some(at("2026-12-04T10:10:00Z")),
            Some(at("2026-12-04T10:10:00Z")),
        );
        let mut running = journey(None, Kv6Kind::Init);
        running.punctuality = None;
        running.predictions = vec![
            prediction("B", 2, "2026-12-04T10:05:00Z", "2026-12-04T10:06:00Z"),
            prediction("A", 3, "2026-12-04T10:10:00Z", "2026-12-04T10:12:00Z"),
        ];
        let placed = PlacedJourney::new(running.clone(), Some(calls(&["A", "B", "A"])));
        assert_eq!(
            estimate(&placed, 1, scheduled),
            (CallTimes::default(), None)
        );
        assert_eq!(estimate(&placed, 3, scheduled).1, Some(120));

        // With nothing to line up with, a lone row for a stop visited twice
        // is not guessed at.
        running.predictions.remove(0);
        let placed = PlacedJourney::new(running, Some(calls(&["A", "B", "A"])));
        assert_eq!(
            estimate(&placed, 3, scheduled),
            (CallTimes::default(), None)
        );
    }

    #[test]
    fn catching_up_carries_on_past_the_last_forecast() {
        // +18 at 20:27 and +12 at 20:28: six seconds a minute.
        let earlier = [
            (12, at("2026-12-05T20:28:00Z")),
            (18, at("2026-12-05T20:27:00Z")),
        ];
        assert_eq!(
            carried_delay(&earlier, Some(at("2026-12-05T20:30:00Z"))),
            Some(0)
        );
        assert_eq!(
            carried_delay(&earlier, Some(at("2026-12-05T20:29:00Z"))),
            Some(6)
        );
        // One forecast, or a delay not shrinking, holds.
        assert_eq!(
            carried_delay(&earlier[..1], Some(at("2026-12-05T20:40:00Z"))),
            Some(12)
        );
        let growing = [
            (30, at("2026-12-05T20:28:00Z")),
            (20, at("2026-12-05T20:27:00Z")),
        ];
        assert_eq!(
            carried_delay(&growing, Some(at("2026-12-05T20:40:00Z"))),
            Some(30)
        );
        assert_eq!(carried_delay(&[], None), None);
    }

    #[test]
    fn early_vehicles_are_not_expected_to_depart_early() {
        let scheduled = CallTimes::new(
            Some(at("2026-12-04T10:10:00Z")),
            Some(at("2026-12-04T10:10:00Z")),
        );
        let mut early = journey(None, Kv6Kind::OnRoute);
        early.punctuality = Some(-120);
        let placed = PlacedJourney::new(early.clone(), None);
        assert_eq!(
            placed.estimate(None, scheduled).times,
            CallTimes::new(Some(at("2026-12-04T10:08:00Z")), scheduled.departure)
        );
        early.punctuality = Some(300);
        let placed = PlacedJourney::new(early, None);
        assert_eq!(
            placed.estimate(None, scheduled).times,
            CallTimes::new(
                Some(at("2026-12-04T10:15:00Z")),
                Some(at("2026-12-04T10:15:00Z"))
            )
        );
    }
}
