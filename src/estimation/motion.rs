//! How a vehicle moves along its trip between reports: a pure function of
//! its last estimated place, its planned calls and the time.
//!
//! Building on the last estimate rather than on the plan alone keeps the
//! movement smooth when the plan changes: a vehicle that turns out to be
//! late slows down, one that is ahead speeds up, and none goes back.

/// Closer than this to a stop, in metres, a vehicle is at it.
const AT_STOP_METRES: f64 = 0.5;
/// A vehicle found to be behind its plan takes at least this many seconds
/// over a whole leg to catch up, or the leg's planned time if that is less.
const CATCH_UP_SECONDS: f64 = 15.0;
/// How trains speed up and brake, in metres per second squared.
const TRAIN_ACCELERATION: f64 = 0.35;
/// The share of a leg's time trains arrive ahead of their published time:
/// what is left in the timetable to make up for delays.
const TRAIN_MARGIN: f64 = 0.05;

/// How a vehicle's speed changes between stops.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Profile {
    /// Evenly: as good as any for buses and trams, which stop often and for
    /// more than stops.
    Even,
    /// Speeding up, cruising and braking.
    Train,
}

/// A call as planned now: from live times where there are any.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct PlannedCall {
    /// Metres along the trip.
    pub along: f64,
    /// In Unix seconds.
    pub arrival: f64,
    pub departure: f64,
    /// The vehicle has not reported leaving, so it is not taken to have left.
    pub held: bool,
}

/// Where a vehicle is estimated to be, and when that was.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Motion {
    /// Metres along the trip.
    pub along: f64,
    /// In Unix seconds.
    pub at: f64,
}

impl Motion {
    /// At the first of `calls`, ready to leave.
    pub fn start(calls: &[PlannedCall]) -> Option<Self> {
        let first = calls.first()?;
        Some(Self {
            along: first.along,
            at: first.departure,
        })
    }

    /// Moves on to `now`, along `calls` (in order, both along the trip and
    /// in time). Returns the index of the call it is at or last left.
    pub fn advance(&mut self, calls: &[PlannedCall], profile: Profile, now: f64) -> usize {
        loop {
            let leg = calls
                .iter()
                .rposition(|call| call.along <= self.along + AT_STOP_METRES)
                .unwrap_or(0);
            let (from, Some(to)) = (calls[leg], calls.get(leg + 1)) else {
                self.at = now;
                return leg;
            };
            let length = to.along - from.along;
            let standing = self.along <= from.along + AT_STOP_METRES;
            if standing && (from.held || now < from.departure) {
                self.along = self.along.max(from.along);
                self.at = now;
                return leg;
            }
            let planned = (to.arrival - from.departure).max(1.0);
            let (ramp, margin) = match profile {
                Profile::Even => (0.0, 0.0),
                Profile::Train => (ramp(length, planned), planned * TRAIN_MARGIN),
            };
            let (done, since) = if standing {
                (0.0, self.at.max(from.departure))
            } else {
                (
                    time_share((self.along - from.along) / length, ramp),
                    self.at,
                )
            };
            let left = 1.0 - done;
            let arrival = (to.arrival - margin).max(since + left * planned.min(CATCH_UP_SECONDS));
            if now >= arrival {
                self.along = to.along;
                self.at = arrival;
                continue;
            }
            let share = done + left * ((now - since) / (arrival - since)).max(0.0);
            self.along = self
                .along
                .max(from.along + length * distance_share(share, ramp));
            self.at = now;
            return leg;
        }
    }
}

/// The share of `seconds` a train spends speeding up over a leg of `metres`,
/// and again braking; half when it never reaches a steady speed.
fn ramp(metres: f64, seconds: f64) -> f64 {
    let top = TRAIN_ACCELERATION * seconds;
    let root = top * top - 4.0 * TRAIN_ACCELERATION * metres;
    if root <= 0.0 {
        0.5
    } else {
        (top - root.sqrt()) / (2.0 * top)
    }
}

/// The share of a leg covered after a share of its time.
fn distance_share(time: f64, ramp: f64) -> f64 {
    let bend = 2.0 * ramp * (1.0 - ramp);
    if time < ramp {
        time * time / bend
    } else if time > 1.0 - ramp {
        1.0 - (1.0 - time).powi(2) / bend
    } else {
        (time - ramp / 2.0) / (1.0 - ramp)
    }
}

/// The inverse of [`distance_share`].
fn time_share(distance: f64, ramp: f64) -> f64 {
    let bend = 2.0 * ramp * (1.0 - ramp);
    let edge = ramp / (2.0 * (1.0 - ramp));
    if distance < edge {
        (distance * bend).sqrt()
    } else if distance > 1.0 - edge {
        1.0 - ((1.0 - distance).max(0.0) * bend).sqrt()
    } else {
        distance * (1.0 - ramp) + ramp / 2.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(along: f64, arrival: f64, departure: f64) -> PlannedCall {
        PlannedCall {
            along,
            arrival,
            departure,
            held: false,
        }
    }

    fn trip() -> Vec<PlannedCall> {
        vec![
            call(0.0, 0.0, 0.0),
            call(1_000.0, 100.0, 120.0),
            call(3_000.0, 220.0, 220.0),
        ]
    }

    fn along(calls: &[PlannedCall], profile: Profile, now: f64) -> f64 {
        let mut motion = Motion::start(calls).unwrap();
        motion.advance(calls, profile, now);
        motion.along
    }

    #[test]
    fn even_movement_follows_the_plan() {
        let calls = trip();
        for (now, expected) in [
            (-10.0, 0.0),
            (50.0, 500.0),
            (110.0, 1_000.0),
            (170.0, 2_000.0),
            (500.0, 3_000.0),
        ] {
            assert!(
                (along(&calls, Profile::Even, now) - expected).abs() < 0.01,
                "at {now}"
            );
        }
    }

    #[test]
    fn small_steps_get_as_far_as_one_large_one() {
        for profile in [Profile::Even, Profile::Train] {
            let calls = trip();
            let mut motion = Motion::start(&calls).unwrap();
            let mut last = 0.0;
            for now in (0..=300).step_by(5) {
                let now = f64::from(now);
                motion.advance(&calls, profile, now);
                assert!(motion.along >= last);
                last = motion.along;
                assert!(
                    (last - along(&calls, profile, now)).abs() < 1.0,
                    "{profile:?} at {now}"
                );
            }
            assert_eq!(last, 3_000.0);
        }
    }

    #[test]
    fn trains_speed_up_and_brake() {
        // Ten kilometres in ten minutes, so 60 km/h on average.
        let calls = [call(0.0, 0.0, 0.0), call(10_000.0, 600.0, 600.0)];
        let at = |now| along(&calls, Profile::Train, now);
        assert!((at(10.0) - 0.5 * 0.35 * 100.0).abs() < 3.0, "{}", at(10.0));
        let cruising = at(300.0) - at(290.0);
        assert!(cruising > 166.0 && cruising < 200.0, "{cruising}");
        assert!(at(565.0) - at(555.0) < cruising / 3.0);
        // A little ahead of time.
        assert_eq!(at(571.0), 10_000.0);
        // Too short to reach a steady speed.
        assert_eq!(ramp(5_000.0, 100.0), 0.5);
    }

    #[test]
    fn shares_are_each_others_inverse() {
        for ramp in [0.0, 0.1, 0.35, 0.5] {
            for step in 0..=20 {
                let time = f64::from(step) / 20.0;
                let distance = distance_share(time, ramp);
                assert!((0.0..=1.0).contains(&distance));
                assert!((time_share(distance, ramp) - time).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn changes_of_plan_neither_jump_nor_go_back() {
        let mut calls = trip();
        let mut motion = Motion::start(&calls).unwrap();
        motion.advance(&calls, Profile::Even, 50.0);
        assert!((motion.along - 500.0).abs() < 0.01);
        // A minute late: it spreads the rest over the time left.
        calls[1].arrival = 160.0;
        calls[1].departure = 180.0;
        motion.advance(&calls, Profile::Even, 55.0);
        assert!((motion.along - 522.7).abs() < 0.1, "{}", motion.along);
        motion.advance(&calls, Profile::Even, 159.9);
        assert!(motion.along > 995.0 && motion.along < 1_000.0);
        // It turns out to have left the next stop already.
        calls[1].arrival = 100.0;
        calls[1].departure = 110.0;
        let before = motion.along;
        motion.advance(&calls, Profile::Even, 161.0);
        assert!(motion.along > before);
    }

    #[test]
    fn vehicles_behind_catch_up_leg_by_leg() {
        let calls = trip();
        let mut motion = Motion {
            along: 100.0,
            at: 200.0,
        };
        motion.advance(&calls, Profile::Even, 205.0);
        assert!(motion.along > 100.0 && motion.along < 1_000.0);
        motion.advance(&calls, Profile::Even, 240.0);
        assert_eq!(motion.along, 3_000.0);
    }

    #[test]
    fn vehicles_wait_until_they_report_leaving() {
        let mut calls = trip();
        calls[1].held = true;
        let mut motion = Motion::start(&calls).unwrap();
        assert_eq!(motion.advance(&calls, Profile::Even, 200.0), 1);
        assert_eq!(motion.along, 1_000.0);
        calls[1].held = false;
        calls[1].departure = 195.0;
        calls[2].arrival = 295.0;
        motion.advance(&calls, Profile::Even, 205.0);
        assert!(motion.along > 1_000.0 && motion.along < 1_200.0);
    }
}
