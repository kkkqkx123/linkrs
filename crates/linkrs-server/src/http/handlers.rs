pub mod auth;
pub mod authz;
pub mod batch;
pub mod config;
pub mod cursor;
pub mod export;
#[cfg(feature = "fulltext")]
pub mod fulltext;
pub mod function;
pub mod health;
#[cfg(all(feature = "fulltext", feature = "vector"))]
pub mod hybrid;
pub mod import;
pub mod metrics;
pub mod migration_progress;
pub mod query;
pub mod rebuild;
pub mod schema;
pub mod session;
pub mod statistics;
pub mod stream;
pub mod sync;
pub mod transaction;
pub mod users;
#[cfg(feature = "vector")]
pub mod vector;

pub use auth::{login, logout};
pub use batch::{
    add_items, cancel as cancel_batch, create as create_batch, delete as delete_batch,
    execute as execute_batch, status as batch_status,
};
pub use config::{get, get_key, reset_key, update, update_key};
pub use cursor::{close_cursor, fetch_cursor, open_cursor};
pub use export::{export_data, ExportQuery};
#[cfg(feature = "fulltext")]
pub use fulltext::search as fulltext_search;
pub use function::{info as function_info, list, register, unregister};
pub use health::check;
#[cfg(all(feature = "fulltext", feature = "vector"))]
pub use hybrid::search as hybrid_search;
pub use import::{import_file, import_status, ImportResponse, ImportStatusResponse};
pub use query::{execute, validate};
pub use schema::{
    create_edge_type, create_space, create_tag, detect_breaking_changes, drop_space,
    get_schema_changes, get_space, get_version_history, list_edge_types, list_spaces, list_tags,
};
pub use session::{create as create_session, delete_session, get_session, list_sessions};
pub use statistics::{database, queries, search as search_stats, session, system};
pub use stream::execute_stream;
pub use sync::status;
pub use transaction::{begin, commit, rollback};
#[cfg(feature = "vector")]
pub use vector::{
    count, create_index, drop_index, get_index_info, get_vector, list_indexes, search,
};
