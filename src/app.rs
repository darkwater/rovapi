use std::{
    any::Any,
    sync::{
        Arc, PoisonError, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    extract::MatchedPath,
    http::{Method, Request, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use rovapi_models::{ErrorDetail, ErrorResponse, error_code};
use tower_http::{
    catch_panic::CatchPanicLayer,
    compression::CompressionLayer,
    cors::{Any as AnyOrigin, CorsLayer},
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer},
    timeout::TimeoutLayer,
    trace::{DefaultOnResponse, TraceLayer},
};
use tracing::Level;

use crate::{
    api::{alerts, live, metrics, routes, schedule, stops, trips, vehicle_day, vehicles},
    error::{method_not_allowed, not_found},
    health::{live, ready},
    realtime::state::RealtimeState,
    storage::SqliteReader,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct AppState {
    pub(crate) started_at: Instant,
    schedule: Arc<RwLock<Option<SqliteReader>>>,
    /// Counts schedule replacements, so caches know when to start over.
    schedule_generation: Arc<AtomicU64>,
    pub(crate) realtime: Option<Arc<RealtimeState>>,
    pub(crate) live_routes: Arc<live::LiveRoutes>,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            schedule: Arc::new(RwLock::new(None)),
            schedule_generation: Arc::new(AtomicU64::new(0)),
            realtime: None,
            live_routes: Arc::default(),
        }
    }

    /// Attaches realtime state, which the API then merges into responses.
    pub fn with_realtime(mut self, realtime: Arc<RealtimeState>) -> Self {
        self.realtime = Some(realtime);
        self
    }

    pub fn with_schedule(schedule: SqliteReader) -> Self {
        let state = Self::new();
        state.replace_schedule(schedule);
        state
    }

    pub fn replace_schedule(&self, schedule: SqliteReader) -> Option<SqliteReader> {
        let previous = self
            .schedule
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(schedule);
        self.schedule_generation.fetch_add(1, Ordering::Relaxed);
        previous
    }

    pub(crate) fn schedule_generation(&self) -> u64 {
        self.schedule_generation.load(Ordering::Relaxed)
    }

    pub fn has_schedule(&self) -> bool {
        self.schedule
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    pub(crate) fn schedule(&self) -> Result<SqliteReader, crate::error::ApiError> {
        self.schedule
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(crate::error::ApiError::schedule_unavailable)
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health/live", get(live))
        .route("/health/ready", get(ready))
        .route("/schedule", get(schedule::metadata))
        .route("/agencies", get(schedule::agencies))
        .route("/stops/search", get(stops::search))
        .route("/stops/nearby", get(stops::nearby))
        .route("/stops/in-rect", get(stops::in_rect))
        .route("/stops/{id}", get(stops::details))
        .route("/stops/{id}/departures", get(stops::departures))
        .route("/routes/search", get(routes::search))
        .route("/routes/{id}", get(routes::details))
        .route("/routes/{id}/trips", get(routes::trips))
        .route("/trips/{id}", get(trips::details))
        .route("/trips/{id}/shape", get(trips::shape))
        .route("/vehicles/in-rect", get(vehicles::in_rect))
        .route("/vehicles/live", get(live::live))
        .route("/vehicles/{id}", get(vehicles::details))
        .route("/vehicles/{id}/trips", get(vehicle_day::trips))
        .route("/realtime", get(vehicles::status))
        .route("/alerts", get(alerts::all_alerts))
        .route("/metrics", get(metrics::metrics))
        .route_layer(middleware::from_fn(record))
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .with_state(Arc::new(state))
        .layer(CatchPanicLayer::custom(panic_response))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::GATEWAY_TIMEOUT,
            REQUEST_TIMEOUT,
        ))
        .layer(CompressionLayer::new())
        .layer(
            CorsLayer::new()
                .allow_origin(AnyOrigin)
                .allow_methods([Method::GET])
                .allow_headers(AnyOrigin),
        )
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(|request: &Request<_>| {
                    let request_id = request
                        .headers()
                        .get("x-request-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("invalid");
                    tracing::info_span!(
                        "http_request",
                        method = %request.method(),
                        uri = %request.uri(),
                        request_id,
                    )
                })
                .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
}

/// Counts each request and how long it took, by its route.
async fn record(request: axum::extract::Request, next: Next) -> Response {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str)
        .to_owned();
    let started = Instant::now();
    let response = next.run(request).await;
    crate::metrics::HTTP_DURATION
        .get(&route)
        .observe(started.elapsed());
    crate::metrics::HTTP_REQUESTS
        .get(&route)
        .get(response.status().as_str())
        .increment();
    response
}

fn panic_response(_panic: Box<dyn Any + Send + 'static>) -> Response {
    tracing::error!("request handler panicked");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: ErrorDetail {
                code: error_code::INTERNAL_ERROR.to_owned(),
                message: "internal error".to_owned(),
            },
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use serde_json::Value;
    use tower::ServiceExt;

    use super::*;

    async fn get_json(uri: &str) -> (StatusCode, Value) {
        let response = router(AppState::new())
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn liveness_reports_ok() {
        let (status, json) = get_json("/health/live").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json["status"], "ok");
    }

    #[tokio::test]
    async fn readiness_reports_missing_schedule() {
        let (status, json) = get_json("/health/ready").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(json["status"], "not_ready");
    }

    #[tokio::test]
    async fn errors_use_the_json_envelope() {
        for (uri, status, code) in [
            ("/missing", StatusCode::NOT_FOUND, "not_found"),
            (
                "/stops/search?q=a",
                StatusCode::SERVICE_UNAVAILABLE,
                "schedule_unavailable",
            ),
            ("/stops/%FF", StatusCode::BAD_REQUEST, "bad_request"),
            (
                "/stops/nearby?lat=91&lon=5&radius=10",
                StatusCode::BAD_REQUEST,
                "bad_request",
            ),
            (
                "/stops/nearby?lat=52&lon=5&radius=5001",
                StatusCode::BAD_REQUEST,
                "bad_request",
            ),
            (
                "/stops/x/departures?limit=0",
                StatusCode::BAD_REQUEST,
                "bad_request",
            ),
            (
                "/stops/x/departures?cursor=nope",
                StatusCode::BAD_REQUEST,
                "bad_request",
            ),
            (
                "/stops/in-rect?min_lat=53&min_lon=4&max_lat=52&max_lon=5",
                StatusCode::BAD_REQUEST,
                "bad_request",
            ),
        ] {
            let (actual, json) = get_json(uri).await;
            assert_eq!(actual, status, "{uri}");
            assert_eq!(json["error"]["code"], code, "{uri}");
        }
    }

    #[tokio::test]
    async fn request_ids_are_set_and_preserved() {
        let response = router(AppState::new())
            .oneshot(
                Request::get("/health/live")
                    .header("x-request-id", "client-request-42")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.headers()["x-request-id"], "client-request-42");
    }

    #[tokio::test]
    async fn unsupported_method_has_json_error() {
        let response = router(AppState::new())
            .oneshot(Request::post("/health/live").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }
}
