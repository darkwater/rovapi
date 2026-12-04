use axum::{Json, extract::State, http::StatusCode};
use jiff::{Timestamp, ToSpan};
use rovapi_models::{LiveResponse, ReadyResponse};

use crate::{api, gtfs::service_day};

const REALTIME_SILENCE: jiff::SignedDuration = jiff::SignedDuration::from_mins(5);

pub(crate) async fn live(State(state): api::State) -> Json<LiveResponse> {
    Json(LiveResponse {
        status: "ok".to_owned(),
        uptime_seconds: state.started_at.elapsed().as_secs(),
    })
}

/// Ready when a schedule is loaded that still covers today. A schedule ending
/// within two days is reported as a problem but still ready.
pub(crate) async fn ready(State(state): api::State) -> (StatusCode, Json<ReadyResponse>) {
    let metadata = api::run(&state, |store, reader| {
        Ok((
            store.schedule_metadata()?,
            service_day::local_date(Timestamp::now(), reader.timezone()),
        ))
    })
    .await;
    let response = |code, status: &str, version, end, problems| {
        (
            code,
            Json(ReadyResponse {
                status: status.to_owned(),
                schedule_version: version,
                schedule_end_date: end,
                problems,
            }),
        )
    };
    let (metadata, today) = match metadata {
        Ok(result) => result,
        Err(error) => {
            return response(
                StatusCode::SERVICE_UNAVAILABLE,
                "not_ready",
                None,
                None,
                vec![format!("{error:?}")],
            );
        }
    };
    let end = metadata.last_service_date;
    let mut problems = Vec::new();
    let mut code = StatusCode::OK;
    match end {
        Some(end) if end < today => {
            code = StatusCode::SERVICE_UNAVAILABLE;
            problems.push(format!("schedule ended on {end}"));
        }
        Some(end) if end < today.saturating_add(2.days()) => {
            problems.push(format!("schedule ends on {end}"));
        }
        Some(_) => {}
        None => problems.push("schedule has no service dates".to_owned()),
    }
    // A silent realtime feed degrades the service but does not make it unready.
    if let Some(realtime) = &state.realtime {
        let newest = realtime
            .sources()
            .into_iter()
            .filter_map(|(_, source)| source.last_received_at)
            .max();
        match newest {
            None => problems.push("no realtime data received yet".to_owned()),
            Some(at) if Timestamp::now().duration_since(at) > REALTIME_SILENCE => {
                problems.push(format!("no realtime data since {at}"));
            }
            Some(_) => {}
        }
    }
    let status = if code == StatusCode::OK {
        "ready"
    } else {
        "not_ready"
    };
    response(code, status, metadata.schedule_version, end, problems)
}
