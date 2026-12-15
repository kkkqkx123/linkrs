use axum::{
    extract::{Extension, Json, Path, Query, State},
    http::StatusCode,
    response::Json as JsonResponse,
};
use linkrs_wire::meta::{
    CreateSessionRequest, DeleteVariableResponse, SessionDetailResponse, SessionListItem,
    SessionListResponse, SessionResponse, SetVariableRequest, SetVariableResponse,
    VariableSnapshotResponse,
};
use serde::Deserialize;

use crate::http::pagination::{matches_query, PageWindow};
use crate::http::{error::HttpError, state::AppState};
use crate::storage::{
    StorageClient, StorageOperationContextOps, StorageSchemaContextOps, StorageSyncContextOps,
};

#[utoipa::path(
    post,
    operation_id = "post_v1_sessions",
    path = "/v1/sessions",
    tag = "Session",
    request_body = CreateSessionRequest,
    responses(
        (status = 200, body = SessionResponse, description = "Session created"),
        (status = 401, description = "Invalid credentials"),
        (status = 403, description = "Account locked"),
        (status = 500, description = "Internal error")
    )
)]
pub async fn create<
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
    Json(request): Json<CreateSessionRequest>,
) -> Result<JsonResponse<SessionResponse>, HttpError> {
    let graph_service = state.server.get_graph_service();

    // Verify account is not disabled (checked regardless of auth mode).
    if graph_service.is_user_locked(&request.username) {
        return Err(HttpError::forbidden(format!(
            "account {} is locked",
            request.username
        )));
    }

    // When authentication is active this endpoint must verify the password
    // before issuing a session — the handler no longer bypasses the
    // authenticator. Authentication already creates the session, so it is
    // reused directly instead of creating a second one.
    if !graph_service.is_auth_disabled() {
        let password = request
            .password
            .as_deref()
            .filter(|p| !p.is_empty())
            .ok_or_else(|| HttpError::unauthorized("password required"))?;

        let session = graph_service
            .authenticate(&request.username, password)
            .await
            .map_err(|message| {
                let lowered = message.to_lowercase();
                if lowered.contains("locked") {
                    HttpError::forbidden(message)
                } else {
                    HttpError::unauthorized(message)
                }
            })?;
        return Ok(JsonResponse(SessionResponse {
            session_id: session.id(),
            username: session.user(),
            created_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("SystemTime before UNIX_EPOCH")
                .as_secs(),
        }));
    }

    let session_manager = state.server.get_session_manager();
    let session = session_manager
        .create_session(request.username.clone(), request.client_ip)
        .await
        .map_err(|e| HttpError::BadRequest(format!("Failed to create session: {}", e)))?;

    Ok(JsonResponse(SessionResponse {
        session_id: session.id(),
        username: session.user(),
        created_at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("SystemTime before UNIX_EPOCH")
            .as_secs(),
    }))
}

/// Query parameters for the session list endpoint.
#[derive(Debug, Deserialize)]
pub struct SessionListQuery {
    pub limit: Option<usize>,
    pub offset: Option<usize>,
    pub q: Option<String>,
}

#[utoipa::path(
    get,
    operation_id = "get_v1_sessions",
    path = "/v1/sessions",
    tag = "Session",
    params(
        ("limit" = Option<usize>, Query, description = "Maximum rows returned; omit for all"),
        ("offset" = Option<usize>, Query, description = "Rows to skip"),
        ("q" = Option<String>, Query, description = "Case-insensitive match on username or space name")
    ),
    responses(
        (status = 200, body = SessionListResponse, description = "Session list"),
        (status = 400, description = "Bad request"),
        (status = 403, description = "Forbidden"),
        (status = 500, description = "Internal error")
    )
)]
pub async fn list_sessions<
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
    Extension(session_id): Extension<i64>,
    Query(params): Query<SessionListQuery>,
) -> Result<JsonResponse<SessionListResponse>, HttpError> {
    super::authz::require_admin_session(&state, session_id)?;
    let window = PageWindow::new(params.limit, params.offset)?;
    let query = params.q.map(|q| q.to_lowercase());

    let sessions = state.server.get_graph_service().list_sessions().await;
    let mut items: Vec<SessionListItem> = sessions
        .into_iter()
        .map(|info| SessionListItem {
            session_id: info.session_id,
            username: info.user_name,
            space_name: info.space_name,
            graph_addr: info.graph_addr,
            active_queries: info.active_queries as u64,
        })
        .filter(|item| {
            query.as_ref().is_none_or(|q| {
                matches_query(&item.username, q)
                    || item
                        .space_name
                        .as_deref()
                        .is_some_and(|space| matches_query(space, q))
            })
        })
        .collect();
    // Session storage iterates a concurrent map, so the page window is only
    // stable when the order is fixed by id first.
    items.sort_by_key(|item| item.session_id);
    let (sessions, total) = window.slice(items);
    Ok(JsonResponse(SessionListResponse { sessions, total }))
}

#[utoipa::path(
    get,
    path = "/v1/sessions/{id}",
    tag = "Session",
    params(("id" = i64, Path, description = "Session id")),
    responses(
        (status = 200, body = SessionDetailResponse, description = "Session details"),
        (status = 404, description = "Not found"),
        (status = 500, description = "Not found")
    )
)]
pub async fn get_session<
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
    Path(session_id): Path<i64>,
) -> Result<JsonResponse<SessionDetailResponse>, HttpError> {
    let caller = super::authz::find_session(&state, caller_session_id)?;
    let graph_service = state.server.get_graph_service();
    let session_manager = state.server.get_session_manager();
    let session = session_manager
        .find_session(session_id)
        .ok_or_else(|| HttpError::NotFound("Session not found".to_string()))?;
    let is_admin = graph_service
        .get_permission_manager()
        .is_admin(&caller.user());
    if !is_admin && session.user() != caller.user() {
        return Err(HttpError::forbidden("Admin permission required"));
    }

    Ok(JsonResponse(SessionDetailResponse {
        session_id: session.id(),
        username: session.user(),
        space_name: session.space_name(),
        graph_addr: session.graph_addr(),
        timezone: session.timezone(),
    }))
}

#[utoipa::path(
    delete,
    path = "/v1/sessions/{id}",
    tag = "Session",
    params(("id" = i64, Path, description = "Session id")),
    responses(
        (status = 204, description = "Session deleted"),
        (status = 500, description = "Internal error")
    )
)]
pub async fn delete_session<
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
    Path(session_id): Path<i64>,
) -> Result<StatusCode, HttpError> {
    let caller = super::authz::find_session(&state, caller_session_id)?;
    state
        .server
        .get_graph_service()
        .kill_session(session_id, &caller.user())
        .await
        .map_err(|e| {
            let msg = e.to_string().to_lowercase();
            if msg.contains("not found") {
                HttpError::NotFound(e.to_string())
            } else if msg.contains("permission") {
                HttpError::forbidden(e.to_string())
            } else {
                HttpError::BadRequest(e.to_string())
            }
        })?;
    Ok(StatusCode::NO_CONTENT)
}

/// List session variables (`$name` snapshot) for one session.
///
/// HTTP equivalent of the embedded `Session::variables_snapshot`. Values
/// are rendered with the same JSON mapping as query results. Callers may
/// only read their own session unless they are admins.
#[utoipa::path(
    get,
    path = "/v1/sessions/{id}/variables",
    tag = "Session",
    params(("id" = i64, Path, description = "Session id")),
    responses(
        (status = 200, body = VariableSnapshotResponse, description = "Variable snapshot"),
        (status = 404, description = "Session not found")
    )
)]
pub async fn list_variables<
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
    Path(session_id): Path<i64>,
) -> Result<JsonResponse<VariableSnapshotResponse>, HttpError> {
    let caller = super::authz::find_session(&state, caller_session_id)?;
    let manager = state.server.get_session_manager();
    let target = manager
        .find_session(session_id)
        .ok_or_else(|| HttpError::NotFound("Session not found".to_string()))?;
    let graph_service = state.server.get_graph_service();
    let is_admin = graph_service
        .get_permission_manager()
        .is_admin(&caller.user());
    if !is_admin && target.user() != caller.user() {
        return Err(HttpError::forbidden("Admin permission required"));
    }
    let snapshot = target.variables_snapshot();
    let variables: std::collections::HashMap<String, serde_json::Value> = snapshot
        .into_iter()
        .map(|(k, v)| (k, crate::value::to_json(v)))
        .collect();
    Ok(JsonResponse(VariableSnapshotResponse {
        session_id,
        variables,
    }))
}

/// Assign one session variable (`$name`) on a session.
///
/// HTTP equivalent of the embedded `Session::set_variable` and the `LET`
/// statement. Assignments inside an explicit transaction join the
/// transaction overlay (rollback-aware), matching embedded semantics.
#[utoipa::path(
    post,
    path = "/v1/sessions/{id}/variables",
    tag = "Session",
    params(("id" = i64, Path, description = "Session id")),
    request_body = SetVariableRequest,
    responses(
        (status = 200, body = SetVariableResponse, description = "Variable assigned"),
        (status = 404, description = "Session not found")
    )
)]
pub async fn set_variable<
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
    Path(session_id): Path<i64>,
    Json(body): Json<SetVariableRequest>,
) -> Result<JsonResponse<SetVariableResponse>, HttpError> {
    let caller = super::authz::find_session(&state, caller_session_id)?;
    let manager = state.server.get_session_manager();
    let target = manager
        .find_session(session_id)
        .ok_or_else(|| HttpError::NotFound("Session not found".to_string()))?;
    let graph_service = state.server.get_graph_service();
    let is_admin = graph_service
        .get_permission_manager()
        .is_admin(&caller.user());
    if !is_admin && target.user() != caller.user() {
        return Err(HttpError::forbidden("Admin permission required"));
    }
    let value_json = body.value.clone().unwrap_or(serde_json::Value::Null);
    let value = crate::value::from_json(&value_json);
    target.set_variable(body.name.clone(), value);
    Ok(JsonResponse(SetVariableResponse {
        session_id,
        name: body.name,
        value: Some(value_json),
    }))
}

/// Remove one session variable (`$name`) from a session.
#[utoipa::path(
    delete,
    path = "/v1/sessions/{id}/variables/{name}",
    tag = "Session",
    params(
        ("id" = i64, Path, description = "Session id"),
        ("name" = String, Path, description = "Variable name")
    ),
    responses(
        (status = 200, body = DeleteVariableResponse, description = "Variable removed"),
        (status = 404, description = "Session or variable not found")
    )
)]
pub async fn delete_variable<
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
    Path((session_id, name)): Path<(i64, String)>,
) -> Result<JsonResponse<DeleteVariableResponse>, HttpError> {
    let caller = super::authz::find_session(&state, caller_session_id)?;
    let manager = state.server.get_session_manager();
    let target = manager
        .find_session(session_id)
        .ok_or_else(|| HttpError::NotFound("Session not found".to_string()))?;
    let graph_service = state.server.get_graph_service();
    let is_admin = graph_service
        .get_permission_manager()
        .is_admin(&caller.user());
    if !is_admin && target.user() != caller.user() {
        return Err(HttpError::forbidden("Admin permission required"));
    }
    if !target.remove_variable(&name) {
        return Err(HttpError::NotFound(format!("Variable '{name}' not found")));
    }
    Ok(JsonResponse(DeleteVariableResponse {
        session_id,
        name,
        removed: true,
    }))
}
