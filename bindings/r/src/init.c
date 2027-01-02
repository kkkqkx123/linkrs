#include <R.h>
#include <Rinternals.h>
#include <R_ext/Rdynload.h>

SEXP C_linkrs_open(SEXP r_path);
SEXP C_linkrs_open_memory(void);
SEXP C_linkrs_open_with_config(SEXP r_cfg);
SEXP C_linkrs_close(SEXP r_db);
SEXP C_linkrs_errcode(SEXP r_db);
SEXP C_linkrs_last_message(void);
SEXP C_linkrs_config_new(void);
SEXP C_linkrs_config_file(SEXP r_path);
SEXP C_linkrs_config_memory(void);
SEXP C_linkrs_config_free(SEXP r_cfg);
SEXP C_linkrs_session_create(SEXP r_db);
SEXP C_linkrs_session_close(SEXP r_sess);
SEXP C_linkrs_use_space(SEXP r_sess, SEXP r_name);
SEXP C_linkrs_current_space(SEXP r_sess);
SEXP C_linkrs_statistics(SEXP r_sess);
SEXP C_linkrs_extended_errcode(SEXP r_sess);
SEXP C_linkrs_error_offset(SEXP r_sess);
SEXP C_linkrs_execute(SEXP r_sess, SEXP r_query);
SEXP C_linkrs_execute_params(SEXP r_sess, SEXP r_query, SEXP r_params);
SEXP C_linkrs_validate(SEXP r_sess, SEXP r_query);
SEXP C_linkrs_explain(SEXP r_sess, SEXP r_query);
SEXP C_linkrs_result_free(SEXP r_res);
SEXP C_linkrs_column_count(SEXP r_res);
SEXP C_linkrs_row_count(SEXP r_res);
SEXP C_linkrs_column_names(SEXP r_res);
SEXP C_linkrs_row_to_json(SEXP r_res, SEXP r_row);
SEXP C_linkrs_result_to_json(SEXP r_res);
SEXP C_linkrs_txn_begin(SEXP r_sess);
SEXP C_linkrs_txn_begin_readonly(SEXP r_sess);
SEXP C_linkrs_txn_execute(SEXP r_txn, SEXP r_query);
SEXP C_linkrs_txn_execute_params(SEXP r_txn, SEXP r_query, SEXP r_params);
SEXP C_linkrs_txn_commit(SEXP r_txn);
SEXP C_linkrs_txn_rollback(SEXP r_txn);
SEXP C_linkrs_txn_free(SEXP r_txn);
SEXP C_linkrs_txn_savepoint(SEXP r_txn, SEXP r_name);
SEXP C_linkrs_txn_release_savepoint(SEXP r_txn, SEXP r_id);
SEXP C_linkrs_txn_rollback_to_savepoint(SEXP r_txn, SEXP r_id);
SEXP C_linkrs_create_space(SEXP r_db, SEXP r_name, SEXP r_partitions, SEXP r_replicas,
                           SEXP r_vid, SEXP r_comment);
SEXP C_linkrs_drop_space(SEXP r_db, SEXP r_name);
SEXP C_linkrs_list_spaces(SEXP r_db);
SEXP C_linkrs_get_space(SEXP r_db, SEXP r_name);
SEXP C_linkrs_create_tag(SEXP r_db, SEXP r_space, SEXP r_name, SEXP r_props);
SEXP C_linkrs_drop_tag(SEXP r_db, SEXP r_space, SEXP r_name);
SEXP C_linkrs_list_tags(SEXP r_db, SEXP r_space);
SEXP C_linkrs_get_tag(SEXP r_db, SEXP r_space, SEXP r_name);
SEXP C_linkrs_create_edge_type(SEXP r_db, SEXP r_space, SEXP r_name, SEXP r_props);
SEXP C_linkrs_drop_edge_type(SEXP r_db, SEXP r_space, SEXP r_name);
SEXP C_linkrs_list_edge_types(SEXP r_db, SEXP r_space);
SEXP C_linkrs_get_edge_type(SEXP r_db, SEXP r_space, SEXP r_name);
SEXP C_linkrs_config_set_cache_size(SEXP r_cfg, SEXP r_size);
SEXP C_linkrs_config_set_timeout(SEXP r_cfg, SEXP r_timeout);
SEXP C_linkrs_config_set_read_only(SEXP r_cfg, SEXP r_flag);
SEXP C_linkrs_config_set_create_if_missing(SEXP r_cfg, SEXP r_flag);
SEXP C_linkrs_config_set_enable_wal(SEXP r_cfg, SEXP r_flag);
SEXP C_linkrs_config_set_checkpoint_on_close(SEXP r_cfg, SEXP r_flag);
SEXP C_linkrs_config_set_sync_mode(SEXP r_cfg, SEXP r_mode);
SEXP C_linkrs_config_set_vector_enabled(SEXP r_cfg, SEXP r_flag);
SEXP C_linkrs_config_set_vector_local_dir(SEXP r_cfg, SEXP r_dir);
SEXP C_linkrs_config_set_vector_qdrant(SEXP r_cfg, SEXP r_client);
SEXP C_linkrs_config_is_memory(SEXP r_cfg);
SEXP C_linkrs_config_get_path(SEXP r_cfg);
SEXP C_linkrs_get_config_value(SEXP r_db, SEXP r_section, SEXP r_key);
SEXP C_linkrs_update_config_value(SEXP r_db, SEXP r_section, SEXP r_key, SEXP r_value);
SEXP C_linkrs_reset_config_value(SEXP r_db, SEXP r_section, SEXP r_key);
SEXP C_linkrs_bulk_update_config(SEXP r_db, SEXP r_updates);
SEXP C_linkrs_overview(SEXP r_db);
SEXP C_linkrs_export_to_file(SEXP r_db, SEXP r_query, SEXP r_path, SEXP r_format);
SEXP C_linkrs_export_result_to_file(SEXP r_sess, SEXP r_res, SEXP r_path, SEXP r_format);
SEXP C_linkrs_kill_transaction(SEXP r_db, SEXP r_id);
SEXP C_linkrs_transaction_count(SEXP r_db);
SEXP C_linkrs_transaction_list(SEXP r_db);
SEXP C_linkrs_transaction_metrics(SEXP r_db);
SEXP C_linkrs_label_version_history(SEXP r_db, SEXP r_space, SEXP r_label, SEXP r_is_edge);
SEXP C_linkrs_applied_versions(SEXP r_db, SEXP r_space, SEXP r_label, SEXP r_is_edge);
SEXP C_linkrs_set_autocommit(SEXP r_sess, SEXP r_flag);
SEXP C_linkrs_get_autocommit(SEXP r_sess);
SEXP C_linkrs_busy_timeout(SEXP r_sess, SEXP r_ms);
SEXP C_linkrs_busy_timeout_get(SEXP r_sess);
SEXP C_linkrs_interrupt(SEXP r_sess);
SEXP C_linkrs_clear_interrupt(SEXP r_sess);
SEXP C_linkrs_is_interrupted(SEXP r_sess);
SEXP C_linkrs_changes(SEXP r_sess);
SEXP C_linkrs_total_changes(SEXP r_sess);
SEXP C_linkrs_last_insert_vertex_id(SEXP r_sess);
SEXP C_linkrs_last_insert_edge_id(SEXP r_sess);
SEXP C_linkrs_execute_named_params(SEXP r_sess, SEXP r_query, SEXP r_params);
SEXP C_linkrs_execute_with_variables(SEXP r_sess, SEXP r_query, SEXP r_params, SEXP r_vars);
SEXP C_linkrs_txn_begin_with_config(SEXP r_sess, SEXP r_config);
SEXP C_linkrs_txn_execute_named_params(SEXP r_txn, SEXP r_query, SEXP r_params);
SEXP C_linkrs_txn_execute_with_variables(SEXP r_txn, SEXP r_query, SEXP r_params, SEXP r_vars);
SEXP C_linkrs_txn_info(SEXP r_txn);
SEXP C_linkrs_txn_list_savepoints(SEXP r_txn);
SEXP C_linkrs_txn_find_savepoint(SEXP r_txn, SEXP r_name);
SEXP C_linkrs_column_type(SEXP r_res, SEXP r_index);
SEXP C_linkrs_column_types(SEXP r_res);
SEXP C_linkrs_execution_time_ms(SEXP r_res);
SEXP C_linkrs_rows_scanned(SEXP r_res);


SEXP C_linkrs_batch_create(SEXP r_sess, SEXP r_size);
SEXP C_linkrs_batch_free(SEXP r_batch);
SEXP C_linkrs_batch_add_vertex(SEXP r_batch, SEXP r_vid, SEXP r_tag);
SEXP C_linkrs_batch_add_vertices(SEXP r_batch, SEXP r_vids, SEXP r_tag);
SEXP C_linkrs_batch_add_edge(SEXP r_batch, SEXP r_src, SEXP r_dst, SEXP r_type);
SEXP C_linkrs_batch_add_edges(SEXP r_batch, SEXP r_srcs, SEXP r_dsts, SEXP r_type);
SEXP C_linkrs_batch_execute(SEXP r_batch);
SEXP C_linkrs_batch_vertices_inserted(SEXP r_batch);
SEXP C_linkrs_batch_edges_inserted(SEXP r_batch);
SEXP C_linkrs_batch_buffered_vertices(SEXP r_batch);
SEXP C_linkrs_batch_buffered_edges(SEXP r_batch);
SEXP C_linkrs_batch_result_json(SEXP r_batch);
SEXP C_linkrs_prepare(SEXP r_sess, SEXP r_sql);
SEXP C_linkrs_stmt_bind(SEXP r_stmt, SEXP r_name, SEXP r_value);
SEXP C_linkrs_stmt_bind_many(SEXP r_stmt, SEXP r_params);
SEXP C_linkrs_stmt_clear_bindings(SEXP r_stmt);
SEXP C_linkrs_stmt_reset(SEXP r_stmt);
SEXP C_linkrs_stmt_execute(SEXP r_stmt);
SEXP C_linkrs_stmt_execute_update(SEXP r_stmt);
SEXP C_linkrs_stmt_param_count(SEXP r_stmt);
SEXP C_linkrs_stmt_param_name(SEXP r_stmt, SEXP r_index);
SEXP C_linkrs_stmt_param_names(SEXP r_stmt);
SEXP C_linkrs_stmt_execute_repeated(SEXP r_stmt, SEXP r_batches);
SEXP C_linkrs_stmt_query(SEXP r_stmt);
SEXP C_linkrs_stmt_free(SEXP r_stmt);
SEXP C_linkrs_set_variable(SEXP r_sess, SEXP r_name, SEXP r_value);
SEXP C_linkrs_remove_variable(SEXP r_sess, SEXP r_name);
SEXP C_linkrs_get_variable(SEXP r_sess, SEXP r_name);
SEXP C_linkrs_variables_snapshot(SEXP r_sess);
SEXP C_linkrs_fulltext_search(SEXP r_sess, SEXP r_tag, SEXP r_field, SEXP r_query,
                              SEXP r_limit);
SEXP C_linkrs_hybrid_search(SEXP r_sess, SEXP r_tag, SEXP r_field, SEXP r_strategy,
                            SEXP r_alpha, SEXP r_rrf_k, SEXP r_per_branch, SEXP r_fused,
                            SEXP r_yield, SEXP r_query_text, SEXP r_vector);
SEXP C_linkrs_vector_create_index(SEXP r_sess, SEXP r_tag, SEXP r_field, SEXP r_size,
                                  SEXP r_distance);
SEXP C_linkrs_vector_drop_index(SEXP r_sess, SEXP r_tag, SEXP r_field);
SEXP C_linkrs_vector_search(SEXP r_sess, SEXP r_tag, SEXP r_field, SEXP r_vector,
                            SEXP r_limit, SEXP r_threshold);
SEXP C_linkrs_migration_plan_json(SEXP r_db, SEXP r_space, SEXP r_label, SEXP r_is_edge,
                                  SEXP r_from, SEXP r_to, SEXP r_expand);
SEXP C_linkrs_migration_execute(SEXP r_db, SEXP r_plan);
SEXP C_linkrs_migration_rollback(SEXP r_db, SEXP r_plan);

SEXP C_linkrs_libversion(void);
SEXP C_linkrs_cell_is_null(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_int(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_int_by_index(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_float(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_float_by_index(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_bool(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_bool_by_index(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_string(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_string_by_index(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_blob(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_get_blob_by_index(SEXP r_res, SEXP r_row, SEXP r_col);
SEXP C_linkrs_load_extension(SEXP r_sess, SEXP r_path);
SEXP C_linkrs_unload_extension(SEXP r_sess, SEXP r_name);
SEXP C_linkrs_reload_extension(SEXP r_sess, SEXP r_name);
SEXP C_linkrs_list_extensions(SEXP r_sess);
SEXP C_linkrs_install_extension(SEXP r_sess, SEXP r_source);
SEXP C_linkrs_busy_handler_create(SEXP r_timeout_ms);
SEXP C_linkrs_busy_handler_free(SEXP r_handler);
SEXP C_linkrs_busy_handler_handle(SEXP r_handler);
SEXP C_linkrs_busy_handler_is_timeout(SEXP r_handler);
SEXP C_linkrs_busy_handler_retry_count(SEXP r_handler);
SEXP C_linkrs_busy_handler_elapsed_ms(SEXP r_handler);
SEXP C_linkrs_busy_handler_reset(SEXP r_handler);
SEXP C_linkrs_create_function(SEXP r_sess, SEXP r_name, SEXP r_argc,
                              SEXP r_callback, SEXP r_destroy);
SEXP C_linkrs_create_aggregate(SEXP r_sess, SEXP r_name, SEXP r_argc,
                               SEXP r_step, SEXP r_final, SEXP r_destroy);
SEXP C_linkrs_delete_function(SEXP r_sess, SEXP r_name);
SEXP C_linkrs_set_trace(SEXP r_sess, SEXP r_callback);
SEXP C_linkrs_set_commit_hook(SEXP r_sess, SEXP r_callback);
SEXP C_linkrs_set_rollback_hook(SEXP r_sess, SEXP r_callback);
SEXP C_linkrs_set_update_hook(SEXP r_sess, SEXP r_callback);

static const R_CallMethodDef call_methods[] = {
    {"C_linkrs_open", (DL_FUNC) &C_linkrs_open, 1},
    {"C_linkrs_open_memory", (DL_FUNC) &C_linkrs_open_memory, 0},
    {"C_linkrs_open_with_config", (DL_FUNC) &C_linkrs_open_with_config, 1},
    {"C_linkrs_close", (DL_FUNC) &C_linkrs_close, 1},
    {"C_linkrs_errcode", (DL_FUNC) &C_linkrs_errcode, 1},
    {"C_linkrs_last_message", (DL_FUNC) &C_linkrs_last_message, 0},
    {"C_linkrs_config_new", (DL_FUNC) &C_linkrs_config_new, 0},
    {"C_linkrs_config_file", (DL_FUNC) &C_linkrs_config_file, 1},
    {"C_linkrs_config_memory", (DL_FUNC) &C_linkrs_config_memory, 0},
    {"C_linkrs_config_free", (DL_FUNC) &C_linkrs_config_free, 1},
    {"C_linkrs_session_create", (DL_FUNC) &C_linkrs_session_create, 1},
    {"C_linkrs_session_close", (DL_FUNC) &C_linkrs_session_close, 1},
    {"C_linkrs_use_space", (DL_FUNC) &C_linkrs_use_space, 2},
    {"C_linkrs_current_space", (DL_FUNC) &C_linkrs_current_space, 1},
    {"C_linkrs_statistics", (DL_FUNC) &C_linkrs_statistics, 1},
    {"C_linkrs_extended_errcode", (DL_FUNC) &C_linkrs_extended_errcode, 1},
    {"C_linkrs_error_offset", (DL_FUNC) &C_linkrs_error_offset, 1},
    {"C_linkrs_execute", (DL_FUNC) &C_linkrs_execute, 2},
    {"C_linkrs_execute_params", (DL_FUNC) &C_linkrs_execute_params, 3},
    {"C_linkrs_validate", (DL_FUNC) &C_linkrs_validate, 2},
    {"C_linkrs_explain", (DL_FUNC) &C_linkrs_explain, 2},
    {"C_linkrs_result_free", (DL_FUNC) &C_linkrs_result_free, 1},
    {"C_linkrs_column_count", (DL_FUNC) &C_linkrs_column_count, 1},
    {"C_linkrs_row_count", (DL_FUNC) &C_linkrs_row_count, 1},
    {"C_linkrs_column_names", (DL_FUNC) &C_linkrs_column_names, 1},
    {"C_linkrs_row_to_json", (DL_FUNC) &C_linkrs_row_to_json, 2},
    {"C_linkrs_result_to_json", (DL_FUNC) &C_linkrs_result_to_json, 1},
    {"C_linkrs_txn_begin", (DL_FUNC) &C_linkrs_txn_begin, 1},
    {"C_linkrs_txn_begin_readonly", (DL_FUNC) &C_linkrs_txn_begin_readonly, 1},
    {"C_linkrs_txn_execute", (DL_FUNC) &C_linkrs_txn_execute, 2},
    {"C_linkrs_txn_execute_params", (DL_FUNC) &C_linkrs_txn_execute_params, 3},
    {"C_linkrs_txn_commit", (DL_FUNC) &C_linkrs_txn_commit, 1},
    {"C_linkrs_txn_rollback", (DL_FUNC) &C_linkrs_txn_rollback, 1},
    {"C_linkrs_txn_free", (DL_FUNC) &C_linkrs_txn_free, 1},
    {"C_linkrs_txn_savepoint", (DL_FUNC) &C_linkrs_txn_savepoint, 2},
    {"C_linkrs_txn_release_savepoint", (DL_FUNC) &C_linkrs_txn_release_savepoint, 2},
    {"C_linkrs_txn_rollback_to_savepoint", (DL_FUNC) &C_linkrs_txn_rollback_to_savepoint, 2},
    {"C_linkrs_create_space", (DL_FUNC) &C_linkrs_create_space, 6},
    {"C_linkrs_drop_space", (DL_FUNC) &C_linkrs_drop_space, 2},
    {"C_linkrs_list_spaces", (DL_FUNC) &C_linkrs_list_spaces, 1},
    {"C_linkrs_get_space", (DL_FUNC) &C_linkrs_get_space, 2},
    {"C_linkrs_create_tag", (DL_FUNC) &C_linkrs_create_tag, 4},
    {"C_linkrs_drop_tag", (DL_FUNC) &C_linkrs_drop_tag, 3},
    {"C_linkrs_list_tags", (DL_FUNC) &C_linkrs_list_tags, 2},
    {"C_linkrs_get_tag", (DL_FUNC) &C_linkrs_get_tag, 3},
    {"C_linkrs_create_edge_type", (DL_FUNC) &C_linkrs_create_edge_type, 4},
    {"C_linkrs_drop_edge_type", (DL_FUNC) &C_linkrs_drop_edge_type, 3},
    {"C_linkrs_list_edge_types", (DL_FUNC) &C_linkrs_list_edge_types, 2},
    {"C_linkrs_get_edge_type", (DL_FUNC) &C_linkrs_get_edge_type, 3},
    {"C_linkrs_config_set_cache_size", (DL_FUNC) &C_linkrs_config_set_cache_size, 2},
    {"C_linkrs_config_set_timeout", (DL_FUNC) &C_linkrs_config_set_timeout, 2},
    {"C_linkrs_config_set_read_only", (DL_FUNC) &C_linkrs_config_set_read_only, 2},
    {"C_linkrs_config_set_create_if_missing", (DL_FUNC) &C_linkrs_config_set_create_if_missing, 2},
    {"C_linkrs_config_set_enable_wal", (DL_FUNC) &C_linkrs_config_set_enable_wal, 2},
    {"C_linkrs_config_set_checkpoint_on_close", (DL_FUNC) &C_linkrs_config_set_checkpoint_on_close, 2},
    {"C_linkrs_config_set_sync_mode", (DL_FUNC) &C_linkrs_config_set_sync_mode, 2},
    {"C_linkrs_config_set_vector_enabled", (DL_FUNC) &C_linkrs_config_set_vector_enabled, 2},
    {"C_linkrs_config_set_vector_local_dir", (DL_FUNC) &C_linkrs_config_set_vector_local_dir, 2},
    {"C_linkrs_config_set_vector_qdrant", (DL_FUNC) &C_linkrs_config_set_vector_qdrant, 2},
    {"C_linkrs_config_is_memory", (DL_FUNC) &C_linkrs_config_is_memory, 1},
    {"C_linkrs_config_get_path", (DL_FUNC) &C_linkrs_config_get_path, 1},
    {"C_linkrs_get_config_value", (DL_FUNC) &C_linkrs_get_config_value, 3},
    {"C_linkrs_update_config_value", (DL_FUNC) &C_linkrs_update_config_value, 4},
    {"C_linkrs_reset_config_value", (DL_FUNC) &C_linkrs_reset_config_value, 3},
    {"C_linkrs_bulk_update_config", (DL_FUNC) &C_linkrs_bulk_update_config, 2},
    {"C_linkrs_overview", (DL_FUNC) &C_linkrs_overview, 1},
    {"C_linkrs_export_to_file", (DL_FUNC) &C_linkrs_export_to_file, 4},
    {"C_linkrs_export_result_to_file", (DL_FUNC) &C_linkrs_export_result_to_file, 4},
    {"C_linkrs_kill_transaction", (DL_FUNC) &C_linkrs_kill_transaction, 2},
    {"C_linkrs_transaction_count", (DL_FUNC) &C_linkrs_transaction_count, 1},
    {"C_linkrs_transaction_list", (DL_FUNC) &C_linkrs_transaction_list, 1},
    {"C_linkrs_transaction_metrics", (DL_FUNC) &C_linkrs_transaction_metrics, 1},
    {"C_linkrs_label_version_history", (DL_FUNC) &C_linkrs_label_version_history, 4},
    {"C_linkrs_applied_versions", (DL_FUNC) &C_linkrs_applied_versions, 4},
    {"C_linkrs_set_autocommit", (DL_FUNC) &C_linkrs_set_autocommit, 2},
    {"C_linkrs_get_autocommit", (DL_FUNC) &C_linkrs_get_autocommit, 1},
    {"C_linkrs_busy_timeout", (DL_FUNC) &C_linkrs_busy_timeout, 2},
    {"C_linkrs_busy_timeout_get", (DL_FUNC) &C_linkrs_busy_timeout_get, 1},
    {"C_linkrs_interrupt", (DL_FUNC) &C_linkrs_interrupt, 1},
    {"C_linkrs_clear_interrupt", (DL_FUNC) &C_linkrs_clear_interrupt, 1},
    {"C_linkrs_is_interrupted", (DL_FUNC) &C_linkrs_is_interrupted, 1},
    {"C_linkrs_changes", (DL_FUNC) &C_linkrs_changes, 1},
    {"C_linkrs_total_changes", (DL_FUNC) &C_linkrs_total_changes, 1},
    {"C_linkrs_last_insert_vertex_id", (DL_FUNC) &C_linkrs_last_insert_vertex_id, 1},
    {"C_linkrs_last_insert_edge_id", (DL_FUNC) &C_linkrs_last_insert_edge_id, 1},
    {"C_linkrs_execute_named_params", (DL_FUNC) &C_linkrs_execute_named_params, 3},
    {"C_linkrs_execute_with_variables", (DL_FUNC) &C_linkrs_execute_with_variables, 4},
    {"C_linkrs_txn_begin_with_config", (DL_FUNC) &C_linkrs_txn_begin_with_config, 2},
    {"C_linkrs_txn_execute_named_params", (DL_FUNC) &C_linkrs_txn_execute_named_params, 3},
    {"C_linkrs_txn_execute_with_variables", (DL_FUNC) &C_linkrs_txn_execute_with_variables, 4},
    {"C_linkrs_txn_info", (DL_FUNC) &C_linkrs_txn_info, 1},
    {"C_linkrs_txn_list_savepoints", (DL_FUNC) &C_linkrs_txn_list_savepoints, 1},
    {"C_linkrs_txn_find_savepoint", (DL_FUNC) &C_linkrs_txn_find_savepoint, 2},
    {"C_linkrs_column_type", (DL_FUNC) &C_linkrs_column_type, 2},
    {"C_linkrs_column_types", (DL_FUNC) &C_linkrs_column_types, 1},
    {"C_linkrs_execution_time_ms", (DL_FUNC) &C_linkrs_execution_time_ms, 1},
    {"C_linkrs_rows_scanned", (DL_FUNC) &C_linkrs_rows_scanned, 1},
    {"C_linkrs_batch_create", (DL_FUNC) &C_linkrs_batch_create, 2},
    {"C_linkrs_batch_free", (DL_FUNC) &C_linkrs_batch_free, 1},
    {"C_linkrs_batch_add_vertex", (DL_FUNC) &C_linkrs_batch_add_vertex, 3},
    {"C_linkrs_batch_add_vertices", (DL_FUNC) &C_linkrs_batch_add_vertices, 3},
    {"C_linkrs_batch_add_edge", (DL_FUNC) &C_linkrs_batch_add_edge, 4},
    {"C_linkrs_batch_add_edges", (DL_FUNC) &C_linkrs_batch_add_edges, 4},
    {"C_linkrs_batch_execute", (DL_FUNC) &C_linkrs_batch_execute, 1},
    {"C_linkrs_batch_vertices_inserted", (DL_FUNC) &C_linkrs_batch_vertices_inserted, 1},
    {"C_linkrs_batch_edges_inserted", (DL_FUNC) &C_linkrs_batch_edges_inserted, 1},
    {"C_linkrs_batch_buffered_vertices", (DL_FUNC) &C_linkrs_batch_buffered_vertices, 1},
    {"C_linkrs_batch_buffered_edges", (DL_FUNC) &C_linkrs_batch_buffered_edges, 1},
    {"C_linkrs_batch_result_json", (DL_FUNC) &C_linkrs_batch_result_json, 1},
    {"C_linkrs_prepare", (DL_FUNC) &C_linkrs_prepare, 2},
    {"C_linkrs_stmt_bind", (DL_FUNC) &C_linkrs_stmt_bind, 3},
    {"C_linkrs_stmt_bind_many", (DL_FUNC) &C_linkrs_stmt_bind_many, 2},
    {"C_linkrs_stmt_clear_bindings", (DL_FUNC) &C_linkrs_stmt_clear_bindings, 1},
    {"C_linkrs_stmt_reset", (DL_FUNC) &C_linkrs_stmt_reset, 1},
    {"C_linkrs_stmt_execute", (DL_FUNC) &C_linkrs_stmt_execute, 1},
    {"C_linkrs_stmt_execute_update", (DL_FUNC) &C_linkrs_stmt_execute_update, 1},
    {"C_linkrs_stmt_param_count", (DL_FUNC) &C_linkrs_stmt_param_count, 1},
    {"C_linkrs_stmt_param_name", (DL_FUNC) &C_linkrs_stmt_param_name, 2},
    {"C_linkrs_stmt_param_names", (DL_FUNC) &C_linkrs_stmt_param_names, 1},
    {"C_linkrs_stmt_execute_repeated", (DL_FUNC) &C_linkrs_stmt_execute_repeated, 2},
    {"C_linkrs_stmt_query", (DL_FUNC) &C_linkrs_stmt_query, 1},
    {"C_linkrs_stmt_free", (DL_FUNC) &C_linkrs_stmt_free, 1},
    {"C_linkrs_set_variable", (DL_FUNC) &C_linkrs_set_variable, 3},
    {"C_linkrs_remove_variable", (DL_FUNC) &C_linkrs_remove_variable, 2},
    {"C_linkrs_get_variable", (DL_FUNC) &C_linkrs_get_variable, 2},
    {"C_linkrs_variables_snapshot", (DL_FUNC) &C_linkrs_variables_snapshot, 1},
    {"C_linkrs_fulltext_search", (DL_FUNC) &C_linkrs_fulltext_search, 5},
    {"C_linkrs_hybrid_search", (DL_FUNC) &C_linkrs_hybrid_search, 11},
    {"C_linkrs_vector_create_index", (DL_FUNC) &C_linkrs_vector_create_index, 5},
    {"C_linkrs_vector_drop_index", (DL_FUNC) &C_linkrs_vector_drop_index, 3},
    {"C_linkrs_vector_search", (DL_FUNC) &C_linkrs_vector_search, 6},
    {"C_linkrs_migration_plan_json", (DL_FUNC) &C_linkrs_migration_plan_json, 7},
    {"C_linkrs_migration_execute", (DL_FUNC) &C_linkrs_migration_execute, 2},
    {"C_linkrs_migration_rollback", (DL_FUNC) &C_linkrs_migration_rollback, 2},
    {"C_linkrs_libversion", (DL_FUNC) &C_linkrs_libversion, 0},
    {"C_linkrs_cell_is_null", (DL_FUNC) &C_linkrs_cell_is_null, 3},
    {"C_linkrs_get_int", (DL_FUNC) &C_linkrs_get_int, 3},
    {"C_linkrs_get_int_by_index", (DL_FUNC) &C_linkrs_get_int_by_index, 3},
    {"C_linkrs_get_float", (DL_FUNC) &C_linkrs_get_float, 3},
    {"C_linkrs_get_float_by_index", (DL_FUNC) &C_linkrs_get_float_by_index, 3},
    {"C_linkrs_get_bool", (DL_FUNC) &C_linkrs_get_bool, 3},
    {"C_linkrs_get_bool_by_index", (DL_FUNC) &C_linkrs_get_bool_by_index, 3},
    {"C_linkrs_get_string", (DL_FUNC) &C_linkrs_get_string, 3},
    {"C_linkrs_get_string_by_index", (DL_FUNC) &C_linkrs_get_string_by_index, 3},
    {"C_linkrs_get_blob", (DL_FUNC) &C_linkrs_get_blob, 3},
    {"C_linkrs_get_blob_by_index", (DL_FUNC) &C_linkrs_get_blob_by_index, 3},
    {"C_linkrs_load_extension", (DL_FUNC) &C_linkrs_load_extension, 2},
    {"C_linkrs_unload_extension", (DL_FUNC) &C_linkrs_unload_extension, 2},
    {"C_linkrs_reload_extension", (DL_FUNC) &C_linkrs_reload_extension, 2},
    {"C_linkrs_list_extensions", (DL_FUNC) &C_linkrs_list_extensions, 1},
    {"C_linkrs_install_extension", (DL_FUNC) &C_linkrs_install_extension, 2},
    {"C_linkrs_busy_handler_create", (DL_FUNC) &C_linkrs_busy_handler_create, 1},
    {"C_linkrs_busy_handler_free", (DL_FUNC) &C_linkrs_busy_handler_free, 1},
    {"C_linkrs_busy_handler_handle", (DL_FUNC) &C_linkrs_busy_handler_handle, 1},
    {"C_linkrs_busy_handler_is_timeout", (DL_FUNC) &C_linkrs_busy_handler_is_timeout, 1},
    {"C_linkrs_busy_handler_retry_count", (DL_FUNC) &C_linkrs_busy_handler_retry_count, 1},
    {"C_linkrs_busy_handler_elapsed_ms", (DL_FUNC) &C_linkrs_busy_handler_elapsed_ms, 1},
    {"C_linkrs_busy_handler_reset", (DL_FUNC) &C_linkrs_busy_handler_reset, 1},
    {"C_linkrs_create_function", (DL_FUNC) &C_linkrs_create_function, 5},
    {"C_linkrs_create_aggregate", (DL_FUNC) &C_linkrs_create_aggregate, 6},
    {"C_linkrs_delete_function", (DL_FUNC) &C_linkrs_delete_function, 2},
    {"C_linkrs_set_trace", (DL_FUNC) &C_linkrs_set_trace, 2},
    {"C_linkrs_set_commit_hook", (DL_FUNC) &C_linkrs_set_commit_hook, 2},
    {"C_linkrs_set_rollback_hook", (DL_FUNC) &C_linkrs_set_rollback_hook, 2},
    {"C_linkrs_set_update_hook", (DL_FUNC) &C_linkrs_set_update_hook, 2},
    {NULL, NULL, 0}
};

void linkrs_init_tags(void);

void R_init_linkrs(DllInfo *dll) {
    linkrs_init_tags();
    R_registerRoutines(dll, NULL, call_methods, NULL, NULL);
    R_useDynamicSymbols(dll, FALSE);
}
