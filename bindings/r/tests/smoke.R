library(linkrs)

fail <- function(msg) {
  stop(sprintf("smoke failure: %s", msg))
}

expect_equal <- function(actual, expected, what) {
  if (!isTRUE(all.equal(actual, expected, check.attributes = FALSE))) {
    fail(sprintf("%s: got %s, want %s",
      what, paste(deparse(actual), collapse = " "),
      paste(deparse(expected), collapse = " ")))
  }
}

expect_true <- function(value, what) {
  if (!isTRUE(value)) {
    fail(what)
  }
}

expect_null <- function(value, what) {
  if (!is.null(value)) {
    fail(what)
  }
}

db <- linkrs_open_memory()
on.exit(tryCatch(linkrs_close(db), error = function(unused) NULL), add = TRUE)

linkrs_create_space(db, "g")
expect_equal(linkrs_list_spaces(db), list("g"), "list_spaces")
expect_true(!is.null(linkrs_get_space(db, "g")), "get_space")
expect_null(linkrs_get_space(db, "missing"), "get_space missing")

linkrs_create_tag(db, "g", "user",
  list(list(name = "name", data_type = "String", nullable = TRUE,
            default = NULL, comment = NULL)))
expect_equal(linkrs_list_tags(db, "g"), list("user"), "list_tags")
expect_true(!is.null(linkrs_get_tag(db, "g", "user")), "get_tag")
linkrs_create_edge_type(db, "g", "knows",
  list(list(name = "since", data_type = "BigInt", nullable = TRUE,
            default = NULL, comment = NULL)))
expect_equal(linkrs_list_edge_types(db, "g"), list("knows"), "list_edge_types")
expect_true(!is.null(linkrs_get_edge_type(db, "g", "knows")), "get_edge_type")

session <- linkrs_session(db)
on.exit(tryCatch(linkrs_session_close(session), error = function(unused) NULL), add = TRUE)
linkrs_use_space(session, "g")
expect_equal(linkrs_current_space(session), "g", "current_space")
linkrs_validate_query(session, "SHOW SPACES")

result <- linkrs_execute(session, "SHOW SPACES")
on.exit(tryCatch(linkrs_result_free(result), error = function(unused) NULL), add = TRUE)
expect_true(!linkrs_result_closed(result), "result open")
expect_true(linkrs_row_count(result) >= 1, "row_count")
expect_true(length(linkrs_column_names(result)) > 0, "column_names")
rows <- linkrs_rows(result)
expect_equal(length(rows), linkrs_row_count(result), "rows length")
expect_equal(linkrs_row(result, 1), rows[[1]], "first row")
linkrs_result_free(result)
expect_true(linkrs_result_closed(result), "result closed")

config <- linkrs_config_new()
expect_true(!linkrs_config_closed(config), "config open")
linkrs_config_free(config)
expect_true(linkrs_config_closed(config), "config closed")

explained <- linkrs_explain_query(session, "SHOW SPACES")
linkrs_result_free(explained)

stats <- linkrs_statistics(session)
expect_true(!is.null(stats$total_changes), "statistics")

txn <- linkrs_begin(session)
expect_true(!linkrs_txn_closed(txn), "txn open")
inner <- linkrs_txn_execute(txn, "SHOW SPACES")
expect_true(linkrs_row_count(inner) >= 1, "txn row_count")
linkrs_result_free(inner)
save <- linkrs_savepoint(txn, "sp1")
linkrs_rollback_to_savepoint(txn, save)
linkrs_release_savepoint(txn, save)
linkrs_txn_commit(txn)
err <- tryCatch({ linkrs_txn_commit(txn); NULL }, error = function(e) e)
expect_true(!is.null(err) && is_misuse(err), "double commit is misuse")
linkrs_txn_free(txn)
expect_true(linkrs_txn_closed(txn), "txn closed")

ro <- linkrs_begin_readonly(session)
linkrs_txn_rollback(ro)
linkrs_txn_free(ro)

expect_true(nzchar(linkrs_libversion()), "libversion")
typed <- linkrs_execute(session, "RETURN 1 AS n, 1.5 AS f, true AS b, 'hi' AS s")
expect_true(!linkrs_cell_is_null(typed, 1, 1), "cell_is_null")
expect_equal(linkrs_get_int(typed, 1, "n"), 1, "get_int")
expect_equal(linkrs_get_int_by_index(typed, 1, 1), 1, "get_int_by_index")
expect_equal(linkrs_get_float(typed, 1, "f"), 1.5, "get_float")
expect_equal(linkrs_get_float_by_index(typed, 1, 2), 1.5, "get_float_by_index")
expect_true(linkrs_get_bool(typed, 1, "b"), "get_bool")
expect_true(linkrs_get_bool_by_index(typed, 1, 3), "get_bool_by_index")
expect_equal(linkrs_get_string(typed, 1, "s"), "hi", "get_string")
expect_equal(linkrs_get_string_by_index(typed, 1, 4), "hi", "get_string_by_index")
err <- tryCatch({ linkrs_get_int(typed, 1, "s"); NULL }, error = function(e) e)
expect_true(!is.null(err) && is_mismatch(err), "string cell as int is mismatch")
err <- tryCatch({ linkrs_get_string(typed, 1, "n"); NULL }, error = function(e) e)
expect_true(!is.null(err) && is_mismatch(err), "int cell as string is mismatch")
err <- tryCatch({ linkrs_cell_is_null(typed, 99, 1); NULL }, error = function(e) e)
expect_true(!is.null(err) && is_misuse(err), "out-of-range cell is misuse")
linkrs_result_free(typed)

null_result <- linkrs_execute_params(session, "RETURN @param_0 AS v", list(NULL))
expect_true(linkrs_cell_is_null(null_result, 1, 1), "null cell")
linkrs_result_free(null_result)

payload <- as.raw(c(0, 1, 255, 98, 105, 110))
blob_result <- linkrs_execute_params(session, "RETURN @param_0 AS blob", list(payload))
expect_equal(linkrs_get_blob(blob_result, 1, "blob"), payload, "get_blob")
expect_equal(linkrs_get_blob_by_index(blob_result, 1, 1), payload, "get_blob_by_index")
err <- tryCatch({ linkrs_get_string(blob_result, 1, "blob"); NULL }, error = function(e) e)
expect_true(!is.null(err) && is_mismatch(err), "blob cell as string is mismatch")
linkrs_result_free(blob_result)

expect_equal(length(linkrs_list_extensions(session)), 0L, "list_extensions empty")
err <- tryCatch({ linkrs_unload_extension(session, "missing"); NULL }, error = function(e) e)
expect_true(!is.null(err) && is_linkrs_error(err), "unload missing extension fails")
err <- tryCatch({ linkrs_reload_extension(session, "missing"); NULL }, error = function(e) e)
expect_true(!is.null(err) && is_linkrs_error(err), "reload missing extension fails")
err <- tryCatch({ linkrs_load_extension(session, "/nonexistent/x.so"); NULL }, error = function(e) e)
expect_true(!is.null(err) && is_linkrs_error(err), "load missing extension fails")
err <- tryCatch({ linkrs_install_extension(session, "/nonexistent/x.so"); NULL }, error = function(e) e)
expect_true(!is.null(err) && is_linkrs_error(err), "install missing extension fails")

handler <- linkrs_busy_handler(50)
expect_true(linkrs_busy_handler_handle(handler), "busy handler continues")
expect_true(linkrs_busy_handler_retry_count(handler) >= 1, "busy retry count")
expect_true(linkrs_busy_handler_elapsed_ms(handler) >= 0, "busy elapsed")
expect_true(!linkrs_busy_handler_is_timeout(handler), "busy not timed out")
linkrs_busy_handler_reset(handler)
expect_equal(linkrs_busy_handler_retry_count(handler), 0, "busy reset")
linkrs_busy_handler_free(handler)
expect_true(linkrs_busy_handler_closed(handler), "busy closed")

linkrs_drop_edge_type(db, "g", "knows")
linkrs_drop_tag(db, "g", "user")
linkrs_drop_space(db, "g")
expect_equal(length(linkrs_list_spaces(db)), 0L, "spaces after drop")

err <- tryCatch({ linkrs_use_space(session, "no_such_space"); NULL },
  error = function(e) e)
expect_true(!is.null(err) && is_linkrs_error(err) && linkrs_code(err) == 10L,
  "missing space maps to IO error")
err <- tryCatch({ linkrs_validate_query(session, "!!! not a query !!!"); NULL },
  error = function(e) e)
expect_true(!is.null(err) && linkrs_code(err) == 1L && linkrs_extended(err) == 1000L,
  "garbage query maps to general error with syntax extended code")

traced <- character()
linkrs_set_trace(session, function(sql) {
  traced <<- c(traced, sql)
})
linkrs_create_function(session, "r_add", 2L, function(args) {
  args[[1]] + args[[2]]
}, destroy = function() NULL)
callback_result <- linkrs_execute(session, "RETURN r_add(2, 3) AS value")
expect_equal(linkrs_get_int(callback_result, 1, "value"), 5, "r callback result")
linkrs_result_free(callback_result)
linkrs_delete_function(session, "r_add")
err <- tryCatch({ linkrs_execute(session, "RETURN r_add(1, 2) AS value"); NULL },
  error = function(e) e)
expect_true(!is.null(err) && is_linkrs_error(err), "deleted r callback fails")
linkrs_set_trace(session, NULL)
linkrs_set_update_hook(session, function(operation, database, table, rowid) NULL)
linkrs_set_update_hook(session, NULL)
expect_true(length(traced) > 0L, "trace captured sql")

linkrs_session_close(session)
linkrs_close(db)

cat("linkrs R smoke passed\n")
