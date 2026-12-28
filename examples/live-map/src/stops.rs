//! The stops on the map: more of them the further it is zoomed in, fetched
//! around the viewport and drawn as squares.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, PoisonError},
};

use eframe::{
    egui::{self, Color32, CornerRadius, Pos2, Rect, Shape, Stroke, StrokeKind, Vec2},
    epaint::RectShape,
};
use rovapi_models::{Bounds, CallStatus, Stop, StopDetail, StopId, StopsInRect, TripDetails};
use walkers::{Projector, lat_lon};

use crate::{api, look};

/// The fetched area extends this fraction of the viewport's size beyond each
/// edge, so small pans need no new stops.
const MARGIN: f64 = 0.5;
/// Minimum seconds between requests while the map moves.
const REQUEST_INTERVAL: f64 = 0.3;
/// Seconds to wait after a failed request.
const RETRY_SECONDS: f64 = 5.0;
/// Stops are fetched anew after this many seconds: the timetable changes
/// about daily.
const KEEP_SECONDS: f64 = 3600.0;

const GREY: Color32 = Color32::from_gray(0xa0);
/// The outline that keeps neighbouring squares apart.
const OUTLINE: Color32 = Color32::from_gray(24);

/// How stops are coloured.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Colours {
    #[default]
    Grey,
    /// The colour of the lines that stop there, if those with one all have
    /// the same; white when there are none or several.
    Line,
}

impl Colours {
    pub const ALL: [Self; 2] = [Self::Grey, Self::Line];

    pub fn name(self) -> &'static str {
        match self {
            Self::Grey => "All grey",
            Self::Line => "Their lines'",
        }
    }

    fn of(self, stop: &Stop) -> Color32 {
        match self {
            Self::Grey => GREY,
            Self::Line => {
                let mut colours = stop.all_lines.iter().filter_map(|line| line.color.as_ref());
                let first = colours.next();
                first
                    .filter(|first| colours.all(|colour| colour == *first))
                    .and_then(|colour| look::published_colour(colour))
                    .unwrap_or(Color32::WHITE)
            }
        }
    }
}

/// From which zoom levels in there are more stops, and how they are drawn;
/// adjustable in the debug window.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Train stations are always there, metro stations from this zoom level
    /// in.
    pub metro_zoom: f64,
    /// And major bus and tram stops.
    pub major_zoom: f64,
    /// And all others, both sides of a road as one.
    pub places_zoom: f64,
    /// Separate stops and platforms, instead of stations.
    pub platforms_zoom: f64,
    pub colours: Colours,
    /// Half a square's side, shrinking along with the vehicles when zoomed
    /// out.
    pub size: f32,
    /// The least they shrink to: train stations are to be found on a map of
    /// the country.
    pub min_size: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            metro_zoom: 10.5,
            major_zoom: 11.5,
            places_zoom: 14.0,
            platforms_zoom: 16.0,
            colours: Colours::default(),
            size: 11.0,
            min_size: 2.5,
        }
    }
}

impl Settings {
    /// Which stops the map shows at `zoom`. The closest limit passed counts,
    /// also when they are set out of order.
    pub fn detail(&self, zoom: f64) -> StopDetail {
        [
            (self.platforms_zoom, StopDetail::Platforms),
            (self.places_zoom, StopDetail::Places),
            (self.major_zoom, StopDetail::Major),
            (self.metro_zoom, StopDetail::Metro),
        ]
        .into_iter()
        .find(|(from, _)| zoom >= *from)
        .map_or(StopDetail::Train, |(_, detail)| detail)
    }

    /// Half a square's side with everything drawn at `scale`.
    pub fn half_side(&self, scale: f32) -> f32 {
        (self.size * scale).max(self.min_size)
    }
}

/// The stops asked for: an area with a level of detail.
#[derive(Clone, Copy, Debug)]
struct Request {
    detail: StopDetail,
    bounds: Bounds,
    /// When, on the UI's clock.
    at: f64,
}

impl Request {
    fn serves(&self, detail: StopDetail, viewport: &Bounds, now: f64) -> bool {
        self.detail == detail && self.bounds.covers(viewport) && now - self.at < KEEP_SECONDS
    }
}

/// The answer to the latest request, once there.
type Answer = Arc<Mutex<Option<Result<StopsInRect, String>>>>;

/// The stops around the viewport, kept until those for a new one arrive.
#[derive(Default)]
pub struct StopLayer {
    loaded: Option<(Request, Vec<Stop>)>,
    /// Each request has its own place for the answer, so late answers to
    /// earlier ones go nowhere.
    pending: Option<(Request, Answer)>,
    /// No requests before this, on the UI's clock.
    next_request: f64,
}

impl StopLayer {
    /// Takes in what arrived, and asks for the stops around `viewport`
    /// unless they are there or on their way.
    pub fn follow(
        &mut self,
        context: &egui::Context,
        api: &api::Client,
        detail: StopDetail,
        viewport: Bounds,
        now: f64,
    ) {
        self.receive(now);
        let coming = self.pending.as_ref().map(|(request, _)| request);
        let present = self.loaded.as_ref().map(|(request, _)| request);
        if present
            .into_iter()
            .chain(coming)
            .any(|request| request.serves(detail, &viewport, now))
        {
            return;
        }
        if now < self.next_request {
            context.request_repaint_after_secs((self.next_request - now) as f32);
            return;
        }
        let request = Request {
            detail,
            bounds: viewport.expand(MARGIN),
            at: now,
        };
        let answer = Answer::default();
        self.pending = Some((request, Arc::clone(&answer)));
        self.next_request = now + REQUEST_INTERVAL;
        let url = api.stops(&request.bounds, detail);
        api::fetch_json(context, url, move |result| {
            *answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(result);
        });
    }

    fn receive(&mut self, now: f64) {
        let Some((request, answer)) = &self.pending else {
            return;
        };
        let answer = answer.lock().unwrap_or_else(PoisonError::into_inner).take();
        match answer {
            None => return,
            Some(Ok(answer)) => {
                let stops = answer.stops.into_iter().map(|stop| stop.stop).collect();
                self.loaded = Some((*request, stops));
            }
            Some(Err(error)) => {
                log::warn!("could not fetch stops: {error}");
                self.next_request = now + RETRY_SECONDS;
            }
        }
        self.pending = None;
    }

    pub fn stops(&self) -> &[Stop] {
        self.loaded.as_ref().map_or(&[], |(_, stops)| stops)
    }
}

/// What a stop is to the selected vehicle's trip.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Part {
    /// No vehicle is selected.
    Plain,
    /// The trip does not stop there.
    Elsewhere,
    Ahead,
    Passed,
}

impl Part {
    fn opacity(self) -> f32 {
        match self {
            Self::Plain | Self::Ahead => 1.0,
            Self::Passed => 0.6,
            Self::Elsewhere => 0.3,
        }
    }
}

/// A stop on the screen.
pub struct Marker<'a> {
    pub stop: &'a Stop,
    pub at: Pos2,
    pub part: Part,
}

/// Which stops to put on the map besides those around the viewport.
#[derive(Clone, Copy, Default)]
pub struct Special<'a> {
    /// The selected vehicle's trip: its stops show at any zoom level,
    /// instead of the stations they belong to.
    pub trip: Option<&'a TripDetails>,
    /// Whether a vehicle is selected, its trip known or not.
    pub vehicle_selected: bool,
    pub selected: Option<&'a Stop>,
}

/// The stops to draw: those of the selected trip and the selected one, then
/// the `others` around the viewport.
pub fn place<'a>(
    projector: &Projector,
    others: &'a [Stop],
    special: Special<'a>,
) -> Vec<Marker<'a>> {
    let visible = projector.map_rect().expand(50.0);
    choose(others, special)
        .into_iter()
        .filter_map(|(stop, part)| {
            let position = lat_lon(stop.latitude?, stop.longitude?);
            let at = projector.project(position).to_pos2();
            visible.contains(at).then_some(Marker { stop, at, part })
        })
        .collect()
}

fn choose<'a>(others: &'a [Stop], special: Special<'a>) -> Vec<(&'a Stop, Part)> {
    let mut chosen: Vec<(&Stop, Part)> = Vec::new();
    // Where each of the trip's stops is in `chosen`; a trip can come by the
    // same one twice, which is ahead until it has passed both times.
    let mut on_trip: HashMap<&StopId, usize> = HashMap::new();
    for call in special.trip.iter().flat_map(|trip| &trip.calls) {
        let status = call.realtime.as_ref().and_then(|live| live.status);
        let part = match status {
            Some(CallStatus::Departed | CallStatus::Skipped) => Part::Passed,
            _ => Part::Ahead,
        };
        match on_trip.get(&call.stop.id) {
            Some(&index) if part == Part::Ahead => chosen[index].1 = part,
            Some(_) => {}
            None => {
                on_trip.insert(&call.stop.id, chosen.len());
                chosen.push((&call.stop, part));
            }
        }
    }
    let mut taken: HashSet<&StopId> = chosen
        .iter()
        .flat_map(|(stop, _)| std::iter::once(&stop.id).chain(&stop.parent_id))
        .collect();
    let part = if special.vehicle_selected {
        Part::Elsewhere
    } else {
        Part::Plain
    };
    for stop in special.selected.into_iter().chain(others) {
        if taken.insert(&stop.id) {
            chosen.push((stop, part));
        }
    }
    chosen
}

/// The squares, `half` being half their side.
pub fn squares(
    markers: &[Marker<'_>],
    colours: Colours,
    half: f32,
    selected: Option<&StopId>,
) -> Vec<Shape> {
    // The selected trip's stops go over the others, the selected stop over
    // everything.
    let mut order: Vec<&Marker> = markers.iter().collect();
    let height = |marker: &&Marker| (Some(&marker.stop.id) == selected, marker.part.opacity());
    order.sort_by(|a, b| {
        let ((a_selected, a), (b_selected, b)) = (height(a), height(b));
        a_selected.cmp(&b_selected).then(a.total_cmp(&b))
    });
    let mut shapes = Vec::with_capacity(order.len() + 1);
    for marker in order {
        let colour = colours
            .of(marker.stop)
            .gamma_multiply(marker.part.opacity());
        shapes.push(Shape::Rect(RectShape::new(
            square(marker.at, half),
            CornerRadius::ZERO,
            colour,
            Stroke::new(1.0, OUTLINE),
            StrokeKind::Outside,
        )));
        if Some(&marker.stop.id) == selected {
            shapes.push(ring(marker.at, half + 4.0, 3.0, Color32::WHITE));
        }
    }
    shapes
}

fn square(at: Pos2, half: f32) -> Rect {
    Rect::from_center_size(at, Vec2::splat(2.0 * half))
}

fn ring(at: Pos2, half: f32, width: f32, colour: Color32) -> Shape {
    Shape::rect_stroke(
        square(at, half),
        CornerRadius::ZERO,
        Stroke::new(width, colour),
        StrokeKind::Middle,
    )
}

/// The ring around the stop the pointer is on.
pub fn hover_ring(marker: &Marker<'_>, half: f32, colour: Color32) -> Shape {
    ring(marker.at, half + 3.0, 2.0, colour)
}

/// How far the arrow reaches from a stop's square, over its side.
pub const ARROW_REACH: f32 = ARROW_GAP + ARROW_LENGTH;
/// Clear of the rings around the square.
const ARROW_GAP: f32 = 10.0;
const ARROW_LENGTH: f32 = 11.0;

/// An arrow the way a stop's vehicles leave, if they all leave the same way.
pub fn arrow(marker: &Marker<'_>, half: f32) -> Option<Shape> {
    let (east, north) = (marker.stop.bearing? as f32).to_radians().sin_cos();
    let ahead = Vec2::new(east, -north);
    // As far from the square's corners as from its sides.
    let edge = half / ahead.x.abs().max(ahead.y.abs());
    let base = marker.at + ahead * (edge + ARROW_GAP);
    let side = ahead.rot90() * 3.5;
    Some(Shape::convex_polygon(
        vec![base + ahead * ARROW_LENGTH, base + side, base - side],
        Color32::WHITE,
        Stroke::NONE,
    ))
}

#[cfg(test)]
mod tests {
    use rovapi_models::{LineRef, Mode};

    use super::*;

    fn stop(id: &str, parent: Option<&str>) -> Stop {
        Stop {
            id: id.into(),
            name: id.to_owned(),
            code: None,
            latitude: Some(52.0),
            longitude: Some(5.0),
            location_type: Default::default(),
            parent_id: parent.map(Into::into),
            platform_code: None,
            wheelchair_boarding: None,
            bearing: None,
            town: None,
            modes: Vec::new(),
            major: false,
            all_lines: Vec::new(),
        }
    }

    #[test]
    fn more_stops_show_further_in() {
        let settings = Settings::default();
        let shown: Vec<_> = [7.0, 10.5, 12.0, 14.0, 18.0]
            .map(|zoom| settings.detail(zoom))
            .into();
        assert_eq!(
            shown,
            [
                StopDetail::Train,
                StopDetail::Metro,
                StopDetail::Major,
                StopDetail::Places,
                StopDetail::Platforms
            ]
        );
    }

    #[test]
    fn a_stop_has_its_lines_colour_or_white() {
        let mut stop = stop("a", None);
        assert_eq!(Colours::Grey.of(&stop), GREY);
        assert_eq!(Colours::Line.of(&stop), Color32::WHITE);
        let line = |color: Option<&str>| LineRef {
            name: None,
            mode: Mode::Bus,
            color: color.map(ToOwned::to_owned),
        };
        // Lines without a colour do not count, nor do more with the same.
        stop.all_lines = [None, Some("FF0000"), Some("FF0000")].map(line).to_vec();
        assert_eq!(Colours::Line.of(&stop), Color32::from_rgb(255, 0, 0));
        stop.all_lines.push(line(Some("00FF00")));
        assert_eq!(Colours::Line.of(&stop), Color32::WHITE);
    }

    #[test]
    fn the_trips_stops_replace_their_stations_and_dim_the_rest() {
        let trip: TripDetails = serde_json::from_value(serde_json::json!({
            "trip": {"id": "t", "realtime_id": null, "headsign": null, "short_name": null,
                     "long_name": null, "direction_id": null, "wheelchair_accessible": null,
                     "bikes_allowed": null},
            "route": {"id": "r", "agency_id": null, "short_name": null, "long_name": null,
                      "mode": "bus", "route_type": 3, "color": null, "text_color": null},
            "pattern_id": null, "shape_id": null, "block_id": null, "service_date": null,
            "service_dates": [],
            "calls": [{
                "stop": stop("quay", Some("place")), "stop_sequence": 1,
                "arrival": null, "departure": null, "arrival_seconds": null,
                "departure_seconds": null, "headsign": null, "pickup": "regular",
                "drop_off": "regular", "timepoint": null, "shape_distance": null,
                "realtime": null
            }]
        }))
        .unwrap();
        let others = [stop("place", None), stop("other", None)];
        let chosen = |special| -> Vec<_> {
            choose(&others, special)
                .into_iter()
                .map(|(stop, part)| (stop.id.to_string(), part))
                .collect()
        };
        assert_eq!(
            chosen(Special {
                trip: Some(&trip),
                vehicle_selected: true,
                selected: None
            }),
            [
                ("quay".to_owned(), Part::Ahead),
                ("other".to_owned(), Part::Elsewhere)
            ]
        );
        // A selected stop is there also when the zoom level leaves it out,
        // and once when not.
        let far = stop("far", None);
        for (selected, count) in [(&far, 3), (&others[1], 2)] {
            let shown = chosen(Special {
                selected: Some(selected),
                ..Special::default()
            });
            assert_eq!(shown.len(), count);
            assert!(shown.iter().all(|(_, part)| *part == Part::Plain));
        }
    }
}
