use gpui_kit::{App, Task};
use linkrs_client::ClientError;

use crate::connection::SessionStore;
use crate::runtime;

/// List one page of server-side sessions plus the filtered total.
///
/// Rows are converted to JSON values so the panel keeps its field-based
/// label and detail handling; `total` is independent of the page window.
pub fn list(
    cx: &App,
    limit: Option<usize>,
    offset: Option<usize>,
    q: Option<String>,
) -> Task<Result<(Vec<serde_json::Value>, u64), ClientError>> {
    let manager = SessionStore::manager(cx);
    runtime::spawn(cx, async move {
        let client = manager.lock().await.client_clone();
        let response = client
            .list_server_sessions(limit, offset, q.as_deref())
            .await?;
        let rows = response
            .sessions
            .iter()
            .map(|item| serde_json::to_value(item).unwrap_or(serde_json::Value::Null))
            .collect();
        Ok((rows, response.total))
    })
}

/// Get one server-side session.
pub fn get(cx: &App, session_id: i64) -> Task<Result<serde_json::Value, ClientError>> {
    let manager = SessionStore::manager(cx);
    runtime::spawn(cx, async move {
        let client = manager.lock().await.client_clone();
        client.get_server_session(session_id).await
    })
}

/// Terminate a server-side session.
pub fn kill(cx: &App, session_id: i64) -> Task<Result<(), ClientError>> {
    let manager = SessionStore::manager(cx);
    runtime::spawn(cx, async move {
        let client = manager.lock().await.client_clone();
        client.kill_server_session(session_id).await
    })
}

/// Snapshot session variables for one session.
pub fn list_variables(cx: &App, session_id: i64) -> Task<Result<serde_json::Value, ClientError>> {
    let manager = SessionStore::manager(cx);
    runtime::spawn(cx, async move {
        let client = manager.lock().await.client_clone();
        client.list_session_variables(session_id).await
    })
}

/// Assign one session variable on a session.
pub fn set_variable(
    cx: &App,
    session_id: i64,
    name: &str,
    value: serde_json::Value,
) -> Task<Result<serde_json::Value, ClientError>> {
    let manager = SessionStore::manager(cx);
    let name = name.to_string();
    runtime::spawn(cx, async move {
        let client = manager.lock().await.client_clone();
        client.set_session_variable(session_id, &name, value).await
    })
}

/// Remove one session variable from a session.
pub fn delete_variable(
    cx: &App,
    session_id: i64,
    name: &str,
) -> Task<Result<serde_json::Value, ClientError>> {
    let manager = SessionStore::manager(cx);
    let name = name.to_string();
    runtime::spawn(cx, async move {
        let client = manager.lock().await.client_clone();
        client.delete_session_variable(session_id, &name).await
    })
}

/// Get the current authenticated identity.
pub fn me(cx: &App) -> Task<Result<linkrs_wire::meta::AuthMeResponse, ClientError>> {
    let manager = SessionStore::manager(cx);
    runtime::spawn(cx, async move {
        let client = manager.lock().await.client_clone();
        client.auth_me().await
    })
}
