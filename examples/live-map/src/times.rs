//! How times are shown, chosen in the debug window: the planned time, the
//! estimate, or either with the delay, in minutes or to the second. Late is
//! red, early blue.

use eframe::egui::Color32;
use rovapi_models::Timestamp;

pub const LATE: Color32 = Color32::from_rgb(0xf0, 0x84, 0x6c);
pub const EARLY: Color32 = Color32::from_rgb(0x6c, 0xa8, 0xf0);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Style {
    /// `12:34`
    Planned,
    /// `12:36`, coloured
    Estimated,
    /// `12:34 +2`, the delay coloured
    #[default]
    PlannedDelay,
    /// `12:36 (+2)`, all coloured
    EstimatedDelay,
}

impl Style {
    pub const ALL: [Self; 4] = [
        Self::Planned,
        Self::Estimated,
        Self::PlannedDelay,
        Self::EstimatedDelay,
    ];

    /// An example, to choose by.
    pub fn example(self) -> &'static str {
        match self {
            Self::Planned => "12:34",
            Self::Estimated => "12:36",
            Self::PlannedDelay => "12:34 +2",
            Self::EstimatedDelay => "12:36 (+2)",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Format {
    pub style: Style,
    /// `HH:MM:SS` and `+M:SS` instead of whole minutes.
    pub seconds: bool,
}

/// A time as shown: the clock time, and the delay beside it, each with its
/// colour when coloured.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Shown {
    pub time: (String, Option<Color32>),
    pub delay: Option<(String, Color32)>,
}

impl Format {
    /// `planned` is seconds into the service day; `delay` how far the
    /// expected (or actual) time is from it, when known.
    pub fn show(self, planned: i64, delay: Option<i64>) -> Shown {
        // Without seconds, the delay and the estimate are whole minutes, so
        // `12:36` and `(+2)` agree.
        let delay = delay.map(|delay| {
            if self.seconds {
                delay
            } else {
                whole_minutes(delay) * 60
            }
        });
        let colour = delay
            .filter(|delay| *delay != 0)
            .map(|delay| if delay > 0 { LATE } else { EARLY });
        let delay_text = |bracketed: bool| {
            let delay = delay.filter(|delay| *delay != 0)?;
            let sign = if delay > 0 { '+' } else { '\u{2212}' };
            let magnitude = delay.abs();
            let text = if self.seconds {
                format!("{sign}{}:{:02}", magnitude / 60, magnitude % 60)
            } else {
                format!("{sign}{}", magnitude / 60)
            };
            let text = if bracketed { format!("({text})") } else { text };
            Some((text, colour?))
        };
        let planned_time = self.clock(planned);
        let estimated_time = self.clock(planned + delay.unwrap_or(0));
        match self.style {
            Style::Planned => Shown {
                time: (planned_time, None),
                delay: None,
            },
            Style::Estimated => Shown {
                time: (estimated_time, colour),
                delay: None,
            },
            Style::PlannedDelay => Shown {
                time: (planned_time, None),
                delay: delay_text(false),
            },
            Style::EstimatedDelay => Shown {
                time: (estimated_time, colour),
                delay: delay_text(true),
            },
        }
    }

    /// Seconds into a service day as a plain clock time, with seconds or
    /// not, past midnight wrapping round.
    pub fn clock(self, seconds: i64) -> String {
        let hours = seconds.div_euclid(3600).rem_euclid(24);
        let minutes = seconds.div_euclid(60).rem_euclid(60);
        if self.seconds {
            format!("{hours:02}:{minutes:02}:{:02}", seconds.rem_euclid(60))
        } else {
            format!("{hours:02}:{minutes:02}")
        }
    }
}

/// Seconds rounded to the nearest whole minute.
pub fn whole_minutes(seconds: i64) -> i64 {
    (seconds as f64 / 60.0).round() as i64
}

/// A delay in words: "on time", "3 min late", "1 min early".
pub fn delay_words(seconds: Option<i32>) -> String {
    let Some(seconds) = seconds else {
        return "unknown".to_owned();
    };
    match whole_minutes(i64::from(seconds)) {
        0 => "on time".to_owned(),
        minutes @ 1.. => format!("{minutes} min late"),
        minutes => format!("{} min early", -minutes),
    }
}

/// How long ago `at` was: "12 s ago", "3 min ago".
pub fn ago(at: Timestamp) -> String {
    let age = Timestamp::now().duration_since(at).as_secs().max(0);
    match age {
        0..60 => format!("{age} s ago"),
        _ => format!("{} min ago", age / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLANNED: i64 = 12 * 3600 + 34 * 60;

    fn show(style: Style, seconds: bool, delay: Option<i64>) -> Shown {
        Format { style, seconds }.show(PLANNED, delay)
    }

    #[test]
    fn the_four_styles() {
        let late = Some(125);
        assert_eq!(
            show(Style::Planned, false, late),
            Shown {
                time: ("12:34".into(), None),
                delay: None
            }
        );
        assert_eq!(
            show(Style::Estimated, false, late),
            Shown {
                time: ("12:36".into(), Some(LATE)),
                delay: None
            }
        );
        assert_eq!(
            show(Style::PlannedDelay, false, late),
            Shown {
                time: ("12:34".into(), None),
                delay: Some(("+2".into(), LATE))
            }
        );
        assert_eq!(
            show(Style::EstimatedDelay, false, late),
            Shown {
                time: ("12:36".into(), Some(LATE)),
                delay: Some(("(+2)".into(), LATE))
            }
        );
    }

    #[test]
    fn seconds_and_early_and_on_time() {
        assert_eq!(
            show(Style::EstimatedDelay, true, Some(-30)),
            Shown {
                time: ("12:33:30".into(), Some(EARLY)),
                delay: Some(("(\u{2212}0:30)".into(), EARLY)),
            }
        );
        // Within half a minute is on time without seconds: plain.
        assert_eq!(
            show(Style::EstimatedDelay, false, Some(20)),
            Shown {
                time: ("12:34".into(), None),
                delay: None
            }
        );
        assert_eq!(
            show(Style::PlannedDelay, false, None),
            Shown {
                time: ("12:34".into(), None),
                delay: None
            }
        );
        // Past midnight in the service day.
        assert_eq!(Format::default().clock(25 * 3600 + 5 * 60), "01:05");
    }

    #[test]
    fn delays_read_naturally() {
        assert_eq!(delay_words(None), "unknown");
        assert_eq!(delay_words(Some(20)), "on time");
        assert_eq!(delay_words(Some(150)), "3 min late");
        assert_eq!(delay_words(Some(-60)), "1 min early");
    }
}
