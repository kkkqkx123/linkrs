//! Statistics reset handler.
//!
//! Cumulative statistics never decay on their own, so a maintenance window or a
//! benchmark run needs an explicit reset. This is the HTTP face of
//! `StatsManager::reset_all_metrics`, restricted to admins because it destroys
//! the only history some panels have.

use axum::{
    extract::{Extension, State},
    response::Json as JsonResponse,
};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::http::{error::HttpError, state::AppState};
use crate::storage::{
    StorageClient, StorageOperationContextOps, StorageSchemaContextOps, StorageSyncContextOps,
};
use linkrs_wire::meta::ResetStatisticsResponse;

#[utoipa::path(
    post,
    path = "/v1/statistics/reset",
    operation_id = "post_v1_statistics_reset",
    tag = "Statistics",
    responses(
        (status = 200, body = ResetStatisticsResponse, description = "Statistics cleared"),
        (status = 403, description = "Not an admin session"),
        (status = 500, description = "Internal error")
    )
)]
/// Clear cumulative statistics, portraits, patterns and error counters.
pub async fn reset<
    S: StorageClient
        + StorageSchemaContextOps
        + StorageSyncContextOps
        + StorageOperationContextOps
        + Clone
        + Send
        + Sync
        + 'static,
>(
    State(state): State<AppState<S>>,
    Extension(caller_session_id): Extension<i64>,
) -> Result<JsonResponse<ResetStatisticsResponse>, HttpError> {
    super::super::authz::require_admin_session(&state, caller_session_id)?;

    let stats_manager = state.server.get_stats_manager();
    stats_manager.reset_all_metrics();
    stats_manager.reset_all_scoped_metrics();
    stats_manager.clear_query_cache();
    stats_manager.clear_aggregated_stats();
    stats_manager.reset_error_counts();
    stats_manager.clear_latency_histogram();
    stats_manager.clear_durability_histograms();
    crate::observability::http_metrics::global().clear();

    let reset_at_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    log::info!(
        "Statistics reset by session {} at {}",
        caller_session_id,
        reset_at_secs
    );

    Ok(JsonResponse(ResetStatisticsResponse {
        reset_at_secs,
        scopes: vec![
            "counters".to_string(),
            "space_and_index_counters".to_string(),
            "query_portraits".to_string(),
            "query_patterns".to_string(),
            "error_counters".to_string(),
            "latency_histograms".to_string(),
            "durability_histograms".to_string(),
            "http_metrics".to_string(),
        ],
    }))
}
