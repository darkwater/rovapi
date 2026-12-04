use axum::{Json, extract::State, http::StatusCode};
use jiff::{Timestamp, ToSpan};
use rovapi_models::{LiveResponse, ReadyResponse};

use crate::{api, gtfs::service_day};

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
    let status = if code == StatusCode::OK {
        "ready"
    } else {
        "not_ready"
    };
    response(code, status, metadata.schedule_version, end, problems)
}
