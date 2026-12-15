//! HTTP Service Module
//!
//! Provides an interface to Linkrs services based on the HTTP protocol.

pub mod error;
pub mod handlers;
pub mod middleware;
pub mod openapi;
pub mod pagination;
pub mod router;
pub mod server;
pub mod state;
pub mod static_files;
pub mod typed_path;

pub use error::HttpError;
pub use handlers::{ExportQuery, ImportResponse, ImportStatusResponse};
pub use linkrs_wire::query::{QueryRequest, QueryResponse};
pub use server::HttpServer;
pub use state::AppState;
