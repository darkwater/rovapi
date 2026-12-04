use axum::{Json, extract::State};
use rovapi_models::{Agency, ScheduleMetadata};

use super::run;
use crate::error::ApiError;

pub(crate) async fn metadata(
    State(state): super::State,
) -> Result<Json<ScheduleMetadata>, ApiError> {
    Ok(Json(
        run(&state, |store, _| store.schedule_metadata()).await?,
    ))
}

pub(crate) async fn agencies(State(state): super::State) -> Result<Json<Vec<Agency>>, ApiError> {
    Ok(Json(run(&state, |store, _| store.agencies()).await?))
}
