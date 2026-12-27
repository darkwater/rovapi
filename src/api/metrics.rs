//! `GET /metrics`: Prometheus metrics.

use axum::{
    extract::State,
    http::header::CONTENT_TYPE,
    response::{IntoResponse, Response},
};

use crate::{
    AppState,
    metrics::{Text, write_process, write_recorded},
    realtime::state::RealtimeState,
};

pub(crate) async fn metrics(State(state): super::State) -> Response {
    let mut out = Text::new();
    out.single(
        "rovapi_uptime_seconds",
        "gauge",
        "Seconds since the server started.",
        state.started_at.elapsed().as_secs_f64(),
    );
    write_schedule(&mut out, &state);
    if let Some(realtime) = &state.realtime {
        write_realtime(&mut out, realtime);
    }
    out.single(
        "rovapi_live_cached_routes",
        "gauge",
        "Runs whose route the live map remembers.",
        state.live_routes.len(),
    );
    write_recorded(&mut out);
    write_process(&mut out);
    (
        [(CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")],
        out.finish(),
    )
        .into_response()
}

fn write_schedule(out: &mut Text, state: &AppState) {
    if let Ok(schedule) = state.schedule() {
        let version = schedule
            .path()
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        out.family(
            "rovapi_schedule_info",
            "gauge",
            "The active schedule's version.",
        )
        .sample("rovapi_schedule_info", &[("version", &version)], 1);
    }
    out.single(
        "rovapi_schedule_activations_total",
        "counter",
        "Schedules activated since the server started.",
        state.schedule_generation(),
    );
}

fn write_realtime(out: &mut Text, realtime: &RealtimeState) {
    let stats = realtime.stats();
    for (name, help, value) in [
        ("journeys", "Journeys tracked.", stats.journeys),
        (
            "changed_journeys",
            "Journeys with KV17 changes.",
            stats.changed_journeys,
        ),
        (
            "predictions",
            "KV8 per-stop predictions held.",
            stats.predictions,
        ),
        ("passages", "KV6 stop passages held.", stats.passages),
        ("vehicles", "BISON vehicles tracked.", stats.vehicles),
        (
            "train_positions",
            "Trains with a position.",
            stats.train_positions,
        ),
        (
            "estimates_live",
            "Positions estimated from live times.",
            stats.estimates[0],
        ),
        (
            "estimates_timetable",
            "Positions estimated from the timetable alone.",
            stats.estimates[1],
        ),
        (
            "train_departures",
            "InfoPlus departures held, per train number and station.",
            stats.train_departures,
        ),
        ("train_runs", "InfoPlus train runs held.", stats.train_runs),
        (
            "stop_messages",
            "KV15 stop messages held.",
            stats.stop_messages,
        ),
        (
            "history_vehicles",
            "Vehicles and trains with a remembered path.",
            stats.history_vehicles,
        ),
        (
            "history_points",
            "Remembered path points.",
            stats.history_points,
        ),
        ("history_runs", "Remembered runs.", stats.history_runs),
        (
            "history_corners",
            "Corners of shapes remembered between path points.",
            stats.history_corners,
        ),
        (
            "history_bytes",
            "Memory the remembered paths take.",
            stats.history_bytes,
        ),
        (
            "shapes",
            "Shapes held for the trips being driven.",
            stats.shapes,
        ),
        (
            "shape_vertices",
            "Vertices of the shapes held.",
            stats.shape_vertices,
        ),
    ] {
        out.single(&format!("rovapi_realtime_{name}"), "gauge", help, value);
    }

    let sources = realtime.sources();
    out.family(
        "rovapi_realtime_messages_total",
        "counter",
        "Realtime messages received per source.",
    );
    for (source, status) in &sources {
        out.sample(
            "rovapi_realtime_messages_total",
            &[("source", source)],
            status.messages,
        );
    }
    out.family(
        "rovapi_realtime_last_message_timestamp_seconds",
        "gauge",
        "When the last realtime message from each source arrived.",
    );
    for (source, status) in &sources {
        if let Some(at) = status.last_received_at {
            out.sample(
                "rovapi_realtime_last_message_timestamp_seconds",
                &[("source", source)],
                at.as_millisecond() as f64 / 1000.0,
            );
        }
    }
}
