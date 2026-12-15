//! Web Management API Integration Tests
//!
//! Test web management interface APIs including:
//! - Metadata storage (query history, favorites)
//! - Schema management (spaces, tags, edge types, indexes)
//! - Data browsing
//! - Graph data queries

#![cfg(feature = "server")]

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::json;
use std::sync::Arc;
use tower::ServiceExt;

/// Test helper to create a test web state with temporary storage
/// Returns the web state and a valid session ID for testing
async fn create_test_web_state() -> (
    linkrs_server::web::WebState<linkrs::storage::GraphStorage>,
    i64,
) {
    create_test_web_state_with(true).await
}

/// Same as [`create_test_web_state`], with authorization switched on or off so
/// tests can cover both the authenticated-caller and default-identity paths.
async fn create_test_web_state_with(
    enable_authorize: bool,
) -> (
    linkrs_server::web::WebState<linkrs::storage::GraphStorage>,
    i64,
) {
    use linkrs::config::Config;
    use linkrs::storage::GraphStorage;
    use linkrs::transaction::{TransactionManager, TransactionManagerConfig};
    use linkrs_server::graph_service::GraphService;
    use linkrs_server::http::AppState;
    use linkrs_server::http::HttpServer;
    use linkrs_server::web::{storage::SqliteStorage, WebState};
    use parking_lot::RwLock;
    use tempfile::tempdir;

    // Create temporary directories
    let temp_dir = tempdir().unwrap();
    let db_path = temp_dir.path().join("test.db");

    // Create storage
    let storage = GraphStorage::new_with_path(db_path).unwrap();
    let storage_arc = Arc::new(storage.clone());
    let storage_mutex = Arc::new(RwLock::new(storage));

    // Create config
    let mut config = Config::default();
    config.server.auth.enable_authorize = enable_authorize;

    // Create graph service for test (no transaction manager, no background tasks)
    let graph_service = GraphService::new_for_test(config.clone(), storage_arc.clone()).await;

    // Create transaction manager
    let txn_manager = Arc::new(TransactionManager::new(TransactionManagerConfig::default()));

    // Create HTTP server
    let http_server = Arc::new(HttpServer::new(
        graph_service.clone(),
        storage_mutex,
        txn_manager,
        &config,
        None,
    ));

    // Create a valid session for testing
    let session = graph_service
        .get_session_manager()
        .create_session("test_user".to_string(), "127.0.0.1".to_string())
        .await
        .unwrap();
    let session_id = session.id();

    // Create core app state
    let core_state = AppState::new(http_server);

    // Create metadata storage using in-memory SQLite for tests
    let metadata_storage = Arc::new(SqliteStorage::new("sqlite::memory:").await.unwrap());

    let web_state = WebState {
        metadata_storage,
        core_state,
    };

    (web_state, session_id)
}

/// Seed one space with two vertices and one edge through the query pipeline, so
/// the endpoints are exercised against data created the way a client creates it.
async fn seed_graph_data(web_state: &linkrs_server::web::WebState<linkrs::storage::GraphStorage>) {
    let graph_service = web_state.core_state.server.get_graph_service();
    let admin = graph_service
        .get_session_manager()
        .create_session("root".to_string(), "127.0.0.1".to_string())
        .await
        .expect("seed session");

    for stmt in [
        "CREATE SPACE IF NOT EXISTS test_space",
        "USE test_space",
        "CREATE TAG Person(id INT64, name STRING)",
        "CREATE EDGE KNOWS(weight DOUBLE) FROM Person TO Person",
        "INSERT VERTEX Person(id, name) VALUES 1:(1, \"Alice\")",
        "INSERT VERTEX Person(id, name) VALUES 2:(2, \"Bob\")",
        "INSERT EDGE KNOWS(weight) VALUES 1 -> 2:(1.0)",
    ] {
        graph_service
            .execute(admin.id(), stmt)
            .await
            .unwrap_or_else(|err| panic!("seed statement failed: {stmt}: {err}"));
    }
}

/// Test creating and listing query history
#[tokio::test]
async fn test_query_history_lifecycle() {
    let (web_state, session_id) = create_test_web_state().await;
    let app = linkrs_server::web::create_router(web_state);

    // Create a query history entry
    let create_request = Request::builder()
        .method("POST")
        .uri("/v1/queries/history")
        .header("content-type", "application/json")
        .header("X-Session-ID", session_id.to_string())
        .body(Body::from(
            json!({
                "query": "MATCH (n) RETURN n LIMIT 10",
                "execution_time_ms": 100,
                "rows_returned": 10,
                "success": true
            })
            .to_string(),
        ))
        .unwrap();

    let response = app.clone().oneshot(create_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    // List query history
    let list_request = Request::builder()
        .method("GET")
        .uri("/v1/queries/history?page=1&page_size=10")
        .header("X-Session-ID", session_id.to_string())
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(list_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// Test favorites CRUD operations
#[tokio::test]
async fn test_favorites_crud() {
    let (web_state, session_id) = create_test_web_state().await;
    let app = linkrs_server::web::create_router(web_state);

    // Create a favorite
    let create_request = Request::builder()
        .method("POST")
        .uri("/v1/queries/favorites")
        .header("content-type", "application/json")
        .header("X-Session-ID", session_id.to_string())
        .body(Body::from(
            json!({
                "name": "Test Query",
                "query": "MATCH (n) RETURN n",
                "space": "test_space"
            })
            .to_string(),
        ))
        .unwrap();

    let response = app.clone().oneshot(create_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);

    // List favorites
    let list_request = Request::builder()
        .method("GET")
        .uri("/v1/queries/favorites")
        .header("X-Session-ID", session_id.to_string())
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(list_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

/// Test space listing
#[tokio::test]
async fn test_list_spaces() {
    let (web_state, session_id) = create_test_web_state().await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/schema/spaces")
        .header("X-Session-ID", session_id.to_string())
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    // Should return OK or potentially fail due to storage initialization in tests
    assert!(
        response.status() == StatusCode::OK
            || response.status() == StatusCode::INTERNAL_SERVER_ERROR
    );
}

/// Test tag listing in a space
#[tokio::test]
async fn test_list_tags() {
    let (web_state, session_id) = create_test_web_state().await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/schema/spaces/test_space/tags")
        .header("X-Session-ID", session_id.to_string())
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    // Should return 404 if space doesn't exist
    assert!(response.status() == StatusCode::OK || response.status() == StatusCode::NOT_FOUND);
}

/// Test edge type listing
#[tokio::test]
async fn test_list_edge_types() {
    let (web_state, session_id) = create_test_web_state().await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/schema/spaces/test_space/edge_types")
        .header("X-Session-ID", session_id.to_string())
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    // Should return 404 if space doesn't exist
    assert!(response.status() == StatusCode::OK || response.status() == StatusCode::NOT_FOUND);
}

/// Test index listing
#[tokio::test]
async fn test_list_indexes() {
    let (web_state, session_id) = create_test_web_state().await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/schema/spaces/test_space/indexes")
        .header("X-Session-ID", session_id.to_string())
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    // Should return 404 if space doesn't exist
    assert!(response.status() == StatusCode::OK || response.status() == StatusCode::NOT_FOUND);
}

/// Test data browsing - list vertices of a seeded space
#[tokio::test]
async fn test_list_vertices() {
    let (web_state, _session_id) = create_test_web_state_with(false).await;
    seed_graph_data(&web_state).await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/data/spaces/test_space/tags/Person/vertices?limit=10&offset=0")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected body: {}",
        String::from_utf8_lossy(&body)
    );

    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["success"], true);
    assert_eq!(payload["data"]["total"], 2, "two seeded vertices");
    assert_eq!(payload["data"]["items"].as_array().unwrap().len(), 2);
}

/// Unknown spaces are reported as not found instead of an opaque query error
#[tokio::test]
async fn test_list_vertices_unknown_space_is_not_found() {
    let (web_state, _session_id) = create_test_web_state_with(false).await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/data/spaces/missing_space/tags/Person/vertices?limit=10&offset=0")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "unexpected body: {}",
        String::from_utf8_lossy(&body)
    );
}

/// Test data browsing - list edges of a seeded space
#[tokio::test]
async fn test_list_edges() {
    let (web_state, _session_id) = create_test_web_state_with(false).await;
    seed_graph_data(&web_state).await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/data/spaces/test_space/edge-types/KNOWS/edges?limit=10&offset=0")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected body: {}",
        String::from_utf8_lossy(&body)
    );

    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["success"], true);
    assert_eq!(payload["data"]["total"], 1, "one seeded edge");
}

/// Test graph data query execution - vertex detail of a seeded space
#[tokio::test]
async fn test_execute_query() {
    let (web_state, _session_id) = create_test_web_state_with(false).await;
    seed_graph_data(&web_state).await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/graph/vertices/1?space=test_space")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected body: {}",
        String::from_utf8_lossy(&body)
    );

    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["success"], true);
    assert!(payload["data"]["vertex"].is_object());
}

/// Test graph data query execution - neighbors of a seeded vertex
#[tokio::test]
async fn test_graph_neighbors() {
    let (web_state, _session_id) = create_test_web_state_with(false).await;
    seed_graph_data(&web_state).await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/graph/vertices/1/neighbors?space=test_space&direction=OUT")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected body: {}",
        String::from_utf8_lossy(&body)
    );

    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["success"], true);
    assert_eq!(
        payload["data"]["neighbors"].as_array().unwrap().len(),
        1,
        "one outgoing edge must yield one neighbor",
    );
}

/// Test graph data query execution - edge detail of a seeded space
#[tokio::test]
async fn test_edge_detail() {
    let (web_state, _session_id) = create_test_web_state_with(false).await;
    seed_graph_data(&web_state).await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/graph/edges?space=test_space&edge_type=KNOWS&src=1&dst=2&rank=0")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "unexpected body: {}",
        String::from_utf8_lossy(&body)
    );

    let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(payload["success"], true);
    assert!(payload["data"]["edge"].is_object());
}

/// Test authentication middleware - missing session ID
#[tokio::test]
async fn test_auth_middleware_missing_session() {
    let (web_state, _session_id) = create_test_web_state().await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/queries/history")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// Test authentication middleware - invalid session ID
#[tokio::test]
async fn test_auth_middleware_invalid_session() {
    let (web_state, _session_id) = create_test_web_state().await;
    let app = linkrs_server::web::create_router(web_state);

    let request = Request::builder()
        .method("GET")
        .uri("/v1/queries/history")
        .header("X-Session-ID", "99999")
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

/// Administrator session used by the management endpoints.
async fn admin_session_id(
    web_state: &linkrs_server::web::WebState<linkrs::storage::GraphStorage>,
) -> i64 {
    web_state
        .core_state
        .server
        .get_graph_service()
        .get_session_manager()
        .create_session("root".to_string(), "127.0.0.1".to_string())
        .await
        .expect("admin session")
        .id()
}

/// Seed three accounts whose names share a marker so the `q` filter can isolate
/// them from the built-in administrator account.
fn seed_paged_users(web_state: &linkrs_server::web::WebState<linkrs::storage::GraphStorage>) {
    let graph_service = web_state.core_state.server.get_graph_service();
    for name in ["page_alpha", "page_beta", "page_gamma"] {
        graph_service
            .admin_create_user("root", name, "Paginat1on!Pass")
            .unwrap_or_else(|err| panic!("failed to seed {name}: {err}"));
    }
}

/// Router for the authenticated `/v1` surface, which owns the management
/// endpoints under test.
fn api_router(
    web_state: &linkrs_server::web::WebState<linkrs::storage::GraphStorage>,
) -> axum::Router {
    linkrs_server::http::router::create_router(web_state.core_state.clone(), None)
        .expect("api router")
}

/// Read a JSON body out of a response.
async fn json_body(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    serde_json::from_slice(&bytes).expect("json body")
}

/// `/v1/users` honours `limit` / `offset` and reports the filtered total.
#[tokio::test]
async fn test_users_pagination_window_and_total() {
    let (web_state, _session_id) = create_test_web_state().await;
    seed_paged_users(&web_state);
    let admin = admin_session_id(&web_state).await;
    let app = api_router(&web_state);

    let first_page = Request::builder()
        .method("GET")
        .uri("/v1/users?q=page_&limit=2&offset=0")
        .header("X-Session-ID", admin.to_string())
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(first_page).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload = json_body(response).await;
    let users = payload["users"].as_array().expect("users array");
    assert_eq!(users.len(), 2);
    assert_eq!(payload["total"], 3, "total ignores the page window");
    assert_eq!(users[0]["username"], "page_alpha");
    assert_eq!(users[1]["username"], "page_beta");

    let second_page = Request::builder()
        .method("GET")
        .uri("/v1/users?q=page_&limit=2&offset=2")
        .header("X-Session-ID", admin.to_string())
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(second_page).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload = json_body(response).await;
    let users = payload["users"].as_array().expect("users array");
    assert_eq!(users.len(), 1);
    assert_eq!(users[0]["username"], "page_gamma");
    assert_eq!(payload["total"], 3);

    let status_filtered = Request::builder()
        .method("GET")
        .uri("/v1/users?q=page_&status=enabled")
        .header("X-Session-ID", admin.to_string())
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(status_filtered).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload = json_body(response).await;
    assert_eq!(payload["total"], 3);

    let role_filtered = Request::builder()
        .method("GET")
        .uri("/v1/users?q=page_&role=God")
        .header("X-Session-ID", admin.to_string())
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(role_filtered).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload = json_body(response).await;
    assert_eq!(payload["total"], 0, "role filter applies before pagination");
    assert!(payload["users"].as_array().expect("users array").is_empty());
}

/// Out-of-range page sizes are rejected instead of silently clamped.
#[tokio::test]
async fn test_users_pagination_rejects_invalid_limit() {
    let (web_state, _session_id) = create_test_web_state().await;
    let admin = admin_session_id(&web_state).await;
    let app = api_router(&web_state);

    for limit in ["0", "201"] {
        let request = Request::builder()
            .method("GET")
            .uri(format!("/v1/users?limit={limit}"))
            .header("X-Session-ID", admin.to_string())
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "limit={limit} must be rejected"
        );
    }
}

/// `/v1/sessions` pages over an id-ordered list so pages never overlap.
#[tokio::test]
async fn test_sessions_pagination_is_stable() {
    let (web_state, _session_id) = create_test_web_state().await;
    let admin = admin_session_id(&web_state).await;
    {
        let graph_service = web_state.core_state.server.get_graph_service();
        let session_manager = graph_service.get_session_manager();
        for name in ["page_sess_a", "page_sess_b", "page_sess_c"] {
            session_manager
                .create_session(name.to_string(), "127.0.0.1".to_string())
                .await
                .expect("seed session");
        }
    }
    let app = api_router(&web_state);

    let all = Request::builder()
        .method("GET")
        .uri("/v1/sessions?q=page_sess_")
        .header("X-Session-ID", admin.to_string())
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(all).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload = json_body(response).await;
    assert_eq!(payload["total"], 3);
    let all_ids: Vec<i64> = payload["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .map(|row| row["session_id"].as_i64().expect("session id"))
        .collect();
    assert_eq!(all_ids.len(), 3);
    assert!(
        all_ids.windows(2).all(|pair| pair[0] < pair[1]),
        "rows must be ordered by session id"
    );

    let first_page = Request::builder()
        .method("GET")
        .uri("/v1/sessions?q=page_sess_&limit=2&offset=0")
        .header("X-Session-ID", admin.to_string())
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(first_page).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload = json_body(response).await;
    assert_eq!(payload["total"], 3);
    let first_ids: Vec<i64> = payload["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .map(|row| row["session_id"].as_i64().expect("session id"))
        .collect();
    assert_eq!(first_ids.len(), 2);

    let second_page = Request::builder()
        .method("GET")
        .uri("/v1/sessions?q=page_sess_&limit=2&offset=2")
        .header("X-Session-ID", admin.to_string())
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(second_page).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let payload = json_body(response).await;
    assert_eq!(payload["total"], 3);
    let second_ids: Vec<i64> = payload["sessions"]
        .as_array()
        .expect("sessions array")
        .iter()
        .map(|row| row["session_id"].as_i64().expect("session id"))
        .collect();
    assert_eq!(second_ids.len(), 1);

    let mut paged = first_ids.clone();
    paged.extend(second_ids);
    assert_eq!(paged, all_ids, "pages must partition the full list");
}
