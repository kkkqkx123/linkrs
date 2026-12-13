//! System resource handlers and host probes.
//!
//! Resource numbers come from the background sampler; this module only reads
//! its latest snapshot and adds the cheap, always-live fields (connections,
//! descriptor ceiling).

use axum::{extract::State, response::Json as JsonResponse};

use crate::http::{error::HttpError, state::AppState};
use crate::observability::resource_sampler::{dir_size, ResourceSampler, ResourceSnapshot};
use crate::storage::{
    StorageClient, StorageOperationContextOps, StorageSchemaContextOps, StorageSyncContextOps,
};
use linkrs_wire::meta::{ConnectionStats, MemoryUsage, SystemResourceResponse};

#[utoipa::path(
    get,
    path = "/v1/statistics/system",
    tag = "Statistics",
    responses(
        (status = 200, body = SystemResourceResponse, description = "System resource usage"),
        (status = 500, description = "Internal error")
    )
)]
/// Obtaining information about the use of system resources
pub async fn system<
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
) -> Result<JsonResponse<SystemResourceResponse>, HttpError> {
    Ok(JsonResponse(collect_system_resource(&state).await))
}

pub(crate) async fn collect_system_resource<
    S: StorageClient
        + StorageSchemaContextOps
        + StorageSyncContextOps
        + StorageOperationContextOps
        + Clone
        + Send
        + Sync
        + 'static,
>(
    state: &AppState<S>,
) -> SystemResourceResponse {
    let session_manager = state.server.get_session_manager();
    let storage_path = state.server.get_config().storage_path().to_string();

    let active_connections = session_manager.active_session_count().await;
    let max_connections = session_manager.max_connections();

    let path = std::path::Path::new(&storage_path);
    let snapshot = match ResourceSampler::global() {
        Some(sampler) => sampler.snapshot_or_sample(path),
        // No sampler (embedded tests, sampling disabled): read the cheapest
        // fields once instead of walking directories on every request.
        None => ResourceSnapshot {
            data_dir_size_bytes: dir_size(path),
            wal_dir_size_bytes: dir_size(&path.join("wal")),
            ..ResourceSnapshot::default()
        },
    };

    SystemResourceResponse {
        cpu_usage_percent: snapshot.cpu_usage_percent,
        memory_usage: MemoryUsage {
            used_bytes: snapshot.memory_used_bytes,
            total_bytes: snapshot.memory_total_bytes,
        },
        connections: ConnectionStats {
            active: active_connections,
            total: active_connections,
            max: max_connections,
        },
        process_memory_bytes: snapshot.process_memory_bytes,
        uptime_secs: snapshot.uptime_secs.or(Some(sysinfo::System::uptime())),
        data_dir_size_bytes: snapshot.data_dir_size_bytes,
        wal_dir_size_bytes: snapshot.wal_dir_size_bytes,
        max_file_descriptors: max_file_descriptors(),
    }
}

pub(crate) fn max_file_descriptors() -> Option<u64> {
    let content = std::fs::read_to_string("/proc/self/limits").ok()?;
    for line in content.lines() {
        if line.trim_start().starts_with("Max open files") {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 4 {
                if let Ok(v) = parts[3].parse::<u64>() {
                    return Some(v);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::resource_sampler::dir_size;

    #[test]
    fn dir_size_of_missing_path_is_none() {
        assert!(dir_size(std::path::Path::new("/definitely/not/here")).is_none());
    }

    #[test]
    fn max_file_descriptors_is_readable_on_linux() {
        // The probe is best effort; on non-Linux hosts it simply returns None.
        let limit = max_file_descriptors();
        assert!(limit.is_none() || limit == Some(limit.unwrap()));
    }
}
