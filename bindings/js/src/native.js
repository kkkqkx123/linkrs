import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { LinkrsError } from "./errors.js";

let ffi;
let dlopen;
try {
  const nodeFfi = await import("node:ffi");
  ffi = nodeFfi.default ?? nodeFfi;
  dlopen = nodeFfi.dlopen ?? ffi.dlopen;
  if (typeof dlopen !== "function") {
    throw new Error("node:ffi does not export dlopen");
  }
} catch (error) {
  throw new LinkrsError(
    `node:ffi is unavailable (${error?.message ?? error}); this binding requires a Node.js runtime with the experimental node:ffi module and callback pointer support`,
    0,
  );
}

function* candidatePaths() {
  const explicit = process.env.LINKRS_LIB;
  if (explicit) {
    yield explicit;
  }
  const here = path.dirname(fileURLToPath(import.meta.url));
  const root = path.resolve(here, "..", "..", "..");
  for (const profile of ["debug", "release"]) {
    yield path.join(root, "target", profile, "liblinkrs.so");
    yield path.join(root, "target", profile, "liblinkrs.dylib");
    yield path.join(root, "target", profile, "linkrs.dll");
  }
}

const DEFINITIONS = {
  linkrs_open: { arguments: ["string", "pointer"], return: "int32" },
  linkrs_open_memory: { arguments: ["pointer"], return: "int32" },
  linkrs_open_with_config: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_close: { arguments: ["pointer"], return: "int32" },
  linkrs_errcode: { arguments: ["pointer"], return: "int32" },
  linkrs_errmsg: { arguments: ["pointer", "uint64"], return: "int32" },
  linkrs_errstr: { arguments: ["int32"], return: "string" },
  linkrs_free_string: { arguments: ["pointer"], return: "void" },
  linkrs_libversion: { arguments: [], return: "string" },
  linkrs_config_new: { arguments: [], return: "pointer" },
  linkrs_config_file: { arguments: ["string"], return: "pointer" },
  linkrs_config_memory: { arguments: [], return: "pointer" },
  linkrs_config_free: { arguments: ["pointer"], return: "int32" },
  linkrs_config_set_cache_size: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_config_set_timeout: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_config_set_read_only: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_config_set_create_if_missing: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_config_set_enable_wal: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_config_set_checkpoint_on_close: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_config_set_sync_mode: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_config_set_vector_enabled: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_config_set_vector_local_dir: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_config_set_vector_qdrant: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_config_is_memory: { arguments: ["pointer"], return: "int32" },
  linkrs_config_get_path: { arguments: ["pointer"], return: "pointer" },
  linkrs_config_get_value: {
    arguments: ["pointer", "string", "string"],
    return: "pointer",
  },
  linkrs_config_update_value: {
    arguments: ["pointer", "string", "string", "string"],
    return: "int32",
  },
  linkrs_config_reset_value: {
    arguments: ["pointer", "string", "string"],
    return: "int32",
  },
  linkrs_config_bulk_update: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_session_create: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_session_close: { arguments: ["pointer"], return: "int32" },
  linkrs_session_use_space: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_session_current_space: { arguments: ["pointer"], return: "pointer" },
  linkrs_session_set_autocommit: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_session_get_autocommit: { arguments: ["pointer"], return: "int32" },
  linkrs_busy_timeout: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_busy_timeout_get: { arguments: ["pointer"], return: "int32" },
  linkrs_connection_interrupt: { arguments: ["pointer"], return: "int32" },
  linkrs_connection_clear_interrupt: { arguments: ["pointer"], return: "int32" },
  linkrs_connection_is_interrupted: { arguments: ["pointer"], return: "int32" },
  linkrs_session_changes: { arguments: ["pointer"], return: "uint64" },
  linkrs_session_total_changes: { arguments: ["pointer"], return: "uint64" },
  linkrs_session_last_insert_vertex_id: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_session_last_insert_edge_id: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_session_get_statistics: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_error_offset: { arguments: ["pointer"], return: "int32" },
  linkrs_extended_errcode: { arguments: ["pointer"], return: "int32" },
  linkrs_execute: { arguments: ["pointer", "string", "pointer"], return: "int32" },
  linkrs_execute_params: {
    arguments: ["pointer", "string", "pointer", "uint64", "pointer"],
    return: "int32",
  },
  linkrs_execute_named_params: {
    arguments: ["pointer", "string", "pointer", "pointer", "uint64", "pointer"],
    return: "int32",
  },
  linkrs_execute_with_variables: {
    arguments: [
      "pointer", "string", "pointer", "pointer", "uint64",
      "pointer", "pointer", "uint64", "pointer",
    ],
    return: "int32",
  },
  linkrs_validate_query: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_explain_query: { arguments: ["pointer", "string", "pointer"], return: "int32" },
  linkrs_result_free: { arguments: ["pointer"], return: "int32" },
  linkrs_column_count: { arguments: ["pointer"], return: "int32" },
  linkrs_row_count: { arguments: ["pointer"], return: "int32" },
  linkrs_column_name: { arguments: ["pointer", "int32"], return: "pointer" },
  linkrs_column_type: { arguments: ["pointer", "int32"], return: "int32" },
  linkrs_result_execution_time_ms: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_result_rows_scanned: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_row_to_json: { arguments: ["pointer", "int32", "pointer"], return: "int32" },
  linkrs_result_to_json: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_cell_is_null: { arguments: ["pointer", "int32", "int32"], return: "int32" },
  linkrs_get_int: { arguments: ["pointer", "int32", "string", "pointer"], return: "int32" },
  linkrs_get_int_by_index: {
    arguments: ["pointer", "int32", "int32", "pointer"],
    return: "int32",
  },
  linkrs_get_float: { arguments: ["pointer", "int32", "string", "pointer"], return: "int32" },
  linkrs_get_float_by_index: {
    arguments: ["pointer", "int32", "int32", "pointer"],
    return: "int32",
  },
  linkrs_get_bool: { arguments: ["pointer", "int32", "string", "pointer"], return: "int32" },
  linkrs_get_bool_by_index: {
    arguments: ["pointer", "int32", "int32", "pointer"],
    return: "int32",
  },
  linkrs_get_string: {
    arguments: ["pointer", "int32", "string", "pointer"],
    return: "pointer",
  },
  linkrs_get_string_by_index: {
    arguments: ["pointer", "int32", "int32", "pointer"],
    return: "pointer",
  },
  linkrs_get_blob: { arguments: ["pointer", "int32", "string", "pointer"], return: "pointer" },
  linkrs_get_blob_by_index: {
    arguments: ["pointer", "int32", "int32", "pointer"],
    return: "pointer",
  },
  linkrs_txn_begin: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_txn_begin_readonly: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_txn_begin_with_config: {
    arguments: ["pointer", "string", "pointer"],
    return: "int32",
  },
  linkrs_txn_execute: { arguments: ["pointer", "string", "pointer"], return: "int32" },
  linkrs_txn_execute_params: {
    arguments: ["pointer", "string", "pointer", "uint64", "pointer"],
    return: "int32",
  },
  linkrs_txn_execute_named_params: {
    arguments: ["pointer", "string", "pointer", "pointer", "uint64", "pointer"],
    return: "int32",
  },
  linkrs_txn_execute_with_variables: {
    arguments: [
      "pointer", "string", "pointer", "pointer", "uint64",
      "pointer", "pointer", "uint64", "pointer",
    ],
    return: "int32",
  },
  linkrs_txn_commit: { arguments: ["pointer"], return: "int32" },
  linkrs_txn_rollback: { arguments: ["pointer"], return: "int32" },
  linkrs_txn_free: { arguments: ["pointer"], return: "void" },
  linkrs_txn_savepoint: { arguments: ["pointer", "string"], return: "int64" },
  linkrs_txn_release_savepoint: { arguments: ["pointer", "int64"], return: "int32" },
  linkrs_txn_rollback_to_savepoint: { arguments: ["pointer", "int64"], return: "int32" },
  linkrs_txn_info: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_txn_list_savepoints: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_txn_find_savepoint: { arguments: ["pointer", "string"], return: "int64" },
  linkrs_database_overview: { arguments: ["pointer"], return: "pointer" },
  linkrs_export_to_file: {
    arguments: ["pointer", "string", "string", "int32", "pointer"],
    return: "int32",
  },
  linkrs_export_result_to_file: {
    arguments: ["pointer", "pointer", "string", "int32", "pointer"],
    return: "int32",
  },
  linkrs_kill_transaction: { arguments: ["pointer", "uint64"], return: "int32" },
  linkrs_transaction_list: { arguments: ["pointer"], return: "pointer" },
  linkrs_transaction_count: { arguments: ["pointer"], return: "int32" },
  linkrs_transaction_metrics: { arguments: ["pointer"], return: "pointer" },
  linkrs_label_version_history: {
    arguments: ["pointer", "string", "string", "int32"],
    return: "pointer",
  },
  linkrs_applied_versions: {
    arguments: ["pointer", "string", "string", "int32"],
    return: "pointer",
  },
  linkrs_create_space: {
    arguments: ["pointer", "string", "int32", "int32", "string", "string"],
    return: "int32",
  },
  linkrs_drop_space: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_list_spaces: { arguments: ["pointer"], return: "pointer" },
  linkrs_get_space: { arguments: ["pointer", "string"], return: "pointer" },
  linkrs_create_tag: {
    arguments: ["pointer", "string", "string", "string"],
    return: "int32",
  },
  linkrs_drop_tag: { arguments: ["pointer", "string", "string"], return: "int32" },
  linkrs_list_tags: { arguments: ["pointer", "string"], return: "pointer" },
  linkrs_get_tag: { arguments: ["pointer", "string", "string"], return: "pointer" },
  linkrs_create_edge_type: {
    arguments: ["pointer", "string", "string", "string"],
    return: "int32",
  },
  linkrs_drop_edge_type: { arguments: ["pointer", "string", "string"], return: "int32" },
  linkrs_list_edge_types: { arguments: ["pointer", "string"], return: "pointer" },
  linkrs_get_edge_type: {
    arguments: ["pointer", "string", "string"],
    return: "pointer",
  },
  linkrs_batch_inserter_create: {
    arguments: ["pointer", "int32", "pointer"],
    return: "int32",
  },
  linkrs_batch_free: { arguments: ["pointer"], return: "int32" },
  linkrs_batch_add_vertex: {
    arguments: ["pointer", "pointer", "string"],
    return: "int32",
  },
  linkrs_batch_add_edge: {
    arguments: ["pointer", "pointer", "pointer", "string"],
    return: "int32",
  },
  linkrs_batch_execute: { arguments: ["pointer"], return: "int32" },
  linkrs_batch_vertices_inserted: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_batch_edges_inserted: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_batch_buffered_vertices: { arguments: ["pointer"], return: "int32" },
  linkrs_batch_buffered_edges: { arguments: ["pointer"], return: "int32" },
  linkrs_batch_add_vertices: {
    arguments: ["pointer", "pointer", "uint64", "string"],
    return: "int32",
  },
  linkrs_batch_add_edges: {
    arguments: ["pointer", "pointer", "pointer", "uint64", "string"],
    return: "int32",
  },
  linkrs_batch_result_json: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_prepare: { arguments: ["pointer", "string", "pointer"], return: "int32" },
  linkrs_stmt_bind: {
    arguments: ["pointer", "string", "pointer"],
    return: "int32",
  },
  linkrs_stmt_clear_bindings: { arguments: ["pointer"], return: "int32" },
  linkrs_stmt_reset: { arguments: ["pointer"], return: "int32" },
  linkrs_stmt_execute: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_stmt_execute_update: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_stmt_param_count: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_stmt_param_name: { arguments: ["pointer", "int32"], return: "pointer" },
  linkrs_stmt_execute_repeated: {
    arguments: ["pointer", "string", "pointer"],
    return: "int32",
  },
  linkrs_stmt_bind_many: {
    arguments: ["pointer", "pointer", "pointer", "uint64"],
    return: "int32",
  },
  linkrs_stmt_query: { arguments: ["pointer"], return: "pointer" },
  linkrs_stmt_free: { arguments: ["pointer"], return: "void" },
  linkrs_load_extension: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_unload_extension: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_reload_extension: {
    arguments: ["pointer", "string", "pointer"],
    return: "int32",
  },
  linkrs_list_extensions: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_install_extension: {
    arguments: ["pointer", "string", "pointer"],
    return: "int32",
  },
  linkrs_busy_handler_create: { arguments: ["int32"], return: "pointer" },
  linkrs_busy_handler_free: { arguments: ["pointer"], return: "int32" },
  linkrs_busy_handler_handle: { arguments: ["pointer"], return: "int32" },
  linkrs_busy_handler_is_timeout: { arguments: ["pointer"], return: "int32" },
  linkrs_busy_handler_retry_count: { arguments: ["pointer"], return: "uint32" },
  linkrs_busy_handler_elapsed_ms: { arguments: ["pointer"], return: "uint64" },
  linkrs_busy_handler_reset: { arguments: ["pointer"], return: "int32" },
  linkrs_session_set_variable: {
    arguments: ["pointer", "string", "pointer"],
    return: "int32",
  },
  linkrs_session_remove_variable: {
    arguments: ["pointer", "string"],
    return: "int32",
  },
  linkrs_session_get_variable: {
    arguments: ["pointer", "string", "pointer"],
    return: "int32",
  },
  linkrs_session_variables_snapshot: { arguments: ["pointer"], return: "pointer" },
  linkrs_fulltext_search: {
    arguments: ["pointer", "string", "string", "string", "uint64", "pointer"],
    return: "int32",
  },
  linkrs_hybrid_search: {
    arguments: [
      "pointer", "string", "string", "string", "float", "uint32",
      "uint64", "uint64", "string", "string", "string", "pointer",
    ],
    return: "int32",
  },
  linkrs_vector_create_index: {
    arguments: ["pointer", "string", "string", "uint64", "string", "pointer"],
    return: "int32",
  },
  linkrs_vector_drop_index: {
    arguments: ["pointer", "string", "string"],
    return: "int32",
  },
  linkrs_vector_search: {
    arguments: [
      "pointer", "string", "string", "string", "uint64", "float", "pointer",
    ],
    return: "int32",
  },
  linkrs_migration_plan_json: {
    arguments: ["pointer", "string", "string", "int32", "uint64", "uint64", "int32"],
    return: "pointer",
  },
  linkrs_migration_execute: {
    arguments: ["pointer", "string"],
    return: "pointer",
  },
  linkrs_migration_rollback: {
    arguments: ["pointer", "string"],
    return: "pointer",
  },
  linkrs_migration_report_free: { arguments: ["pointer"], return: "void" },
  linkrs_create_function: {
    arguments: ["pointer", "string", "int32", "pointer", "pointer", "pointer"],
    return: "int32",
  },
  linkrs_create_aggregate: {
    arguments: ["pointer", "string", "int32", "pointer", "pointer", "pointer", "pointer"],
    return: "int32",
  },
  linkrs_delete_function: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_context_set_result: { arguments: ["pointer", "pointer"], return: "int32" },
  linkrs_context_result_type: { arguments: ["pointer"], return: "int32" },
  linkrs_context_set_error: { arguments: ["pointer", "string"], return: "int32" },
  linkrs_context_get_arg: { arguments: ["pointer", "int32"], return: "pointer" },
  linkrs_context_arg_count: { arguments: ["pointer"], return: "int32" },
  linkrs_context_user_data: { arguments: ["pointer"], return: "pointer" },
  linkrs_trace: { arguments: ["pointer", "pointer", "pointer"], return: "int32" },
  linkrs_commit_hook: { arguments: ["pointer", "pointer", "pointer"], return: "pointer" },
  linkrs_rollback_hook: { arguments: ["pointer", "pointer", "pointer"], return: "pointer" },
  linkrs_update_hook: { arguments: ["pointer", "pointer", "pointer"], return: "pointer" },
};

function loadLibrary() {
  const tried = [];
  for (const candidate of candidatePaths()) {
    if (candidate && fs.existsSync(candidate)) {
      return dlopen(candidate, DEFINITIONS);
    }
    tried.push(String(candidate));
  }
  throw new LinkrsError(
    `liblinkrs not found; set LINKRS_LIB or run cargo build --features c_api. Tried: ${tried.join(", ")}`,
    0,
  );
}

const handle = loadLibrary();

export const lib = handle.lib;
export const functions = handle.functions;
export { ffi };

/**
 * Create a native function pointer for a callback.
 *
 * node:ffi runtimes differ in how they expose callback construction; the
 * binding accepts either `new ffi.Callback` or `ffi.createCallback`. The
 * returned object keeps both the callback and its raw pointer so callers can
 * retain the callback for as long as the native side holds the pointer.
 */
export function createNativeCallback(signature, fn) {
  let callback;
  if (typeof ffi.Callback === "function") {
    callback = new ffi.Callback(signature.return, signature.arguments, fn);
  } else if (typeof ffi.createCallback === "function") {
    callback = ffi.createCallback(signature.return, signature.arguments, fn);
  } else {
    throw new LinkrsError(
      "node:ffi runtime does not expose callback creation; "
        + "callbacks require a node:ffi build with Callback/createCallback support",
      0,
    );
  }
  const pointer = typeof ffi.getRawPointer === "function"
    ? ffi.getRawPointer(callback)
    : callback;
  return { callback, pointer };
}
