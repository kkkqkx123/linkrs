\name{linkrs}
\alias{linkrs-package}
\alias{linkrs_open}
\alias{linkrs_open_memory}
\alias{linkrs_open_with_config}
\alias{linkrs_close}
\alias{linkrs_closed}
\alias{linkrs_errcode}
\alias{linkrs_last_message}
\alias{linkrs_config_new}
\alias{linkrs_config_file}
\alias{linkrs_config_memory}
\alias{linkrs_config_free}
\alias{linkrs_config_closed}
\alias{linkrs_session}
\alias{linkrs_session_close}
\alias{linkrs_session_closed}
\alias{linkrs_use_space}
\alias{linkrs_current_space}
\alias{linkrs_execute}
\alias{linkrs_execute_params}
\alias{linkrs_validate_query}
\alias{linkrs_explain_query}
\alias{linkrs_statistics}
\alias{linkrs_result_free}
\alias{linkrs_result_closed}
\alias{linkrs_column_count}
\alias{linkrs_row_count}
\alias{linkrs_column_names}
\alias{linkrs_rows}
\alias{linkrs_row}
\alias{linkrs_begin}
\alias{linkrs_begin_readonly}
\alias{linkrs_txn_execute}
\alias{linkrs_txn_execute_params}
\alias{linkrs_txn_commit}
\alias{linkrs_txn_rollback}
\alias{linkrs_txn_free}
\alias{linkrs_txn_closed}
\alias{linkrs_savepoint}
\alias{linkrs_release_savepoint}
\alias{linkrs_rollback_to_savepoint}
\alias{linkrs_create_space}
\alias{linkrs_drop_space}
\alias{linkrs_list_spaces}
\alias{linkrs_get_space}
\alias{linkrs_create_tag}
\alias{linkrs_drop_tag}
\alias{linkrs_list_tags}
\alias{linkrs_get_tag}
\alias{linkrs_create_edge_type}
\alias{linkrs_drop_edge_type}
\alias{linkrs_list_edge_types}
\alias{linkrs_get_edge_type}
\alias{linkrs_code}
\alias{linkrs_extended}
\alias{is_linkrs_error}
\alias{is_busy}
\alias{is_readonly}
\alias{is_not_found}
\alias{is_schema}
\alias{is_constraint}
\alias{is_mismatch}
\alias{is_misuse}
\alias{linkrs_applied_versions}
\alias{linkrs_begin_with_config}
\alias{linkrs_bulk_update_config}
\alias{linkrs_busy_timeout}
\alias{linkrs_busy_timeout_get}
\alias{linkrs_changes}
\alias{linkrs_clear_interrupt}
\alias{linkrs_column_type}
\alias{linkrs_column_types}
\alias{linkrs_config_get_path}
\alias{linkrs_config_is_memory}
\alias{linkrs_config_set_cache_size}
\alias{linkrs_config_set_checkpoint_on_close}
\alias{linkrs_config_set_create_if_missing}
\alias{linkrs_config_set_enable_wal}
\alias{linkrs_config_set_read_only}
\alias{linkrs_config_set_sync_mode}
\alias{linkrs_config_set_timeout}
\alias{linkrs_config_set_vector_enabled}
\alias{linkrs_config_set_vector_local_dir}
\alias{linkrs_config_set_vector_qdrant}
\alias{linkrs_execute_named_params}
\alias{linkrs_execute_with_variables}
\alias{linkrs_execution_time_ms}
\alias{linkrs_export_result_to_file}
\alias{linkrs_export_to_file}
\alias{linkrs_get_autocommit}
\alias{linkrs_get_config_value}
\alias{linkrs_interrupt}
\alias{linkrs_is_interrupted}
\alias{linkrs_kill_transaction}
\alias{linkrs_label_version_history}
\alias{linkrs_last_insert_edge_id}
\alias{linkrs_last_insert_vertex_id}
\alias{linkrs_overview}
\alias{linkrs_reset_config_value}
\alias{linkrs_rows_scanned}
\alias{linkrs_set_autocommit}
\alias{linkrs_total_changes}
\alias{linkrs_transaction_count}
\alias{linkrs_transaction_list}
\alias{linkrs_transaction_metrics}
\alias{linkrs_txn_execute_named_params}
\alias{linkrs_txn_execute_with_variables}
\alias{linkrs_txn_find_savepoint}
\alias{linkrs_txn_info}
\alias{linkrs_txn_list_savepoints}
\alias{linkrs_update_config_value}
\alias{linkrs_batch_create}
\alias{linkrs_batch_free}
\alias{linkrs_batch_closed}
\alias{linkrs_batch_add_vertex}
\alias{linkrs_batch_add_vertices}
\alias{linkrs_batch_add_edge}
\alias{linkrs_batch_add_edges}
\alias{linkrs_batch_execute}
\alias{linkrs_batch_vertices_inserted}
\alias{linkrs_batch_edges_inserted}
\alias{linkrs_batch_buffered_vertices}
\alias{linkrs_batch_buffered_edges}
\alias{linkrs_batch_result}
\alias{linkrs_prepare}
\alias{linkrs_stmt_free}
\alias{linkrs_stmt_closed}
\alias{linkrs_stmt_bind}
\alias{linkrs_stmt_bind_many}
\alias{linkrs_stmt_clear_bindings}
\alias{linkrs_stmt_reset}
\alias{linkrs_stmt_execute}
\alias{linkrs_stmt_execute_update}
\alias{linkrs_stmt_param_count}
\alias{linkrs_stmt_param_name}
\alias{linkrs_stmt_param_names}
\alias{linkrs_stmt_execute_repeated}
\alias{linkrs_stmt_query}
\alias{linkrs_set_variable}
\alias{linkrs_remove_variable}
\alias{linkrs_get_variable}
\alias{linkrs_variables_snapshot}
\alias{linkrs_fulltext_search}
\alias{linkrs_hybrid_search}
\alias{linkrs_vector_create_index}
\alias{linkrs_vector_drop_index}
\alias{linkrs_vector_search}
\alias{linkrs_migration_plan}
\alias{linkrs_migration_execute}
\alias{linkrs_migration_rollback}
\alias{linkrs_libversion}
\alias{linkrs_cell_is_null}
\alias{linkrs_get_int}
\alias{linkrs_get_int_by_index}
\alias{linkrs_get_float}
\alias{linkrs_get_float_by_index}
\alias{linkrs_get_bool}
\alias{linkrs_get_bool_by_index}
\alias{linkrs_get_string}
\alias{linkrs_get_string_by_index}
\alias{linkrs_get_blob}
\alias{linkrs_get_blob_by_index}
\alias{linkrs_load_extension}
\alias{linkrs_unload_extension}
\alias{linkrs_reload_extension}
\alias{linkrs_list_extensions}
\alias{linkrs_install_extension}
\alias{linkrs_busy_handler}
\alias{linkrs_busy_handler_free}
\alias{linkrs_busy_handler_closed}
\alias{linkrs_busy_handler_handle}
\alias{linkrs_busy_handler_is_timeout}
\alias{linkrs_busy_handler_retry_count}
\alias{linkrs_busy_handler_elapsed_ms}
\alias{linkrs_busy_handler_reset}
\alias{linkrs_create_function}
\alias{linkrs_create_aggregate}
\alias{linkrs_delete_function}
\alias{linkrs_set_trace}
\alias{linkrs_set_commit_hook}
\alias{linkrs_set_rollback_hook}
\alias{linkrs_set_update_hook}
\title{R bindings for the linkrs embedded graph database}
\description{
The linkrs R package wraps the linkrs C ABI. Handles are external pointers
tagged with R classes; failures raise condition objects carrying the numeric
C error code (see \code{is_busy()}, \code{is_mismatch()} and friends).
Complex values and query results use JSON payloads parsed with jsonlite,
scalars and typed cells use scalar C entry points, and BLOB values are passed
as \code{raw} vectors and returned as \code{raw}.
}
\usage{
linkrs_libversion()
linkrs_cell_is_null(result, row, col)
linkrs_get_int(result, row, col)
linkrs_get_int_by_index(result, row, index)
linkrs_get_float(result, row, col)
linkrs_get_float_by_index(result, row, index)
linkrs_get_bool(result, row, col)
linkrs_get_bool_by_index(result, row, index)
linkrs_get_string(result, row, col)
linkrs_get_string_by_index(result, row, index)
linkrs_get_blob(result, row, col)
linkrs_get_blob_by_index(result, row, index)
linkrs_load_extension(session, path)
linkrs_unload_extension(session, name)
linkrs_reload_extension(session, name)
linkrs_list_extensions(session)
linkrs_install_extension(session, source)
linkrs_busy_handler(timeout_ms = 0L)
linkrs_busy_handler_free(handler)
linkrs_busy_handler_closed(handler)
linkrs_busy_handler_handle(handler)
linkrs_busy_handler_is_timeout(handler)
linkrs_busy_handler_retry_count(handler)
linkrs_busy_handler_elapsed_ms(handler)
linkrs_busy_handler_reset(handler)
linkrs_config_closed(config)
linkrs_result_closed(result)
linkrs_txn_closed(txn)
}
\arguments{
  \item{result}{A result handle returned by \code{linkrs_execute()} or a query helper.}
  \item{session}{A session handle returned by \code{linkrs_session()}.}
  \item{row, col}{One-based row position and column name.}
  \item{index}{One-based column index.}
  \item{path}{Path to a shared library implementing the linkrs extension ABI.}
  \item{name}{Extension name.}
  \item{source}{Extension source location accepted by the C API.}
  \item{timeout_ms}{Busy timeout in milliseconds; zero means no wait.}
  \item{handler}{A busy handler handle returned by \code{linkrs_busy_handler()}.}
  \item{config}{A configuration handle returned by \code{linkrs_config_new()}.}
  \item{txn}{A transaction handle returned by \code{linkrs_begin()}.}
}
\value{
\code{linkrs_libversion()} returns the library version string.
Cell accessors return the requested scalar or \code{raw} vector and signal a
type-mismatch condition when the stored type differs. Extension helpers return
the C API result (parsed JSON for listing and installation). Busy handler
helpers return a logical scalar for predicates and handle state, or invisibly
\code{TRUE} after a successful mutation.
}
\details{
Cell accessors accept either a column name or a one-based column index via
\code{_by_index} variants; rows and columns are always one-based in R, while
the C ABI is zero-based. BLOB parameters are supplied as \code{raw} vectors
and are reported back as \code{raw}. Extension management and busy handlers
are available through the functions documented in \code{\usage}; the
remaining exported helpers mirror the C API and are covered by the package
vignette and the repository design document.
}
\keyword{database}
