//! Estimated positions of vehicles that do not report theirs, kept beside
//! the reported ones and published in the same way. [`crate::estimation`]
//! makes them; a report of the vehicle itself always replaces them.

use jiff::{Timestamp, civil::Date};
use rovapi_models::{Bounds, LivePosition, VehicleId, Waypoint};

use super::{
    JourneyKey, RealtimeTripId, RunKey, VehicleKey, VehicleRef,
    kv8::PassStatus,
    path::Point,
    state::{HISTORY_POINTS, JourneyStatus, LiveChange, RealtimeState, STALE_AFTER},
};
use crate::geo::LatLon;

/// Where the vehicle on a trip is estimated to be.
#[derive(Clone, Debug, PartialEq)]
pub struct Estimate {
    /// With its route, and what the estimate is based on.
    pub live: LivePosition,
    pub trip_id: String,
    pub service_date: Date,
}

impl Estimate {
    pub(super) fn position(&self) -> LatLon {
        LatLon::new(self.live.latitude, self.live.longitude)
    }
}

/// A new estimate, and the corners passed since the last one with when
/// that was.
#[derive(Clone, Debug, PartialEq)]
pub struct EstimatedMove {
    pub estimate: Estimate,
    pub corners: Vec<(LatLon, i64)>,
}

/// What is known about the vehicle on a journey.
#[derive(Clone, Debug, PartialEq)]
pub enum Tracking {
    /// It reports its position, or it is done with the journey.
    Settled,
    /// It is followed, but not its position.
    Followed {
        vehicle: Option<VehicleKey>,
        /// Where it last reported being, if it ever did.
        last: Option<(LatLon, Timestamp)>,
        /// The last report about the journey.
        reported_at: Timestamp,
    },
    /// Nothing was reported about it.
    Silent,
}

impl JourneyStatus {
    /// Whether anything was heard of the vehicle itself: plans that are
    /// merely passed on do not count.
    fn followed(&self) -> bool {
        self.kv6_at.is_some()
            || self.predictions.iter().any(|prediction| {
                matches!(
                    prediction.status,
                    PassStatus::Driving | PassStatus::Arrived | PassStatus::Passed
                )
            })
    }
}

impl RealtimeState {
    /// What is known about the vehicle on the planned journey `key`.
    pub fn tracking(&self, key: &JourneyKey, now: Timestamp) -> Tracking {
        let inner = self.read();
        let run = RunKey::planned(key.clone());
        let Some(journey) = inner.journeys.get(&run) else {
            return Tracking::Silent;
        };
        if journey.cancelled || journey.progress == rovapi_models::TripProgress::Finished {
            return Tracking::Settled;
        }
        if !journey.followed() {
            return Tracking::Silent;
        }
        let vehicle = journey
            .vehicle
            .as_ref()
            .and_then(|key| Some((key, inner.vehicles.get(key)?)));
        let mut last = None;
        if let Some((_, vehicle)) = vehicle {
            if vehicle.journey.as_ref().is_some_and(|on| *on != run) {
                return Tracking::Settled;
            }
            last = vehicle.position.zip(vehicle.positioned_at);
            if last.is_some_and(|(_, at)| now.duration_since(at) < STALE_AFTER) {
                return Tracking::Settled;
            }
        }
        Tracking::Followed {
            vehicle: journey.vehicle.clone(),
            last,
            reported_at: journey.observed_at,
        }
    }

    /// Where a train last reported being.
    pub fn train_fix(&self, number: u32) -> Option<(LatLon, Timestamp)> {
        let inner = self.read();
        let train = inner.train_positions.get(&number)?;
        Some((train.position, train.timestamp))
    }

    /// Whether the line of `key` has not reported for weeks.
    pub fn line_is_silent(&self, key: &JourneyKey) -> bool {
        self.read().lines.silent(key)
    }

    /// Takes in new estimates, and drops those of `ended`.
    pub fn place_estimates(&self, moves: Vec<EstimatedMove>, ended: &[VehicleId]) {
        let mut changes = Vec::new();
        {
            let mut inner = self.write();
            for id in ended {
                let Some(estimate) = inner.estimates.remove(id) else {
                    continue;
                };
                inner.forget_position(id);
                changes.push(LiveChange::Forgotten {
                    id: id.clone(),
                    last: estimate.position(),
                });
            }
            for EstimatedMove {
                mut estimate,
                corners,
            } in moves
            {
                let id = estimate.live.id.clone();
                let now = estimate.live.observed_at;
                // It may have reported since the estimate was begun.
                if inner.reports_position(&id, now) {
                    continue;
                }
                let known = inner.estimates.get(&id);
                let previous = known.map(Estimate::position);
                let moved = previous != Some(estimate.position());
                if !moved
                    && known.is_some_and(|known| known.live.estimated == estimate.live.estimated)
                {
                    continue;
                }
                let mut live = estimate.live.clone();
                if moved {
                    let end = Point::new(estimate.position(), now.as_second());
                    let corners: Vec<Point> = corners
                        .into_iter()
                        .map(|(corner, at)| Point::new(corner, at))
                        .collect();
                    let history = inner.history.entry(id.clone()).or_default();
                    // What it reports next is not a step from here.
                    history.path_run = None;
                    history.path.push(&corners, end, HISTORY_POINTS);
                    live.via = corners
                        .into_iter()
                        .chain([end])
                        .map(Point::waypoint)
                        .collect::<Vec<Waypoint>>();
                }
                estimate.live.via.clear();
                inner.estimates.insert(id, estimate);
                changes.push(LiveChange::Moved {
                    previous,
                    position: Box::new(live),
                    run: None,
                });
            }
        }
        self.publish(changes);
    }

    /// The estimate for a vehicle, if it does not report its position.
    pub fn estimate(&self, id: &VehicleId) -> Option<Estimate> {
        self.read().estimates.get(id).cloned()
    }

    /// The estimates inside the bounds.
    pub fn estimates_in(&self, bounds: &Bounds) -> Vec<Estimate> {
        self.read()
            .estimates
            .values()
            .filter(|estimate| bounds.contains(estimate.live.latitude, estimate.live.longitude))
            .cloned()
            .collect()
    }
}

impl super::state::Inner {
    fn reports_position(&self, id: &VehicleId, now: Timestamp) -> bool {
        let at = match VehicleRef::parse(id.as_str()) {
            Some(VehicleRef::Train(number)) => self
                .train_positions
                .get(&number)
                .map(|train| train.timestamp),
            Some(VehicleRef::Bison(key)) => self
                .vehicles
                .get(&key)
                .and_then(|vehicle| vehicle.position.and(vehicle.positioned_at)),
            None => None,
        };
        at.is_some_and(|at| now.duration_since(at) < STALE_AFTER)
    }

    /// Forgets where a vehicle was before it was estimated: it is not there
    /// any more.
    fn forget_position(&mut self, id: &VehicleId) {
        match VehicleRef::parse(id.as_str()) {
            Some(VehicleRef::Train(number)) => {
                self.train_positions.remove(&number);
            }
            Some(VehicleRef::Bison(key)) => {
                if let Some(vehicle) = self.vehicles.get_mut(&key) {
                    vehicle.position = None;
                }
            }
            None => {}
        }
    }
}

/// What the IDs of vehicles start with that are only known by their trip.
pub const TRIP_VEHICLE_PREFIX: &str = "trip:";

/// The ID of the vehicle on a trip that is only known by the trip.
pub fn trip_vehicle_id(trip_id: &str) -> VehicleId {
    VehicleId::from(format!("{TRIP_VEHICLE_PREFIX}{trip_id}"))
}

/// The journey or train a realtime ID names; `None` for the train number 0,
/// which rail replacement buses share.
pub fn named_run(realtime_id: &str) -> Option<RealtimeTripId> {
    realtime_id
        .parse()
        .ok()
        .filter(|id| *id != RealtimeTripId::Train(0))
}
