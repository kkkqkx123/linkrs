tostring <- function(x, what) {
  if (is.null(x)) {
    return(NULL)
  }
  if (length(x) != 1L || is.na(x)) {
    stop_linkrs(20L, sprintf("%s must be a non-missing single string", what))
  }
  as.character(x)
}

to_json_or_null <- function(x) {
  if (is.null(x)) {
    return(NULL)
  }
  as.character(jsonlite::toJSON(x, auto_unbox = TRUE, null = "null", digits = NA))
}

to_flag <- function(x, what) {
  if (!is.logical(x) || length(x) != 1L || is.na(x)) {
    stop_linkrs(20L, sprintf("%s must be a non-missing single logical", what))
  }
  as.integer(x)
}

to_json_text <- function(x, what) {
  if (is.null(x)) {
    stop_linkrs(20L, sprintf("%s must not be NULL", what))
  }
  if (is.character(x) && length(x) == 1L && !is.na(x)) {
    return(as.character(x))
  }
  to_json_or_null(x)
}

from_json <- function(text) {
  jsonlite::fromJSON(text, simplifyVector = FALSE, simplifyDataFrame = FALSE,
    simplifyMatrix = FALSE)
}

new_handle <- function(class, ptr, parent = NULL) {
  obj <- new.env(parent = emptyenv())
  obj$ptr <- ptr
  obj$parent <- parent
  class(obj) <- class
  obj
}

check_open <- function(obj, class, what) {
  if (!inherits(obj, class) || is.null(obj$ptr)) {
    stop_linkrs(20L, sprintf("%s is closed", what))
  }
  obj
}

check_db <- function(db) check_open(db, "linkrs_db", "database")
check_session <- function(session) check_open(session, "linkrs_session", "session")
check_result <- function(result) check_open(result, "linkrs_result", "result")
check_txn <- function(txn) check_open(txn, "linkrs_txn", "transaction")
check_config <- function(config) check_open(config, "linkrs_config", "config")
check_batch <- function(batch) check_open(batch, "linkrs_batch", "batch")
check_stmt <- function(stmt) check_open(stmt, "linkrs_stmt", "statement")
check_busy <- function(handler) check_open(handler, "linkrs_busy", "busy handler")

as_scalar_list <- function(x, what) {
  if (is.null(x)) {
    return(list())
  }
  if (!is.list(x)) {
    return(as.list(x))
  }
  x
}

to_json_array_arg <- function(x, what) {
  if (is.null(x)) {
    return("[]")
  }
  if (is.character(x) && length(x) == 1L && !is.na(x)) {
    return(as.character(x))
  }
  to_json_or_null(unname(as.list(x)))
}

#' Open the database at a path.
#'
#' The caller keeps the binding and liblinkrs from the same checkout.
#' @export
linkrs_open <- function(path) {
  res <- .Call(C_linkrs_open, tostring(path, "path"))
  db <- new_handle("linkrs_db", payload_or_raise(res))
  reg.finalizer(db, function(e) tryCatch(linkrs_close(e), error = function(unused) NULL),
    onexit = TRUE)
  db
}

#' Open an in-memory database.
#' @export
linkrs_open_memory <- function() {
  res <- .Call(C_linkrs_open_memory)
  db <- new_handle("linkrs_db", payload_or_raise(res))
  reg.finalizer(db, function(e) tryCatch(linkrs_close(e), error = function(unused) NULL),
    onexit = TRUE)
  db
}

#' Open the database described by a config object.
#' @export
linkrs_open_with_config <- function(config) {
  check_config(config)
  res <- .Call(C_linkrs_open_with_config, config$ptr)
  db <- new_handle("linkrs_db", payload_or_raise(res))
  reg.finalizer(db, function(e) tryCatch(linkrs_close(e), error = function(unused) NULL),
    onexit = TRUE)
  db
}

#' Close the database; safe to call more than once.
#' @export
linkrs_close <- function(db) {
  if (!inherits(db, "linkrs_db") || is.null(db$ptr)) {
    return(invisible(FALSE))
  }
  res <- .Call(C_linkrs_close, db$ptr)
  db$ptr <- NULL
  raise_if_failed(res)
  invisible(TRUE)
}

#' Whether the database has been closed.
#' @export
linkrs_closed <- function(db) {
  if (!inherits(db, "linkrs_db") || is.null(db$ptr)) {
    return(TRUE)
  }
  FALSE
}

#' Database-level status code.
#' @export
linkrs_errcode <- function(db) {
  if (!inherits(db, "linkrs_db") || is.null(db$ptr)) {
    return(20L)
  }
  as.integer(.Call(C_linkrs_errcode, db$ptr)$payload)
}

#' Thread-local error text without raising.
#' @export
linkrs_last_message <- function() {
  res <- .Call(C_linkrs_last_message)
  if (is.null(res$payload)) {
    return("")
  }
  res$payload
}

#' Create a default configuration object.
#' @export
linkrs_config_new <- function() {
  res <- .Call(C_linkrs_config_new)
  new_handle("linkrs_config", payload_or_raise(res))
}

#' Load a configuration object from a file.
#' @export
linkrs_config_file <- function(path) {
  res <- .Call(C_linkrs_config_file, tostring(path, "path"))
  new_handle("linkrs_config", payload_or_raise(res))
}

#' Create an in-memory configuration object.
#' @export
linkrs_config_memory <- function() {
  res <- .Call(C_linkrs_config_memory)
  new_handle("linkrs_config", payload_or_raise(res))
}

#' Whether a configuration object handle has been closed.
#' @export
linkrs_config_closed <- function(config) {
  if (!inherits(config, "linkrs_config") || is.null(config$ptr)) {
    return(TRUE)
  }
  FALSE
}

#' Close a configuration object; safe to call more than once.
#' @export
linkrs_config_free <- function(config) {
  if (!inherits(config, "linkrs_config") || is.null(config$ptr)) {
    return(invisible(FALSE))
  }
  res <- .Call(C_linkrs_config_free, config$ptr)
  config$ptr <- NULL
  raise_if_failed(res)
  invisible(TRUE)
}

#' Open a new session on the database.
#' @export
linkrs_session <- function(db) {
  check_db(db)
  res <- .Call(C_linkrs_session_create, db$ptr)
  session <- new_handle("linkrs_session", payload_or_raise(res), parent = db)
  reg.finalizer(session,
    function(e) tryCatch(linkrs_session_close(e), error = function(unused) NULL),
    onexit = TRUE)
  session
}

#' Close a session; safe to call more than once.
#' @export
linkrs_session_close <- function(session) {
  if (!inherits(session, "linkrs_session") || is.null(session$ptr)) {
    return(invisible(FALSE))
  }
  res <- .Call(C_linkrs_session_close, session$ptr)
  session$ptr <- NULL
  raise_if_failed(res)
  invisible(TRUE)
}

#' Whether the session has been closed.
#' @export
linkrs_session_closed <- function(session) {
  if (!inherits(session, "linkrs_session") || is.null(session$ptr)) {
    return(TRUE)
  }
  FALSE
}

#' Switch the session to a graph space.
#' @export
linkrs_use_space <- function(session, name) {
  check_session(session)
  res <- .Call(C_linkrs_use_space, session$ptr, tostring(name, "name"))
  raise_if_failed(res, session)
}

#' Current graph space name, or NULL when unset.
#' @export
linkrs_current_space <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_current_space, session$ptr)
  payload_or_raise(res, session)
}

#' Register a scalar R callback as a custom function.
#'
#' The callback receives a list of scalar arguments and returns one scalar
#' (NULL, logical, numeric, single string or raw vector). Callbacks run on
#' the calling R thread only.
#' @export
linkrs_create_function <- function(session, name, argc, callback, destroy = NULL) {
  check_session(session)
  if (!is.function(callback)) {
    stop_linkrs(20L, "callback must be an R function")
  }
  if (!is.null(destroy) && !is.function(destroy)) {
    stop_linkrs(20L, "destroy must be NULL or an R function")
  }
  res <- .Call(C_linkrs_create_function, session$ptr, tostring(name, "name"),
    as.integer(argc), callback, destroy)
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Register an aggregate R callback as a custom function.
#'
#' `step` receives a list of scalar arguments per row; `final` takes no
#' arguments and returns the aggregate value. Both share their R closure
#' environment for accumulated state.
#' @export
linkrs_create_aggregate <- function(session, name, argc, step, final, destroy = NULL) {
  check_session(session)
  if (!is.function(step) || !is.function(final)) {
    stop_linkrs(20L, "step and final must be R functions")
  }
  if (!is.null(destroy) && !is.function(destroy)) {
    stop_linkrs(20L, "destroy must be NULL or an R function")
  }
  res <- .Call(C_linkrs_create_aggregate, session$ptr, tostring(name, "name"),
    as.integer(argc), step, final, destroy)
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Unregister a custom function; runs its destroy callback when present.
#' @export
linkrs_delete_function <- function(session, name) {
  check_session(session)
  res <- .Call(C_linkrs_delete_function, session$ptr, tostring(name, "name"))
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Install or clear (NULL) the SQL trace callback.
#' @export
linkrs_set_trace <- function(session, callback) {
  check_session(session)
  if (!is.null(callback) && !is.function(callback)) {
    stop_linkrs(20L, "callback must be NULL or an R function")
  }
  res <- .Call(C_linkrs_set_trace, session$ptr, callback)
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Install or clear (NULL) the commit hook; returning TRUE vetoes commit.
#' @export
linkrs_set_commit_hook <- function(session, callback) {
  check_session(session)
  if (!is.null(callback) && !is.function(callback)) {
    stop_linkrs(20L, "callback must be NULL or an R function")
  }
  res <- .Call(C_linkrs_set_commit_hook, session$ptr, callback)
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Install or clear (NULL) the rollback hook.
#' @export
linkrs_set_rollback_hook <- function(session, callback) {
  check_session(session)
  if (!is.null(callback) && !is.function(callback)) {
    stop_linkrs(20L, "callback must be NULL or an R function")
  }
  res <- .Call(C_linkrs_set_rollback_hook, session$ptr, callback)
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Install or clear (NULL) the update hook.
#'
#' Callback signature: `function(operation, database, table, rowid)`.
#' @export
linkrs_set_update_hook <- function(session, callback) {
  check_session(session)
  if (!is.null(callback) && !is.function(callback)) {
    stop_linkrs(20L, "callback must be NULL or an R function")
  }
  res <- .Call(C_linkrs_set_update_hook, session$ptr, callback)
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Execute a query and return its result object.
#' @export
linkrs_execute <- function(session, query) {
  check_session(session)
  res <- .Call(C_linkrs_execute, session$ptr, tostring(query, "query"))
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Execute a parameterized query.
#'
#' Params arrive as a list of scalars: NULL, logical, integer, double,
#' single strings and raw vectors (binary blobs). Doubles stay floats even
#' when whole.
#' @export
linkrs_execute_params <- function(session, query, params = list()) {
  check_session(session)
  if (!is.list(params)) {
    stop_linkrs(20L, "params must be a list of scalars")
  }
  res <- .Call(C_linkrs_execute_params, session$ptr, tostring(query, "query"), params)
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Validate a query without running it.
#' @export
linkrs_validate_query <- function(session, query) {
  check_session(session)
  res <- .Call(C_linkrs_validate, session$ptr, tostring(query, "query"))
  raise_if_failed(res, session)
  invisible(TRUE)
}

#' Explain a query without running it.
#' @export
linkrs_explain_query <- function(session, query) {
  check_session(session)
  res <- .Call(C_linkrs_explain, session$ptr, tostring(query, "query"))
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Session statistics snapshot as a named list of doubles.
#' @export
linkrs_statistics <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_statistics, session$ptr)
  as.list(payload_or_raise(res, session))
}

#' Whether a result handle has been closed.
#' @export
linkrs_result_closed <- function(result) {
  if (!inherits(result, "linkrs_result") || is.null(result$ptr)) {
    return(TRUE)
  }
  FALSE
}

#' Free a result object; safe to call more than once.
#' @export
linkrs_result_free <- function(result) {
  if (!inherits(result, "linkrs_result") || is.null(result$ptr)) {
    return(invisible(FALSE))
  }
  res <- .Call(C_linkrs_result_free, result$ptr)
  result$ptr <- NULL
  raise_if_failed(res)
  invisible(TRUE)
}

#' Number of columns in the result.
#' @export
linkrs_column_count <- function(result) {
  check_result(result)
  res <- .Call(C_linkrs_column_count, result$ptr)
  as.integer(payload_or_raise(res))
}

#' Number of rows in the result, as a double.
#' @export
linkrs_row_count <- function(result) {
  check_result(result)
  res <- .Call(C_linkrs_row_count, result$ptr)
  payload_or_raise(res)
}

#' Column names in order.
#' @export
linkrs_column_names <- function(result) {
  check_result(result)
  res <- .Call(C_linkrs_column_names, result$ptr)
  payload_or_raise(res)
}

#' All rows as a list via the JSON shortcut.
#'
#' The engine wraps the payload as a {columns, rows, metadata} envelope;
#' the row list is returned. Cell values keep their tagged serde shape.
#' @export
linkrs_rows <- function(result) {
  check_result(result)
  res <- .Call(C_linkrs_result_to_json, result$ptr)
  payload <- from_json(payload_or_raise(res))
  if (is.list(payload) && !is.null(payload$rows)) {
    return(payload$rows)
  }
  payload
}

#' One row (1-based) as a list via the JSON shortcut.
#' @export
linkrs_row <- function(result, index) {
  check_result(result)
  res <- .Call(C_linkrs_row_to_json, result$ptr, as.numeric(index) - 1)
  from_json(payload_or_raise(res))
}

#' Begin a transaction on the session.
#' @export
linkrs_begin <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_txn_begin, session$ptr)
  txn <- new_handle("linkrs_txn", payload_or_raise(res, session), parent = session)
  reg.finalizer(txn,
    function(e) tryCatch(linkrs_txn_free(e), error = function(unused) NULL),
    onexit = TRUE)
  txn
}

#' Begin a read-only transaction on the session.
#' @export
linkrs_begin_readonly <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_txn_begin_readonly, session$ptr)
  txn <- new_handle("linkrs_txn", payload_or_raise(res, session), parent = session)
  reg.finalizer(txn,
    function(e) tryCatch(linkrs_txn_free(e), error = function(unused) NULL),
    onexit = TRUE)
  txn
}

#' Execute a query inside a transaction.
#' @export
linkrs_txn_execute <- function(txn, query) {
  check_txn(txn)
  res <- .Call(C_linkrs_txn_execute, txn$ptr, tostring(query, "query"))
  session <- txn$parent
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Execute a parameterized query inside a transaction.
#' @export
linkrs_txn_execute_params <- function(txn, query, params = list()) {
  check_txn(txn)
  if (!is.list(params)) {
    stop_linkrs(20L, "params must be a list of scalars")
  }
  res <- .Call(C_linkrs_txn_execute_params, txn$ptr, tostring(query, "query"), params)
  session <- txn$parent
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Commit a transaction. The handle still needs `linkrs_txn_free`.
#' @export
linkrs_txn_commit <- function(txn) {
  check_txn(txn)
  res <- .Call(C_linkrs_txn_commit, txn$ptr)
  raise_if_failed(res, txn$parent)
}

#' Roll back a transaction. The handle still needs `linkrs_txn_free`.
#' @export
linkrs_txn_rollback <- function(txn) {
  check_txn(txn)
  res <- .Call(C_linkrs_txn_rollback, txn$ptr)
  raise_if_failed(res, txn$parent)
}

#' Whether a transaction handle has been closed.
#' @export
linkrs_txn_closed <- function(txn) {
  if (!inherits(txn, "linkrs_txn") || is.null(txn$ptr)) {
    return(TRUE)
  }
  FALSE
}

#' Free a transaction handle; safe to call more than once.
#' @export
linkrs_txn_free <- function(txn) {
  if (!inherits(txn, "linkrs_txn") || is.null(txn$ptr)) {
    return(invisible(FALSE))
  }
  res <- .Call(C_linkrs_txn_free, txn$ptr)
  txn$ptr <- NULL
  raise_if_failed(res)
  invisible(TRUE)
}

#' Create a savepoint and return its id as a double.
#' @export
linkrs_savepoint <- function(txn, name) {
  check_txn(txn)
  res <- .Call(C_linkrs_txn_savepoint, txn$ptr, tostring(name, "name"))
  payload_or_raise(res, txn$parent)
}

#' Release a savepoint by id.
#' @export
linkrs_release_savepoint <- function(txn, id) {
  check_txn(txn)
  res <- .Call(C_linkrs_txn_release_savepoint, txn$ptr, as.numeric(id))
  raise_if_failed(res, txn$parent)
}

#' Roll back to a savepoint by id.
#' @export
linkrs_rollback_to_savepoint <- function(txn, id) {
  check_txn(txn)
  res <- .Call(C_linkrs_txn_rollback_to_savepoint, txn$ptr, as.numeric(id))
  raise_if_failed(res, txn$parent)
}

#' Create a graph space. NULL vid_type/comment select defaults.
#' @export
linkrs_create_space <- function(db, name, partitions = 1L, replicas = 1L,
                                vid_type = NULL, comment = NULL) {
  check_db(db)
  res <- .Call(C_linkrs_create_space, db$ptr, tostring(name, "name"),
    as.integer(partitions), as.integer(replicas),
    tostring(vid_type, "vid_type"), tostring(comment, "comment"))
  raise_if_failed(res)
}

#' Drop a graph space by name.
#' @export
linkrs_drop_space <- function(db, name) {
  check_db(db)
  res <- .Call(C_linkrs_drop_space, db$ptr, tostring(name, "name"))
  raise_if_failed(res)
}

#' List graph space names.
#' @export
linkrs_list_spaces <- function(db) {
  check_db(db)
  res <- .Call(C_linkrs_list_spaces, db$ptr)
  from_json(payload_or_raise(res))
}

#' Describe a graph space as a list, or NULL when unknown.
#' @export
linkrs_get_space <- function(db, name) {
  check_db(db)
  res <- .Call(C_linkrs_get_space, db$ptr, tostring(name, "name"))
  payload <- payload_or_raise(res)
  if (is.null(payload)) {
    return(NULL)
  }
  from_json(payload)
}

#' Create a tag in a space. NULL properties store no fields.
#' @export
linkrs_create_tag <- function(db, space, name, properties = NULL) {
  check_db(db)
  res <- .Call(C_linkrs_create_tag, db$ptr, tostring(space, "space"),
    tostring(name, "name"), to_json_or_null(properties))
  raise_if_failed(res)
}

#' Drop a tag from a space.
#' @export
linkrs_drop_tag <- function(db, space, name) {
  check_db(db)
  res <- .Call(C_linkrs_drop_tag, db$ptr, tostring(space, "space"),
    tostring(name, "name"))
  raise_if_failed(res)
}

#' List tag names in a space.
#' @export
linkrs_list_tags <- function(db, space) {
  check_db(db)
  res <- .Call(C_linkrs_list_tags, db$ptr, tostring(space, "space"))
  from_json(payload_or_raise(res))
}

#' Describe a tag as a list, or NULL when unknown.
#' @export
linkrs_get_tag <- function(db, space, name) {
  check_db(db)
  res <- .Call(C_linkrs_get_tag, db$ptr, tostring(space, "space"),
    tostring(name, "name"))
  payload <- payload_or_raise(res)
  if (is.null(payload)) {
    return(NULL)
  }
  from_json(payload)
}

#' Create an edge type in a space.
#' @export
linkrs_create_edge_type <- function(db, space, name, properties = NULL) {
  check_db(db)
  res <- .Call(C_linkrs_create_edge_type, db$ptr, tostring(space, "space"),
    tostring(name, "name"), to_json_or_null(properties))
  raise_if_failed(res)
}

#' Drop an edge type from a space.
#' @export
linkrs_drop_edge_type <- function(db, space, name) {
  check_db(db)
  res <- .Call(C_linkrs_drop_edge_type, db$ptr, tostring(space, "space"),
    tostring(name, "name"))
  raise_if_failed(res)
}

#' List edge type names in a space.
#' @export
linkrs_list_edge_types <- function(db, space) {
  check_db(db)
  res <- .Call(C_linkrs_list_edge_types, db$ptr, tostring(space, "space"))
  from_json(payload_or_raise(res))
}

#' Describe an edge type as a list, or NULL when unknown.
#' @export
linkrs_get_edge_type <- function(db, space, name) {
  check_db(db)
  res <- .Call(C_linkrs_get_edge_type, db$ptr, tostring(space, "space"),
    tostring(name, "name"))
  payload <- payload_or_raise(res)
  if (is.null(payload)) {
    return(NULL)
  }
  from_json(payload)
}

#' Set the configuration cache size in megabytes.
#' @export
linkrs_config_set_cache_size <- function(config, size_mb) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_cache_size, config$ptr, as.integer(size_mb))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Set the configuration default timeout in milliseconds.
#' @export
linkrs_config_set_timeout <- function(config, timeout_ms) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_timeout, config$ptr, as.integer(timeout_ms))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Open the database read-only.
#' @export
linkrs_config_set_read_only <- function(config, read_only) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_read_only, config$ptr, to_flag(read_only, "read_only"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Create the database when the path is absent.
#' @export
linkrs_config_set_create_if_missing <- function(config, create) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_create_if_missing, config$ptr,
    to_flag(create, "create"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Enable write-ahead logging.
#' @export
linkrs_config_set_enable_wal <- function(config, enable) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_enable_wal, config$ptr, to_flag(enable, "enable"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Request a final checkpoint when the database closes.
#' @export
linkrs_config_set_checkpoint_on_close <- function(config, enable) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_checkpoint_on_close, config$ptr,
    to_flag(enable, "enable"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Select the sync mode: 0 = Full, 1 = Normal, 2 = Off.
#' @export
linkrs_config_set_sync_mode <- function(config, mode) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_sync_mode, config$ptr, as.integer(mode))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Enable the vector subsystem.
#' @export
linkrs_config_set_vector_enabled <- function(config, enable) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_vector_enabled, config$ptr,
    to_flag(enable, "enable"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Select the local vector engine data directory.
#' @export
linkrs_config_set_vector_local_dir <- function(config, dir) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_vector_local_dir, config$ptr,
    tostring(dir, "dir"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Configure the remote Qdrant engine from a list or JSON string.
#' @export
linkrs_config_set_vector_qdrant <- function(config, client) {
  check_config(config)
  res <- .Call(C_linkrs_config_set_vector_qdrant, config$ptr,
    to_json_text(client, "client"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Whether the configuration targets an in-memory database.
#' @export
linkrs_config_is_memory <- function(config) {
  check_config(config)
  res <- .Call(C_linkrs_config_is_memory, config$ptr)
  payload_or_raise(res)
}

#' Configured database path, or NULL for in-memory configurations.
#' @export
linkrs_config_get_path <- function(config) {
  check_config(config)
  res <- .Call(C_linkrs_config_get_path, config$ptr)
  payload_or_raise(res)
}

#' Read one runtime section.key configuration value, or NULL when unknown.
#' @export
linkrs_get_config_value <- function(db, section, key) {
  check_db(db)
  res <- .Call(C_linkrs_get_config_value, db$ptr, tostring(section, "section"),
    tostring(key, "key"))
  payload_or_raise(res)
}

#' Write one runtime section.key configuration value.
#' @export
linkrs_update_config_value <- function(db, section, key, value) {
  check_db(db)
  res <- .Call(C_linkrs_update_config_value, db$ptr, tostring(section, "section"),
    tostring(key, "key"), tostring(value, "value"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Reset one runtime section.key configuration value to its default.
#' @export
linkrs_reset_config_value <- function(db, section, key) {
  check_db(db)
  res <- .Call(C_linkrs_reset_config_value, db$ptr, tostring(section, "section"),
    tostring(key, "key"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Apply a section.key -> value map or JSON object at runtime.
#' @export
linkrs_bulk_update_config <- function(db, updates) {
  check_db(db)
  res <- .Call(C_linkrs_bulk_update_config, db$ptr,
    to_json_text(updates, "updates"))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Database overview as a parsed list.
#' @export
linkrs_overview <- function(db) {
  check_db(db)
  res <- .Call(C_linkrs_overview, db$ptr)
  from_json(payload_or_raise(res))
}

#' Run a query and write CSV (0) or JSONL (1) to path; returns rows written.
#' @export
linkrs_export_to_file <- function(db, query, path, format = 0L) {
  check_db(db)
  res <- .Call(C_linkrs_export_to_file, db$ptr, tostring(query, "query"),
    tostring(path, "path"), as.integer(format))
  payload_or_raise(res)
}

#' Terminate another transaction by id.
#' @export
linkrs_kill_transaction <- function(db, id) {
  check_db(db)
  res <- .Call(C_linkrs_kill_transaction, db$ptr, as.numeric(id))
  raise_if_failed(res)
  invisible(TRUE)
}

#' Number of active transactions.
#' @export
linkrs_transaction_count <- function(db) {
  check_db(db)
  res <- .Call(C_linkrs_transaction_count, db$ptr)
  as.integer(payload_or_raise(res))
}

#' Active transactions as a parsed list.
#' @export
linkrs_transaction_list <- function(db) {
  check_db(db)
  res <- .Call(C_linkrs_transaction_list, db$ptr)
  from_json(payload_or_raise(res))
}

#' Transaction metrics as a parsed list.
#' @export
linkrs_transaction_metrics <- function(db) {
  check_db(db)
  res <- .Call(C_linkrs_transaction_metrics, db$ptr)
  from_json(payload_or_raise(res))
}

#' Label version history as a parsed list, or NULL when unknown.
#' @export
linkrs_label_version_history <- function(db, space, label, is_edge = FALSE) {
  check_db(db)
  res <- .Call(C_linkrs_label_version_history, db$ptr, tostring(space, "space"),
    tostring(label, "label"), to_flag(is_edge, "is_edge"))
  payload <- payload_or_raise(res)
  if (is.null(payload)) {
    return(NULL)
  }
  from_json(payload)
}

#' Schema versions applied to a label, as a numeric vector.
#' @export
linkrs_applied_versions <- function(db, space, label, is_edge = FALSE) {
  check_db(db)
  res <- .Call(C_linkrs_applied_versions, db$ptr, tostring(space, "space"),
    tostring(label, "label"), to_flag(is_edge, "is_edge"))
  as.numeric(unlist(from_json(payload_or_raise(res))))
}

#' Write an executed result to CSV (0) or JSONL (1); returns rows written.
#' @export
linkrs_export_result_to_file <- function(session, result, path, format = 0L) {
  check_session(session)
  check_result(result)
  res <- .Call(C_linkrs_export_result_to_file, session$ptr, result$ptr,
    tostring(path, "path"), as.integer(format))
  payload_or_raise(res, session)
}

#' Toggle automatic commit mode for the session.
#' @export
linkrs_set_autocommit <- function(session, enabled) {
  check_session(session)
  res <- .Call(C_linkrs_set_autocommit, session$ptr, to_flag(enabled, "enabled"))
  raise_if_failed(res, session)
  invisible(TRUE)
}

#' Whether automatic commit mode is enabled.
#' @export
linkrs_get_autocommit <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_get_autocommit, session$ptr)
  payload_or_raise(res, session)
}

#' Store the advisory lock wait timeout in milliseconds.
#' @export
linkrs_busy_timeout <- function(session, timeout_ms) {
  check_session(session)
  res <- .Call(C_linkrs_busy_timeout, session$ptr, as.integer(timeout_ms))
  raise_if_failed(res, session)
  invisible(TRUE)
}

#' Read back the advisory busy timeout in milliseconds.
#' @export
linkrs_busy_timeout_get <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_busy_timeout_get, session$ptr)
  as.integer(payload_or_raise(res, session))
}

#' Request cooperative cancellation of the running query.
#' @export
linkrs_interrupt <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_interrupt, session$ptr)
  raise_if_failed(res, session)
  invisible(TRUE)
}

#' Clear a previously requested interrupt.
#' @export
linkrs_clear_interrupt <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_clear_interrupt, session$ptr)
  raise_if_failed(res, session)
  invisible(TRUE)
}

#' Whether an interrupt is pending on the session.
#' @export
linkrs_is_interrupted <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_is_interrupted, session$ptr)
  payload_or_raise(res, session)
}

#' Rows affected by the most recent operation.
#' @export
linkrs_changes <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_changes, session$ptr)
  payload_or_raise(res, session)
}

#' Cumulative rows affected by the session.
#' @export
linkrs_total_changes <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_total_changes, session$ptr)
  payload_or_raise(res, session)
}

#' Most recently inserted vertex id; raises not-found when none.
#' @export
linkrs_last_insert_vertex_id <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_last_insert_vertex_id, session$ptr)
  payload_or_raise(res, session)
}

#' Most recently inserted edge id; raises not-found when none.
#' @export
linkrs_last_insert_edge_id <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_last_insert_edge_id, session$ptr)
  payload_or_raise(res, session)
}

#' Execute a query with @name parameters from a named list.
#' @export
linkrs_execute_named_params <- function(session, query, params = list()) {
  check_session(session)
  if (!is.list(params)) {
    stop_linkrs(20L, "params must be a named list of scalars")
  }
  res <- .Call(C_linkrs_execute_named_params, session$ptr,
    tostring(query, "query"), params)
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Execute a query with @name parameters and $name variable bindings.
#' @export
linkrs_execute_with_variables <- function(session, query, params = list(),
                                          variables = list()) {
  check_session(session)
  if (!is.list(params)) {
    stop_linkrs(20L, "params must be a named list of scalars")
  }
  if (!is.list(variables)) {
    stop_linkrs(20L, "variables must be a named list of scalars")
  }
  res <- .Call(C_linkrs_execute_with_variables, session$ptr,
    tostring(query, "query"), params, variables)
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Begin a transaction from a config list, JSON string, or NULL for defaults.
#' @export
linkrs_begin_with_config <- function(session, config = NULL) {
  check_session(session)
  if (!is.null(config)) {
    if (is.character(config) && length(config) == 1L && !is.na(config)) {
      config <- as.character(config)
    } else if (is.list(config)) {
      config <- if (length(config) == 0L) NULL else to_json_or_null(config)
    } else {
      stop_linkrs(20L, "config must be a list, JSON string or NULL")
    }
  }
  res <- .Call(C_linkrs_txn_begin_with_config, session$ptr, config)
  txn <- new_handle("linkrs_txn", payload_or_raise(res, session), parent = session)
  reg.finalizer(txn,
    function(e) tryCatch(linkrs_txn_free(e), error = function(unused) NULL),
    onexit = TRUE)
  txn
}

#' Execute a query with @name parameters inside a transaction.
#' @export
linkrs_txn_execute_named_params <- function(txn, query, params = list()) {
  check_txn(txn)
  if (!is.list(params)) {
    stop_linkrs(20L, "params must be a named list of scalars")
  }
  res <- .Call(C_linkrs_txn_execute_named_params, txn$ptr,
    tostring(query, "query"), params)
  session <- txn$parent
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Execute a query with @name parameters and $name variable bindings in a transaction.
#' @export
linkrs_txn_execute_with_variables <- function(txn, query, params = list(),
                                              variables = list()) {
  check_txn(txn)
  if (!is.list(params)) {
    stop_linkrs(20L, "params must be a named list of scalars")
  }
  if (!is.list(variables)) {
    stop_linkrs(20L, "variables must be a named list of scalars")
  }
  res <- .Call(C_linkrs_txn_execute_with_variables, txn$ptr,
    tostring(query, "query"), params, variables)
  session <- txn$parent
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Transaction description as a parsed list.
#' @export
linkrs_txn_info <- function(txn) {
  check_txn(txn)
  res <- .Call(C_linkrs_txn_info, txn$ptr)
  from_json(payload_or_raise(res, txn$parent))
}

#' Active savepoints as a parsed list.
#' @export
linkrs_txn_list_savepoints <- function(txn) {
  check_txn(txn)
  res <- .Call(C_linkrs_txn_list_savepoints, txn$ptr)
  from_json(payload_or_raise(res, txn$parent))
}

#' Savepoint id for name, or -1 when absent.
#' @export
linkrs_txn_find_savepoint <- function(txn, name) {
  check_txn(txn)
  res <- .Call(C_linkrs_txn_find_savepoint, txn$ptr, tostring(name, "name"))
  payload_or_raise(res, txn$parent)
}

#' linkrs_value_type_t tag of a column (1-based index).
#' @export
linkrs_column_type <- function(result, index) {
  check_result(result)
  res <- .Call(C_linkrs_column_type, result$ptr, as.integer(index) - 1L)
  as.integer(payload_or_raise(res))
}

#' linkrs_value_type_t tags of every column.
#' @export
linkrs_column_types <- function(result) {
  check_result(result)
  res <- .Call(C_linkrs_column_types, result$ptr)
  payload_or_raise(res)
}

#' Query execution time in milliseconds.
#' @export
linkrs_execution_time_ms <- function(result) {
  check_result(result)
  res <- .Call(C_linkrs_execution_time_ms, result$ptr)
  payload_or_raise(res)
}

#' Rows scanned while producing the result.
#' @export
linkrs_rows_scanned <- function(result) {
  check_result(result)
  res <- .Call(C_linkrs_rows_scanned, result$ptr)
  payload_or_raise(res)
}

#' Create a batch inserter bound to a session.
#' @export
linkrs_batch_create <- function(session, batch_size = 100L) {
  check_session(session)
  res <- .Call(C_linkrs_batch_create, session$ptr, as.integer(batch_size))
  batch <- new_handle("linkrs_batch", payload_or_raise(res, session), parent = session)
  reg.finalizer(batch,
    function(e) tryCatch(linkrs_batch_free(e), error = function(unused) NULL),
    onexit = TRUE)
  batch
}

#' Free a batch inserter; safe to call more than once.
#' @export
linkrs_batch_free <- function(batch) {
  if (!inherits(batch, "linkrs_batch") || is.null(batch$ptr)) {
    return(invisible(FALSE))
  }
  res <- .Call(C_linkrs_batch_free, batch$ptr)
  batch$ptr <- NULL
  raise_if_failed(res, batch$parent)
  invisible(TRUE)
}

#' Whether the batch inserter has been closed.
#' @export
linkrs_batch_closed <- function(batch) {
  if (!inherits(batch, "linkrs_batch") || is.null(batch$ptr)) {
    return(TRUE)
  }
  FALSE
}

#' Buffer one vertex id under a single tag.
#' @export
linkrs_batch_add_vertex <- function(batch, vid, tag) {
  check_batch(batch)
  res <- .Call(C_linkrs_batch_add_vertex, batch$ptr, vid, tostring(tag, "tag"))
  raise_if_failed(res, batch$parent)
  invisible(NULL)
}

#' Buffer many vertex ids under one tag, in order.
#' @export
linkrs_batch_add_vertices <- function(batch, vids, tag) {
  check_batch(batch)
  res <- .Call(C_linkrs_batch_add_vertices, batch$ptr,
    as_scalar_list(vids, "vids"), tostring(tag, "tag"))
  raise_if_failed(res, batch$parent)
  invisible(NULL)
}

#' Buffer one edge between two vertex ids.
#' @export
linkrs_batch_add_edge <- function(batch, src_vid, dst_vid, edge_type) {
  check_batch(batch)
  res <- .Call(C_linkrs_batch_add_edge, batch$ptr, src_vid, dst_vid,
    tostring(edge_type, "edge_type"))
  raise_if_failed(res, batch$parent)
  invisible(NULL)
}

#' Buffer edges from parallel source and destination lists.
#' @export
linkrs_batch_add_edges <- function(batch, src_vids, dst_vids, edge_type) {
  check_batch(batch)
  sources <- as_scalar_list(src_vids, "src_vids")
  targets <- as_scalar_list(dst_vids, "dst_vids")
  if (length(sources) != length(targets)) {
    stop_linkrs(20L, "src_vids and dst_vids must have the same length")
  }
  res <- .Call(C_linkrs_batch_add_edges, batch$ptr, sources, targets,
    tostring(edge_type, "edge_type"))
  raise_if_failed(res, batch$parent)
  invisible(NULL)
}

#' Flush all buffered vertices and edges.
#' @export
linkrs_batch_execute <- function(batch) {
  check_batch(batch)
  res <- .Call(C_linkrs_batch_execute, batch$ptr)
  raise_if_failed(res, batch$parent)
  invisible(NULL)
}

#' Number of vertices inserted so far.
#' @export
linkrs_batch_vertices_inserted <- function(batch) {
  check_batch(batch)
  res <- .Call(C_linkrs_batch_vertices_inserted, batch$ptr)
  as.integer(payload_or_raise(res, batch$parent))
}

#' Number of edges inserted so far.
#' @export
linkrs_batch_edges_inserted <- function(batch) {
  check_batch(batch)
  res <- .Call(C_linkrs_batch_edges_inserted, batch$ptr)
  as.integer(payload_or_raise(res, batch$parent))
}

#' Number of vertices waiting to be flushed.
#' @export
linkrs_batch_buffered_vertices <- function(batch) {
  check_batch(batch)
  res <- .Call(C_linkrs_batch_buffered_vertices, batch$ptr)
  as.integer(payload_or_raise(res, batch$parent))
}

#' Number of edges waiting to be flushed.
#' @export
linkrs_batch_buffered_edges <- function(batch) {
  check_batch(batch)
  res <- .Call(C_linkrs_batch_buffered_edges, batch$ptr)
  as.integer(payload_or_raise(res, batch$parent))
}

#' Batch counters and recorded errors as a parsed list.
#' @export
linkrs_batch_result <- function(batch) {
  check_batch(batch)
  res <- .Call(C_linkrs_batch_result_json, batch$ptr)
  from_json(payload_or_raise(res, batch$parent))
}

#' Prepare a statement whose @name parameters can be bound.
#' @export
linkrs_prepare <- function(session, sql) {
  check_session(session)
  res <- .Call(C_linkrs_prepare, session$ptr, tostring(sql, "sql"))
  stmt <- new_handle("linkrs_stmt", payload_or_raise(res, session), parent = session)
  reg.finalizer(stmt,
    function(e) tryCatch(linkrs_stmt_free(e), error = function(unused) NULL),
    onexit = TRUE)
  stmt
}

#' Free a prepared statement; safe to call more than once.
#' @export
linkrs_stmt_free <- function(stmt) {
  if (!inherits(stmt, "linkrs_stmt") || is.null(stmt$ptr)) {
    return(invisible(FALSE))
  }
  res <- .Call(C_linkrs_stmt_free, stmt$ptr)
  stmt$ptr <- NULL
  raise_if_failed(res, stmt$parent)
  invisible(TRUE)
}

#' Whether the prepared statement has been closed.
#' @export
linkrs_stmt_closed <- function(stmt) {
  if (!inherits(stmt, "linkrs_stmt") || is.null(stmt$ptr)) {
    return(TRUE)
  }
  FALSE
}

#' Bind one @name parameter; rebinding replaces the previous value.
#' @export
linkrs_stmt_bind <- function(stmt, name, value) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_bind, stmt$ptr, tostring(name, "name"), value)
  raise_if_failed(res, stmt$parent)
  invisible(NULL)
}

#' Merge a named list of @name bindings into the statement.
#' @export
linkrs_stmt_bind_many <- function(stmt, params = list()) {
  check_stmt(stmt)
  if (!is.list(params)) {
    stop_linkrs(20L, "params must be a named list of scalars")
  }
  res <- .Call(C_linkrs_stmt_bind_many, stmt$ptr, params)
  raise_if_failed(res, stmt$parent)
  invisible(NULL)
}

#' Remove every bound parameter.
#' @export
linkrs_stmt_clear_bindings <- function(stmt) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_clear_bindings, stmt$ptr)
  raise_if_failed(res, stmt$parent)
  invisible(NULL)
}

#' Reset the statement for re-execution.
#' @export
linkrs_stmt_reset <- function(stmt) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_reset, stmt$ptr)
  raise_if_failed(res, stmt$parent)
  invisible(NULL)
}

#' Execute the statement with its current bindings.
#' @export
linkrs_stmt_execute <- function(stmt) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_execute, stmt$ptr)
  session <- stmt$parent
  result <- new_handle("linkrs_result", payload_or_raise(res, session), parent = session)
  reg.finalizer(result,
    function(e) tryCatch(linkrs_result_free(e), error = function(unused) NULL),
    onexit = TRUE)
  result
}

#' Execute the statement and return the number of rows returned.
#' @export
linkrs_stmt_execute_update <- function(stmt) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_execute_update, stmt$ptr)
  payload_or_raise(res, stmt$parent)
}

#' Number of distinct @name parameters in the statement.
#' @export
linkrs_stmt_param_count <- function(stmt) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_param_count, stmt$ptr)
  as.integer(payload_or_raise(res, stmt$parent))
}

#' Parameter name at a 1-based index, or NULL when out of range.
#' @export
linkrs_stmt_param_name <- function(stmt, index) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_param_name, stmt$ptr, as.integer(index) - 1L)
  payload_or_raise(res, stmt$parent)
}

#' Every parameter name in prepare-text order.
#' @export
linkrs_stmt_param_names <- function(stmt) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_param_names, stmt$ptr)
  payload_or_raise(res, stmt$parent)
}

#' Execute once per parameter object; returns total rows returned.
#' @export
linkrs_stmt_execute_repeated <- function(stmt, batches) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_execute_repeated, stmt$ptr,
    to_json_text(batches, "batches"))
  payload_or_raise(res, stmt$parent)
}

#' SQL text the statement was prepared from.
#' @export
linkrs_stmt_query <- function(stmt) {
  check_stmt(stmt)
  res <- .Call(C_linkrs_stmt_query, stmt$ptr)
  payload_or_raise(res, stmt$parent)
}

#' Assign a $name session variable.
#' @export
linkrs_set_variable <- function(session, name, value) {
  check_session(session)
  res <- .Call(C_linkrs_set_variable, session$ptr, tostring(name, "name"), value)
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Remove a session variable; raises not-found when absent.
#' @export
linkrs_remove_variable <- function(session, name) {
  check_session(session)
  res <- .Call(C_linkrs_remove_variable, session$ptr, tostring(name, "name"))
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Read one session variable in engine serde encoding.
#' @export
linkrs_get_variable <- function(session, name) {
  check_session(session)
  res <- .Call(C_linkrs_get_variable, session$ptr, tostring(name, "name"))
  from_json(payload_or_raise(res, session))
}

#' All session variables in engine serde encoding.
#' @export
linkrs_variables_snapshot <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_variables_snapshot, session$ptr)
  from_json(payload_or_raise(res, session))
}

#' Search the fulltext index over (tag, field).
#' @export
linkrs_fulltext_search <- function(session, tag, field, query, limit = 10L) {
  check_session(session)
  res <- .Call(C_linkrs_fulltext_search, session$ptr, tostring(tag, "tag"),
    tostring(field, "field"), tostring(query, "query"), as.numeric(limit))
  from_json(payload_or_raise(res, session))
}

#' Fused fulltext + vector search over (tag, field).
#' @export
linkrs_hybrid_search <- function(session, tag, field, strategy = "rrf",
                                 alpha = 0.5, rrf_k = 0L, per_branch_limit = 10L,
                                 fused_limit = 10L, yield_fields = list(),
                                 query_text = "", vector = list()) {
  check_session(session)
  res <- .Call(C_linkrs_hybrid_search, session$ptr, tostring(tag, "tag"),
    tostring(field, "field"), tostring(strategy, "strategy"), as.numeric(alpha),
    as.integer(rrf_k), as.numeric(per_branch_limit), as.numeric(fused_limit),
    to_json_array_arg(yield_fields, "yield_fields"), tostring(query_text, "query_text"),
    to_json_array_arg(vector, "vector"))
  from_json(payload_or_raise(res, session))
}

#' Create a vector index over (tag, field) and return its collection name.
#' @export
linkrs_vector_create_index <- function(session, tag, field, vector_size,
                                       distance = "cosine") {
  check_session(session)
  res <- .Call(C_linkrs_vector_create_index, session$ptr, tostring(tag, "tag"),
    tostring(field, "field"), as.numeric(vector_size), tostring(distance, "distance"))
  payload_or_raise(res, session)
}

#' Drop the vector index over (tag, field).
#' @export
linkrs_vector_drop_index <- function(session, tag, field) {
  check_session(session)
  res <- .Call(C_linkrs_vector_drop_index, session$ptr, tostring(tag, "tag"),
    tostring(field, "field"))
  raise_if_failed(res, session)
  invisible(NULL)
}

#' Search the vector index over (tag, field).
#' @export
linkrs_vector_search <- function(session, tag, field, vector, limit = 10L,
                                 threshold = -1) {
  check_session(session)
  res <- .Call(C_linkrs_vector_search, session$ptr, tostring(tag, "tag"),
    tostring(field, "field"), to_json_array_arg(vector, "vector"),
    as.numeric(limit), as.numeric(threshold))
  from_json(payload_or_raise(res, session))
}

#' Generate a migration plan for a label.
#' @export
linkrs_migration_plan <- function(db, space, label, is_edge = FALSE,
                                  from_version = 0, to_version = 0,
                                  expand_contract = FALSE) {
  check_db(db)
  res <- .Call(C_linkrs_migration_plan_json, db$ptr, tostring(space, "space"),
    tostring(label, "label"), to_flag(is_edge, "is_edge"), as.numeric(from_version),
    as.numeric(to_version), to_flag(expand_contract, "expand_contract"))
  from_json(payload_or_raise(res))
}

migration_report_from_payload <- function(res) {
  report <- payload_or_raise(res)
  report$errors <- from_json(report$errors_json)
  report$errors_json <- NULL
  report
}

#' Execute a migration plan (list or JSON string); returns a report list.
#' @export
linkrs_migration_execute <- function(db, plan) {
  check_db(db)
  res <- .Call(C_linkrs_migration_execute, db$ptr, to_json_text(plan, "plan"))
  migration_report_from_payload(res)
}

#' Roll back a migration plan (list or JSON string); returns a report list.
#' @export
linkrs_migration_rollback <- function(db, plan) {
  check_db(db)
  res <- .Call(C_linkrs_migration_rollback, db$ptr, to_json_text(plan, "plan"))
  migration_report_from_payload(res)
}

#' Library version string.
#' @export
linkrs_libversion <- function() {
  res <- .Call(C_linkrs_libversion)
  payload_or_raise(res)
}

#' Whether the cell at (row, col) (both 1-based) is an explicit NULL.
#' @export
linkrs_cell_is_null <- function(result, row, col) {
  check_result(result)
  res <- .Call(C_linkrs_cell_is_null, result$ptr, as.numeric(row) - 1,
    as.integer(col) - 1L)
  payload_or_raise(res)
}

#' Integer cell by column name.
#' @export
linkrs_get_int <- function(result, row, col) {
  check_result(result)
  res <- .Call(C_linkrs_get_int, result$ptr, as.numeric(row) - 1,
    tostring(col, "col"))
  payload_or_raise(res)
}

#' Integer cell by column index.
#' @export
linkrs_get_int_by_index <- function(result, row, index) {
  check_result(result)
  res <- .Call(C_linkrs_get_int_by_index, result$ptr, as.numeric(row) - 1,
    as.integer(index) - 1L)
  payload_or_raise(res)
}

#' Floating-point cell by column name.
#' @export
linkrs_get_float <- function(result, row, col) {
  check_result(result)
  res <- .Call(C_linkrs_get_float, result$ptr, as.numeric(row) - 1,
    tostring(col, "col"))
  payload_or_raise(res)
}

#' Floating-point cell by column index.
#' @export
linkrs_get_float_by_index <- function(result, row, index) {
  check_result(result)
  res <- .Call(C_linkrs_get_float_by_index, result$ptr, as.numeric(row) - 1,
    as.integer(index) - 1L)
  payload_or_raise(res)
}

#' Boolean cell by column name.
#' @export
linkrs_get_bool <- function(result, row, col) {
  check_result(result)
  res <- .Call(C_linkrs_get_bool, result$ptr, as.numeric(row) - 1,
    tostring(col, "col"))
  payload_or_raise(res)
}

#' Boolean cell by column index.
#' @export
linkrs_get_bool_by_index <- function(result, row, index) {
  check_result(result)
  res <- .Call(C_linkrs_get_bool_by_index, result$ptr, as.numeric(row) - 1,
    as.integer(index) - 1L)
  payload_or_raise(res)
}

#' String cell by column name.
#' @export
linkrs_get_string <- function(result, row, col) {
  check_result(result)
  res <- .Call(C_linkrs_get_string, result$ptr, as.numeric(row) - 1,
    tostring(col, "col"))
  payload_or_raise(res)
}

#' String cell by column index.
#' @export
linkrs_get_string_by_index <- function(result, row, index) {
  check_result(result)
  res <- .Call(C_linkrs_get_string_by_index, result$ptr, as.numeric(row) - 1,
    as.integer(index) - 1L)
  payload_or_raise(res)
}

#' Binary cell by column name as a raw vector.
#' @export
linkrs_get_blob <- function(result, row, col) {
  check_result(result)
  res <- .Call(C_linkrs_get_blob, result$ptr, as.numeric(row) - 1,
    tostring(col, "col"))
  payload_or_raise(res)
}

#' Binary cell by column index as a raw vector.
#' @export
linkrs_get_blob_by_index <- function(result, row, index) {
  check_result(result)
  res <- .Call(C_linkrs_get_blob_by_index, result$ptr, as.numeric(row) - 1,
    as.integer(index) - 1L)
  payload_or_raise(res)
}

#' Load a dynamic UDF extension library from a path.
#' @export
linkrs_load_extension <- function(session, path) {
  check_session(session)
  res <- .Call(C_linkrs_load_extension, session$ptr, tostring(path, "path"))
  raise_if_failed(res, session)
  invisible(TRUE)
}

#' Unload a previously loaded dynamic UDF extension by name.
#' @export
linkrs_unload_extension <- function(session, name) {
  check_session(session)
  res <- .Call(C_linkrs_unload_extension, session$ptr, tostring(name, "name"))
  raise_if_failed(res, session)
  invisible(TRUE)
}

#' Reload a loaded extension; TRUE when the library was reloaded.
#' @export
linkrs_reload_extension <- function(session, name) {
  check_session(session)
  res <- .Call(C_linkrs_reload_extension, session$ptr, tostring(name, "name"))
  as.logical(payload_or_raise(res, session))
}

#' All loaded extensions as a parsed list.
#' @export
linkrs_list_extensions <- function(session) {
  check_session(session)
  res <- .Call(C_linkrs_list_extensions, session$ptr)
  payload <- payload_or_raise(res, session)
  if (is.null(payload)) {
    return(list())
  }
  from_json(payload)
}

#' Install an extension from a source string; returns its registered name.
#' @export
linkrs_install_extension <- function(session, source) {
  check_session(session)
  res <- .Call(C_linkrs_install_extension, session$ptr,
    tostring(source, "source"))
  payload_or_raise(res, session)
}

#' Create a busy handler with timeout_ms milliseconds; 0 means no wait.
#' @export
linkrs_busy_handler <- function(timeout_ms = 0L) {
  res <- .Call(C_linkrs_busy_handler_create, as.numeric(timeout_ms))
  handler <- new_handle("linkrs_busy", payload_or_raise(res))
  reg.finalizer(handler,
    function(e) tryCatch(linkrs_busy_handler_free(e), error = function(unused) NULL),
    onexit = TRUE)
  handler
}

#' Release a busy handler; safe to call more than once.
#' @export
linkrs_busy_handler_free <- function(handler) {
  if (!inherits(handler, "linkrs_busy") || is.null(handler$ptr)) {
    return(invisible(FALSE))
  }
  res <- .Call(C_linkrs_busy_handler_free, handler$ptr)
  handler$ptr <- NULL
  raise_if_failed(res)
  invisible(TRUE)
}

#' Whether the busy handler has been closed.
#' @export
linkrs_busy_handler_closed <- function(handler) {
  if (!inherits(handler, "linkrs_busy") || is.null(handler$ptr)) {
    return(TRUE)
  }
  FALSE
}

#' Record one busy wait step; TRUE means keep waiting.
#' @export
linkrs_busy_handler_handle <- function(handler) {
  check_busy(handler)
  res <- .Call(C_linkrs_busy_handler_handle, handler$ptr)
  payload_or_raise(res)
}

#' Whether the busy timeout has expired.
#' @export
linkrs_busy_handler_is_timeout <- function(handler) {
  check_busy(handler)
  res <- .Call(C_linkrs_busy_handler_is_timeout, handler$ptr)
  payload_or_raise(res)
}

#' Number of retry steps recorded so far.
#' @export
linkrs_busy_handler_retry_count <- function(handler) {
  check_busy(handler)
  res <- .Call(C_linkrs_busy_handler_retry_count, handler$ptr)
  payload_or_raise(res)
}

#' Elapsed milliseconds since creation or the last reset.
#' @export
linkrs_busy_handler_elapsed_ms <- function(handler) {
  check_busy(handler)
  res <- .Call(C_linkrs_busy_handler_elapsed_ms, handler$ptr)
  payload_or_raise(res)
}

#' Reset the retry count and elapsed timer.
#' @export
linkrs_busy_handler_reset <- function(handler) {
  check_busy(handler)
  res <- .Call(C_linkrs_busy_handler_reset, handler$ptr)
  raise_if_failed(res)
  invisible(TRUE)
}
