//! In-memory realtime state, fed by KV6 and KV17 and read by the API.
//!
//! Journeys are keyed by their BISON identity; reinforcements (extra
//! vehicles on a planned journey) are tracked but never matched to a
//! scheduled trip. Older reports never overwrite newer ones.

use std::{
    collections::HashMap,
    fmt,
    sync::{PoisonError, RwLock},
};

use jiff::{SignedDuration, Timestamp, civil::Date};

use super::{JourneyChange, JourneyKey, Kv6Event, Kv6Kind, Kv17Mutation};

/// A vehicle is reported as stale when it has not reported for this long.
pub const STALE_AFTER: SignedDuration = SignedDuration::from_mins(3);
/// Vehicles silent for longer are forgotten.
const FORGET_VEHICLE_AFTER: SignedDuration = SignedDuration::from_mins(30);
/// Journeys are kept this long after their last report, so finished and
/// cancelled journeys stay visible on boards for a while.
const FORGET_JOURNEY_AFTER: SignedDuration = SignedDuration::from_hours(6);
/// Minimum movement for a new heading, to ignore GPS jitter at standstill.
const MIN_HEADING_DISTANCE_METRES: f64 = 15.0;

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct VehicleKey {
    pub data_owner: String,
    pub number: u32,
}

impl fmt::Display for VehicleKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}:{}", self.data_owner, self.number)
    }
}

impl VehicleKey {
    pub fn parse(id: &str) -> Option<Self> {
        let (data_owner, number) = id.rsplit_once(':')?;
        Some(Self {
            data_owner: data_owner.to_owned(),
            number: number.parse().ok()?,
        })
    }
}

/// Where a journey is in its life cycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JourneyProgress {
    /// A vehicle is assigned but has not left the first stop.
    NotStarted,
    Underway,
    Finished,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JourneyStatus {
    /// Seconds behind schedule at the last report; negative when early.
    pub punctuality: Option<i32>,
    pub vehicle: Option<VehicleKey>,
    pub progress: JourneyProgress,
    pub last_kind: Option<Kv6Kind>,
    pub last_stop: Option<String>,
    pub cancelled: bool,
    /// Time of the newest report about this journey.
    pub observed_at: Timestamp,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VehicleStatus {
    pub journey: Option<(JourneyKey, u32)>,
    pub position: Option<(f64, f64)>,
    /// Heading in degrees clockwise from north, from the vehicle's movement.
    pub bearing: Option<f64>,
    pub punctuality: Option<i32>,
    pub last_kind: Kv6Kind,
    pub observed_at: Timestamp,
}

/// Per data owner: when its last message was received, and counts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SourceStatus {
    pub last_received_at: Option<Timestamp>,
    pub messages: u64,
}

#[derive(Default)]
pub struct RealtimeState {
    inner: RwLock<Inner>,
}

#[derive(Default)]
struct Inner {
    journeys: HashMap<(JourneyKey, u32), JourneyStatus>,
    vehicles: HashMap<VehicleKey, VehicleStatus>,
    sources: HashMap<String, SourceStatus>,
}

impl fmt::Debug for RealtimeState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (journeys, vehicles) = self.counts();
        formatter
            .debug_struct("RealtimeState")
            .field("journeys", &journeys)
            .field("vehicles", &vehicles)
            .finish()
    }
}

impl RealtimeState {
    pub fn new() -> Self {
        Self::default()
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Inner> {
        self.inner.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Inner> {
        self.inner.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records that a message from `data_owner` was received at `now`.
    pub fn note_message(&self, data_owner: &str, now: Timestamp) {
        let mut inner = self.write();
        let source = inner.sources.entry(data_owner.to_owned()).or_default();
        source.last_received_at = Some(now);
        source.messages += 1;
    }

    pub fn apply_kv6(&self, events: impl IntoIterator<Item = Kv6Event>) {
        let mut inner = self.write();
        for event in events {
            inner.apply_kv6(event);
        }
    }

    pub fn apply_kv17(&self, mutations: impl IntoIterator<Item = Kv17Mutation>) {
        let mut inner = self.write();
        for mutation in mutations {
            inner.apply_kv17(mutation);
        }
    }

    /// The planned (non-reinforcement) journey with this GTFS realtime ID on
    /// this operating day.
    pub fn journey_by_realtime_id(&self, realtime_id: &str, date: Date) -> Option<JourneyStatus> {
        let key = parse_realtime_id(realtime_id, date)?;
        self.read().journeys.get(&(key, 0)).cloned()
    }

    pub fn vehicle(&self, key: &VehicleKey) -> Option<VehicleStatus> {
        self.read().vehicles.get(key).cloned()
    }

    /// Vehicles with a known position inside the rectangle.
    pub fn vehicles_in_rect(
        &self,
        (min_latitude, min_longitude): (f64, f64),
        (max_latitude, max_longitude): (f64, f64),
    ) -> Vec<(VehicleKey, VehicleStatus)> {
        self.read()
            .vehicles
            .iter()
            .filter(|(_, vehicle)| {
                vehicle.position.is_some_and(|(latitude, longitude)| {
                    (min_latitude..=max_latitude).contains(&latitude)
                        && (min_longitude..=max_longitude).contains(&longitude)
                })
            })
            .map(|(key, vehicle)| (key.clone(), vehicle.clone()))
            .collect()
    }

    pub fn sources(&self) -> Vec<(String, SourceStatus)> {
        let mut sources: Vec<_> = self
            .read()
            .sources
            .iter()
            .map(|(owner, status)| (owner.clone(), status.clone()))
            .collect();
        sources.sort_by(|left, right| left.0.cmp(&right.0));
        sources
    }

    pub fn counts(&self) -> (usize, usize) {
        let inner = self.read();
        (inner.journeys.len(), inner.vehicles.len())
    }

    /// Forgets vehicles and journeys that have been silent for long.
    pub fn prune(&self, now: Timestamp) {
        let mut inner = self.write();
        inner
            .vehicles
            .retain(|_, vehicle| now.duration_since(vehicle.observed_at) < FORGET_VEHICLE_AFTER);
        inner
            .journeys
            .retain(|_, journey| now.duration_since(journey.observed_at) < FORGET_JOURNEY_AFTER);
    }
}

impl Inner {
    fn apply_kv6(&mut self, event: Kv6Event) {
        let key = (event.journey.clone(), event.reinforcement);
        let vehicle_key = event.vehicle_number.map(|number| VehicleKey {
            data_owner: event.journey.data_owner.clone(),
            number,
        });

        let journey = self
            .journeys
            .entry(key.clone())
            .or_insert_with(|| JourneyStatus {
                punctuality: None,
                vehicle: None,
                progress: JourneyProgress::NotStarted,
                last_kind: None,
                last_stop: None,
                cancelled: false,
                observed_at: event.timestamp,
            });
        if event.timestamp < journey.observed_at {
            return;
        }
        journey.observed_at = event.timestamp;
        journey.last_kind = Some(event.kind);
        if event.punctuality.is_some() {
            journey.punctuality = event.punctuality;
        }
        if event.user_stop_code.is_some() {
            journey.last_stop.clone_from(&event.user_stop_code);
        }
        if vehicle_key.is_some() {
            journey.vehicle.clone_from(&vehicle_key);
        }
        journey.progress = match event.kind {
            Kv6Kind::Init | Kv6Kind::Delay => journey.progress,
            Kv6Kind::End => JourneyProgress::Finished,
            // Arriving at or waiting at the first stop is not yet underway.
            Kv6Kind::Arrival | Kv6Kind::OnStop
                if journey.progress == JourneyProgress::NotStarted =>
            {
                JourneyProgress::NotStarted
            }
            _ => JourneyProgress::Underway,
        };
        let punctuality = journey.punctuality;

        let Some(vehicle_key) = vehicle_key else {
            return;
        };
        let vehicle = self
            .vehicles
            .entry(vehicle_key)
            .or_insert_with(|| VehicleStatus {
                journey: None,
                position: None,
                bearing: None,
                punctuality: None,
                last_kind: event.kind,
                observed_at: event.timestamp,
            });
        if event.timestamp < vehicle.observed_at {
            return;
        }
        vehicle.observed_at = event.timestamp;
        vehicle.last_kind = event.kind;
        vehicle.punctuality = punctuality;
        vehicle.journey = (event.kind != Kv6Kind::End).then_some(key);
        if let Some(position) = event.position {
            if let Some(previous) = vehicle.position
                && let Some(bearing) = heading(previous, position)
            {
                vehicle.bearing = Some(bearing);
            }
            if vehicle.position.is_none_or(|previous| {
                distance_metres(previous, position) >= MIN_HEADING_DISTANCE_METRES
            }) {
                vehicle.position = Some(position);
            }
        }
    }

    fn apply_kv17(&mut self, mutation: Kv17Mutation) {
        let cancelled = match mutation.change {
            JourneyChange::Cancel if mutation.user_stop_code.is_none() => true,
            JourneyChange::Recover if mutation.user_stop_code.is_none() => false,
            _ => return,
        };
        let journey = self
            .journeys
            .entry((mutation.journey, mutation.reinforcement))
            .or_insert_with(|| JourneyStatus {
                punctuality: None,
                vehicle: None,
                progress: JourneyProgress::NotStarted,
                last_kind: None,
                last_stop: None,
                cancelled,
                observed_at: mutation.timestamp,
            });
        if mutation.timestamp >= journey.observed_at {
            journey.cancelled = cancelled;
            journey.observed_at = mutation.timestamp;
        }
    }
}

/// Splits a GTFS `realtime_trip_id` (`OWNER:LINE:JOURNEY`). The line planning
/// number may itself contain colons, so the outer separators are used.
pub fn parse_realtime_id(realtime_id: &str, operating_day: Date) -> Option<JourneyKey> {
    let (data_owner, rest) = realtime_id.split_once(':')?;
    let (line_planning_number, journey_number) = rest.rsplit_once(':')?;
    Some(JourneyKey {
        data_owner: data_owner.to_owned(),
        line_planning_number: line_planning_number.to_owned(),
        operating_day,
        journey_number: journey_number.parse().ok()?,
    })
}

/// Expected times for one scheduled call, from a journey's punctuality.
///
/// The delay is assumed to persist for the rest of the journey, except that a
/// vehicle running early waits at stops: it is not expected to depart before
/// its scheduled time. Before the journey is underway, a vehicle cannot leave
/// earlier than scheduled either.
pub fn expected_times(
    journey: &JourneyStatus,
    scheduled_arrival: Option<Timestamp>,
    scheduled_departure: Option<Timestamp>,
) -> (Option<Timestamp>, Option<Timestamp>) {
    let Some(delay) = journey
        .punctuality
        .map(|seconds| SignedDuration::from_secs(seconds.into()))
    else {
        return (None, None);
    };
    let late_only = delay.max(SignedDuration::ZERO);
    let arrival_delay = match journey.progress {
        JourneyProgress::Underway => delay,
        _ => late_only,
    };
    (
        scheduled_arrival.map(|at| at + arrival_delay),
        scheduled_departure.map(|at| at + late_only),
    )
}

fn distance_metres(from: (f64, f64), to: (f64, f64)) -> f64 {
    let scale = from.0.to_radians().cos();
    let north = (to.0 - from.0).to_radians() * 6_371_000.0;
    let east = (to.1 - from.1).to_radians() * 6_371_000.0 * scale;
    east.hypot(north)
}

fn heading(from: (f64, f64), to: (f64, f64)) -> Option<f64> {
    if distance_metres(from, to) < MIN_HEADING_DISTANCE_METRES {
        return None;
    }
    let scale = from.0.to_radians().cos();
    let north = to.0 - from.0;
    let east = (to.1 - from.1) * scale;
    let degrees = east.atan2(north).to_degrees().rem_euclid(360.0);
    Some((degrees * 10.0).round() / 10.0 % 360.0)
}

#[cfg(test)]
mod tests {
    use jiff::civil::date;

    use super::*;

    fn journey(number: u32) -> JourneyKey {
        JourneyKey {
            data_owner: "GVB".to_owned(),
            line_planning_number: "19".to_owned(),
            operating_day: date(2026, 12, 4),
            journey_number: number,
        }
    }

    fn event(
        kind: Kv6Kind,
        at: &str,
        punctuality: Option<i32>,
        position: Option<(f64, f64)>,
    ) -> Kv6Event {
        Kv6Event {
            kind,
            journey: journey(31484),
            reinforcement: 0,
            timestamp: at.parse().unwrap(),
            user_stop_code: Some("02174".to_owned()),
            passage_sequence: Some(0),
            vehicle_number: Some(2090),
            punctuality,
            position,
            distance_since_last_stop: None,
        }
    }

    #[test]
    fn tracks_journeys_and_vehicles_and_ignores_older_reports() {
        let state = RealtimeState::new();
        state.apply_kv6([
            event(Kv6Kind::Init, "2026-12-04T10:00:00Z", None, None),
            event(
                Kv6Kind::Departure,
                "2026-12-04T10:05:00Z",
                Some(60),
                Some((52.37, 4.89)),
            ),
            event(
                Kv6Kind::OnRoute,
                "2026-12-04T10:06:00Z",
                Some(90),
                Some((52.371, 4.89)),
            ),
            // Delivered late: must not roll the state back.
            event(
                Kv6Kind::Arrival,
                "2026-12-04T10:04:00Z",
                Some(10),
                Some((52.0, 4.0)),
            ),
        ]);
        let status = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(status.punctuality, Some(90));
        assert_eq!(status.progress, JourneyProgress::Underway);
        let vehicle = state
            .vehicle(&VehicleKey::parse("GVB:2090").unwrap())
            .unwrap();
        assert_eq!(vehicle.position, Some((52.371, 4.89)));
        assert_eq!(vehicle.bearing, Some(0.0));
        assert_eq!(state.vehicles_in_rect((52.0, 4.0), (53.0, 5.0)).len(), 1);
        assert!(state.vehicles_in_rect((51.0, 4.0), (52.0, 5.0)).is_empty());
        assert!(
            state
                .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 5))
                .is_none()
        );
    }

    #[test]
    fn ending_a_journey_releases_the_vehicle() {
        let state = RealtimeState::new();
        state.apply_kv6([
            event(Kv6Kind::Departure, "2026-12-04T10:05:00Z", Some(0), None),
            event(Kv6Kind::End, "2026-12-04T10:30:00Z", None, None),
        ]);
        let vehicle = state
            .vehicle(&VehicleKey::parse("GVB:2090").unwrap())
            .unwrap();
        assert_eq!(vehicle.journey, None);
        let journey = state
            .journey_by_realtime_id("GVB:19:31484", date(2026, 12, 4))
            .unwrap();
        assert_eq!(journey.progress, JourneyProgress::Finished);
    }

    #[test]
    fn cancellations_apply_and_can_be_recovered() {
        let state = RealtimeState::new();
        let mutation = |change, at: &str| Kv17Mutation {
            journey: journey(31484),
            reinforcement: 0,
            timestamp: at.parse().unwrap(),
            change,
            user_stop_code: None,
        };
        state.apply_kv17([mutation(JourneyChange::Cancel, "2026-12-04T09:00:00Z")]);
        let realtime_id = "GVB:19:31484";
        assert!(
            state
                .journey_by_realtime_id(realtime_id, date(2026, 12, 4))
                .unwrap()
                .cancelled
        );
        state.apply_kv17([mutation(JourneyChange::Recover, "2026-12-04T09:10:00Z")]);
        assert!(
            !state
                .journey_by_realtime_id(realtime_id, date(2026, 12, 4))
                .unwrap()
                .cancelled
        );
    }

    #[test]
    fn early_vehicles_are_not_expected_to_depart_early() {
        let at = |value: &str| value.parse::<Timestamp>().unwrap();
        let mut status = JourneyStatus {
            punctuality: Some(-120),
            vehicle: None,
            progress: JourneyProgress::Underway,
            last_kind: None,
            last_stop: None,
            cancelled: false,
            observed_at: at("2026-12-04T10:00:00Z"),
        };
        let scheduled = Some(at("2026-12-04T10:10:00Z"));
        assert_eq!(
            expected_times(&status, scheduled, scheduled),
            (Some(at("2026-12-04T10:08:00Z")), scheduled)
        );
        status.punctuality = Some(300);
        assert_eq!(
            expected_times(&status, scheduled, scheduled),
            (
                Some(at("2026-12-04T10:15:00Z")),
                Some(at("2026-12-04T10:15:00Z"))
            )
        );
    }

    #[test]
    fn realtime_ids_split_on_the_outer_colons() {
        let key = parse_realtime_id("IFF:SPR:5722", date(2026, 12, 4)).unwrap();
        assert_eq!(key.line_planning_number, "SPR");
        assert_eq!(key.journey_number, 5722);
        let key = parse_realtime_id("ARR:a:b:12", date(2026, 12, 4)).unwrap();
        assert_eq!(key.line_planning_number, "a:b");
        assert!(parse_realtime_id("nonsense", date(2026, 12, 4)).is_none());
    }
}
