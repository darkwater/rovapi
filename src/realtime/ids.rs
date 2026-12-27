//! How realtime sources name journeys, trains and vehicles, and how those
//! names map to scheduled trips and API vehicle IDs.

use std::{fmt, str::FromStr};

use jiff::civil::Date;
use rovapi_models::VehicleId;
use serde::{Deserialize, Serialize};

/// What stands for the operator in the vehicle IDs of trains, whose numbers
/// are unique among all operators: `train:{train number}`.
const TRAIN_VEHICLE_PREFIX: &str = "train";

/// The prefix of a train's `realtime_trip_id`: `IFF:{train number}`.
const TRAIN_TRIP_PREFIX: &str = "IFF";

/// A planned journey as BISON (KV1, KV6, KV17) identifies it.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct JourneyKey {
    pub data_owner: String,
    pub line_planning_number: String,
    pub operating_day: Date,
    pub journey_number: u32,
}

impl JourneyKey {
    /// The GTFS `realtime_trip_id` of this journey.
    pub fn realtime_id(&self) -> RealtimeTripId {
        RealtimeTripId::Journey {
            data_owner: self.data_owner.clone(),
            line_planning_number: self.line_planning_number.clone(),
            journey_number: self.journey_number,
        }
    }
}

/// One journey run: the planned journey (reinforcement 0) or an extra
/// vehicle on it.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct RunKey {
    pub journey: JourneyKey,
    pub reinforcement: u32,
}

impl RunKey {
    pub fn planned(journey: JourneyKey) -> Self {
        Self {
            journey,
            reinforcement: 0,
        }
    }

    pub fn is_planned(&self) -> bool {
        self.reinforcement == 0
    }
}

/// A journey's call at a stop as KV6 and KV17 name it: the operator stop
/// code, and which visit to that stop it is (0 for the first), as a journey
/// can call at one stop more than once.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct StopVisit {
    pub code: String,
    pub visit: u32,
}

/// A scheduled trip's GTFS `realtime_trip_id`: what realtime sources call it,
/// regardless of date.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum RealtimeTripId {
    /// A BISON journey: `{data owner}:{line planning number}:{journey number}`.
    Journey {
        data_owner: String,
        line_planning_number: String,
        journey_number: u32,
    },
    /// A train by its number: `IFF:{number}`.
    Train(u32),
}

impl RealtimeTripId {
    /// The journey on an operating day; `None` for trains.
    pub fn on(self, operating_day: Date) -> Option<JourneyKey> {
        match self {
            Self::Journey {
                data_owner,
                line_planning_number,
                journey_number,
            } => Some(JourneyKey {
                data_owner,
                line_planning_number,
                operating_day,
                journey_number,
            }),
            Self::Train(_) => None,
        }
    }
}

impl fmt::Display for RealtimeTripId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Journey {
                data_owner,
                line_planning_number,
                journey_number,
            } => write!(
                formatter,
                "{data_owner}:{line_planning_number}:{journey_number}"
            ),
            Self::Train(number) => write!(formatter, "{TRAIN_TRIP_PREFIX}:{number}"),
        }
    }
}

impl FromStr for RealtimeTripId {
    type Err = ();

    /// The line planning number may itself contain colons, so a journey is
    /// split on the outer separators.
    fn from_str(text: &str) -> Result<Self, ()> {
        let (owner, rest) = text.split_once(':').ok_or(())?;
        if owner == TRAIN_TRIP_PREFIX
            && let Ok(number) = rest.parse()
        {
            return Ok(Self::Train(number));
        }
        let (line_planning_number, journey_number) = rest.rsplit_once(':').ok_or(())?;
        Ok(Self::Journey {
            data_owner: owner.to_owned(),
            line_planning_number: line_planning_number.to_owned(),
            journey_number: journey_number.parse().map_err(|_| ())?,
        })
    }
}

/// A BISON vehicle: its operator and vehicle number.
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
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
    pub fn id(&self) -> VehicleId {
        VehicleId::from(self.to_string())
    }
}

/// What an API vehicle ID names: a BISON vehicle, or a train by number.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum VehicleRef {
    Bison(VehicleKey),
    Train(u32),
}

impl VehicleRef {
    /// Parses `{operator}:{number}`; `train` names trains.
    pub fn parse(id: &str) -> Option<Self> {
        let (operator, number) = id.rsplit_once(':')?;
        let number = number.parse().ok()?;
        Some(if operator == TRAIN_VEHICLE_PREFIX {
            Self::Train(number)
        } else {
            Self::Bison(VehicleKey {
                data_owner: operator.to_owned(),
                number,
            })
        })
    }

    pub fn id(&self) -> VehicleId {
        match self {
            Self::Bison(key) => key.id(),
            Self::Train(number) => VehicleId::from(format!("{TRAIN_VEHICLE_PREFIX}:{number}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn realtime_ids_split_on_the_outer_colons() {
        let journey = |text: &str| match text.parse() {
            Ok(RealtimeTripId::Journey {
                line_planning_number,
                journey_number,
                ..
            }) => Some((line_planning_number, journey_number)),
            _ => None,
        };
        assert_eq!(journey("IFF:SPR:5722"), Some(("SPR".to_owned(), 5722)));
        assert_eq!(journey("ARR:a:b:12"), Some(("a:b".to_owned(), 12)));
        assert_eq!("nonsense".parse::<RealtimeTripId>(), Err(()));
        assert_eq!("IFF:3052".parse(), Ok(RealtimeTripId::Train(3052)));
        for text in ["IFF:3052", "ARR:a:b:12"] {
            assert_eq!(text.parse::<RealtimeTripId>().unwrap().to_string(), text);
        }
    }

    #[test]
    fn vehicle_ids_name_buses_and_trains() {
        assert_eq!(VehicleRef::parse("train:583"), Some(VehicleRef::Train(583)));
        let bus = VehicleRef::parse("GVB:2090").unwrap();
        assert_eq!(bus.id().as_str(), "GVB:2090");
        assert_eq!(VehicleRef::Train(583).id().as_str(), "train:583");
        assert_eq!(VehicleRef::parse("GVB"), None);
    }
}
