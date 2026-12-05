//! How times are shown: the planned time, then the delay when there is
//! one, as `HH:MM (+M)`, or with seconds `HH:MM:SS (+M:SS)`. Late is red,
//! early blue.

use eframe::egui::Color32;

pub const LATE: Color32 = Color32::from_rgb(0xf0, 0x84, 0x6c);
pub const EARLY: Color32 = Color32::from_rgb(0x6c, 0xa8, 0xf0);

/// Seconds into a service day as a clock time, past midnight wrapping
/// round.
pub fn clock(seconds: i64, with_seconds: bool) -> String {
    let (hours, minutes) = (seconds.div_euclid(3600), seconds.div_euclid(60));
    let (hours, minutes) = (hours.rem_euclid(24), minutes.rem_euclid(60));
    if with_seconds {
        format!("{hours:02}:{minutes:02}:{:02}", seconds.rem_euclid(60))
    } else {
        format!("{hours:02}:{minutes:02}")
    }
}

/// A delay as `(+M)`/`(−M)` in whole minutes, or `(+M:SS)`/`(−M:SS)`, and
/// whether it is late; `None` when there is none to show. Early uses the
/// minus sign (U+2212), which unlike the hyphen is as wide as `+` and the
/// digits in egui's font, so delays line up.
pub fn delay(seconds: i64, with_seconds: bool) -> Option<(String, bool)> {
    let late = seconds > 0;
    let sign = if late { '+' } else { '\u{2212}' };
    if with_seconds {
        let magnitude = seconds.abs();
        (magnitude > 0).then(|| {
            let text = format!("({sign}{}:{:02})", magnitude / 60, magnitude % 60);
            (text, late)
        })
    } else {
        let minutes = (seconds as f64 / 60.0).round() as i64;
        (minutes != 0).then(|| (format!("({sign}{})", minutes.abs()), late))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_times() {
        assert_eq!(clock(8 * 3600 + 5 * 60 + 9, false), "08:05");
        assert_eq!(clock(8 * 3600 + 5 * 60 + 9, true), "08:05:09");
        assert_eq!(clock(25 * 3600 + 30 * 60 + 59, false), "01:30");
    }

    #[test]
    fn delays() {
        assert_eq!(delay(20, false), None);
        assert_eq!(delay(150, false), Some(("(+3)".to_owned(), true)));
        assert_eq!(delay(-60, false), Some(("(\u{2212}1)".to_owned(), false)));
        assert_eq!(delay(0, true), None);
        assert_eq!(delay(125, true), Some(("(+2:05)".to_owned(), true)));
        assert_eq!(delay(-30, true), Some(("(\u{2212}0:30)".to_owned(), false)));
    }
}
