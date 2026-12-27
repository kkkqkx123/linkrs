//! HTTP client for connecting to Linkrs server
//!
//! All request/response bodies use the shared `linkrs-wire` DTOs, so the
//! CLI never maintains a second copy of the HTTP contract.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use linkrs_wire::batch::{
    AddBatchItemsRequest, AddBatchItemsResponse, BatchItem, BatchStatusResponse, BatchType,
    CreateBatchRequest, CreateBatchResponse, ExecuteBatchResponse,
};
use linkrs_wire::meta::{
    BeginTransactionRequest, CreateSavepointRequest, DatabaseStatistics, LoginRequest,
    LoginResponse, LogoutRequest, QueryStatistics, SavepointResponse, SessionStatistics,
    TransactionActionRequest, TransactionResponse,
};
use linkrs_wire::query::{BatchQueryRequest, BatchQueryResponse, QueryRequest, QueryResponse};
use linkrs_wire::schema::{
    CreateEdgeTypeRequest, CreateSpaceRequest, CreateTagRequest, EdgeTypeInfo, PropertyDef,
    SpaceInfo, TagInfo,
};

use crate::config::{ClientConfig, SessionInfo};
use crate::transaction::TransactionOptions;
use crate::types::QueryResult;
use crate::utils::error::{ClientError, Result};
use serde::{Deserialize, Serialize};

/// Standard `{ success, data, error }` envelope shared by the `/v1/data`
/// and `/v1/graph` web endpoints (see `linkrs-server/src/web/models.rs`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiEnvelope<T> {
    pub success: bool,
    pub data: Option<T>,
    pub error: Option<ApiErrorBody>,
}

/// Failure payload carried inside [`ApiEnvelope`] when `success` is false.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub code: String,
    pub message: String,
}

impl<T> ApiEnvelope<T> {
    /// Unwrap the envelope, mapping a backend-reported failure onto
    /// [`ClientError::Http`] so service layers keep one error type.
    pub fn into_result(self) -> Result<T> {
        if self.success {
            self.data
                .ok_or_else(|| ClientError::http(200, "Server returned success without data"))
        } else {
            match self.error {
                Some(error) => Err(ClientError::http_coded(
                    200,
                    error.code.clone(),
                    format!("{}: {}", error.code, error.message),
                )),
                None => Err(ClientError::http(200, "Request failed")),
            }
        }
    }
}

/// One paginated vertex/edge page from the data browser endpoints.
///
/// Rows stay plain JSON values; the GPUI views normalize them into
/// display columns the same way `frontend/.../dataBrowser.ts` does.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataPage {
    #[serde(default)]
    pub items: Vec<serde_json::Value>,
    #[serde(default)]
    pub total: i64,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

/// Neighbor list payload from `GET /v1/graph/vertices/{vid}/neighbors`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NeighborListData {
    #[serde(default)]
    pub vid: String,
    #[serde(default)]
    pub space: String,
    #[serde(default)]
    pub direction: String,
    pub edge_type: Option<String>,
    #[serde(default)]
    pub neighbors: Vec<serde_json::Value>,
}

/// Session fields that change over the lifetime of a connection. They live in
/// shared storage so cloned request handles observe login/logout immediately.
#[derive(Debug, Default)]
struct SessionState {
    connected: bool,
    session_info: Option<SessionInfo>,
}

/// HTTP client for connecting to remote Linkrs server.
///
/// Clones share one session state, so request tasks can hold a cheap handle
/// without serializing behind the session owner's lock.
#[derive(Clone)]
pub struct HttpClient {
    inner: reqwest::Client,
    /// Client for long-lived SSE responses: no total timeout so a slow stream
    /// is not truncated mid-read; idle timeout still applies at the transport.
    stream_inner: reqwest::Client,
    base_url: String,
    config: ClientConfig,
    session: Arc<RwLock<SessionState>>,
}

/// Extract a structured error code and a bounded message from the three
/// backend failure payload shapes; plain text is truncated to keep UI details
/// bounded even when the server returns a large body.
fn parse_error_body(body: &str, status: u16, context: &str) -> (Option<String>, String) {
    let detail = if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        let error = value.get("error");
        if let Some(object) = error.and_then(|entry| entry.as_object()) {
            let code = object
                .get("code")
                .and_then(|entry| entry.as_str())
                .map(str::to_string);
            let message = object
                .get("message")
                .and_then(|entry| entry.as_str())
                .unwrap_or("Request failed");
            return (code, format!("{}: {}", context, message));
        }
        if let Some(text) = error.and_then(|entry| entry.as_str()) {
            text.to_string()
        } else if let Some(text) = value.get("message").and_then(|entry| entry.as_str()) {
            text.to_string()
        } else {
            format!("HTTP {status}")
        }
    } else {
        let text = body.trim();
        if text.is_empty() {
            format!("HTTP {status}")
        } else {
            text.to_string()
        }
    };
    let bounded = if detail.len() > 300 {
        format!("{}...", &detail[..detail.floor_char_boundary(300)])
    } else {
        detail
    };
    (None, format!("{}: {}", context, bounded))
}

impl HttpClient {
    /// Create a new HTTP client with default settings
    pub fn new(host: &str, port: u16) -> Result<Self> {
        let config = ClientConfig::new().with_host(host).with_port(port);
        Self::with_config(config)
    }

    /// Build the regular request client with a total timeout.
    fn build_client(config: &ClientConfig) -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_seconds))
            .build()
            .map_err(|e| ClientError::connection(format!("Failed to create HTTP client: {}", e)))
    }

    /// Build a client for long-lived SSE streams. No total timeout is set, so a
    /// slow stream is not cut off mid-read; a connect timeout still guards the
    /// initial TCP/TLS handshake.
    fn build_stream_client() -> Result<reqwest::Client> {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| ClientError::connection(format!("Failed to create stream client: {}", e)))
    }

    /// Create a new HTTP client with custom configuration
    pub fn with_config(config: ClientConfig) -> Result<Self> {
        let base_url = format!("http://{}:{}/v1", config.host, config.port);
        let inner = Self::build_client(&config)?;
        let stream_inner = Self::build_stream_client()?;

        Ok(Self {
            inner,
            stream_inner,
            base_url,
            config,
            session: Arc::new(RwLock::new(SessionState::default())),
        })
    }

    /// Reconfigure the endpoint in place, preserving the shared session state
    /// so previously handed-out clones keep observing login/logout changes.
    pub fn reconfigure(&mut self, config: ClientConfig) -> Result<()> {
        let base_url = format!("http://{}:{}/v1", config.host, config.port);
        let inner = Self::build_client(&config)?;
        self.base_url = base_url;
        self.config = config;
        self.inner = inner;
        Ok(())
    }

    /// Get the base URL
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Get the underlying reqwest client
    pub fn inner(&self) -> &reqwest::Client {
        &self.inner
    }

    /// Check if client is currently connected
    pub fn is_connected(&self) -> bool {
        self.session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .connected
    }

    /// Get connection string
    pub fn connection_string(&self) -> String {
        self.base_url.clone()
    }

    /// Active session identifier for authenticated requests.
    pub fn session_id(&self) -> Option<i64> {
        self.session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .session_info
            .as_ref()
            .map(|s| s.session_id)
    }

    /// Clone of this request handle sharing the same session state.
    pub fn client_clone(&self) -> HttpClient {
        self.clone()
    }

    /// Attach the session header required by protected routes.
    pub fn authed(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match self.session_id() {
            Some(id) => builder.header("X-Session-ID", id),
            None => builder,
        }
    }

    /// Reject non-2xx responses with a shared [`ClientError::Http`] carrying
    /// the status, the structured backend code when present, and a bounded
    /// human-readable message prefixed with the operation context.
    pub async fn check_response(
        response: reqwest::Response,
        context: impl Into<String>,
    ) -> Result<reqwest::Response> {
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        let (code, message) = parse_error_body(&body, status, &context.into());
        Err(match code {
            Some(code) => ClientError::http_coded(status, code, message),
            None => ClientError::http(status, message),
        })
    }

    /// Drop the stored password so it does not linger after disconnect.
    pub fn clear_credentials(&mut self) {
        self.config.password.clear();
    }

    /// Connect to the database
    pub async fn connect(&mut self) -> Result<SessionInfo> {
        let login = self
            .login(&self.config.username, &self.config.password)
            .await?;

        let session_info = SessionInfo {
            session_id: login.session_id,
            username: login.username.clone(),
            host: self.config.host.clone(),
            port: self.config.port,
            roles: login.roles,
            display_role: login.display_role,
            must_change_password: login.must_change_password.unwrap_or(false),
        };

        {
            let mut state = self.session.write().unwrap_or_else(|e| e.into_inner());
            state.session_info = Some(session_info.clone());
            state.connected = true;
        }

        Ok(session_info)
    }

    /// Disconnect from the database
    pub async fn disconnect(&self) -> Result<()> {
        // Take a snapshot before the await so no lock is held across network I/O.
        let session_snapshot = self
            .session
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .session_info
            .clone();
        if let Some(ref session_info) = session_snapshot {
            let url = format!("{}/auth/logout", self.base_url);
            let request = LogoutRequest {
                session_id: session_info.session_id,
            };

            match self.inner.post(&url).json(&request).send().await {
                Ok(response) => {
                    if !response.status().is_success() {
                        let status = response.status();
                        let body = response.text().await.unwrap_or_default();
                        log::warn!("Logout failed ({}): {}", status, body);
                    }
                }
                Err(e) => {
                    log::warn!("Failed to contact server during logout: {}", e);
                }
            }
        }

        {
            let mut state = self.session.write().unwrap_or_else(|e| e.into_inner());
            state.connected = false;
            state.session_info = None;
        }
        Ok(())
    }

    /// Execute a query and return results
    pub async fn execute_query(&self, query: &str, session_id: i64) -> Result<QueryResult> {
        let url = format!("{}/query", self.base_url);
        let request = QueryRequest {
            query: query.to_string(),
            session_id,
            parameters: std::collections::HashMap::new(),
            session_variables: std::collections::HashMap::new(),
            consistency: None,
            consistency_timeout_ms: None,
            minimum_lsn: None,
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Query failed").await?;

        let wire: QueryResponse = response.json().await?;
        Ok(QueryResult::from(wire))
    }

    /// Execute multiple auto-commit DML statements inside a single shared
    /// auto-commit batch window on the server. Returns one
    /// [`QueryResult`] per input statement, in order; failures are reported
    /// per statement (inline `error`) and do not abort the rest of the batch.
    pub async fn execute_query_batch(
        &self,
        statements: &[String],
        session_id: i64,
    ) -> Result<Vec<QueryResult>> {
        if statements.is_empty() {
            return Ok(Vec::new());
        }
        let url = format!("{}/query/batch", self.base_url);
        let request = BatchQueryRequest {
            session_id,
            statements: statements.to_vec(),
            parameters: std::collections::HashMap::new(),
            session_variables: std::collections::HashMap::new(),
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Batch query failed").await?;

        let batch_resp: BatchQueryResponse = response.json().await?;
        Ok(batch_resp
            .results
            .into_iter()
            .map(QueryResult::from)
            .collect())
    }

    /// Execute a query without variable substitution
    pub async fn execute_query_raw(&self, query: &str, session_id: i64) -> Result<QueryResult> {
        self.execute_query(query, session_id).await
    }

    /// Execute a query with explicit parameters and session variables.
    /// Both maps bind by name; empty maps behave like [`Self::execute_query`].
    pub async fn execute_query_with_options(
        &self,
        query: &str,
        session_id: i64,
        parameters: std::collections::HashMap<String, serde_json::Value>,
        session_variables: std::collections::HashMap<String, serde_json::Value>,
    ) -> Result<QueryResult> {
        let url = format!("{}/query", self.base_url);
        let request = QueryRequest {
            query: query.to_string(),
            session_id,
            parameters,
            session_variables,
            consistency: None,
            consistency_timeout_ms: None,
            minimum_lsn: None,
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Query failed").await?;

        let wire: QueryResponse = response.json().await?;
        Ok(QueryResult::from(wire))
    }

    /// List all available spaces
    pub async fn list_spaces(&self) -> Result<Vec<SpaceInfo>> {
        let url = format!("{}/schema/spaces", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to list spaces").await?;

        let body: serde_json::Value = response.json().await?;
        let spaces = body
            .get("spaces")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        Ok(spaces)
    }

    /// Switch to a specific space
    pub async fn switch_space(&self, space: &str) -> Result<()> {
        let url = format!("{}/schema/spaces/{}", self.base_url, space);
        let response = self.authed(self.inner.get(&url)).send().await?;

        Self::check_response(response, format!("Failed to use space '{}'", space)).await?;

        Ok(())
    }

    /// List all tags in current space
    pub async fn list_tags(&self, space: &str) -> Result<Vec<TagInfo>> {
        let url = format!("{}/schema/spaces/{}/tags", self.base_url, space);
        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to list tags").await?;

        let body: serde_json::Value = response.json().await?;
        let tags = body
            .get("tags")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        Ok(tags)
    }

    /// List all edge types in current space
    pub async fn list_edge_types(&self, space: &str) -> Result<Vec<EdgeTypeInfo>> {
        let url = format!("{}/schema/spaces/{}/edge-types", self.base_url, space);
        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to list edge types").await?;

        let body: serde_json::Value = response.json().await?;
        let edge_types = body
            .get("edge_types")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();

        Ok(edge_types)
    }

    /// Check server/database health
    pub async fn health_check(&self) -> Result<bool> {
        let url = format!("{}/health", self.base_url);
        let response = self.inner.get(&url).send().await;
        match response {
            Ok(resp) => Ok(resp.status().is_success()),
            Err(_) => Ok(false),
        }
    }

    /// Fetch the full `/v1/health` payload (status + dependency map).
    pub async fn health_detail(&self) -> Result<serde_json::Value> {
        let url = format!("{}/health", self.base_url);
        let response = self.inner().get(&url).send().await?;
        let response = Self::check_response(response, "Failed to get health detail").await?;
        Ok(response.json().await?)
    }

    /// Fetch the `/v1/health/live` liveness probe payload.
    pub async fn live_check(&self) -> Result<serde_json::Value> {
        let url = format!("{}/health/live", self.base_url);
        let response = self.inner().get(&url).send().await?;
        let response = Self::check_response(response, "Failed to get liveness").await?;
        Ok(response.json().await?)
    }

    /// Fetch the `/v1/health/ready` readiness probe payload.
    pub async fn ready_check(&self) -> Result<serde_json::Value> {
        let url = format!("{}/health/ready", self.base_url);
        let response = self.inner().get(&url).send().await?;
        let response = Self::check_response(response, "Failed to get readiness").await?;
        Ok(response.json().await?)
    }

    // ── Schema DDL (admin commands) ──

    /// Create a new graph space
    pub async fn create_space(
        &self,
        name: &str,
        vid_type: Option<&str>,
        comment: Option<&str>,
    ) -> Result<()> {
        let url = format!("{}/schema/spaces", self.base_url);
        let request = CreateSpaceRequest {
            name: name.to_string(),
            vid_type: vid_type.map(|s| s.to_string()),
            comment: comment.map(|s| s.to_string()),
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        Self::check_response(response, "Failed to create space").await?;

        Ok(())
    }

    /// Drop a graph space
    pub async fn drop_space(&self, name: &str) -> Result<()> {
        let url = format!("{}/schema/spaces/{}", self.base_url, name);

        let response = self.authed(self.inner.delete(&url)).send().await?;

        Self::check_response(response, "Failed to drop space").await?;

        Ok(())
    }

    /// Create a tag in a space
    pub async fn create_tag(
        &self,
        space: &str,
        name: &str,
        properties: Vec<PropertyDef>,
    ) -> Result<()> {
        let url = format!("{}/schema/spaces/{}/tags", self.base_url, space);

        let request = CreateTagRequest {
            name: name.to_string(),
            properties,
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        Self::check_response(response, "Failed to create tag").await?;

        Ok(())
    }

    /// Create an edge type in a space
    pub async fn create_edge_type(
        &self,
        space: &str,
        name: &str,
        properties: Vec<PropertyDef>,
    ) -> Result<()> {
        let url = format!("{}/schema/spaces/{}/edge-types", self.base_url, space);

        let request = CreateEdgeTypeRequest {
            name: name.to_string(),
            properties,
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        Self::check_response(response, "Failed to create edge type").await?;

        Ok(())
    }

    /// Get a single tag by name (`GET /v1/schema/spaces/{space}/tags/{tag}`).
    pub async fn get_tag(&self, space: &str, tag: &str) -> Result<serde_json::Value> {
        let url = format!("{}/schema/spaces/{}/tags/{}", self.base_url, space, tag);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get tag").await?;
        Ok(response.json().await?)
    }

    /// Drop a single tag by name (`DELETE /v1/schema/spaces/{space}/tags/{tag}`).
    pub async fn drop_tag(&self, space: &str, tag: &str) -> Result<()> {
        let url = format!("{}/schema/spaces/{}/tags/{}", self.base_url, space, tag);
        let response = self.authed(self.inner.delete(&url)).send().await?;
        Self::check_response(response, "Failed to drop tag").await?;
        Ok(())
    }

    /// Get a single edge type by name
    /// (`GET /v1/schema/spaces/{space}/edge-types/{edge}`).
    pub async fn get_edge_type(&self, space: &str, edge: &str) -> Result<serde_json::Value> {
        let url = format!(
            "{}/schema/spaces/{}/edge-types/{}",
            self.base_url, space, edge
        );
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get edge type").await?;
        Ok(response.json().await?)
    }

    /// Drop a single edge type by name
    /// (`DELETE /v1/schema/spaces/{space}/edge-types/{edge}`).
    pub async fn drop_edge_type(&self, space: &str, edge: &str) -> Result<()> {
        let url = format!(
            "{}/schema/spaces/{}/edge-types/{}",
            self.base_url, space, edge
        );
        let response = self.authed(self.inner.delete(&url)).send().await?;
        Self::check_response(response, "Failed to drop edge type").await?;
        Ok(())
    }

    // ── Schema indexes (web management mount) ──

    /// Server origin hosting the `/api` web management mount. `base_url`
    /// always ends in `/v1`, so trimming it yields the same-origin root
    /// the browser studio uses for `/api/v1/schema/...` index calls.
    fn web_root_of(base_url: &str) -> String {
        base_url.trim_end_matches("/v1").to_string()
    }

    /// List graph indexes of a space
    /// (`GET /api/v1/schema/spaces/{space}/indexes`).
    pub async fn list_schema_indexes(&self, space: &str) -> Result<Vec<serde_json::Value>> {
        let url = format!(
            "{}/api/v1/schema/spaces/{}/indexes",
            Self::web_root_of(&self.base_url),
            space
        );
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to list indexes").await?;
        let envelope: ApiEnvelope<serde_json::Value> = response.json().await?;
        let data = envelope.into_result()?;
        Ok(data
            .get("indexes")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default())
    }

    /// Create a graph index (`POST /api/v1/schema/spaces/{space}/indexes`).
    /// `index_type` is `INDEX` or `UNIQUE`; `entity_type` is `TAG` or `EDGE`.
    pub async fn create_schema_index(
        &self,
        space: &str,
        name: &str,
        index_type: &str,
        entity_type: &str,
        entity_name: &str,
        fields: Vec<String>,
    ) -> Result<()> {
        let url = format!(
            "{}/api/v1/schema/spaces/{}/indexes",
            Self::web_root_of(&self.base_url),
            space
        );
        let body = serde_json::json!({
            "name": name,
            "index_type": index_type,
            "entity_type": entity_type,
            "entity_name": entity_name,
            "fields": fields,
        });
        let response = self
            .authed(self.inner.post(&url))
            .json(&body)
            .send()
            .await?;
        Self::check_response(response, "Failed to create index").await?;
        Ok(())
    }

    /// Drop a graph index (`DELETE /api/v1/schema/spaces/{space}/indexes/{index}`).
    pub async fn drop_schema_index(&self, space: &str, index: &str) -> Result<()> {
        let url = format!(
            "{}/api/v1/schema/spaces/{}/indexes/{}",
            Self::web_root_of(&self.base_url),
            space,
            index
        );
        let response = self.authed(self.inner.delete(&url)).send().await?;
        Self::check_response(response, "Failed to drop index").await?;
        Ok(())
    }

    /// Rebuild a graph index
    /// (`POST /api/v1/schema/spaces/{space}/indexes/{index}/rebuild`).
    pub async fn rebuild_schema_index(&self, space: &str, index: &str) -> Result<()> {
        let url = format!(
            "{}/api/v1/schema/spaces/{}/indexes/{}/rebuild",
            Self::web_root_of(&self.base_url),
            space,
            index
        );
        let response = self.authed(self.inner.post(&url)).send().await?;
        Self::check_response(response, "Failed to rebuild index").await?;
        Ok(())
    }

    // ── Transactions ──

    /// Begin a new transaction
    pub async fn begin_transaction(
        &self,
        options: TransactionOptions,
    ) -> Result<TransactionResponse> {
        let url = format!("{}/transactions", self.base_url);

        let request = BeginTransactionRequest {
            read_only: options.read_only,
            timeout_seconds: options.timeout_seconds,
            query_timeout_seconds: options.query_timeout_seconds,
            statement_timeout_seconds: options.statement_timeout_seconds,
            idle_timeout_seconds: options.idle_timeout_seconds,
            isolation_level: options.isolation_level,
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Failed to begin transaction").await?;

        Ok(response.json().await?)
    }

    /// Commit a transaction
    pub async fn commit_transaction(&self, txn_id: u64) -> Result<()> {
        let url = format!("{}/transactions/{}/commit", self.base_url, txn_id);

        let session_id = self
            .session_id()
            .ok_or_else(|| ClientError::session("Not connected".to_string()))?;

        let request = TransactionActionRequest { session_id };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        Self::check_response(response, "Failed to commit transaction").await?;

        Ok(())
    }

    /// List server-side transactions (`GET /v1/transactions`).
    ///
    /// Unlike the local `\txstatus` view, this reflects the server truth
    /// across all sessions and owners.
    pub async fn list_transactions(&self) -> Result<Vec<serde_json::Value>> {
        let url = format!("{}/transactions", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to list transactions").await?;
        Ok(response.json().await?)
    }

    /// Fetch transaction outcome and resource gauges
    /// (`GET /v1/transactions/metrics`).
    pub async fn transaction_metrics(&self) -> Result<serde_json::Value> {
        let url = format!("{}/transactions/metrics", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get transaction metrics").await?;
        Ok(response.json().await?)
    }

    /// Kill a server-side transaction (`POST /v1/transactions/{id}/kill`).
    pub async fn kill_transaction(&self, txn_id: u64) -> Result<serde_json::Value> {
        let url = format!("{}/transactions/{}/kill", self.base_url, txn_id);
        let response = self.authed(self.inner.post(&url)).send().await?;
        let response =
            Self::check_response(response, format!("Failed to kill transaction {}", txn_id))
                .await?;
        Ok(response.json().await?)
    }

    /// Retry outbox projection scoped to one transaction
    /// (`POST /v1/transactions/{id}/outbox/retry`).
    ///
    /// Note: the current engine performs a global retry pass; the id is
    /// validated server-side so unknown ids fail instead of silently
    /// reporting a global count.
    pub async fn retry_transaction_outbox(&self, txn_id: u64) -> Result<serde_json::Value> {
        let url = format!("{}/transactions/{}/outbox/retry", self.base_url, txn_id);
        let response = self.authed(self.inner.post(&url)).send().await?;
        let response = Self::check_response(
            response,
            format!("Failed to retry outbox for transaction {}", txn_id),
        )
        .await?;
        Ok(response.json().await?)
    }

    /// Rollback a transaction
    pub async fn rollback_transaction(&self, txn_id: u64) -> Result<()> {
        let url = format!("{}/transactions/{}/rollback", self.base_url, txn_id);

        let session_id = self
            .session_id()
            .ok_or_else(|| ClientError::session("Not connected".to_string()))?;

        let request = TransactionActionRequest { session_id };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        Self::check_response(response, "Failed to rollback transaction").await?;

        Ok(())
    }

    // ── Savepoints on explicit server-side transactions ──

    /// Create a savepoint inside an explicit transaction
    /// (`POST /v1/transactions/{id}/savepoints`).
    ///
    /// Session-bound interactive transactions keep using GQL `SAVEPOINT`;
    /// this covers the explicit transaction-handle path used by admin
    /// tooling and programmatic clients.
    pub async fn create_savepoint(
        &self,
        txn_id: u64,
        name: Option<String>,
    ) -> Result<SavepointResponse> {
        let url = format!("{}/transactions/{}/savepoints", self.base_url, txn_id);
        let request = CreateSavepointRequest { name };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to create savepoint").await?;
        Ok(response.json().await?)
    }

    /// List savepoints of an explicit transaction
    /// (`GET /v1/transactions/{id}/savepoints`).
    pub async fn list_savepoints(&self, txn_id: u64) -> Result<Vec<serde_json::Value>> {
        let url = format!("{}/transactions/{}/savepoints", self.base_url, txn_id);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to list savepoints").await?;
        Ok(response.json().await?)
    }

    /// Roll back an explicit transaction to a savepoint
    /// (`POST /v1/transactions/{id}/savepoints/{sid}/rollback`).
    pub async fn rollback_to_savepoint(
        &self,
        txn_id: u64,
        savepoint_id: u64,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/transactions/{}/savepoints/{}/rollback",
            self.base_url, txn_id, savepoint_id
        );
        let response = self.authed(self.inner.post(&url)).send().await?;
        let response = Self::check_response(response, "Failed to rollback to savepoint").await?;
        Ok(response.json().await?)
    }

    /// Release a savepoint of an explicit transaction
    /// (`DELETE /v1/transactions/{id}/savepoints/{sid}`).
    pub async fn release_savepoint(
        &self,
        txn_id: u64,
        savepoint_id: u64,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/transactions/{}/savepoints/{}",
            self.base_url, txn_id, savepoint_id
        );
        let response = self.authed(self.inner.delete(&url)).send().await?;
        let response = Self::check_response(response, "Failed to release savepoint").await?;
        Ok(response.json().await?)
    }

    // ── Server-side import/export ──

    /// Create a batch task
    pub async fn create_batch(
        &self,
        space_id: u64,
        batch_type: BatchType,
        batch_size: usize,
    ) -> Result<String> {
        let url = format!("{}/batch", self.base_url);

        let request = CreateBatchRequest {
            space_id,
            batch_type,
            batch_size,
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Failed to create batch").await?;

        let batch_resp: CreateBatchResponse = response.json().await?;
        Ok(batch_resp.batch_id)
    }

    /// Add items to a batch
    pub async fn add_batch_items(&self, batch_id: &str, items: Vec<BatchItem>) -> Result<usize> {
        let url = format!("{}/batch/{}/items", self.base_url, batch_id);

        let request = AddBatchItemsRequest { items };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Failed to add batch items").await?;

        let add_resp: AddBatchItemsResponse = response.json().await?;
        Ok(add_resp.accepted)
    }

    /// Execute a batch task
    pub async fn execute_batch(&self, batch_id: &str) -> Result<ExecuteBatchResponse> {
        let url = format!("{}/batch/{}/execute", self.base_url, batch_id);

        let response = self.authed(self.inner.post(&url)).send().await?;

        let response = Self::check_response(response, "Failed to execute batch").await?;

        Ok(response.json().await?)
    }

    /// Get batch status
    pub async fn get_batch_status(&self, batch_id: &str) -> Result<BatchStatusResponse> {
        let url = format!("{}/batch/{}", self.base_url, batch_id);

        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to get batch status").await?;

        Ok(response.json().await?)
    }

    /// Cancel a batch task
    pub async fn cancel_batch(&self, batch_id: &str) -> Result<()> {
        let url = format!("{}/batch/{}/cancel", self.base_url, batch_id);

        let response = self.authed(self.inner.post(&url)).send().await?;

        Self::check_response(response, "Failed to cancel batch").await?;

        Ok(())
    }

    /// Delete a batch task
    pub async fn delete_batch(&self, batch_id: &str) -> Result<()> {
        let url = format!("{}/batch/{}", self.base_url, batch_id);

        let response = self.authed(self.inner.delete(&url)).send().await?;

        Self::check_response(response, "Failed to delete batch").await?;

        Ok(())
    }

    // ── Server-side import/export ──

    /// Upload a data file for server-side import (`POST /v1/import`, multipart).
    ///
    /// Unlike the local row-by-row importer, the server parses the file and
    /// loads it through the core bulk insert path, bypassing the statement
    /// pipeline. `format` is `csv`, `json` or `jsonl`; `target_type` is
    /// `tag`/`vertex` or `edge`.
    pub async fn server_import_file(
        &self,
        space: &str,
        format: &str,
        target_type: &str,
        target_name: &str,
        batch_size: Option<usize>,
        file_name: &str,
        file_bytes: Vec<u8>,
    ) -> Result<serde_json::Value> {
        use reqwest::multipart::{Form, Part};
        let url = format!("{}/import", self.base_url);
        let file_part = Part::bytes(file_bytes)
            .file_name(file_name.to_string())
            .mime_str("application/octet-stream")
            .map_err(|e| ClientError::connection(e.to_string()))?;
        let mut form = Form::new()
            .text("space", space.to_string())
            .text("format", format.to_string())
            .text("target_type", target_type.to_string())
            .text("target_name", target_name.to_string())
            .part("file", file_part);
        if let Some(batch_size) = batch_size {
            form = form.text("batch_size", batch_size.to_string());
        }
        let response = self
            .authed(self.inner.post(&url))
            .multipart(form)
            .send()
            .await?;
        let response = Self::check_response(response, "Server import failed").await?;
        Ok(response.json().await?)
    }

    /// Query a server-side import job (`GET /v1/import/{id}`).
    ///
    /// The server records a finished job per import; unknown ids report
    /// a missing-job error.
    pub async fn import_status(&self, job_id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/import/{}", self.base_url, job_id);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get import status").await?;
        Ok(response.json().await?)
    }

    /// Download a server-side export (`GET /v1/export`) into memory.
    ///
    /// Only `csv` and `jsonl` are supported by the server; the caller picks
    /// the format. `space` is reserved by the server and optional.
    pub async fn server_export_bytes(
        &self,
        query: &str,
        session_id: i64,
        format: &str,
        space: Option<&str>,
    ) -> Result<Vec<u8>> {
        let url = format!("{}/export", self.base_url);
        let mut request = self.authed(self.inner.get(&url)).query(&[
            ("query", query),
            ("session_id", &session_id.to_string()),
            ("format", format),
        ]);
        if let Some(space) = space {
            request = request.query(&[("space", space)]);
        }
        let response = request.send().await?;
        let response = Self::check_response(response, "Server export failed").await?;
        Ok(response.bytes().await?.to_vec())
    }

    /// Download a server-side export straight into a local file.
    /// Returns the number of bytes written.
    pub async fn server_export_to_file(
        &self,
        query: &str,
        session_id: i64,
        format: &str,
        space: Option<&str>,
        path: &str,
    ) -> Result<usize> {
        let bytes = self
            .server_export_bytes(query, session_id, format, space)
            .await?;
        std::fs::write(path, &bytes).map_err(|e| ClientError::connection(e.to_string()))?;
        Ok(bytes.len())
    }

    /// Subscribe to migration progress events
    /// (`GET /v1/migration/stream/{space}/{label}`, SSE).
    ///
    /// Collects the `data:` payloads of the event stream into JSON values.
    /// Callers that need live updates should poll this with a short-lived
    /// subscription; connection failures surface as errors so the caller
    /// can fall back to polling `migration_status`.
    pub async fn stream_migration_progress(
        &self,
        space: &str,
        label: &str,
        is_edge: bool,
    ) -> Result<Vec<serde_json::Value>> {
        let url = format!("{}/migration/stream/{}/{}", self.base_url, space, label);
        let response = self
            .authed(self.stream_inner.get(&url))
            .header("Accept", "text/event-stream")
            .query(&[("is_edge", is_edge.to_string())])
            .send()
            .await?;
        let response = Self::check_response(response, "Migration progress stream failed").await?;
        use futures::StreamExt;
        let mut byte_stream = response.bytes_stream();
        let mut events = Vec::new();
        let mut line_buffer = String::new();
        while let Some(chunk) = byte_stream.next().await {
            let chunk = chunk?;
            let text = String::from_utf8_lossy(&chunk);
            for ch in text.chars() {
                if ch == '\n' {
                    Self::collect_migration_line(&line_buffer, &mut events);
                    line_buffer.clear();
                } else {
                    line_buffer.push(ch);
                }
            }
        }
        if !line_buffer.is_empty() {
            Self::collect_migration_line(&line_buffer, &mut events);
        }
        Ok(events)
    }

    /// Parse one SSE line of a migration stream into the collected payloads.
    fn collect_migration_line(line: &str, events: &mut Vec<serde_json::Value>) {
        let line = line.trim();
        let Some(payload) = line.strip_prefix("data:") else {
            return;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        if let Ok(value) = serde_json::from_str(payload) {
            events.push(value);
        }
    }

    // ── Statistics ──

    /// Subscribe to the monitoring snapshot stream (`GET /v1/statistics/stream`,
    /// SSE). Each `snapshot` event carries an overview JSON payload; the
    /// callback runs for every parsed snapshot until the stream ends or the
    /// connection drops.
    pub async fn stream_statistics<F>(
        &self,
        interval_ms: Option<u64>,
        mut on_snapshot: F,
    ) -> Result<()>
    where
        F: FnMut(serde_json::Value),
    {
        let url = format!("{}/statistics/stream", self.base_url);
        let mut request = self
            .authed(self.stream_inner.get(&url))
            .header("Accept", "text/event-stream");
        if let Some(ms) = interval_ms {
            request = request.query(&[("interval_ms", ms.to_string())]);
        }
        let response = request.send().await?;
        let response = Self::check_response(response, "Statistics stream failed").await?;
        use futures::StreamExt;
        let mut byte_stream = response.bytes_stream();
        let mut line_buffer = String::new();
        while let Some(chunk) = byte_stream.next().await {
            let chunk = chunk?;
            let text = String::from_utf8_lossy(&chunk);
            for ch in text.chars() {
                if ch == '\n' {
                    Self::dispatch_statistics_line(&line_buffer, &mut on_snapshot);
                    line_buffer.clear();
                } else {
                    line_buffer.push(ch);
                }
            }
        }
        if !line_buffer.is_empty() {
            Self::dispatch_statistics_line(&line_buffer, &mut on_snapshot);
        }
        Ok(())
    }

    fn dispatch_statistics_line<F>(line: &str, on_snapshot: &mut F)
    where
        F: FnMut(serde_json::Value),
    {
        let line = line.trim();
        let Some(payload) = line.strip_prefix("data:") else {
            return;
        };
        let payload = payload.trim();
        if payload.is_empty() || payload == "[DONE]" {
            return;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(payload) {
            on_snapshot(value);
        }
    }

    /// Get session statistics
    pub async fn get_session_statistics(&self, session_id: i64) -> Result<SessionStatistics> {
        let url = format!("{}/statistics/sessions/{}", self.base_url, session_id);

        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to get session statistics").await?;

        Ok(response.json().await?)
    }

    /// Get query statistics
    pub async fn get_query_statistics(&self) -> Result<QueryStatistics> {
        let url = format!("{}/statistics/queries", self.base_url);

        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to get query statistics").await?;

        Ok(response.json().await?)
    }

    /// Get database statistics
    pub async fn get_database_statistics(&self) -> Result<DatabaseStatistics> {
        let url = format!("{}/statistics/database", self.base_url);

        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to get database statistics").await?;

        Ok(response.json().await?)
    }

    // ── Server configuration ──

    /// Get server configuration (flat section map as served by `GET /v1/config`).
    pub async fn get_config(&self) -> Result<serde_json::Value> {
        let url = format!("{}/config", self.base_url);

        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to get config").await?;

        Ok(response.json().await?)
    }

    /// Get a single configuration item via `GET /v1/config/{section}/{key}`.
    pub async fn get_config_key(&self, section: &str, key: &str) -> Result<serde_json::Value> {
        let url = format!("{}/config/{}/{}", self.base_url, section, key);

        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to get config item").await?;

        Ok(response.json().await?)
    }

    /// Update a single configuration item via `PUT /v1/config/{section}/{key}`.
    pub async fn update_config(
        &self,
        section: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/config/{}/{}", self.base_url, section, key);

        let response = self
            .authed(self.inner.put(&url))
            .json(&serde_json::json!({ "value": value }))
            .send()
            .await?;

        let response = Self::check_response(response, "Failed to update config").await?;

        Ok(response.json().await?)
    }

    /// Bulk update configuration via `PUT /v1/config`.
    ///
    /// `updates` maps section names to key/value maps, matching the
    /// server bulk schema (`{ "section": { "key": value } }`) and the
    /// gRPC `BulkUpdateConfig` RPC.
    pub async fn bulk_update_config(
        &self,
        updates: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/config", self.base_url);

        let response = self
            .authed(self.inner.put(&url))
            .json(&updates)
            .send()
            .await?;

        let response = Self::check_response(response, "Failed to bulk update config").await?;

        Ok(response.json().await?)
    }

    /// Reset a single configuration item via `DELETE /v1/config/{section}/{key}`.
    pub async fn reset_config(&self, section: &str, key: &str) -> Result<serde_json::Value> {
        let url = format!("{}/config/{}/{}", self.base_url, section, key);

        let response = self.authed(self.inner.delete(&url)).send().await?;

        let response = Self::check_response(response, "Failed to reset config").await?;

        Ok(response.json().await?)
    }

    /// Get system resource statistics via `GET /v1/statistics/system`.
    pub async fn get_system_statistics(&self) -> Result<serde_json::Value> {
        let url = format!("{}/statistics/system", self.base_url);

        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to get system statistics").await?;

        Ok(response.json().await?)
    }

    /// Get cross-subsystem overview via `GET /v1/statistics/overview`.
    pub async fn get_overview(&self) -> Result<serde_json::Value> {
        let url = format!("{}/statistics/overview", self.base_url);

        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to get overview").await?;

        Ok(response.json().await?)
    }

    /// Execute a query in streaming mode (`POST /v1/query/stream`, SSE).
    /// Rows are collected as they arrive and returned as one [`QueryResult`],
    /// so large results avoid the materialized row ceiling of `/v1/query`.
    pub async fn execute_query_stream(&self, query: &str, session_id: i64) -> Result<QueryResult> {
        use linkrs_wire::query::StreamQueryRequest;
        let url = format!("{}/query/stream", self.base_url);
        let request = StreamQueryRequest {
            query: query.to_string(),
            session_id,
            event_buffer_capacity: 100,
            statements: Vec::new(),
            parameters: std::collections::HashMap::new(),
            session_variables: std::collections::HashMap::new(),
            fail_fast: true,
        };

        let response = self
            .authed(self.stream_inner.post(&url))
            .header("Accept", "text/event-stream")
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Stream query failed").await?;

        // Read the body incrementally so the whole SSE text is never buffered
        // at once and the stream client's lack of a total timeout can take
        // effect on long-running queries.
        use futures::StreamExt;
        let mut byte_stream = response.bytes_stream();
        let mut parser = crate::sse::SseParser::new();
        let mut line_buffer = String::new();
        while let Some(chunk) = byte_stream.next().await {
            let chunk = chunk?;
            let text = String::from_utf8_lossy(&chunk);
            for ch in text.chars() {
                if ch == '\n' {
                    parser.feed_line(line_buffer.trim_end_matches('\r'));
                    line_buffer.clear();
                } else {
                    line_buffer.push(ch);
                }
            }
        }
        if !line_buffer.is_empty() {
            parser.feed_line(line_buffer.trim_end_matches('\r'));
        }
        parser.finish()
    }

    /// Open a forward-only cursor over a query via `POST /v1/query/cursor/open`.
    pub async fn open_cursor(&self, query: &str, session_id: i64) -> Result<(u64, Vec<String>)> {
        use linkrs_wire::query::{OpenCursorRequest, OpenCursorResponse};
        let url = format!("{}/query/cursor/open", self.base_url);
        let request = OpenCursorRequest {
            session_id,
            query: query.to_string(),
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Open cursor failed").await?;

        let body: OpenCursorResponse = response.json().await?;
        Ok((body.cursor_id, body.columns))
    }

    /// Fetch a cursor page with the exhaustion flag.
    pub async fn fetch_cursor_page(
        &self,
        cursor_id: u64,
        page_size: usize,
        session_id: i64,
    ) -> Result<(QueryResult, bool)> {
        use linkrs_wire::query::{FetchCursorRequest, FetchCursorResponse};
        let url = format!("{}/query/cursor/fetch", self.base_url);
        let request = FetchCursorRequest {
            session_id,
            cursor_id,
            page_size,
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Fetch cursor failed").await?;

        let body: FetchCursorResponse = response.json().await?;
        let has_more = body.has_more;
        let row_count = body.rows.len();
        Ok((
            QueryResult {
                columns: body.columns,
                rows: body.rows,
                row_count,
                execution_time_ms: 0,
                rows_scanned: 0,
                trace_id: body.trace_id,
                error: None,
                column_types: Vec::new(),
            },
            has_more,
        ))
    }

    /// Release a cursor via `POST /v1/query/cursor/close`.
    pub async fn close_cursor(&self, cursor_id: u64, session_id: i64) -> Result<bool> {
        use linkrs_wire::query::{CloseCursorRequest, CloseCursorResponse};
        let url = format!("{}/query/cursor/close", self.base_url);
        let request = CloseCursorRequest {
            session_id,
            cursor_id,
        };

        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;

        let response = Self::check_response(response, "Close cursor failed").await?;

        let body: CloseCursorResponse = response.json().await?;
        Ok(body.closed)
    }

    /// List all functions registered on the server.
    ///
    /// The server exposes the live function registry; names include both
    /// builtins and loaded custom UDFs.
    pub async fn list_functions(&self) -> Result<Vec<String>> {
        let url = format!("{}/functions", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;

        let response = Self::check_response(response, "Failed to list functions").await?;

        let body: serde_json::Value = response.json().await?;
        let names = body
            .get("functions")
            .and_then(|v| v.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        item.get("name")
                            .and_then(|n| n.as_str())
                            .map(|s| s.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(names)
    }

    // ── User management ──

    /// List users via `GET /v1/users` (admin only).
    pub async fn list_users(&self) -> Result<linkrs_wire::meta::UserListResponse> {
        let url = format!("{}/users", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to list users").await?;
        Ok(response.json().await?)
    }

    /// Create a user via `POST /v1/users` (admin only).
    pub async fn create_user(&self, username: &str, password: &str) -> Result<()> {
        let url = format!("{}/users", self.base_url);
        let request = linkrs_wire::meta::CreateUserRequest {
            username: username.to_string(),
            password: password.to_string(),
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        Self::check_response(response, "Failed to create user").await?;
        Ok(())
    }

    /// Drop a user via `DELETE /v1/users/{name}` (admin only).
    pub async fn drop_user(&self, name: &str) -> Result<()> {
        let url = format!("{}/users/{}", self.base_url, name);
        let response = self.authed(self.inner.delete(&url)).send().await?;
        Self::check_response(response, format!("Failed to drop user '{}'", name)).await?;
        Ok(())
    }

    /// Reset a user's password via `POST /v1/users/{name}/password` (admin only).
    pub async fn reset_user_password(&self, name: &str, new_password: &str) -> Result<()> {
        let url = format!("{}/users/{}/password", self.base_url, name);
        let request = linkrs_wire::meta::ResetPasswordRequest {
            password: new_password.to_string(),
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        Self::check_response(response, format!("Failed to reset password for '{}'", name)).await?;
        Ok(())
    }

    /// Enable a user via `POST /v1/users/{name}/enable` (admin only).
    pub async fn enable_user(&self, name: &str) -> Result<()> {
        let url = format!("{}/users/{}/enable", self.base_url, name);
        let response = self.authed(self.inner.post(&url)).send().await?;
        Self::check_response(response, format!("Failed to enable user '{}'", name)).await?;
        Ok(())
    }

    /// Disable a user via `POST /v1/users/{name}/disable` (admin only).
    pub async fn disable_user(&self, name: &str) -> Result<()> {
        let url = format!("{}/users/{}/disable", self.base_url, name);
        let response = self.authed(self.inner.post(&url)).send().await?;
        Self::check_response(response, format!("Failed to disable user '{}'", name)).await?;
        Ok(())
    }

    /// Grant a role on a space via `POST /v1/users/{name}/grant` (admin only).
    pub async fn grant_user_role(&self, name: &str, role: &str, space: &str) -> Result<()> {
        let url = format!("{}/users/{}/grant", self.base_url, name);
        let request = linkrs_wire::meta::GrantRoleRequest {
            role: role.to_string(),
            space: space.to_string(),
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        Self::check_response(response, format!("Failed to grant role to '{}'", name)).await?;
        Ok(())
    }

    /// Revoke a role on a space via `POST /v1/users/{name}/revoke` (admin only).
    pub async fn revoke_user_role(&self, name: &str, space: &str) -> Result<()> {
        let url = format!("{}/users/{}/revoke", self.base_url, name);
        let request = linkrs_wire::meta::RevokeRoleRequest {
            space: space.to_string(),
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        Self::check_response(response, format!("Failed to revoke role from '{}'", name)).await?;
        Ok(())
    }

    // ── Server session management ──

    /// List active server sessions via `GET /v1/sessions` (admin only).
    ///
    /// `limit`/`offset` select the page window (omitting `limit` returns
    /// every row); `q` filters on username or space name. The response
    /// `total` counts rows matching the filter, independent of the window.
    pub async fn list_server_sessions(
        &self,
        limit: Option<usize>,
        offset: Option<usize>,
        q: Option<&str>,
    ) -> Result<linkrs_wire::meta::SessionListResponse> {
        let url = format!("{}/sessions", self.base_url);
        let mut request = self.authed(self.inner.get(&url));
        if let Some(limit) = limit {
            request = request.query(&[("limit", limit.to_string())]);
        }
        if let Some(offset) = offset {
            request = request.query(&[("offset", offset.to_string())]);
        }
        if let Some(q) = q.filter(|s| !s.trim().is_empty()) {
            request = request.query(&[("q", q)]);
        }
        let response = request.send().await?;
        let response = Self::check_response(response, "Failed to list sessions").await?;
        Ok(response.json().await?)
    }

    /// Get one server session via `GET /v1/sessions/{id}` (admin only).
    pub async fn get_server_session(&self, session_id: i64) -> Result<serde_json::Value> {
        let url = format!("{}/sessions/{}", self.base_url, session_id);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get session").await?;
        Ok(response.json().await?)
    }

    /// Kill a server session via `DELETE /v1/sessions/{id}` (admin only).
    pub async fn kill_server_session(&self, session_id: i64) -> Result<()> {
        let url = format!("{}/sessions/{}", self.base_url, session_id);
        let response = self.authed(self.inner.delete(&url)).send().await?;
        Self::check_response(response, format!("Failed to kill session {}", session_id)).await?;
        Ok(())
    }

    /// List running queries via `GET /v1/queries` (`SHOW QUERIES` over HTTP).
    pub async fn list_queries(&self) -> Result<serde_json::Value> {
        let url = format!("{}/queries", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to list queries").await?;
        Ok(response.json().await?)
    }

    /// Cancel a running query via
    /// `POST /v1/sessions/{session_id}/queries/{query_id}/kill`
    /// (HTTP equivalent of `KILL QUERY`).
    pub async fn kill_query(&self, session_id: i64, query_id: i64) -> Result<serde_json::Value> {
        let url = format!(
            "{}/sessions/{}/queries/{}/kill",
            self.base_url, session_id, query_id
        );
        let response = self.authed(self.inner.post(&url)).send().await?;
        let response = Self::check_response(
            response,
            format!("Failed to kill query {query_id} in session {session_id}"),
        )
        .await?;
        Ok(response.json().await?)
    }

    /// Snapshot session variables via `GET /v1/sessions/{id}/variables`.
    pub async fn list_session_variables(&self, session_id: i64) -> Result<serde_json::Value> {
        let url = format!("{}/sessions/{}/variables", self.base_url, session_id);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to list session variables").await?;
        Ok(response.json().await?)
    }

    /// Assign a session variable via `POST /v1/sessions/{id}/variables`.
    pub async fn set_session_variable(
        &self,
        session_id: i64,
        name: &str,
        value: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/sessions/{}/variables", self.base_url, session_id);
        let body = serde_json::json!({ "name": name, "value": value });
        let response = self
            .authed(self.inner.post(&url).json(&body))
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to set session variable").await?;
        Ok(response.json().await?)
    }

    /// Remove a session variable via `DELETE /v1/sessions/{id}/variables/{name}`.
    pub async fn delete_session_variable(
        &self,
        session_id: i64,
        name: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/sessions/{}/variables/{}",
            self.base_url, session_id, name
        );
        let response = self.authed(self.inner.delete(&url)).send().await?;
        let response = Self::check_response(response, "Failed to delete session variable").await?;
        Ok(response.json().await?)
    }

    /// Refresh current identity via `GET /v1/auth/me`.
    pub async fn auth_me(&self) -> Result<linkrs_wire::meta::AuthMeResponse> {
        let url = format!("{}/auth/me", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to fetch current identity").await?;
        Ok(response.json().await?)
    }

    // ── Query tooling ──

    /// Validate a GQL statement without executing it via
    /// `POST /v1/query/validate`.
    pub async fn validate_query(&self, query: &str, session_id: i64) -> Result<serde_json::Value> {
        use linkrs_wire::query::ValidateRequest;
        let url = format!("{}/query/validate", self.base_url);
        let request = ValidateRequest {
            query: query.to_string(),
            session_id,
            need_estimate: true,
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        let response = Self::check_response(response, "Validate failed").await?;
        Ok(response.json().await?)
    }

    /// Plan a statement without executing it via `POST /v1/query/explain`.
    pub async fn explain_query(&self, query: &str, session_id: i64) -> Result<QueryResult> {
        use linkrs_wire::query::ExplainRequest;
        let url = format!("{}/query/explain", self.base_url);
        let request = ExplainRequest {
            query: query.to_string(),
            session_id,
            parameters: std::collections::HashMap::new(),
            session_variables: std::collections::HashMap::new(),
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        let response = Self::check_response(response, "Explain failed").await?;
        let wire: linkrs_wire::query::QueryResponse = response.json().await?;
        Ok(QueryResult::from(wire))
    }

    /// Fetch one query portrait via `GET /v1/statistics/queries/{trace_id}`.
    pub async fn get_query_profile_detail(
        &self,
        trace_id: &str,
    ) -> Result<linkrs_wire::meta::QueryProfileDetailResponse> {
        let url = format!("{}/statistics/queries/{}", self.base_url, trace_id);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to fetch query profile").await?;
        Ok(response.json().await?)
    }

    // ── Extended statistics ──

    /// Get per-index search statistics via `GET /v1/statistics/search`.
    pub async fn get_search_statistics(&self) -> Result<serde_json::Value> {
        let url = format!("{}/statistics/search", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get search statistics").await?;
        Ok(response.json().await?)
    }

    /// Get freeze statistics via `GET /v1/statistics/freeze`.
    pub async fn get_freeze_statistics(&self) -> Result<serde_json::Value> {
        let url = format!("{}/statistics/freeze", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get freeze statistics").await?;
        Ok(response.json().await?)
    }

    /// Trigger a manual freeze via `POST /v1/statistics/freeze`.
    pub async fn trigger_freeze(&self) -> Result<serde_json::Value> {
        let url = format!("{}/statistics/freeze", self.base_url);
        let response = self.authed(self.inner.post(&url)).send().await?;
        let response = Self::check_response(response, "Failed to trigger freeze").await?;
        Ok(response.json().await?)
    }

    /// Get migration statistics via `GET /v1/statistics/migration`.
    pub async fn get_migration_statistics(&self) -> Result<serde_json::Value> {
        let url = format!("{}/statistics/migration", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get migration statistics").await?;
        Ok(response.json().await?)
    }

    // ── Migration ──

    /// Create a migration plan via `POST /v1/migration/plan/{space}/{label}`.
    pub async fn create_migration_plan(
        &self,
        space: &str,
        label: &str,
        from_version: u64,
        to_version: u64,
        is_edge: bool,
        expand_contract: bool,
    ) -> Result<linkrs_wire::migration::MigrationPlanResponse> {
        let url = format!("{}/migration/plan/{}/{}", self.base_url, space, label);
        let mut params = vec![
            ("from_version", from_version.to_string()),
            ("to_version", to_version.to_string()),
        ];
        if is_edge {
            params.push(("is_edge", "true".to_string()));
        }
        if expand_contract {
            params.push(("expand_contract", "true".to_string()));
        }
        let response = self
            .authed(self.inner.post(&url))
            .query(&params)
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to create migration plan").await?;
        Ok(response.json().await?)
    }

    /// Execute a migration plan via `POST /v1/migration/execute`.
    pub async fn execute_migration(
        &self,
        plan_json: &str,
    ) -> Result<linkrs_wire::migration::MigrationExecuteResponse> {
        self.post_migration_plan(
            "migration/execute",
            plan_json,
            "Failed to execute migration",
        )
        .await
    }

    /// Dry-run a migration plan via `POST /v1/migration/dry-run`.
    pub async fn dry_run_migration(
        &self,
        plan_json: &str,
    ) -> Result<linkrs_wire::migration::MigrationExecuteResponse> {
        self.post_migration_plan(
            "migration/dry-run",
            plan_json,
            "Failed to dry-run migration",
        )
        .await
    }

    /// Rollback a migration plan via `POST /v1/migration/rollback`.
    pub async fn rollback_migration(
        &self,
        plan_json: &str,
    ) -> Result<linkrs_wire::migration::MigrationExecuteResponse> {
        self.post_migration_plan(
            "migration/rollback",
            plan_json,
            "Failed to rollback migration",
        )
        .await
    }

    async fn post_migration_plan(
        &self,
        path: &str,
        plan_json: &str,
        context: &str,
    ) -> Result<linkrs_wire::migration::MigrationExecuteResponse> {
        let url = format!("{}/{}", self.base_url, path);
        let body = linkrs_wire::migration::MigrationExecuteRequest {
            plan_json: plan_json.to_string(),
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&body)
            .send()
            .await?;
        let response = Self::check_response(response, context).await?;
        Ok(response.json().await?)
    }

    /// Get migration status via `GET /v1/migration/status/{space}/{label}`.
    pub async fn migration_status(
        &self,
        space: &str,
        label: &str,
        is_edge: bool,
    ) -> Result<linkrs_wire::migration::MigrationStatusResponse> {
        let mut url = format!("{}/migration/status/{}/{}", self.base_url, space, label);
        if is_edge {
            url.push_str("?is_edge=true");
        }
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get migration status").await?;
        Ok(response.json().await?)
    }

    /// Get migration history via `GET /v1/migration/history/{space}/{label}`.
    pub async fn migration_history(
        &self,
        space: &str,
        label: &str,
        is_edge: bool,
    ) -> Result<linkrs_wire::migration::MigrationHistoryResponse> {
        let mut url = format!("{}/migration/history/{}/{}", self.base_url, space, label);
        if is_edge {
            url.push_str("?is_edge=true");
        }
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get migration history").await?;
        Ok(response.json().await?)
    }

    // ── Function management ──

    /// Get function details via `GET /v1/functions/{name}`.
    pub async fn get_function_info(&self, name: &str) -> Result<serde_json::Value> {
        let url = format!("{}/functions/{}", self.base_url, name);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get function info").await?;
        Ok(response.json().await?)
    }

    /// Unregister a custom function via `DELETE /v1/functions/{name}`.
    pub async fn unregister_function(&self, name: &str) -> Result<()> {
        let url = format!("{}/functions/{}", self.base_url, name);
        let response = self.authed(self.inner.delete(&url)).send().await?;
        Self::check_response(
            response,
            format!("Failed to unregister function '{}'", name),
        )
        .await?;
        Ok(())
    }

    /// Register a custom function via `POST /v1/functions`.
    pub async fn register_function(
        &self,
        name: &str,
        implementation: &str,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/functions", self.base_url);
        let body = serde_json::json!({
            "name": name,
            "implementation": implementation,
        });
        let response = self
            .authed(self.inner.post(&url))
            .json(&body)
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to register function").await?;
        Ok(response.json().await?)
    }

    // ── Schema versioning ──

    /// Get schema version history via `GET /v1/schema/versions/{space}/{label}`.
    pub async fn get_schema_version_history(
        &self,
        space: &str,
        label: &str,
        is_edge: bool,
    ) -> Result<serde_json::Value> {
        let mut url = format!("{}/schema/versions/{}/{}", self.base_url, space, label);
        if is_edge {
            url.push_str("?is_edge=true");
        }
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response =
            Self::check_response(response, "Failed to get schema version history").await?;
        Ok(response.json().await?)
    }

    /// Get schema changes between versions via
    /// `GET /v1/schema/changes/{space}/{label}/{from}/{to}`.
    pub async fn get_schema_changes(
        &self,
        space: &str,
        label: &str,
        from_version: u64,
        to_version: u64,
        is_edge: bool,
    ) -> Result<serde_json::Value> {
        let mut url = format!(
            "{}/schema/changes/{}/{}/{}/{}",
            self.base_url, space, label, from_version, to_version
        );
        if is_edge {
            url.push_str("?is_edge=true");
        }
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get schema changes").await?;
        Ok(response.json().await?)
    }

    /// Detect breaking schema changes via
    /// `GET /v1/schema/breaking-changes/{space}/{label}/{from}/{to}`.
    pub async fn detect_schema_breaking_changes(
        &self,
        space: &str,
        label: &str,
        from_version: u64,
        to_version: u64,
        is_edge: bool,
    ) -> Result<serde_json::Value> {
        let mut url = format!(
            "{}/schema/breaking-changes/{}/{}/{}/{}",
            self.base_url, space, label, from_version, to_version
        );
        if is_edge {
            url.push_str("?is_edge=true");
        }
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to detect breaking changes").await?;
        Ok(response.json().await?)
    }

    // ── Fulltext search management ──

    /// Search a fulltext index via `POST /v1/fulltext/search`.
    pub async fn fulltext_search(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        query: &str,
        limit: usize,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/fulltext/search", self.base_url);
        let body = serde_json::json!({
            "space_id": space_id,
            "tag_name": tag_name,
            "field_name": field_name,
            "query": query,
            "limit": limit,
        });
        let response = self
            .authed(self.inner.post(&url))
            .json(&body)
            .send()
            .await?;
        let response = Self::check_response(response, "Fulltext search failed").await?;
        Ok(response.json().await?)
    }

    /// List fulltext indexes via `GET /v1/fulltext/indexes`.
    pub async fn list_fulltext_indexes(&self) -> Result<serde_json::Value> {
        let url = format!("{}/fulltext/indexes", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to list fulltext indexes").await?;
        Ok(response.json().await?)
    }

    /// List inconsistent fulltext indexes via `GET /v1/fulltext/indexes/inconsistent`.
    pub async fn list_inconsistent_fulltext_indexes(&self) -> Result<serde_json::Value> {
        let url = format!("{}/fulltext/indexes/inconsistent", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response =
            Self::check_response(response, "Failed to list inconsistent fulltext indexes").await?;
        Ok(response.json().await?)
    }

    /// Start an async fulltext index rebuild via
    /// `POST /v1/fulltext/indexes/rebuild`.
    pub async fn rebuild_fulltext_index(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
    ) -> Result<serde_json::Value> {
        use linkrs_wire::fulltext::RebuildFulltextIndexRequest;
        let url = format!("{}/fulltext/indexes/rebuild", self.base_url);
        let request = RebuildFulltextIndexRequest {
            space_id,
            tag_name: tag_name.to_string(),
            field_name: field_name.to_string(),
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to start fulltext rebuild").await?;
        Ok(response.json().await?)
    }

    /// Poll a fulltext rebuild via `GET /v1/fulltext/rebuilds/{id}`.
    pub async fn fulltext_rebuild_status(&self, rebuild_id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/fulltext/rebuilds/{}", self.base_url, rebuild_id);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get rebuild status").await?;
        Ok(response.json().await?)
    }

    /// Clear all documents of a fulltext index via
    /// `POST /v1/fulltext/indexes/clear` (destructive).
    pub async fn clear_fulltext_index(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        force: bool,
    ) -> Result<serde_json::Value> {
        use linkrs_wire::fulltext::ClearFulltextIndexRequest;
        let url = format!("{}/fulltext/indexes/clear", self.base_url);
        let request = ClearFulltextIndexRequest {
            space_id,
            tag_name: tag_name.to_string(),
            field_name: field_name.to_string(),
            force,
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to clear fulltext index").await?;
        Ok(response.json().await?)
    }

    // ── Vector search management ──

    /// Create a vector index via `POST /v1/vector/indexes`.
    pub async fn create_vector_index(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        vector_size: usize,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/vector/indexes", self.base_url);
        let body = serde_json::json!({
            "space_id": space_id,
            "tag_name": tag_name,
            "field_name": field_name,
            "vector_size": vector_size,
        });
        let response = self
            .authed(self.inner.post(&url))
            .json(&body)
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to create vector index").await?;
        Ok(response.json().await?)
    }

    /// List vector indexes via `GET /v1/vector/indexes`.
    pub async fn list_vector_indexes(&self) -> Result<serde_json::Value> {
        let url = format!("{}/vector/indexes", self.base_url);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to list vector indexes").await?;
        Ok(response.json().await?)
    }

    /// Get one vector index via
    /// `GET /v1/vector/indexes/{space_id}/{tag_name}/{field_name}`.
    pub async fn get_vector_index_info(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/vector/indexes/{}/{}/{}",
            self.base_url, space_id, tag_name, field_name
        );
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get vector index").await?;
        Ok(response.json().await?)
    }

    /// Drop a vector index via
    /// `DELETE /v1/vector/indexes/{space_id}/{tag_name}/{field_name}`.
    pub async fn drop_vector_index(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
    ) -> Result<()> {
        let url = format!(
            "{}/vector/indexes/{}/{}/{}",
            self.base_url, space_id, tag_name, field_name
        );
        let response = self.authed(self.inner.delete(&url)).send().await?;
        Self::check_response(response, "Failed to drop vector index").await?;
        Ok(())
    }

    /// Vector similarity search via `POST /v1/vector/search`.
    pub async fn vector_search(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        query_vector: &[f32],
        limit: usize,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/vector/search", self.base_url);
        let body = serde_json::json!({
            "space_id": space_id,
            "tag_name": tag_name,
            "field_name": field_name,
            "query_vector": query_vector,
            "limit": limit,
        });
        let response = self
            .authed(self.inner.post(&url))
            .json(&body)
            .send()
            .await?;
        let response = Self::check_response(response, "Vector search failed").await?;
        Ok(response.json().await?)
    }

    /// Count vectors of one index via
    /// `GET /v1/vector/{space_id}/{tag_name}/{field_name}/count`.
    pub async fn vector_count(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/vector/{}/{}/{}/count",
            self.base_url, space_id, tag_name, field_name
        );
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to count vectors").await?;
        Ok(response.json().await?)
    }

    /// Start an async vector index rebuild via
    /// `POST /v1/vector/indexes/rebuild`.
    pub async fn rebuild_vector_index(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
    ) -> Result<serde_json::Value> {
        use linkrs_wire::vector::RebuildVectorIndexRequest;
        let url = format!("{}/vector/indexes/rebuild", self.base_url);
        let request = RebuildVectorIndexRequest {
            space_id,
            tag_name: tag_name.to_string(),
            field_name: field_name.to_string(),
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to start vector rebuild").await?;
        Ok(response.json().await?)
    }

    /// Poll a vector rebuild via `GET /v1/vector/rebuilds/{id}`.
    pub async fn vector_rebuild_status(&self, rebuild_id: &str) -> Result<serde_json::Value> {
        let url = format!("{}/vector/rebuilds/{}", self.base_url, rebuild_id);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get rebuild status").await?;
        Ok(response.json().await?)
    }

    /// Clear all vectors of one index via
    /// `POST /v1/vector/indexes/clear` (destructive).
    pub async fn clear_vector_index(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        force: bool,
    ) -> Result<serde_json::Value> {
        use linkrs_wire::vector::ClearVectorIndexRequest;
        let url = format!("{}/vector/indexes/clear", self.base_url);
        let request = ClearVectorIndexRequest {
            space_id,
            tag_name: tag_name.to_string(),
            field_name: field_name.to_string(),
            force,
        };
        let response = self
            .authed(self.inner.post(&url))
            .json(&request)
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to clear vector index").await?;
        Ok(response.json().await?)
    }

    /// Get one vector point by id via
    /// `GET /v1/vector/{space_id}/{tag_name}/{field_name}/{point_id}`.
    pub async fn get_vector_point(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        point_id: &str,
    ) -> Result<serde_json::Value> {
        let url = format!(
            "{}/vector/{}/{}/{}/{}",
            self.base_url, space_id, tag_name, field_name, point_id
        );
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get vector point").await?;
        Ok(response.json().await?)
    }

    /// Scroll vector points via `POST /v1/vector/scroll`.
    ///
    /// `offset` resumes a previous page; payload/vector inclusion is left to
    /// the server defaults by omitting those keys.
    pub async fn scroll_vectors(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        limit: usize,
        offset: Option<&str>,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/vector/scroll", self.base_url);
        let mut body = serde_json::json!({
            "space_id": space_id,
            "tag_name": tag_name,
            "field_name": field_name,
            "limit": limit,
        });
        if let Some(offset) = offset {
            body["offset"] = serde_json::Value::String(offset.to_string());
        }
        let response = self
            .authed(self.inner.post(&url))
            .json(&body)
            .send()
            .await?;
        let response = Self::check_response(response, "Vector scroll failed").await?;
        Ok(response.json().await?)
    }

    /// Overwrite payload for vector points via `PUT /v1/vector/payload`.
    pub async fn set_vector_payload(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        point_ids: &[String],
        payload: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/vector/payload", self.base_url);
        let body = serde_json::json!({
            "space_id": space_id,
            "tag_name": tag_name,
            "field_name": field_name,
            "point_ids": point_ids,
            "payload": payload,
        });
        let response = self.authed(self.inner.put(&url)).json(&body).send().await?;
        let response = Self::check_response(response, "Failed to set vector payload").await?;
        Ok(response.json().await?)
    }

    /// Merge payload fields for vector points via `PUT /v1/vector/payload/fields`.
    pub async fn merge_vector_payload_fields(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        point_ids: &[String],
        payload: serde_json::Map<String, serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/vector/payload/fields", self.base_url);
        let body = serde_json::json!({
            "space_id": space_id,
            "tag_name": tag_name,
            "field_name": field_name,
            "point_ids": point_ids,
            "payload": payload,
        });
        let response = self.authed(self.inner.put(&url)).json(&body).send().await?;
        let response = Self::check_response(response, "Failed to merge vector payload").await?;
        Ok(response.json().await?)
    }

    /// Delete payload keys from vector points via `POST /v1/vector/payload/delete`.
    pub async fn delete_vector_payload(
        &self,
        space_id: u64,
        tag_name: &str,
        field_name: &str,
        point_ids: &[String],
        keys: &[String],
    ) -> Result<serde_json::Value> {
        let url = format!("{}/vector/payload/delete", self.base_url);
        let body = serde_json::json!({
            "space_id": space_id,
            "tag_name": tag_name,
            "field_name": field_name,
            "point_ids": point_ids,
            "keys": keys,
        });
        let response = self
            .authed(self.inner.post(&url))
            .json(&body)
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to delete vector payload").await?;
        Ok(response.json().await?)
    }

    // ── Auth ──

    /// Login and authenticate (low-level API, public route without session header)
    async fn login(&self, username: &str, password: &str) -> Result<LoginResponse> {
        let url = format!("{}/auth/login", self.base_url);
        let request = LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        };

        let response = self.inner.post(&url).json(&request).send().await?;

        let response = Self::check_response(response, "Login failed").await?;

        let login_resp: LoginResponse = response.json().await?;
        Ok(login_resp)
    }

    // ── Data browser (`/v1/data`) ──

    /// List vertices of one tag with server-side pagination, filtering and
    /// sorting (`GET /v1/data/spaces/{space}/tags/{tag}/vertices`).
    ///
    /// `filter` is a property expression such as `age>18`; `sort_order` is
    /// `ASC` or `DESC`. Mirrors `frontend/src/lib/services/dataBrowser.ts`.
    pub async fn list_vertices_by_tag(
        &self,
        space: &str,
        tag: &str,
        limit: usize,
        offset: usize,
        filter: Option<&str>,
        sort_by: Option<&str>,
        sort_order: Option<&str>,
    ) -> Result<DataPage> {
        let url = format!(
            "{}/data/spaces/{}/tags/{}/vertices",
            self.base_url, space, tag
        );
        let mut request = self
            .authed(self.inner.get(&url))
            .query(&[("limit", limit.to_string()), ("offset", offset.to_string())]);
        if let Some(filter) = filter.filter(|s| !s.trim().is_empty()) {
            request = request.query(&[("filter", filter)]);
        }
        if let Some(sort_by) = sort_by.filter(|s| !s.trim().is_empty()) {
            request = request.query(&[("sort_by", sort_by)]);
        }
        if let Some(order) = sort_order.filter(|s| !s.trim().is_empty()) {
            request = request.query(&[("sort_order", order)]);
        }
        let response = request.send().await?;
        let response = Self::check_response(response, "Failed to list vertices").await?;
        let envelope: ApiEnvelope<DataPage> = response.json().await?;
        envelope.into_result()
    }

    /// List edges of one edge type with server-side pagination, filtering
    /// and sorting (`GET /v1/data/spaces/{space}/edge-types/{edge}/edges`).
    pub async fn list_edges_by_type(
        &self,
        space: &str,
        edge_type: &str,
        limit: usize,
        offset: usize,
        filter: Option<&str>,
        sort_by: Option<&str>,
        sort_order: Option<&str>,
    ) -> Result<DataPage> {
        let url = format!(
            "{}/data/spaces/{}/edge-types/{}/edges",
            self.base_url, space, edge_type
        );
        let mut request = self
            .authed(self.inner.get(&url))
            .query(&[("limit", limit.to_string()), ("offset", offset.to_string())]);
        if let Some(filter) = filter.filter(|s| !s.trim().is_empty()) {
            request = request.query(&[("filter", filter)]);
        }
        if let Some(sort_by) = sort_by.filter(|s| !s.trim().is_empty()) {
            request = request.query(&[("sort_by", sort_by)]);
        }
        if let Some(order) = sort_order.filter(|s| !s.trim().is_empty()) {
            request = request.query(&[("sort_order", order)]);
        }
        let response = request.send().await?;
        let response = Self::check_response(response, "Failed to list edges").await?;
        let envelope: ApiEnvelope<DataPage> = response.json().await?;
        envelope.into_result()
    }

    // ── Graph data (`/v1/graph`) ──

    /// Fetch one vertex by id (`GET /v1/graph/vertices/{vid}?space=`).
    pub async fn get_vertex(&self, vid: &str, space: &str) -> Result<serde_json::Value> {
        let url = format!("{}/graph/vertices/{}", self.base_url, vid);
        let response = self
            .authed(self.inner.get(&url))
            .query(&[("space", space)])
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to get vertex").await?;
        let envelope: ApiEnvelope<serde_json::Value> = response.json().await?;
        envelope.into_result()
    }

    /// Fetch space statistics (`GET /v1/schema/spaces/{name}/statistics`).
    pub async fn get_space_statistics(&self, space: &str) -> Result<serde_json::Value> {
        let url = format!("{}/schema/spaces/{}/statistics", self.base_url, space);
        let response = self.authed(self.inner.get(&url)).send().await?;
        let response = Self::check_response(response, "Failed to get space statistics").await?;
        let envelope: ApiEnvelope<serde_json::Value> = response.json().await?;
        envelope.into_result()
    }

    /// Fetch one edge by endpoints (`GET /v1/graph/edges`).
    pub async fn get_edge(
        &self,
        space: &str,
        src: &str,
        dst: &str,
        edge_type: &str,
        rank: i64,
    ) -> Result<serde_json::Value> {
        let url = format!("{}/graph/edges", self.base_url);
        let response = self
            .authed(self.inner.get(&url))
            .query(&[
                ("space", space),
                ("src", src),
                ("dst", dst),
                ("edge_type", edge_type),
                ("rank", &rank.to_string()),
            ])
            .send()
            .await?;
        let response = Self::check_response(response, "Failed to get edge").await?;
        let envelope: ApiEnvelope<serde_json::Value> = response.json().await?;
        envelope.into_result()
    }

    /// List 1-hop neighbors of one vertex
    /// (`GET /v1/graph/vertices/{vid}/neighbors`). `direction` is
    /// `OUT`, `IN` or `BOTH`; `edge_type` optionally narrows the traversal.
    pub async fn get_neighbors(
        &self,
        vid: &str,
        space: &str,
        direction: &str,
        edge_type: Option<&str>,
    ) -> Result<Vec<serde_json::Value>> {
        let url = format!("{}/graph/vertices/{}/neighbors", self.base_url, vid);
        let mut request = self
            .authed(self.inner.get(&url))
            .query(&[("space", space), ("direction", direction)]);
        if let Some(edge_type) = edge_type.filter(|s| !s.trim().is_empty()) {
            request = request.query(&[("edge_type", edge_type)]);
        }
        let response = request.send().await?;
        let response = Self::check_response(response, "Failed to get neighbors").await?;
        let envelope: ApiEnvelope<NeighborListData> = response.json().await?;
        Ok(envelope.into_result()?.neighbors)
    }
}

#[cfg(test)]
mod data_browser_tests {
    use super::{ApiEnvelope, DataPage, NeighborListData};

    #[test]
    fn envelope_unwraps_success_payload() {
        let raw = r#"{"success": true, "data": {"items": [], "total": 0, "limit": 20, "offset": 0}, "error": null}"#;
        let envelope: ApiEnvelope<DataPage> = serde_json::from_str(raw).expect("valid envelope");
        let page = envelope.into_result().expect("success unwraps");
        assert_eq!(page.total, 0);
        assert!(page.items.is_empty());
    }

    #[test]
    fn envelope_maps_failure_to_http_error() {
        let raw = r#"{"success": false, "data": null, "error": {"code": "NOT_FOUND", "message": "no such space"}}"#;
        let envelope: ApiEnvelope<DataPage> = serde_json::from_str(raw).expect("valid envelope");
        let error = envelope.into_result().expect_err("failure maps to error");
        assert_eq!(error.code(), Some("NOT_FOUND"));
        assert!(error.to_string().contains("NOT_FOUND"));
    }

    #[test]
    fn parses_structured_auth_and_generic_error_bodies() {
        let (code, message) = super::parse_error_body(
            r#"{"error":{"code":"account_locked","message":"account alice is locked"},"status":403}"#,
            403,
            "Query failed",
        );
        assert_eq!(code.as_deref(), Some("account_locked"));
        assert!(message.contains("account alice is locked"));

        let (code, message) = super::parse_error_body(
            r#"{"error":"Space 'demo' not found","status":404}"#,
            404,
            "Use space",
        );
        assert_eq!(code, None);
        assert!(message.contains("Space 'demo' not found"));

        let (code, message) = super::parse_error_body(&"x".repeat(500), 500, "Query failed");
        assert_eq!(code, None);
        assert!(message.len() <= 320);
    }

    #[test]
    fn neighbor_list_parses_with_missing_direction() {
        let raw = r#"{"vid": "1", "space": "demo", "neighbors": [{"vertex": {"vid": "2"}}]}"#;
        let list: NeighborListData = serde_json::from_str(raw).expect("valid neighbor list");
        assert_eq!(list.direction, "");
        assert_eq!(list.neighbors.len(), 1);
    }

    #[test]
    fn web_root_trims_v1_suffix() {
        let root = super::HttpClient::web_root_of("http://127.0.0.1:9758/v1");
        assert_eq!(root, "http://127.0.0.1:9758");
    }
}
