"""Native library loading and raw C signature declarations."""

import ctypes
import os
from pathlib import Path

from . import errors


def _candidate_paths():
    explicit = os.environ.get("LINKRS_LIB")
    if explicit:
        yield Path(explicit)
    here = Path(__file__).resolve()
    for profile in ("debug", "release"):
        yield here.parents[3] / "target" / profile / "liblinkrs.so"
        yield here.parents[3] / "target" / profile / "liblinkrs.dylib"
        yield here.parents[3] / "target" / profile / "linkrs.dll"


def load_library():
    """Locate and return the compiled liblinkrs shared library."""
    tried = []
    for path in _candidate_paths():
        if path is not None and path.exists():
            return ctypes.CDLL(str(path))
        tried.append(str(path))
    raise errors.LinkrsError(
        "liblinkrs not found; set LINKRS_LIB or run cargo build --features c_api. "
        f"Tried: {', '.join(tried)}"
    )


_lib = load_library()

_c_str = ctypes.c_char_p
_c_out_str = ctypes.POINTER(ctypes.c_void_p)
_db_p = ctypes.c_void_p
_session_p = ctypes.c_void_p
_txn_p = ctypes.c_void_p
_result_p = ctypes.c_void_p
_config_p = ctypes.c_void_p
_batch_p = ctypes.c_void_p
_stmt_p = ctypes.c_void_p
_busy_handler_p = ctypes.c_void_p


class LinkrsMigrationReport(ctypes.Structure):
    _fields_ = [
        ("success", ctypes.c_uint8),
        ("steps_completed", ctypes.c_uint64),
        ("rows_migrated", ctypes.c_uint64),
        ("errors_json", ctypes.c_void_p),
    ]


_report_p = ctypes.POINTER(LinkrsMigrationReport)


class LinkrsString(ctypes.Structure):
    _fields_ = [("data", _c_str), ("len", ctypes.c_size_t)]


class LinkrsBlob(ctypes.Structure):
    _fields_ = [("data", ctypes.c_void_p), ("len", ctypes.c_size_t)]


class LinkrsValueData(ctypes.Union):
    _fields_ = [
        ("boolean", ctypes.c_bool),
        ("integer", ctypes.c_int64),
        ("floating", ctypes.c_double),
        ("string", LinkrsString),
        ("blob", LinkrsBlob),
        ("ptr", ctypes.c_void_p),
    ]


class LinkrsValue(ctypes.Structure):
    _fields_ = [("type_", ctypes.c_int), ("data", LinkrsValueData)]


class LinkrsSessionStatistics(ctypes.Structure):
    _fields_ = [
        ("last_changes", ctypes.c_uint64),
        ("total_changes", ctypes.c_uint64),
        ("last_insert_vertex_id", ctypes.c_uint64),
        ("last_insert_edge_id", ctypes.c_uint64),
    ]


def _sig(name, argtypes, restype):
    fn = getattr(_lib, name)
    fn.argtypes = argtypes
    fn.restype = restype


_sig("linkrs_open", [_c_str, ctypes.POINTER(_db_p)], ctypes.c_int)
_sig("linkrs_open_memory", [ctypes.POINTER(_db_p)], ctypes.c_int)
_sig("linkrs_open_with_config", [_config_p, ctypes.POINTER(_db_p)], ctypes.c_int)
_sig("linkrs_close", [_db_p], ctypes.c_int)
_sig("linkrs_errcode", [_db_p], ctypes.c_int)
_sig("linkrs_errmsg", [ctypes.c_char_p, ctypes.c_size_t], ctypes.c_int32)
_sig("linkrs_errstr", [ctypes.c_int32], ctypes.c_char_p)
_sig("linkrs_free_string", [ctypes.c_void_p], None)
_sig("linkrs_free", [ctypes.c_void_p], None)
_sig("linkrs_libversion", [], ctypes.c_char_p)

_sig("linkrs_config_new", [], _config_p)
_sig("linkrs_config_file", [_c_str], _config_p)
_sig("linkrs_config_memory", [], _config_p)
_sig("linkrs_config_free", [_config_p], ctypes.c_int)
_sig("linkrs_config_set_cache_size", [_config_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_config_set_timeout", [_config_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_config_set_read_only", [_config_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_config_set_create_if_missing", [_config_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_config_set_enable_wal", [_config_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_config_set_checkpoint_on_close", [_config_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_config_set_sync_mode", [_config_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_config_set_vector_enabled", [_config_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_config_set_vector_local_dir", [_config_p, _c_str], ctypes.c_int)
_sig("linkrs_config_set_vector_qdrant", [_config_p, _c_str], ctypes.c_int)
_sig("linkrs_config_is_memory", [_config_p], ctypes.c_int)
_sig("linkrs_config_get_path", [_config_p], ctypes.c_void_p)
_sig("linkrs_config_get_value", [_db_p, _c_str, _c_str], ctypes.c_void_p)
_sig("linkrs_config_update_value", [_db_p, _c_str, _c_str, _c_str], ctypes.c_int)
_sig("linkrs_config_reset_value", [_db_p, _c_str, _c_str], ctypes.c_int)
_sig("linkrs_config_bulk_update", [_db_p, _c_str], ctypes.c_int)

_sig("linkrs_session_create", [_db_p, ctypes.POINTER(_session_p)], ctypes.c_int)
_sig("linkrs_session_close", [_session_p], ctypes.c_int)
_sig("linkrs_session_use_space", [_session_p, _c_str], ctypes.c_int)
_sig("linkrs_session_current_space", [_session_p], ctypes.c_void_p)
_sig("linkrs_session_set_autocommit", [_session_p, ctypes.c_bool], ctypes.c_int)
_sig("linkrs_session_get_autocommit", [_session_p], ctypes.c_bool)
_sig("linkrs_busy_timeout", [_session_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_busy_timeout_get", [_session_p], ctypes.c_int)
_sig("linkrs_connection_interrupt", [_session_p], ctypes.c_int)
_sig("linkrs_connection_clear_interrupt", [_session_p], ctypes.c_int)
_sig("linkrs_connection_is_interrupted", [_session_p], ctypes.c_int)
_sig("linkrs_session_changes", [_session_p], ctypes.c_uint64)
_sig("linkrs_session_total_changes", [_session_p], ctypes.c_uint64)
_sig(
    "linkrs_session_last_insert_vertex_id",
    [_session_p, ctypes.POINTER(ctypes.c_uint64)],
    ctypes.c_int,
)
_sig(
    "linkrs_session_last_insert_edge_id",
    [_session_p, ctypes.POINTER(ctypes.c_uint64)],
    ctypes.c_int,
)
_sig(
    "linkrs_session_get_statistics",
    [_session_p, ctypes.POINTER(LinkrsSessionStatistics)],
    ctypes.c_int,
)
_sig("linkrs_error_offset", [_session_p], ctypes.c_int)
_sig("linkrs_extended_errcode", [_session_p], ctypes.c_int)

_sig("linkrs_execute", [_session_p, _c_str, ctypes.POINTER(_result_p)], ctypes.c_int)
_sig(
    "linkrs_execute_params",
    [_session_p, _c_str, ctypes.POINTER(LinkrsValue), ctypes.c_size_t,
     ctypes.POINTER(_result_p)],
    ctypes.c_int,
)
_sig(
    "linkrs_execute_with_variables",
    [
        _session_p, _c_str,
        ctypes.POINTER(ctypes.c_char_p), ctypes.POINTER(LinkrsValue), ctypes.c_size_t,
        ctypes.POINTER(ctypes.c_char_p), ctypes.POINTER(LinkrsValue), ctypes.c_size_t,
        ctypes.POINTER(_result_p),
    ],
    ctypes.c_int,
)
_sig(
    "linkrs_execute_named_params",
    [
        _session_p, _c_str, ctypes.POINTER(ctypes.c_char_p),
        ctypes.POINTER(LinkrsValue), ctypes.c_size_t, ctypes.POINTER(_result_p),
    ],
    ctypes.c_int,
)
_sig("linkrs_export_to_file", [_db_p, _c_str, _c_str, ctypes.c_int, ctypes.POINTER(ctypes.c_uint64)], ctypes.c_int)
_sig("linkrs_export_result_to_file", [_session_p, _result_p, _c_str, ctypes.c_int, ctypes.POINTER(ctypes.c_uint64)], ctypes.c_int)
_sig("linkrs_validate_query", [_session_p, _c_str], ctypes.c_int)
_sig("linkrs_explain_query", [_session_p, _c_str, ctypes.POINTER(_result_p)], ctypes.c_int)

_sig("linkrs_result_free", [_result_p], ctypes.c_int)
_sig("linkrs_column_count", [_result_p], ctypes.c_int)
_sig("linkrs_row_count", [_result_p], ctypes.c_int)
_sig("linkrs_column_name", [_result_p, ctypes.c_int], ctypes.c_void_p)
_sig("linkrs_column_type", [_result_p, ctypes.c_int], ctypes.c_int)
_sig("linkrs_result_execution_time_ms", [_result_p, ctypes.POINTER(ctypes.c_uint64)], ctypes.c_int)
_sig("linkrs_result_rows_scanned", [_result_p, ctypes.POINTER(ctypes.c_uint64)], ctypes.c_int)
_sig("linkrs_row_to_json", [_result_p, ctypes.c_int, _c_out_str], ctypes.c_int)
_sig("linkrs_result_to_json", [_result_p, _c_out_str], ctypes.c_int)
_sig("linkrs_cell_is_null", [_result_p, ctypes.c_int, ctypes.c_int], ctypes.c_int)
_sig(
    "linkrs_get_int",
    [_result_p, ctypes.c_int, _c_str, ctypes.POINTER(ctypes.c_int64)],
    ctypes.c_int,
)
_sig(
    "linkrs_get_int_by_index",
    [_result_p, ctypes.c_int, ctypes.c_int, ctypes.POINTER(ctypes.c_int64)],
    ctypes.c_int,
)
_sig(
    "linkrs_get_float",
    [_result_p, ctypes.c_int, _c_str, ctypes.POINTER(ctypes.c_double)],
    ctypes.c_int,
)
_sig(
    "linkrs_get_float_by_index",
    [_result_p, ctypes.c_int, ctypes.c_int, ctypes.POINTER(ctypes.c_double)],
    ctypes.c_int,
)
_sig(
    "linkrs_get_bool",
    [_result_p, ctypes.c_int, _c_str, ctypes.POINTER(ctypes.c_bool)],
    ctypes.c_int,
)
_sig(
    "linkrs_get_bool_by_index",
    [_result_p, ctypes.c_int, ctypes.c_int, ctypes.POINTER(ctypes.c_bool)],
    ctypes.c_int,
)
_sig(
    "linkrs_get_string",
    [_result_p, ctypes.c_int, _c_str, ctypes.POINTER(ctypes.c_int)],
    ctypes.c_void_p,
)
_sig(
    "linkrs_get_string_by_index",
    [_result_p, ctypes.c_int, ctypes.c_int, ctypes.POINTER(ctypes.c_int)],
    ctypes.c_void_p,
)
_sig(
    "linkrs_get_blob",
    [_result_p, ctypes.c_int, _c_str, ctypes.POINTER(ctypes.c_int)],
    ctypes.c_void_p,
)
_sig(
    "linkrs_get_blob_by_index",
    [_result_p, ctypes.c_int, ctypes.c_int, ctypes.POINTER(ctypes.c_int)],
    ctypes.c_void_p,
)

_sig("linkrs_txn_begin", [_session_p, ctypes.POINTER(_txn_p)], ctypes.c_int)
_sig("linkrs_txn_begin_readonly", [_session_p, ctypes.POINTER(_txn_p)], ctypes.c_int)
_sig("linkrs_txn_begin_with_config", [_session_p, _c_str, ctypes.POINTER(_txn_p)], ctypes.c_int)
_sig("linkrs_txn_execute", [_txn_p, _c_str, ctypes.POINTER(_result_p)], ctypes.c_int)
_sig(
    "linkrs_txn_execute_params",
    [_txn_p, _c_str, ctypes.POINTER(LinkrsValue), ctypes.c_size_t,
     ctypes.POINTER(_result_p)],
    ctypes.c_int,
)
_sig(
    "linkrs_txn_execute_named_params",
    [
        _txn_p, _c_str, ctypes.POINTER(ctypes.c_char_p),
        ctypes.POINTER(LinkrsValue), ctypes.c_size_t, ctypes.POINTER(_result_p),
    ],
    ctypes.c_int,
)
_sig(
    "linkrs_txn_execute_with_variables",
    [
        _txn_p, _c_str,
        ctypes.POINTER(ctypes.c_char_p), ctypes.POINTER(LinkrsValue), ctypes.c_size_t,
        ctypes.POINTER(ctypes.c_char_p), ctypes.POINTER(LinkrsValue), ctypes.c_size_t,
        ctypes.POINTER(_result_p),
    ],
    ctypes.c_int,
)
_sig("linkrs_txn_commit", [_txn_p], ctypes.c_int)
_sig("linkrs_txn_rollback", [_txn_p], ctypes.c_int)
_sig("linkrs_txn_free", [_txn_p], None)
_sig("linkrs_txn_savepoint", [_txn_p, _c_str], ctypes.c_int64)
_sig("linkrs_txn_release_savepoint", [_txn_p, ctypes.c_int64], ctypes.c_int)
_sig("linkrs_txn_rollback_to_savepoint", [_txn_p, ctypes.c_int64], ctypes.c_int)
_sig("linkrs_txn_info", [_txn_p, _c_out_str], ctypes.c_int)
_sig("linkrs_txn_list_savepoints", [_txn_p, _c_out_str], ctypes.c_int)
_sig("linkrs_txn_find_savepoint", [_txn_p, _c_str], ctypes.c_int64)

_sig("linkrs_database_overview", [_db_p], ctypes.c_void_p)
_sig("linkrs_kill_transaction", [_db_p, ctypes.c_uint64], ctypes.c_int)
_sig("linkrs_transaction_list", [_db_p], ctypes.c_void_p)
_sig("linkrs_transaction_count", [_db_p], ctypes.c_int)
_sig("linkrs_transaction_metrics", [_db_p], ctypes.c_void_p)
_sig("linkrs_label_version_history", [_db_p, _c_str, _c_str, ctypes.c_int], ctypes.c_void_p)
_sig("linkrs_applied_versions", [_db_p, _c_str, _c_str, ctypes.c_int], ctypes.c_void_p)

_sig(
    "linkrs_create_space",
    [_db_p, _c_str, ctypes.c_int, ctypes.c_int, _c_str, _c_str],
    ctypes.c_int,
)
_sig("linkrs_drop_space", [_db_p, _c_str], ctypes.c_int)
_sig("linkrs_list_spaces", [_db_p], ctypes.c_void_p)
_sig("linkrs_get_space", [_db_p, _c_str], ctypes.c_void_p)
_sig("linkrs_create_tag", [_db_p, _c_str, _c_str, _c_str], ctypes.c_int)
_sig("linkrs_drop_tag", [_db_p, _c_str, _c_str], ctypes.c_int)
_sig("linkrs_list_tags", [_db_p, _c_str], ctypes.c_void_p)
_sig("linkrs_get_tag", [_db_p, _c_str, _c_str], ctypes.c_void_p)
_sig("linkrs_create_edge_type", [_db_p, _c_str, _c_str, _c_str], ctypes.c_int)
_sig("linkrs_drop_edge_type", [_db_p, _c_str, _c_str], ctypes.c_int)
_sig("linkrs_list_edge_types", [_db_p, _c_str], ctypes.c_void_p)
_sig("linkrs_get_edge_type", [_db_p, _c_str, _c_str], ctypes.c_void_p)

_sig(
    "linkrs_batch_inserter_create",
    [_session_p, ctypes.c_int, ctypes.POINTER(_batch_p)],
    ctypes.c_int,
)
_sig("linkrs_batch_free", [_batch_p], ctypes.c_int)
_sig(
    "linkrs_batch_add_vertex",
    [_batch_p, ctypes.POINTER(LinkrsValue), _c_str],
    ctypes.c_int,
)
_sig(
    "linkrs_batch_add_edge",
    [_batch_p, ctypes.POINTER(LinkrsValue), ctypes.POINTER(LinkrsValue), _c_str],
    ctypes.c_int,
)
_sig("linkrs_batch_execute", [_batch_p], ctypes.c_int)
_sig(
    "linkrs_batch_vertices_inserted",
    [_batch_p, ctypes.POINTER(ctypes.c_int)],
    ctypes.c_int,
)
_sig(
    "linkrs_batch_edges_inserted",
    [_batch_p, ctypes.POINTER(ctypes.c_int)],
    ctypes.c_int,
)
_sig("linkrs_batch_buffered_vertices", [_batch_p], ctypes.c_int)
_sig("linkrs_batch_buffered_edges", [_batch_p], ctypes.c_int)
_sig(
    "linkrs_batch_add_vertices",
    [_batch_p, ctypes.POINTER(LinkrsValue), ctypes.c_size_t, _c_str],
    ctypes.c_int,
)
_sig(
    "linkrs_batch_add_edges",
    [
        _batch_p, ctypes.POINTER(LinkrsValue), ctypes.POINTER(LinkrsValue),
        ctypes.c_size_t, _c_str,
    ],
    ctypes.c_int,
)
_sig("linkrs_batch_result_json", [_batch_p, _c_out_str], ctypes.c_int)

_sig("linkrs_prepare", [_session_p, _c_str, ctypes.POINTER(_stmt_p)], ctypes.c_int)
_sig(
    "linkrs_stmt_bind",
    [_stmt_p, _c_str, ctypes.POINTER(LinkrsValue)],
    ctypes.c_int,
)
_sig("linkrs_stmt_clear_bindings", [_stmt_p], ctypes.c_int)
_sig("linkrs_stmt_reset", [_stmt_p], ctypes.c_int)
_sig(
    "linkrs_stmt_execute",
    [_stmt_p, ctypes.POINTER(_result_p)],
    ctypes.c_int,
)
_sig(
    "linkrs_stmt_execute_update",
    [_stmt_p, ctypes.POINTER(ctypes.c_uint64)],
    ctypes.c_int,
)
_sig(
    "linkrs_stmt_param_count",
    [_stmt_p, ctypes.POINTER(ctypes.c_int)],
    ctypes.c_int,
)
_sig("linkrs_stmt_param_name", [_stmt_p, ctypes.c_int], ctypes.c_void_p)
_sig(
    "linkrs_stmt_execute_repeated",
    [_stmt_p, _c_str, ctypes.POINTER(ctypes.c_uint64)],
    ctypes.c_int,
)
_sig(
    "linkrs_stmt_bind_many",
    [
        _stmt_p, ctypes.POINTER(ctypes.c_char_p), ctypes.POINTER(LinkrsValue),
        ctypes.c_size_t,
    ],
    ctypes.c_int,
)
_sig("linkrs_stmt_query", [_stmt_p], ctypes.c_void_p)
_sig("linkrs_stmt_free", [_stmt_p], None)

_sig("linkrs_load_extension", [_session_p, _c_str], ctypes.c_int)
_sig("linkrs_unload_extension", [_session_p, _c_str], ctypes.c_int)
_sig(
    "linkrs_reload_extension",
    [_session_p, _c_str, ctypes.POINTER(ctypes.c_int)],
    ctypes.c_int,
)
_sig("linkrs_list_extensions", [_session_p, _c_out_str], ctypes.c_int)
_sig("linkrs_install_extension", [_session_p, _c_str, _c_out_str], ctypes.c_int)

_sig("linkrs_busy_handler_create", [ctypes.c_int], _busy_handler_p)
_sig("linkrs_busy_handler_free", [_busy_handler_p], ctypes.c_int)
_sig("linkrs_busy_handler_handle", [_busy_handler_p], ctypes.c_int)
_sig("linkrs_busy_handler_is_timeout", [_busy_handler_p], ctypes.c_int)
_sig("linkrs_busy_handler_retry_count", [_busy_handler_p], ctypes.c_uint32)
_sig("linkrs_busy_handler_elapsed_ms", [_busy_handler_p], ctypes.c_uint64)
_sig("linkrs_busy_handler_reset", [_busy_handler_p], ctypes.c_int)

_sig(
    "linkrs_session_set_variable",
    [_session_p, _c_str, ctypes.POINTER(LinkrsValue)],
    ctypes.c_int,
)
_sig("linkrs_session_remove_variable", [_session_p, _c_str], ctypes.c_int)
_sig(
    "linkrs_session_get_variable",
    [_session_p, _c_str, _c_out_str],
    ctypes.c_int,
)
_sig("linkrs_session_variables_snapshot", [_session_p], ctypes.c_void_p)

_sig(
    "linkrs_fulltext_search",
    [_session_p, _c_str, _c_str, _c_str, ctypes.c_uint64, _c_out_str],
    ctypes.c_int,
)
_sig(
    "linkrs_hybrid_search",
    [
        _session_p, _c_str, _c_str, _c_str, ctypes.c_float, ctypes.c_uint32,
        ctypes.c_uint64, ctypes.c_uint64, _c_str, _c_str, _c_str, _c_out_str,
    ],
    ctypes.c_int,
)
_sig(
    "linkrs_vector_create_index",
    [_session_p, _c_str, _c_str, ctypes.c_uint64, _c_str, _c_out_str],
    ctypes.c_int,
)
_sig(
    "linkrs_vector_drop_index",
    [_session_p, _c_str, _c_str],
    ctypes.c_int,
)
_sig(
    "linkrs_vector_search",
    [
        _session_p, _c_str, _c_str, _c_str, ctypes.c_uint64, ctypes.c_float,
        _c_out_str,
    ],
    ctypes.c_int,
)

_sig(
    "linkrs_migration_plan_json",
    [
        _db_p, _c_str, _c_str, ctypes.c_int, ctypes.c_uint64, ctypes.c_uint64,
        ctypes.c_int,
    ],
    ctypes.c_void_p,
)
_sig("linkrs_migration_execute", [_db_p, _c_str], _report_p)
_sig("linkrs_migration_rollback", [_db_p, _c_str], _report_p)
_sig("linkrs_migration_report_free", [_report_p], None)


_scalar_callback_t = ctypes.CFUNCTYPE(
    None, ctypes.c_void_p, ctypes.c_int, ctypes.POINTER(LinkrsValue)
)
_aggregate_step_callback_t = ctypes.CFUNCTYPE(
    None, ctypes.c_void_p, ctypes.c_int, ctypes.POINTER(LinkrsValue)
)
_aggregate_final_callback_t = ctypes.CFUNCTYPE(None, ctypes.c_void_p)
_function_destroy_callback_t = ctypes.CFUNCTYPE(None, ctypes.c_void_p)
_trace_callback_t = ctypes.CFUNCTYPE(None, ctypes.c_char_p, ctypes.c_void_p)
_commit_hook_callback_t = ctypes.CFUNCTYPE(ctypes.c_int, ctypes.c_void_p)
_rollback_hook_callback_t = ctypes.CFUNCTYPE(None, ctypes.c_void_p)
_update_hook_callback_t = ctypes.CFUNCTYPE(
    None, ctypes.c_void_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_char_p, ctypes.c_int64
)

_sig(
    "linkrs_create_function",
    [
        _session_p, _c_str, ctypes.c_int, ctypes.c_void_p, _scalar_callback_t,
        _function_destroy_callback_t,
    ],
    ctypes.c_int,
)
_sig(
    "linkrs_create_aggregate",
    [
        _session_p, _c_str, ctypes.c_int, ctypes.c_void_p,
        _aggregate_step_callback_t, _aggregate_final_callback_t,
        _function_destroy_callback_t,
    ],
    ctypes.c_int,
)
_sig("linkrs_delete_function", [_session_p, _c_str], ctypes.c_int)
_sig(
    "linkrs_context_set_result",
    [ctypes.c_void_p, ctypes.POINTER(LinkrsValue)],
    ctypes.c_int,
)
_sig("linkrs_context_result_type", [ctypes.c_void_p], ctypes.c_int)
_sig("linkrs_context_set_error", [ctypes.c_void_p, _c_str], ctypes.c_int)
_sig(
    "linkrs_context_get_arg",
    [ctypes.c_void_p, ctypes.c_int],
    ctypes.POINTER(LinkrsValue),
)
_sig("linkrs_context_arg_count", [ctypes.c_void_p], ctypes.c_int)
_sig("linkrs_context_user_data", [ctypes.c_void_p], ctypes.c_void_p)

_sig("linkrs_trace", [_session_p, _trace_callback_t, ctypes.c_void_p], ctypes.c_int)
_sig(
    "linkrs_commit_hook",
    [_session_p, _commit_hook_callback_t, ctypes.c_void_p],
    ctypes.c_void_p,
)
_sig(
    "linkrs_rollback_hook",
    [_session_p, _rollback_hook_callback_t, ctypes.c_void_p],
    ctypes.c_void_p,
)
_sig(
    "linkrs_update_hook",
    [_session_p, _update_hook_callback_t, ctypes.c_void_p],
    ctypes.c_void_p,
)


def lib():
    """Return the configured native library handle."""
    return _lib
