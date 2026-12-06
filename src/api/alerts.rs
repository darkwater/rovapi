//! Operator messages to travellers at stops (KV15).

use std::collections::HashSet;

use axum::{Json, extract::State};
use jiff::Timestamp;
use rovapi_models::{Alert, StopId};

use super::{run, vehicles::realtime};
use crate::{AppState, error::ApiError, realtime::kv15::StopMessage};

/// Operator messages in effect for a stop or station, with the stops each
/// applies to.
pub(crate) async fn stop_alerts(
    state: &AppState,
    stop_source_id: String,
) -> Result<Vec<Alert>, ApiError> {
    let Some(realtime) = state.realtime.clone() else {
        return Ok(Vec::new());
    };
    run(state, move |store, _| {
        let codes = store.stop_codes(&stop_source_id)?;
        let messages = realtime.stop_messages(&codes, Timestamp::now());
        alerts(store, messages)
    })
    .await
}

fn alerts(
    store: &crate::storage::SqliteStore,
    messages: Vec<StopMessage>,
) -> Result<Vec<Alert>, crate::storage::StorageError> {
    let codes: Vec<(String, String)> = messages
        .iter()
        .flat_map(|message| {
            message
                .user_stop_codes
                .iter()
                .map(|code| (message.key.data_owner.clone(), code.clone()))
        })
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let stops = store.stops_for_codes(&codes)?;
    Ok(messages
        .into_iter()
        .map(|message| {
            let mut stop_ids: Vec<StopId> = message
                .user_stop_codes
                .iter()
                .filter_map(|code| stops.get(&(message.key.data_owner.clone(), code.clone())))
                .flatten()
                .map(|id| id.clone().into())
                .collect();
            stop_ids.sort();
            stop_ids.dedup();
            Alert {
                id: message.key.id(),
                operator: message.key.data_owner,
                priority: message.priority,
                text: message.text,
                reason: message.reason,
                effect: message.effect,
                measure: message.measure,
                advice: message.advice,
                starts_at: message.starts_at,
                ends_at: message.ends_at,
                stop_ids,
                lines: message.lines,
            }
        })
        .collect())
}

/// `GET /alerts`: every operator message in effect.
pub(crate) async fn all_alerts(State(state): super::State) -> Result<Json<Vec<Alert>>, ApiError> {
    let realtime = realtime(&state)?.active_stop_messages(Timestamp::now());
    if state.schedule().is_err() {
        return Ok(Json(Vec::new()));
    }
    Ok(Json(
        run(&state, move |store, _| alerts(store, realtime)).await?,
    ))
}
