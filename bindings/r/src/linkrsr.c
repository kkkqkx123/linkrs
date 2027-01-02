/* Uniform .Call bridge over the Linkrs C API.
 *
 * Each entry returns a 3-list: code (integer status), payload (result value
 * or NULL), errmsg (message string or NULL). Error mapping stays in R: the
 * bridge never signals Linkrs failures itself, it only reports them. Only
 * programming errors in the SEXP shapes use Rf_error.
 *
 * Handles cross as external pointers tagged by kind ("linkrs_db",
 * "linkrs_config", "linkrs_session", "linkrs_result", "linkrs_txn") with a
 * C finalizer that releases whatever the R layer forgot to close. Text
 * arrives as UTF-8 strings and JSON outputs leave marked CE_UTF8.
 * Query parameters arrive as an R list of scalars: NULL, logical,
 * integer, double, single strings and raw vectors map to the value scalars
 * (raw becomes a binary blob); doubles stay floats even when whole.
 */
#include <R.h>
#include <Rinternals.h>
#include <R_ext/Rdynload.h>

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "linkrs.h"

typedef struct linkrs_t db_t;
typedef struct linkrs_config_t config_t;
typedef struct linkrs_session_t session_t;
typedef struct linkrs_result_t result_t;
typedef struct linkrs_txn_t txn_t;
typedef struct linkrs_batch_t batch_t;
typedef struct linkrs_stmt_t stmt_t;
typedef struct linkrs_busy_handler_t busy_handler_t;

static SEXP tag_db = NULL;
static SEXP tag_config = NULL;
static SEXP tag_session = NULL;
static SEXP tag_result = NULL;
static SEXP tag_txn = NULL;
static SEXP tag_batch = NULL;
static SEXP tag_stmt = NULL;
static SEXP tag_busy = NULL;

/* Called once from R_init_linkrs (see init.c). Symbols are permanent. */
void linkrs_init_tags(void) {
    tag_db = install("linkrs_db");
    tag_config = install("linkrs_config");
    tag_session = install("linkrs_session");
    tag_result = install("linkrs_result");
    tag_txn = install("linkrs_txn");
    tag_batch = install("linkrs_batch");
    tag_stmt = install("linkrs_stmt");
    tag_busy = install("linkrs_busy");
}

static void free_db(SEXP ext) {
    db_t *db = (db_t *)R_ExternalPtrAddr(ext);
    if (db != NULL) {
        linkrs_close(db);
        R_ClearExternalPtr(ext);
    }
}

static void free_config(SEXP ext) {
    config_t *cfg = (config_t *)R_ExternalPtrAddr(ext);
    if (cfg != NULL) {
        linkrs_config_free(cfg);
        R_ClearExternalPtr(ext);
    }
}

static void hook_entries_release_session(session_t *session);

static void free_session(SEXP ext) {
    session_t *s = (session_t *)R_ExternalPtrAddr(ext);
    if (s != NULL) {
        linkrs_session_close(s);
        hook_entries_release_session(s);
        R_ClearExternalPtr(ext);
    }
}

static void free_result(SEXP ext) {
    result_t *r = (result_t *)R_ExternalPtrAddr(ext);
    if (r != NULL) {
        linkrs_result_free(r);
        R_ClearExternalPtr(ext);
    }
}

static void free_txn(SEXP ext) {
    txn_t *t = (txn_t *)R_ExternalPtrAddr(ext);
    if (t != NULL) {
        linkrs_txn_free(t);
        R_ClearExternalPtr(ext);
    }
}

static void free_batch(SEXP ext) {
    batch_t *batch = (batch_t *)R_ExternalPtrAddr(ext);
    if (batch != NULL) {
        linkrs_batch_free(batch);
        R_ClearExternalPtr(ext);
    }
}

static void free_stmt(SEXP ext) {
    stmt_t *stmt = (stmt_t *)R_ExternalPtrAddr(ext);
    if (stmt != NULL) {
        linkrs_stmt_free(stmt);
        R_ClearExternalPtr(ext);
    }
}

static void free_busy(SEXP ext) {
    busy_handler_t *handler = (busy_handler_t *)R_ExternalPtrAddr(ext);
    if (handler != NULL) {
        linkrs_busy_handler_free(handler);
        R_ClearExternalPtr(ext);
    }
}

static SEXP make_ptr(void *p, SEXP tag, R_CFinalizer_t fin) {
    SEXP ext = PROTECT(R_MakeExternalPtr(p, tag, R_NilValue));
    R_RegisterCFinalizerEx(ext, fin, TRUE);
    UNPROTECT(1);
    return ext;
}

static void *checked_ptr(SEXP ext, SEXP tag) {
    if (TYPEOF(ext) != EXTPTRSXP || R_ExternalPtrTag(ext) != tag) {
        return NULL;
    }
    return R_ExternalPtrAddr(ext);
}

static SEXP make_result(int code, SEXP payload, const char *msg) {
    SEXP res = PROTECT(allocVector(VECSXP, 3));
    SEXP names = PROTECT(allocVector(STRSXP, 3));
    SET_STRING_ELT(names, 0, mkChar("code"));
    SET_STRING_ELT(names, 1, mkChar("payload"));
    SET_STRING_ELT(names, 2, mkChar("errmsg"));
    setAttrib(res, R_NamesSymbol, names);
    SET_VECTOR_ELT(res, 0, ScalarInteger(code));
    SET_VECTOR_ELT(res, 1, payload ? payload : R_NilValue);
    if (msg) {
        SET_VECTOR_ELT(res, 2, ScalarString(mkCharCE(msg, CE_UTF8)));
    } else {
        SET_VECTOR_ELT(res, 2, R_NilValue);
    }
    UNPROTECT(2);
    return res;
}

#define RETURN3(code, payload, msg)                 \
    do {                                            \
        SEXP keep_ = (payload);                     \
        PROTECT(keep_);                             \
        SEXP out_ = make_result((code), keep_, (msg)); \
        UNPROTECT(1);                               \
        return out_;                                \
    } while (0)

/* Thread-local detail; empty string counts as no message. */
static char *fetch_message(void) {
    char buf[4096];
    int32_t n = linkrs_errmsg(buf, sizeof(buf));
    if (n <= 0) {
        return NULL;
    }
    if ((size_t)n >= sizeof(buf)) {
        n = (int32_t)sizeof(buf) - 1;
    }
    char *copy = (char *)malloc((size_t)n + 1);
    if (!copy) {
        return NULL;
    }
    memcpy(copy, buf, (size_t)n);
    copy[n] = '\0';
    return copy;
}

#define FAIL(code)                                  \
    do {                                            \
        char *msg_ = fetch_message();               \
        SEXP res_ = make_result((code), R_NilValue, msg_); \
        free(msg_);                                 \
        return res_;                                \
    } while (0)

static const char *borrow_str(SEXP value, int *bad) {
    *bad = 0;
    if (isNull(value)) {
        return NULL;
    }
    if (TYPEOF(value) != STRSXP || XLENGTH(value) != 1) {
        *bad = 1;
        return NULL;
    }
    SEXP elt = STRING_ELT(value, 0);
    if (elt == NA_STRING) {
        *bad = 1;
        return NULL;
    }
    return translateCharUTF8(elt);
}

#define NEED_STR(name, sexp)                                                \
    int name##_bad = 0;                                                     \
    const char *name = borrow_str((sexp), &name##_bad);                      \
    if (name##_bad) {                                                       \
        RETURN3(20, R_NilValue, "string argument must be a non-missing single string"); \
    }

static SEXP json_payload(char *text) {
    if (!text) {
        return R_NilValue;
    }
    SEXP out = ScalarString(mkCharCE(text, CE_UTF8));
    linkrs_free_string(text);
    return out;
}

#define NEED_HANDLE(var, type, ext, tagval)                                 \
    type *var = (type *)checked_ptr((ext), (tagval));                        \
    if (var == NULL) {                                                      \
        RETURN3(20, R_NilValue, "handle is closed or of the wrong kind");    \
    }

/* -- database lifecycle and config -- */

SEXP C_linkrs_open(SEXP r_path) {
    NEED_STR(path, r_path);
    if (path == NULL) {
        RETURN3(20, R_NilValue, "path must be a non-missing single string");
    }
    db_t *db = NULL;
    int code = linkrs_open(path, &db);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(db, tag_db, free_db), NULL);
}

SEXP C_linkrs_open_memory(void) {
    db_t *db = NULL;
    int code = linkrs_open_memory(&db);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(db, tag_db, free_db), NULL);
}

SEXP C_linkrs_open_with_config(SEXP r_cfg) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    db_t *db = NULL;
    int code = linkrs_open_with_config(cfg, &db);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(db, tag_db, free_db), NULL);
}

SEXP C_linkrs_close(SEXP r_db) {
    db_t *db = (db_t *)checked_ptr(r_db, tag_db);
    if (db == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    int code = linkrs_close(db);
    if (code != 0) {
        FAIL(code);
    }
    R_ClearExternalPtr(r_db);
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_errcode(SEXP r_db) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    RETURN3(0, ScalarInteger(linkrs_errcode(db)), NULL);
}

SEXP C_linkrs_last_message(void) {
    char *msg = fetch_message();
    SEXP payload = msg ? ScalarString(mkCharCE(msg, CE_UTF8)) : R_NilValue;
    free(msg);
    RETURN3(0, payload, NULL);
}

SEXP C_linkrs_config_new(void) {
    config_t *cfg = linkrs_config_new();
    if (cfg == NULL) {
        FAIL(7);
    }
    RETURN3(0, make_ptr(cfg, tag_config, free_config), NULL);
}

SEXP C_linkrs_config_file(SEXP r_path) {
    NEED_STR(path, r_path);
    if (path == NULL) {
        RETURN3(20, R_NilValue, "path must be a non-missing single string");
    }
    config_t *cfg = linkrs_config_file(path);
    if (cfg == NULL) {
        FAIL(14);
    }
    RETURN3(0, make_ptr(cfg, tag_config, free_config), NULL);
}

SEXP C_linkrs_config_memory(void) {
    config_t *cfg = linkrs_config_memory();
    if (cfg == NULL) {
        FAIL(7);
    }
    RETURN3(0, make_ptr(cfg, tag_config, free_config), NULL);
}

SEXP C_linkrs_config_free(SEXP r_cfg) {
    config_t *cfg = (config_t *)checked_ptr(r_cfg, tag_config);
    if (cfg == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    int code = linkrs_config_free(cfg);
    if (code != 0) {
        FAIL(code);
    }
    R_ClearExternalPtr(r_cfg);
    RETURN3(0, R_NilValue, NULL);
}

/* -- sessions -- */

SEXP C_linkrs_session_create(SEXP r_db) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    session_t *s = NULL;
    int code = linkrs_session_create(db, &s);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(s, tag_session, free_session), NULL);
}

SEXP C_linkrs_session_close(SEXP r_sess) {
    session_t *s = (session_t *)checked_ptr(r_sess, tag_session);
    if (s == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    int code = linkrs_session_close(s);
    if (code != 0) {
        FAIL(code);
    }
    hook_entries_release_session(s);
    R_ClearExternalPtr(r_sess);
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_use_space(SEXP r_sess, SEXP r_name) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(name, r_name);
    int code = linkrs_session_use_space(s, name);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_extended_errcode(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    RETURN3(0, ScalarInteger(linkrs_extended_errcode(s)), NULL);
}

SEXP C_linkrs_error_offset(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    RETURN3(0, ScalarInteger(linkrs_error_offset(s)), NULL);
}

SEXP C_linkrs_current_space(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    char *out = linkrs_session_current_space(s);
    if (out == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    SEXP payload = ScalarString(mkCharCE(out, CE_UTF8));
    linkrs_free_string(out);
    RETURN3(0, payload, NULL);
}

SEXP C_linkrs_statistics(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    struct linkrs_session_statistics_t stats;
    int code = linkrs_session_get_statistics(s, &stats);
    if (code != 0) {
        FAIL(code);
    }
    SEXP payload = PROTECT(allocVector(REALSXP, 4));
    REAL(payload)[0] = (double)stats.last_changes;
    REAL(payload)[1] = (double)stats.total_changes;
    REAL(payload)[2] = (double)stats.last_insert_vertex_id;
    REAL(payload)[3] = (double)stats.last_insert_edge_id;
    SEXP names = PROTECT(allocVector(STRSXP, 4));
    SET_STRING_ELT(names, 0, mkChar("last_changes"));
    SET_STRING_ELT(names, 1, mkChar("total_changes"));
    SET_STRING_ELT(names, 2, mkChar("last_insert_vertex_id"));
    SET_STRING_ELT(names, 3, mkChar("last_insert_edge_id"));
    setAttrib(payload, R_NamesSymbol, names);
    UNPROTECT(2);
    RETURN3(0, payload, NULL);
}

/* -- query parameter packing: R list of scalars to linkrs_value_t -- */

static int pack_values(SEXP r_params, linkrs_value_t **values_out, char ***owned_out) {
    R_xlen_t n = XLENGTH(r_params);
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    if (n > 0) {
        values = (linkrs_value_t *)calloc((size_t)n, sizeof(linkrs_value_t));
        owned = (char **)calloc((size_t)n, sizeof(char *));
        if (!values || !owned) {
            free(values);
            free(owned);
            return 7;
        }
    }
    for (R_xlen_t i = 0; i < n; i++) {
        SEXP elt = VECTOR_ELT(r_params, i);
        switch (TYPEOF(elt)) {
        case NILSXP:
            values[i].type_ = LINKRS_NULL;
            break;
        case LGLSXP:
            if (XLENGTH(elt) != 1 || LOGICAL(elt)[0] == NA_LOGICAL) {
                goto bad;
            }
            values[i].type_ = LINKRS_BOOL;
            values[i].data.boolean = LOGICAL(elt)[0] != 0;
            break;
        case INTSXP:
            if (XLENGTH(elt) != 1 || INTEGER(elt)[0] == NA_INTEGER) {
                goto bad;
            }
            values[i].type_ = LINKRS_INT;
            values[i].data.integer = (int64_t)INTEGER(elt)[0];
            break;
        case REALSXP:
            if (XLENGTH(elt) != 1 || ISNA(REAL(elt)[0])) {
                goto bad;
            }
            values[i].type_ = LINKRS_FLOAT;
            values[i].data.floating = REAL(elt)[0];
            break;
        case RAWSXP: {
            R_xlen_t len = XLENGTH(elt);
            unsigned char *copy = (unsigned char *)malloc(len > 0 ? (size_t)len : 1);
            if (!copy) {
                goto bad;
            }
            if (len > 0) {
                memcpy(copy, RAW(elt), (size_t)len);
            }
            owned[i] = (char *)copy;
            values[i].type_ = LINKRS_BLOB;
            values[i].data.blob.data = copy;
            values[i].data.blob.len = (uintptr_t)len;
            break;
        }
        case STRSXP: {
            if (XLENGTH(elt) != 1 || STRING_ELT(elt, 0) == NA_STRING) {
                goto bad;
            }
            const char *text = translateCharUTF8(STRING_ELT(elt, 0));
            size_t len = strlen(text);
            char *copy = (char *)malloc(len + 1);
            if (!copy) {
                goto bad;
            }
            memcpy(copy, text, len + 1);
            owned[i] = copy;
            values[i].type_ = LINKRS_STRING;
            values[i].data.string.data = copy;
            values[i].data.string.len = (uintptr_t)len;
            break;
        }
        default:
            goto bad;
        }
    }
    *values_out = values;
    *owned_out = owned;
    return 0;
bad:
    if (owned) {
        for (R_xlen_t i = 0; i < n; i++) {
            free(owned[i]);
        }
    }
    free(owned);
    free(values);
    *values_out = NULL;
    *owned_out = NULL;
    return 20;
}

static void drop_values(linkrs_value_t *values, char **owned, R_xlen_t n) {
    if (owned) {
        for (R_xlen_t i = 0; i < n; i++) {
            free(owned[i]);
        }
        free(owned);
    }
    free(values);
}

static void drop_names(char **names, R_xlen_t n) {
    if (!names) {
        return;
    }
    for (R_xlen_t i = 0; i < n; i++) {
        free(names[i]);
    }
    free(names);
}

static void drop_named(linkrs_value_t *values, char **owned, char **names, R_xlen_t n) {
    drop_names(names, n);
    drop_values(values, owned, n);
}

/* Pack a named list into parallel name and value arrays. */
static int pack_named(SEXP r_params, linkrs_value_t **values_out, char ***owned_out,
        char ***names_out, R_xlen_t *count_out) {
    if (TYPEOF(r_params) != VECSXP) {
        return 20;
    }
    R_xlen_t n = XLENGTH(r_params);
    SEXP names = getAttrib(r_params, R_NamesSymbol);
    if (n > 0) {
        if (TYPEOF(names) != STRSXP || XLENGTH(names) != n) {
            return 20;
        }
        for (R_xlen_t i = 0; i < n; i++) {
            if (STRING_ELT(names, i) == NA_STRING) {
                return 20;
            }
            if (strlen(translateCharUTF8(STRING_ELT(names, i))) == 0) {
                return 20;
            }
        }
    }
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    int pack = pack_values(r_params, &values, &owned);
    if (pack != 0) {
        return pack;
    }
    char **name_arr = NULL;
    if (n > 0) {
        name_arr = (char **)calloc((size_t)n, sizeof(char *));
        if (!name_arr) {
            drop_values(values, owned, n);
            return 7;
        }
        for (R_xlen_t i = 0; i < n; i++) {
            const char *text = translateCharUTF8(STRING_ELT(names, i));
            size_t len = strlen(text);
            char *copy = (char *)malloc(len + 1);
            if (!copy) {
                drop_named(values, owned, name_arr, i);
                return 7;
            }
            memcpy(copy, text, len + 1);
            name_arr[i] = copy;
        }
    }
    *values_out = values;
    *owned_out = owned;
    *names_out = name_arr;
    *count_out = n;
    return 0;
}

/* -- queries -- */

SEXP C_linkrs_execute(SEXP r_sess, SEXP r_query) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(query, r_query);
    result_t *r = NULL;
    int code = linkrs_execute(s, query, &r);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(r, tag_result, free_result), NULL);
}

SEXP C_linkrs_execute_params(SEXP r_sess, SEXP r_query, SEXP r_params) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(query, r_query);
    if (TYPEOF(r_params) != VECSXP) {
        RETURN3(20, R_NilValue, "params must be a list of scalars");
    }
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    int pack = pack_values(r_params, &values, &owned);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "params must be NULL, logical, integer, double, single strings or raw");
    }
    result_t *r = NULL;
    int code;
    R_xlen_t n = XLENGTH(r_params);
    if (n == 0) {
        code = linkrs_execute(s, query, &r);
    } else {
        code = linkrs_execute_params(s, query, values, (size_t)n, &r);
    }
    drop_values(values, owned, n);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(r, tag_result, free_result), NULL);
}

SEXP C_linkrs_validate(SEXP r_sess, SEXP r_query) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(query, r_query);
    int code = linkrs_validate_query(s, query);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_explain(SEXP r_sess, SEXP r_query) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(query, r_query);
    result_t *r = NULL;
    int code = linkrs_explain_query(s, query, &r);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(r, tag_result, free_result), NULL);
}

/* -- results -- */

SEXP C_linkrs_result_free(SEXP r_res) {
    result_t *r = (result_t *)checked_ptr(r_res, tag_result);
    if (r == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    int code = linkrs_result_free(r);
    if (code != 0) {
        FAIL(code);
    }
    R_ClearExternalPtr(r_res);
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_column_count(SEXP r_res) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int count = linkrs_column_count(r);
    if (count < 0) {
        FAIL(1);
    }
    RETURN3(0, ScalarInteger(count), NULL);
}

SEXP C_linkrs_row_count(SEXP r_res) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int count = linkrs_row_count(r);
    if (count < 0) {
        FAIL(1);
    }
    RETURN3(0, ScalarReal((double)count), NULL);
}

SEXP C_linkrs_column_names(SEXP r_res) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int count = linkrs_column_count(r);
    if (count < 0) {
        FAIL(1);
    }
    SEXP names = PROTECT(allocVector(STRSXP, count));
    for (int i = 0; i < count; i++) {
        char *name = linkrs_column_name(r, i);
        if (name == NULL) {
            UNPROTECT(1);
            FAIL(1);
        }
        SET_STRING_ELT(names, i, mkCharCE(name, CE_UTF8));
        linkrs_free_string(name);
    }
    UNPROTECT(1);
    RETURN3(0, names, NULL);
}

SEXP C_linkrs_row_to_json(SEXP r_res, SEXP r_row) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    if (TYPEOF(r_row) != REALSXP && TYPEOF(r_row) != INTSXP) {
        RETURN3(20, R_NilValue, "row must be a number");
    }
    int row = TYPEOF(r_row) == REALSXP ? (int)REAL(r_row)[0] : INTEGER(r_row)[0];
    char *text = NULL;
    int code = linkrs_row_to_json(r, row, &text);
    if (code != 0) {
        if (text) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_result_to_json(SEXP r_res) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    char *text = NULL;
    int code = linkrs_result_to_json(r, &text);
    if (code != 0) {
        if (text) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

/* -- transactions -- */

SEXP C_linkrs_txn_begin(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    txn_t *t = NULL;
    int code = linkrs_txn_begin(s, &t);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(t, tag_txn, free_txn), NULL);
}

SEXP C_linkrs_txn_begin_readonly(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    txn_t *t = NULL;
    int code = linkrs_txn_begin_readonly(s, &t);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(t, tag_txn, free_txn), NULL);
}

SEXP C_linkrs_txn_execute(SEXP r_txn, SEXP r_query) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    NEED_STR(query, r_query);
    result_t *r = NULL;
    int code = linkrs_txn_execute(t, query, &r);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(r, tag_result, free_result), NULL);
}

SEXP C_linkrs_txn_execute_params(SEXP r_txn, SEXP r_query, SEXP r_params) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    NEED_STR(query, r_query);
    if (TYPEOF(r_params) != VECSXP) {
        RETURN3(20, R_NilValue, "params must be a list of scalars");
    }
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    int pack = pack_values(r_params, &values, &owned);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "params must be NULL, logical, integer, double, single strings or raw");
    }
    result_t *r = NULL;
    int code;
    R_xlen_t n = XLENGTH(r_params);
    if (n == 0) {
        code = linkrs_txn_execute(t, query, &r);
    } else {
        code = linkrs_txn_execute_params(t, query, values, (size_t)n, &r);
    }
    drop_values(values, owned, n);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(r, tag_result, free_result), NULL);
}

SEXP C_linkrs_txn_commit(SEXP r_txn) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    int code = linkrs_txn_commit(t);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_txn_rollback(SEXP r_txn) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    int code = linkrs_txn_rollback(t);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_txn_free(SEXP r_txn) {
    txn_t *t = (txn_t *)checked_ptr(r_txn, tag_txn);
    if (t == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    linkrs_txn_free(t);
    R_ClearExternalPtr(r_txn);
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_txn_savepoint(SEXP r_txn, SEXP r_name) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    NEED_STR(name, r_name);
    int64_t id = linkrs_txn_savepoint(t, name);
    if (id < 0) {
        FAIL(1);
    }
    RETURN3(0, ScalarReal((double)id), NULL);
}

SEXP C_linkrs_txn_release_savepoint(SEXP r_txn, SEXP r_id) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    SEXP num = PROTECT(coerceVector(r_id, REALSXP));
    int64_t id = (int64_t)REAL(num)[0];
    UNPROTECT(1);
    int code = linkrs_txn_release_savepoint(t, id);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_txn_rollback_to_savepoint(SEXP r_txn, SEXP r_id) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    SEXP num = PROTECT(coerceVector(r_id, REALSXP));
    int64_t id = (int64_t)REAL(num)[0];
    UNPROTECT(1);
    int code = linkrs_txn_rollback_to_savepoint(t, id);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

/* -- schema -- */

SEXP C_linkrs_create_space(SEXP r_db, SEXP r_name, SEXP r_partitions, SEXP r_replicas,
        SEXP r_vid, SEXP r_comment) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(name, r_name);
    NEED_STR(vid, r_vid);
    NEED_STR(comment, r_comment);
    int code = linkrs_create_space(db, name, asInteger(r_partitions), asInteger(r_replicas),
            vid, comment);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_drop_space(SEXP r_db, SEXP r_name) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(name, r_name);
    int code = linkrs_drop_space(db, name);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_list_spaces(SEXP r_db) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    char *text = linkrs_list_spaces(db);
    if (text == NULL) {
        FAIL(1);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_get_space(SEXP r_db, SEXP r_name) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(name, r_name);
    /* NULL means unknown, mirroring the C API. */
    RETURN3(0, json_payload(linkrs_get_space(db, name)), NULL);
}

SEXP C_linkrs_create_tag(SEXP r_db, SEXP r_space, SEXP r_name, SEXP r_props) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    NEED_STR(name, r_name);
    NEED_STR(props, r_props);
    int code = linkrs_create_tag(db, space, name, props);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_drop_tag(SEXP r_db, SEXP r_space, SEXP r_name) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    NEED_STR(name, r_name);
    int code = linkrs_drop_tag(db, space, name);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_list_tags(SEXP r_db, SEXP r_space) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    char *text = linkrs_list_tags(db, space);
    if (text == NULL) {
        FAIL(1);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_get_tag(SEXP r_db, SEXP r_space, SEXP r_name) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    NEED_STR(name, r_name);
    RETURN3(0, json_payload(linkrs_get_tag(db, space, name)), NULL);
}

SEXP C_linkrs_create_edge_type(SEXP r_db, SEXP r_space, SEXP r_name, SEXP r_props) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    NEED_STR(name, r_name);
    NEED_STR(props, r_props);
    int code = linkrs_create_edge_type(db, space, name, props);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_drop_edge_type(SEXP r_db, SEXP r_space, SEXP r_name) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    NEED_STR(name, r_name);
    int code = linkrs_drop_edge_type(db, space, name);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_list_edge_types(SEXP r_db, SEXP r_space) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    char *text = linkrs_list_edge_types(db, space);
    if (text == NULL) {
        FAIL(1);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_get_edge_type(SEXP r_db, SEXP r_space, SEXP r_name) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    NEED_STR(name, r_name);
    RETURN3(0, json_payload(linkrs_get_edge_type(db, space, name)), NULL);
}

/* -- configuration setters and queries -- */

SEXP C_linkrs_config_set_cache_size(SEXP r_cfg, SEXP r_size) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    int code = linkrs_config_set_cache_size(cfg, asInteger(r_size));
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_set_timeout(SEXP r_cfg, SEXP r_timeout) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    int code = linkrs_config_set_timeout(cfg, asInteger(r_timeout));
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_set_read_only(SEXP r_cfg, SEXP r_flag) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    int code = linkrs_config_set_read_only(cfg, asInteger(r_flag));
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_set_create_if_missing(SEXP r_cfg, SEXP r_flag) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    int code = linkrs_config_set_create_if_missing(cfg, asInteger(r_flag));
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_set_enable_wal(SEXP r_cfg, SEXP r_flag) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    int code = linkrs_config_set_enable_wal(cfg, asInteger(r_flag));
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_set_checkpoint_on_close(SEXP r_cfg, SEXP r_flag) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    int code = linkrs_config_set_checkpoint_on_close(cfg, asInteger(r_flag));
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_set_sync_mode(SEXP r_cfg, SEXP r_mode) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    int code = linkrs_config_set_sync_mode(cfg, asInteger(r_mode));
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_set_vector_enabled(SEXP r_cfg, SEXP r_flag) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    int code = linkrs_config_set_vector_enabled(cfg, asInteger(r_flag));
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_set_vector_local_dir(SEXP r_cfg, SEXP r_dir) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    NEED_STR(dir, r_dir);
    if (dir == NULL) {
        RETURN3(20, R_NilValue, "dir must be a non-missing single string");
    }
    int code = linkrs_config_set_vector_local_dir(cfg, dir);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_set_vector_qdrant(SEXP r_cfg, SEXP r_client) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    NEED_STR(client, r_client);
    if (client == NULL) {
        RETURN3(20, R_NilValue, "client must be a non-missing single string");
    }
    int code = linkrs_config_set_vector_qdrant(cfg, client);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_config_is_memory(SEXP r_cfg) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    int flag = linkrs_config_is_memory(cfg);
    if (flag < 0) {
        RETURN3(20, R_NilValue, "config handle is invalid");
    }
    RETURN3(0, ScalarLogical(flag != 0), NULL);
}

SEXP C_linkrs_config_get_path(SEXP r_cfg) {
    NEED_HANDLE(cfg, config_t, r_cfg, tag_config);
    RETURN3(0, json_payload(linkrs_config_get_path(cfg)), NULL);
}

SEXP C_linkrs_get_config_value(SEXP r_db, SEXP r_section, SEXP r_key) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(section, r_section);
    NEED_STR(key, r_key);
    RETURN3(0, json_payload(linkrs_config_get_value(db, section, key)), NULL);
}

SEXP C_linkrs_update_config_value(SEXP r_db, SEXP r_section, SEXP r_key, SEXP r_value) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(section, r_section);
    NEED_STR(key, r_key);
    NEED_STR(value, r_value);
    int code = linkrs_config_update_value(db, section, key, value);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_reset_config_value(SEXP r_db, SEXP r_section, SEXP r_key) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(section, r_section);
    NEED_STR(key, r_key);
    int code = linkrs_config_reset_value(db, section, key);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_bulk_update_config(SEXP r_db, SEXP r_updates) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(updates, r_updates);
    if (updates == NULL) {
        RETURN3(20, R_NilValue, "updates must be a JSON string");
    }
    int code = linkrs_config_bulk_update(db, updates);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

/* -- database overview, export and transaction operations -- */

SEXP C_linkrs_overview(SEXP r_db) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    char *text = linkrs_database_overview(db);
    if (text == NULL) {
        FAIL(1);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_export_to_file(SEXP r_db, SEXP r_query, SEXP r_path, SEXP r_format) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(query, r_query);
    NEED_STR(path, r_path);
    uint64_t rows = 0;
    int code = linkrs_export_to_file(db, query, path, asInteger(r_format), &rows);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarReal((double)rows), NULL);
}

SEXP C_linkrs_export_result_to_file(SEXP r_sess, SEXP r_res, SEXP r_path, SEXP r_format) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_HANDLE(r, result_t, r_res, tag_result);
    NEED_STR(path, r_path);
    uint64_t rows = 0;
    int code = linkrs_export_result_to_file(s, r, path, asInteger(r_format), &rows);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarReal((double)rows), NULL);
}

SEXP C_linkrs_kill_transaction(SEXP r_db, SEXP r_id) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    SEXP num = PROTECT(coerceVector(r_id, REALSXP));
    uint64_t id = (uint64_t)REAL(num)[0];
    UNPROTECT(1);
    int code = linkrs_kill_transaction(db, id);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_transaction_count(SEXP r_db) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    int count = linkrs_transaction_count(db);
    if (count < 0) {
        FAIL(1);
    }
    RETURN3(0, ScalarInteger(count), NULL);
}

SEXP C_linkrs_transaction_list(SEXP r_db) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    char *text = linkrs_transaction_list(db);
    if (text == NULL) {
        FAIL(1);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_transaction_metrics(SEXP r_db) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    char *text = linkrs_transaction_metrics(db);
    if (text == NULL) {
        FAIL(1);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_label_version_history(SEXP r_db, SEXP r_space, SEXP r_label, SEXP r_is_edge) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    NEED_STR(label, r_label);
    RETURN3(0, json_payload(linkrs_label_version_history(db, space, label,
            asInteger(r_is_edge))), NULL);
}

SEXP C_linkrs_applied_versions(SEXP r_db, SEXP r_space, SEXP r_label, SEXP r_is_edge) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    NEED_STR(label, r_label);
    char *text = linkrs_applied_versions(db, space, label, asInteger(r_is_edge));
    if (text == NULL) {
        FAIL(1);
    }
    RETURN3(0, json_payload(text), NULL);
}

/* -- session control, statistics and named execution -- */

SEXP C_linkrs_set_autocommit(SEXP r_sess, SEXP r_flag) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    int code = linkrs_session_set_autocommit(s, asInteger(r_flag) != 0);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_get_autocommit(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    RETURN3(0, ScalarLogical(linkrs_session_get_autocommit(s)), NULL);
}

SEXP C_linkrs_busy_timeout(SEXP r_sess, SEXP r_ms) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    int code = linkrs_busy_timeout(s, asInteger(r_ms));
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_busy_timeout_get(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    int value = linkrs_busy_timeout_get(s);
    if (value < 0) {
        FAIL(1);
    }
    RETURN3(0, ScalarInteger(value), NULL);
}

SEXP C_linkrs_interrupt(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    int code = linkrs_connection_interrupt(s);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_clear_interrupt(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    int code = linkrs_connection_clear_interrupt(s);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_is_interrupted(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    int flag = linkrs_connection_is_interrupted(s);
    if (flag < 0) {
        FAIL(1);
    }
    RETURN3(0, ScalarLogical(flag != 0), NULL);
}

SEXP C_linkrs_changes(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    RETURN3(0, ScalarReal((double)linkrs_session_changes(s)), NULL);
}

SEXP C_linkrs_total_changes(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    RETURN3(0, ScalarReal((double)linkrs_session_total_changes(s)), NULL);
}

SEXP C_linkrs_last_insert_vertex_id(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    uint64_t id = 0;
    int code = linkrs_session_last_insert_vertex_id(s, &id);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarReal((double)id), NULL);
}

SEXP C_linkrs_last_insert_edge_id(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    uint64_t id = 0;
    int code = linkrs_session_last_insert_edge_id(s, &id);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarReal((double)id), NULL);
}

SEXP C_linkrs_execute_named_params(SEXP r_sess, SEXP r_query, SEXP r_params) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(query, r_query);
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    char **names = NULL;
    R_xlen_t n = 0;
    int pack = pack_named(r_params, &values, &owned, &names, &n);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing named parameters");
        }
        RETURN3(20, R_NilValue, "params must be a named list of scalars");
    }
    result_t *r = NULL;
    int code;
    if (n == 0) {
        code = linkrs_execute(s, query, &r);
    } else {
        code = linkrs_execute_named_params(s, query, (const char *const *)names, values,
                (uintptr_t)n, &r);
    }
    drop_named(values, owned, names, n);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(r, tag_result, free_result), NULL);
}

SEXP C_linkrs_execute_with_variables(SEXP r_sess, SEXP r_query, SEXP r_params,
        SEXP r_vars) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(query, r_query);
    linkrs_value_t *p_values = NULL;
    char **p_owned = NULL;
    char **p_names = NULL;
    R_xlen_t p_n = 0;
    int pack = pack_named(r_params, &p_values, &p_owned, &p_names, &p_n);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue, "params must be a named list of scalars");
    }
    linkrs_value_t *v_values = NULL;
    char **v_owned = NULL;
    char **v_names = NULL;
    R_xlen_t v_n = 0;
    pack = pack_named(r_vars, &v_values, &v_owned, &v_names, &v_n);
    if (pack != 0) {
        drop_named(p_values, p_owned, p_names, p_n);
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing variables");
        }
        RETURN3(20, R_NilValue, "variables must be a named list of scalars");
    }
    result_t *r = NULL;
    int code;
    if (p_n == 0 && v_n == 0) {
        code = linkrs_execute(s, query, &r);
    } else {
        code = linkrs_execute_with_variables(s, query,
                (const char *const *)p_names, p_values, (uintptr_t)p_n,
                (const char *const *)v_names, v_values, (uintptr_t)v_n, &r);
    }
    drop_named(p_values, p_owned, p_names, p_n);
    drop_named(v_values, v_owned, v_names, v_n);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(r, tag_result, free_result), NULL);
}

SEXP C_linkrs_txn_begin_with_config(SEXP r_sess, SEXP r_config) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    int bad = 0;
    const char *config = borrow_str(r_config, &bad);
    if (bad) {
        RETURN3(20, R_NilValue, "config must be a JSON string or NULL");
    }
    txn_t *t = NULL;
    int code = linkrs_txn_begin_with_config(s, config, &t);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(t, tag_txn, free_txn), NULL);
}

/* -- transaction info, named execution and savepoint lookup -- */

SEXP C_linkrs_txn_execute_named_params(SEXP r_txn, SEXP r_query, SEXP r_params) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    NEED_STR(query, r_query);
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    char **names = NULL;
    R_xlen_t n = 0;
    int pack = pack_named(r_params, &values, &owned, &names, &n);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing named parameters");
        }
        RETURN3(20, R_NilValue, "params must be a named list of scalars");
    }
    result_t *r = NULL;
    int code;
    if (n == 0) {
        code = linkrs_txn_execute(t, query, &r);
    } else {
        code = linkrs_txn_execute_named_params(t, query, (const char *const *)names, values,
                (uintptr_t)n, &r);
    }
    drop_named(values, owned, names, n);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(r, tag_result, free_result), NULL);
}

SEXP C_linkrs_txn_execute_with_variables(SEXP r_txn, SEXP r_query, SEXP r_params,
        SEXP r_vars) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    NEED_STR(query, r_query);
    linkrs_value_t *p_values = NULL;
    char **p_owned = NULL;
    char **p_names = NULL;
    R_xlen_t p_n = 0;
    int pack = pack_named(r_params, &p_values, &p_owned, &p_names, &p_n);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue, "params must be a named list of scalars");
    }
    linkrs_value_t *v_values = NULL;
    char **v_owned = NULL;
    char **v_names = NULL;
    R_xlen_t v_n = 0;
    pack = pack_named(r_vars, &v_values, &v_owned, &v_names, &v_n);
    if (pack != 0) {
        drop_named(p_values, p_owned, p_names, p_n);
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing variables");
        }
        RETURN3(20, R_NilValue, "variables must be a named list of scalars");
    }
    result_t *r = NULL;
    int code;
    if (p_n == 0 && v_n == 0) {
        code = linkrs_txn_execute(t, query, &r);
    } else {
        code = linkrs_txn_execute_with_variables(t, query,
                (const char *const *)p_names, p_values, (uintptr_t)p_n,
                (const char *const *)v_names, v_values, (uintptr_t)v_n, &r);
    }
    drop_named(p_values, p_owned, p_names, p_n);
    drop_named(v_values, v_owned, v_names, v_n);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(r, tag_result, free_result), NULL);
}

SEXP C_linkrs_txn_info(SEXP r_txn) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    char *text = NULL;
    int code = linkrs_txn_info(t, &text);
    if (code != 0) {
        if (text) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_txn_list_savepoints(SEXP r_txn) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    char *text = NULL;
    int code = linkrs_txn_list_savepoints(t, &text);
    if (code != 0) {
        if (text) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_txn_find_savepoint(SEXP r_txn, SEXP r_name) {
    NEED_HANDLE(t, txn_t, r_txn, tag_txn);
    NEED_STR(name, r_name);
    int64_t id = linkrs_txn_find_savepoint(t, name);
    RETURN3(0, ScalarReal((double)id), NULL);
}

/* -- result metadata -- */

SEXP C_linkrs_column_type(SEXP r_res, SEXP r_index) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    RETURN3(0, ScalarInteger((int)linkrs_column_type(r, asInteger(r_index))), NULL);
}

SEXP C_linkrs_column_types(SEXP r_res) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int count = linkrs_column_count(r);
    if (count < 0) {
        FAIL(1);
    }
    SEXP types = PROTECT(allocVector(INTSXP, count));
    for (int i = 0; i < count; i++) {
        INTEGER(types)[i] = (int)linkrs_column_type(r, i);
    }
    UNPROTECT(1);
    RETURN3(0, types, NULL);
}

SEXP C_linkrs_execution_time_ms(SEXP r_res) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    uint64_t ms = 0;
    int code = linkrs_result_execution_time_ms(r, &ms);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarReal((double)ms), NULL);
}

SEXP C_linkrs_rows_scanned(SEXP r_res) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    uint64_t rows = 0;
    int code = linkrs_result_rows_scanned(r, &rows);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarReal((double)rows), NULL);
}

/* -- batch inserters -- */

static int pack_one(SEXP r_value, linkrs_value_t **values_out, char ***owned_out) {
    SEXP holder = PROTECT(allocVector(VECSXP, 1));
    SET_VECTOR_ELT(holder, 0, r_value);
    int pack = pack_values(holder, values_out, owned_out);
    UNPROTECT(1);
    return pack;
}

SEXP C_linkrs_batch_create(SEXP r_sess, SEXP r_size) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    batch_t *batch = NULL;
    int code = linkrs_batch_inserter_create(s, asInteger(r_size), &batch);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(batch, tag_batch, free_batch), NULL);
}

SEXP C_linkrs_batch_free(SEXP r_batch) {
    batch_t *batch = (batch_t *)checked_ptr(r_batch, tag_batch);
    if (batch == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    int code = linkrs_batch_free(batch);
    if (code != 0) {
        FAIL(code);
    }
    R_ClearExternalPtr(r_batch);
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_batch_add_vertex(SEXP r_batch, SEXP r_vid, SEXP r_tag) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    NEED_STR(tag, r_tag);
    if (tag == NULL) {
        RETURN3(20, R_NilValue, "tag must be a non-missing single string");
    }
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    int pack = pack_one(r_vid, &values, &owned);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "value must be NULL, logical, integer, double, a single string or raw");
    }
    int code = linkrs_batch_add_vertex(batch, values, tag);
    drop_values(values, owned, 1);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_batch_add_vertices(SEXP r_batch, SEXP r_vids, SEXP r_tag) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    NEED_STR(tag, r_tag);
    if (TYPEOF(r_vids) != VECSXP) {
        RETURN3(20, R_NilValue, "vids must be a list of scalars");
    }
    if (tag == NULL) {
        RETURN3(20, R_NilValue, "tag must be a non-missing single string");
    }
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    int pack = pack_values(r_vids, &values, &owned);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "vids must contain NULL, logical, integer, double, single strings or raw");
    }
    R_xlen_t n = XLENGTH(r_vids);
    int code = linkrs_batch_add_vertices(batch, values, (uintptr_t)n, tag);
    drop_values(values, owned, n);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_batch_add_edge(SEXP r_batch, SEXP r_src, SEXP r_dst, SEXP r_type) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    NEED_STR(edge_type, r_type);
    if (edge_type == NULL) {
        RETURN3(20, R_NilValue, "edge_type must be a non-missing single string");
    }
    linkrs_value_t *src_values = NULL;
    char **src_owned = NULL;
    int pack = pack_one(r_src, &src_values, &src_owned);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "source vid must be NULL, logical, integer, double, a single string or raw");
    }
    linkrs_value_t *dst_values = NULL;
    char **dst_owned = NULL;
    pack = pack_one(r_dst, &dst_values, &dst_owned);
    if (pack != 0) {
        drop_values(src_values, src_owned, 1);
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "destination vid must be NULL, logical, integer, double, a single string or raw");
    }
    int code = linkrs_batch_add_edge(batch, src_values, dst_values, edge_type);
    drop_values(src_values, src_owned, 1);
    drop_values(dst_values, dst_owned, 1);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_batch_add_edges(SEXP r_batch, SEXP r_srcs, SEXP r_dsts, SEXP r_type) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    NEED_STR(edge_type, r_type);
    if (TYPEOF(r_srcs) != VECSXP || TYPEOF(r_dsts) != VECSXP) {
        RETURN3(20, R_NilValue, "srcs and dsts must be lists of scalars");
    }
    if (edge_type == NULL) {
        RETURN3(20, R_NilValue, "edge_type must be a non-missing single string");
    }
    R_xlen_t src_n = XLENGTH(r_srcs);
    R_xlen_t dst_n = XLENGTH(r_dsts);
    if (src_n != dst_n) {
        RETURN3(20, R_NilValue, "srcs and dsts must have the same length");
    }
    linkrs_value_t *src_values = NULL;
    char **src_owned = NULL;
    int pack = pack_values(r_srcs, &src_values, &src_owned);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "srcs must contain NULL, logical, integer, double, single strings or raw");
    }
    linkrs_value_t *dst_values = NULL;
    char **dst_owned = NULL;
    pack = pack_values(r_dsts, &dst_values, &dst_owned);
    if (pack != 0) {
        drop_values(src_values, src_owned, src_n);
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "dsts must contain NULL, logical, integer, double, single strings or raw");
    }
    int code = linkrs_batch_add_edges(batch, src_values, dst_values, (uintptr_t)src_n,
            edge_type);
    drop_values(src_values, src_owned, src_n);
    drop_values(dst_values, dst_owned, dst_n);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_batch_execute(SEXP r_batch) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    int code = linkrs_batch_execute(batch);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_batch_vertices_inserted(SEXP r_batch) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    int count = 0;
    int code = linkrs_batch_vertices_inserted(batch, &count);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarInteger(count), NULL);
}

SEXP C_linkrs_batch_edges_inserted(SEXP r_batch) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    int count = 0;
    int code = linkrs_batch_edges_inserted(batch, &count);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarInteger(count), NULL);
}

SEXP C_linkrs_batch_buffered_vertices(SEXP r_batch) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    int count = linkrs_batch_buffered_vertices(batch);
    if (count < 0) {
        FAIL(1);
    }
    RETURN3(0, ScalarInteger(count), NULL);
}

SEXP C_linkrs_batch_buffered_edges(SEXP r_batch) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    int count = linkrs_batch_buffered_edges(batch);
    if (count < 0) {
        FAIL(1);
    }
    RETURN3(0, ScalarInteger(count), NULL);
}

SEXP C_linkrs_batch_result_json(SEXP r_batch) {
    NEED_HANDLE(batch, batch_t, r_batch, tag_batch);
    char *text = NULL;
    int code = linkrs_batch_result_json(batch, &text);
    if (code != 0) {
        if (text != NULL) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

/* -- prepared statements -- */

SEXP C_linkrs_prepare(SEXP r_sess, SEXP r_sql) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(sql, r_sql);
    if (sql == NULL) {
        RETURN3(20, R_NilValue, "sql must be a non-missing single string");
    }
    stmt_t *stmt = NULL;
    int code = linkrs_prepare(s, sql, &stmt);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(stmt, tag_stmt, free_stmt), NULL);
}

SEXP C_linkrs_stmt_bind(SEXP r_stmt, SEXP r_name, SEXP r_value) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    NEED_STR(name, r_name);
    if (name == NULL) {
        RETURN3(20, R_NilValue, "name must be a non-missing single string");
    }
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    int pack = pack_one(r_value, &values, &owned);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "value must be NULL, logical, integer, double, a single string or raw");
    }
    int code = linkrs_stmt_bind(stmt, name, values);
    drop_values(values, owned, 1);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_stmt_bind_many(SEXP r_stmt, SEXP r_params) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    char **names = NULL;
    R_xlen_t count = 0;
    int pack = pack_named(r_params, &values, &owned, &names, &count);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue, "params must be a named list of scalars");
    }
    int code = linkrs_stmt_bind_many(stmt, (const char *const *)names, values,
            (uintptr_t)count);
    drop_named(values, owned, names, count);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_stmt_clear_bindings(SEXP r_stmt) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    int code = linkrs_stmt_clear_bindings(stmt);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_stmt_reset(SEXP r_stmt) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    int code = linkrs_stmt_reset(stmt);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_stmt_execute(SEXP r_stmt) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    result_t *result = NULL;
    int code = linkrs_stmt_execute(stmt, &result);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, make_ptr(result, tag_result, free_result), NULL);
}

SEXP C_linkrs_stmt_execute_update(SEXP r_stmt) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    uint64_t changes = 0;
    int code = linkrs_stmt_execute_update(stmt, &changes);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarReal((double)changes), NULL);
}

SEXP C_linkrs_stmt_param_count(SEXP r_stmt) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    int count = 0;
    int code = linkrs_stmt_param_count(stmt, &count);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarInteger(count), NULL);
}

SEXP C_linkrs_stmt_param_name(SEXP r_stmt, SEXP r_index) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    char *text = linkrs_stmt_param_name(stmt, asInteger(r_index));
    if (text == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_stmt_param_names(SEXP r_stmt) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    int count = 0;
    int code = linkrs_stmt_param_count(stmt, &count);
    if (code != 0) {
        FAIL(code);
    }
    SEXP names = PROTECT(allocVector(STRSXP, count));
    for (int i = 0; i < count; i++) {
        char *text = linkrs_stmt_param_name(stmt, i);
        if (text == NULL) {
            SET_STRING_ELT(names, i, NA_STRING);
        } else {
            SET_STRING_ELT(names, i, mkCharCE(text, CE_UTF8));
            linkrs_free_string(text);
        }
    }
    UNPROTECT(1);
    RETURN3(0, names, NULL);
}

SEXP C_linkrs_stmt_execute_repeated(SEXP r_stmt, SEXP r_batches) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    NEED_STR(batches, r_batches);
    if (batches == NULL) {
        RETURN3(20, R_NilValue, "batches must be a JSON string");
    }
    uint64_t total = 0;
    int code = linkrs_stmt_execute_repeated(stmt, batches, &total);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarReal((double)total), NULL);
}

SEXP C_linkrs_stmt_query(SEXP r_stmt) {
    NEED_HANDLE(stmt, stmt_t, r_stmt, tag_stmt);
    char *text = linkrs_stmt_query(stmt);
    if (text == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_stmt_free(SEXP r_stmt) {
    stmt_t *stmt = (stmt_t *)checked_ptr(r_stmt, tag_stmt);
    if (stmt == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    linkrs_stmt_free(stmt);
    R_ClearExternalPtr(r_stmt);
    RETURN3(0, R_NilValue, NULL);
}

/* -- session variables -- */

SEXP C_linkrs_set_variable(SEXP r_sess, SEXP r_name, SEXP r_value) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(name, r_name);
    if (name == NULL) {
        RETURN3(20, R_NilValue, "name must be a non-missing single string");
    }
    linkrs_value_t *values = NULL;
    char **owned = NULL;
    int pack = pack_one(r_value, &values, &owned);
    if (pack != 0) {
        if (pack == 7) {
            RETURN3(7, R_NilValue, "out of memory packing parameters");
        }
        RETURN3(20, R_NilValue,
                "value must be NULL, logical, integer, double, a single string or raw");
    }
    int code = linkrs_session_set_variable(s, name, values);
    drop_values(values, owned, 1);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_remove_variable(SEXP r_sess, SEXP r_name) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(name, r_name);
    if (name == NULL) {
        RETURN3(20, R_NilValue, "name must be a non-missing single string");
    }
    int code = linkrs_session_remove_variable(s, name);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_get_variable(SEXP r_sess, SEXP r_name) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(name, r_name);
    if (name == NULL) {
        RETURN3(20, R_NilValue, "name must be a non-missing single string");
    }
    char *text = NULL;
    int code = linkrs_session_get_variable(s, name, &text);
    if (code != 0) {
        if (text != NULL) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_variables_snapshot(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    char *text = linkrs_session_variables_snapshot(s);
    if (text == NULL) {
        FAIL(1);
    }
    RETURN3(0, json_payload(text), NULL);
}

/* -- fulltext, hybrid and vector search -- */

SEXP C_linkrs_fulltext_search(SEXP r_sess, SEXP r_tag, SEXP r_field, SEXP r_query,
        SEXP r_limit) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(tag, r_tag);
    NEED_STR(field, r_field);
    NEED_STR(query, r_query);
    if (tag == NULL || field == NULL || query == NULL) {
        RETURN3(20, R_NilValue, "tag, field and query must be non-missing strings");
    }
    char *text = NULL;
    int code = linkrs_fulltext_search(s, tag, field, query, (uint64_t)asReal(r_limit), &text);
    if (code != 0) {
        if (text != NULL) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_hybrid_search(SEXP r_sess, SEXP r_tag, SEXP r_field, SEXP r_strategy,
        SEXP r_alpha, SEXP r_rrf_k, SEXP r_per_branch, SEXP r_fused, SEXP r_yield,
        SEXP r_query_text, SEXP r_vector) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(tag, r_tag);
    NEED_STR(field, r_field);
    NEED_STR(strategy, r_strategy);
    NEED_STR(yield, r_yield);
    NEED_STR(query_text, r_query_text);
    NEED_STR(vector, r_vector);
    if (tag == NULL || field == NULL || strategy == NULL || yield == NULL ||
            query_text == NULL || vector == NULL) {
        RETURN3(20, R_NilValue, "string arguments must be non-missing single strings");
    }
    char *text = NULL;
    int code = linkrs_hybrid_search(s, tag, field, strategy, (float)asReal(r_alpha),
            (uint32_t)asInteger(r_rrf_k), (uint64_t)asReal(r_per_branch),
            (uint64_t)asReal(r_fused), yield, query_text, vector, &text);
    if (code != 0) {
        if (text != NULL) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_vector_create_index(SEXP r_sess, SEXP r_tag, SEXP r_field, SEXP r_size,
        SEXP r_distance) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(tag, r_tag);
    NEED_STR(field, r_field);
    NEED_STR(distance, r_distance);
    if (tag == NULL || field == NULL || distance == NULL) {
        RETURN3(20, R_NilValue, "tag, field and distance must be non-missing strings");
    }
    char *collection = NULL;
    int code = linkrs_vector_create_index(s, tag, field, (uint64_t)asReal(r_size),
            distance, &collection);
    if (code != 0) {
        if (collection != NULL) {
            linkrs_free_string(collection);
        }
        FAIL(code);
    }
    if (collection == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    RETURN3(0, json_payload(collection), NULL);
}

SEXP C_linkrs_vector_drop_index(SEXP r_sess, SEXP r_tag, SEXP r_field) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(tag, r_tag);
    NEED_STR(field, r_field);
    if (tag == NULL || field == NULL) {
        RETURN3(20, R_NilValue, "tag and field must be non-missing strings");
    }
    int code = linkrs_vector_drop_index(s, tag, field);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_vector_search(SEXP r_sess, SEXP r_tag, SEXP r_field, SEXP r_vector,
        SEXP r_limit, SEXP r_threshold) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(tag, r_tag);
    NEED_STR(field, r_field);
    NEED_STR(vector, r_vector);
    if (tag == NULL || field == NULL || vector == NULL) {
        RETURN3(20, R_NilValue, "tag, field and vector must be non-missing strings");
    }
    char *text = NULL;
    int code = linkrs_vector_search(s, tag, field, vector, (uint64_t)asReal(r_limit),
            (float)asReal(r_threshold), &text);
    if (code != 0) {
        if (text != NULL) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

/* -- migrations -- */

SEXP C_linkrs_migration_plan_json(SEXP r_db, SEXP r_space, SEXP r_label, SEXP r_is_edge,
        SEXP r_from, SEXP r_to, SEXP r_expand) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(space, r_space);
    NEED_STR(label, r_label);
    if (space == NULL || label == NULL) {
        RETURN3(20, R_NilValue, "space and label must be non-missing strings");
    }
    char *text = linkrs_migration_plan_json(db, space, label, asInteger(r_is_edge),
            (uint64_t)asReal(r_from), (uint64_t)asReal(r_to), asInteger(r_expand));
    if (text == NULL) {
        FAIL(1);
    }
    RETURN3(0, json_payload(text), NULL);
}

static SEXP make_migration_report(struct linkrs_migration_report_t *report) {
    const char *errors = report->errors_json != NULL ? report->errors_json : "[]";
    SEXP out = PROTECT(allocVector(VECSXP, 4));
    SEXP names = PROTECT(allocVector(STRSXP, 4));
    SET_STRING_ELT(names, 0, mkChar("success"));
    SET_STRING_ELT(names, 1, mkChar("steps_completed"));
    SET_STRING_ELT(names, 2, mkChar("rows_migrated"));
    SET_STRING_ELT(names, 3, mkChar("errors_json"));
    setAttrib(out, R_NamesSymbol, names);
    SET_VECTOR_ELT(out, 0, ScalarLogical(report->success != 0));
    SET_VECTOR_ELT(out, 1, ScalarReal((double)report->steps_completed));
    SET_VECTOR_ELT(out, 2, ScalarReal((double)report->rows_migrated));
    SET_VECTOR_ELT(out, 3, ScalarString(mkCharCE(errors, CE_UTF8)));
    UNPROTECT(2);
    return out;
}

SEXP C_linkrs_migration_execute(SEXP r_db, SEXP r_plan) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(plan, r_plan);
    if (plan == NULL) {
        RETURN3(20, R_NilValue, "plan must be a JSON string");
    }
    struct linkrs_migration_report_t *report = linkrs_migration_execute(db, plan);
    if (report == NULL) {
        FAIL(1);
    }
    SEXP payload = make_migration_report(report);
    linkrs_migration_report_free(report);
    RETURN3(0, payload, NULL);
}

SEXP C_linkrs_migration_rollback(SEXP r_db, SEXP r_plan) {
    NEED_HANDLE(db, db_t, r_db, tag_db);
    NEED_STR(plan, r_plan);
    if (plan == NULL) {
        RETURN3(20, R_NilValue, "plan must be a JSON string");
    }
    struct linkrs_migration_report_t *report = linkrs_migration_rollback(db, plan);
    if (report == NULL) {
        FAIL(1);
    }
    SEXP payload = make_migration_report(report);
    linkrs_migration_report_free(report);
    RETURN3(0, payload, NULL);
}

/* -- libversion -- */

SEXP C_linkrs_libversion(void) {
    const char *version = linkrs_libversion();
    if (version == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    RETURN3(0, ScalarString(mkCharCE(version, CE_UTF8)), NULL);
}

/* -- typed cell accessors -- */

static int read_index(SEXP value, int *out) {
    if (TYPEOF(value) == INTSXP && XLENGTH(value) >= 1) {
        if (INTEGER(value)[0] == NA_INTEGER) {
            return 0;
        }
        *out = INTEGER(value)[0];
        return 1;
    }
    if (TYPEOF(value) == REALSXP && XLENGTH(value) >= 1) {
        if (ISNA(REAL(value)[0])) {
            return 0;
        }
        *out = (int)REAL(value)[0];
        return 1;
    }
    return 0;
}

static int valid_row(result_t *r, int row) {
    int rows = linkrs_row_count(r);
    return rows >= 0 && row >= 0 && row < rows;
}

static int valid_column_index(result_t *r, int col) {
    int count = linkrs_column_count(r);
    return count >= 0 && col >= 0 && col < count;
}

static int has_column_name(result_t *r, const char *name) {
    int count = linkrs_column_count(r);
    if (count < 0) {
        return 0;
    }
    for (int i = 0; i < count; i++) {
        char *col = linkrs_column_name(r, i);
        if (col == NULL) {
            continue;
        }
        int same = strcmp(col, name) == 0;
        linkrs_free_string(col);
        if (same) {
            return 1;
        }
    }
    return 0;
}

#define FAIL_TYPED(code)                                                        \
    do {                                                                        \
        int typed_code_ = (code);                                               \
        if (typed_code_ == 19) {                                                \
            RETURN3(19, R_NilValue, "cell value does not match the requested type"); \
        }                                                                       \
        if (typed_code_ == 12) {                                                \
            RETURN3(12, R_NilValue, "row or column not found");                 \
        }                                                                       \
        FAIL(typed_code_);                                                      \
    } while (0)

SEXP C_linkrs_cell_is_null(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int row = 0;
    int col = 0;
    if (!read_index(r_row, &row) || !read_index(r_col, &col)) {
        RETURN3(20, R_NilValue, "row and col must be numbers");
    }
    int flag = linkrs_cell_is_null(r, row, col);
    if (flag < 0) {
        RETURN3(20, R_NilValue, "cell index out of range");
    }
    RETURN3(0, ScalarLogical(flag == 1), NULL);
}

SEXP C_linkrs_get_int(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    NEED_STR(col, r_col);
    int row = 0;
    if (!read_index(r_row, &row)) {
        RETURN3(20, R_NilValue, "row must be a number");
    }
    if (col == NULL) {
        RETURN3(20, R_NilValue, "column must be a non-missing single string");
    }
    if (!valid_row(r, row) || !has_column_name(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    int64_t value = 0;
    int code = linkrs_get_int(r, row, col, &value);
    if (code != 0) {
        FAIL_TYPED(code);
    }
    RETURN3(0, ScalarReal((double)value), NULL);
}

SEXP C_linkrs_get_int_by_index(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int row = 0;
    int col = 0;
    if (!read_index(r_row, &row) || !read_index(r_col, &col)) {
        RETURN3(20, R_NilValue, "row and col must be numbers");
    }
    if (!valid_row(r, row) || !valid_column_index(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    int64_t value = 0;
    int code = linkrs_get_int_by_index(r, row, col, &value);
    if (code != 0) {
        FAIL_TYPED(code);
    }
    RETURN3(0, ScalarReal((double)value), NULL);
}

SEXP C_linkrs_get_float(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    NEED_STR(col, r_col);
    int row = 0;
    if (!read_index(r_row, &row)) {
        RETURN3(20, R_NilValue, "row must be a number");
    }
    if (col == NULL) {
        RETURN3(20, R_NilValue, "column must be a non-missing single string");
    }
    if (!valid_row(r, row) || !has_column_name(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    double value = 0.0;
    int code = linkrs_get_float(r, row, col, &value);
    if (code != 0) {
        FAIL_TYPED(code);
    }
    RETURN3(0, ScalarReal(value), NULL);
}

SEXP C_linkrs_get_float_by_index(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int row = 0;
    int col = 0;
    if (!read_index(r_row, &row) || !read_index(r_col, &col)) {
        RETURN3(20, R_NilValue, "row and col must be numbers");
    }
    if (!valid_row(r, row) || !valid_column_index(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    double value = 0.0;
    int code = linkrs_get_float_by_index(r, row, col, &value);
    if (code != 0) {
        FAIL_TYPED(code);
    }
    RETURN3(0, ScalarReal(value), NULL);
}

SEXP C_linkrs_get_bool(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    NEED_STR(col, r_col);
    int row = 0;
    if (!read_index(r_row, &row)) {
        RETURN3(20, R_NilValue, "row must be a number");
    }
    if (col == NULL) {
        RETURN3(20, R_NilValue, "column must be a non-missing single string");
    }
    if (!valid_row(r, row) || !has_column_name(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    bool value = false;
    int code = linkrs_get_bool(r, row, col, &value);
    if (code != 0) {
        FAIL_TYPED(code);
    }
    RETURN3(0, ScalarLogical(value ? 1 : 0), NULL);
}

SEXP C_linkrs_get_bool_by_index(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int row = 0;
    int col = 0;
    if (!read_index(r_row, &row) || !read_index(r_col, &col)) {
        RETURN3(20, R_NilValue, "row and col must be numbers");
    }
    if (!valid_row(r, row) || !valid_column_index(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    bool value = false;
    int code = linkrs_get_bool_by_index(r, row, col, &value);
    if (code != 0) {
        FAIL_TYPED(code);
    }
    RETURN3(0, ScalarLogical(value ? 1 : 0), NULL);
}

SEXP C_linkrs_get_string(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    NEED_STR(col, r_col);
    int row = 0;
    if (!read_index(r_row, &row)) {
        RETURN3(20, R_NilValue, "row must be a number");
    }
    if (col == NULL) {
        RETURN3(20, R_NilValue, "column must be a non-missing single string");
    }
    if (!valid_row(r, row) || !has_column_name(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    int len = -1;
    char *text = linkrs_get_string(r, row, col, &len);
    if (text == NULL || len < 0) {
        if (text != NULL) {
            linkrs_free_string(text);
        }
        RETURN3(19, R_NilValue, "cell is not a string");
    }
    SEXP out = PROTECT(ScalarString(mkCharLenCE(text, len, CE_UTF8)));
    linkrs_free_string(text);
    UNPROTECT(1);
    RETURN3(0, out, NULL);
}

SEXP C_linkrs_get_string_by_index(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int row = 0;
    int col = 0;
    if (!read_index(r_row, &row) || !read_index(r_col, &col)) {
        RETURN3(20, R_NilValue, "row and col must be numbers");
    }
    if (!valid_row(r, row) || !valid_column_index(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    int len = -1;
    char *text = linkrs_get_string_by_index(r, row, col, &len);
    if (text == NULL || len < 0) {
        if (text != NULL) {
            linkrs_free_string(text);
        }
        RETURN3(19, R_NilValue, "cell is not a string");
    }
    SEXP out = PROTECT(ScalarString(mkCharLenCE(text, len, CE_UTF8)));
    linkrs_free_string(text);
    UNPROTECT(1);
    RETURN3(0, out, NULL);
}

SEXP C_linkrs_get_blob(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    NEED_STR(col, r_col);
    int row = 0;
    if (!read_index(r_row, &row)) {
        RETURN3(20, R_NilValue, "row must be a number");
    }
    if (col == NULL) {
        RETURN3(20, R_NilValue, "column must be a non-missing single string");
    }
    if (!valid_row(r, row) || !has_column_name(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    int len = -1;
    const uint8_t *data = linkrs_get_blob(r, row, col, &len);
    if (data == NULL || len < 0) {
        RETURN3(19, R_NilValue, "cell is not a blob");
    }
    SEXP out = PROTECT(allocVector(RAWSXP, len));
    if (len > 0) {
        memcpy(RAW(out), data, (size_t)len);
    }
    UNPROTECT(1);
    RETURN3(0, out, NULL);
}

SEXP C_linkrs_get_blob_by_index(SEXP r_res, SEXP r_row, SEXP r_col) {
    NEED_HANDLE(r, result_t, r_res, tag_result);
    int row = 0;
    int col = 0;
    if (!read_index(r_row, &row) || !read_index(r_col, &col)) {
        RETURN3(20, R_NilValue, "row and col must be numbers");
    }
    if (!valid_row(r, row) || !valid_column_index(r, col)) {
        RETURN3(12, R_NilValue, "row or column not found");
    }
    int len = -1;
    const uint8_t *data = linkrs_get_blob_by_index(r, row, col, &len);
    if (data == NULL || len < 0) {
        RETURN3(19, R_NilValue, "cell is not a blob");
    }
    SEXP out = PROTECT(allocVector(RAWSXP, len));
    if (len > 0) {
        memcpy(RAW(out), data, (size_t)len);
    }
    UNPROTECT(1);
    RETURN3(0, out, NULL);
}

/* -- extensions -- */

SEXP C_linkrs_load_extension(SEXP r_sess, SEXP r_path) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(path, r_path);
    if (path == NULL) {
        RETURN3(20, R_NilValue, "path must be a non-missing single string");
    }
    int code = linkrs_load_extension(s, path);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_unload_extension(SEXP r_sess, SEXP r_name) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(name, r_name);
    if (name == NULL) {
        RETURN3(20, R_NilValue, "name must be a non-missing single string");
    }
    int code = linkrs_unload_extension(s, name);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_reload_extension(SEXP r_sess, SEXP r_name) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(name, r_name);
    if (name == NULL) {
        RETURN3(20, R_NilValue, "name must be a non-missing single string");
    }
    int reloaded = 0;
    int code = linkrs_reload_extension(s, name, &reloaded);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, ScalarLogical(reloaded != 0), NULL);
}

SEXP C_linkrs_list_extensions(SEXP r_sess) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    char *text = NULL;
    int code = linkrs_list_extensions(s, &text);
    if (code != 0) {
        if (text != NULL) {
            linkrs_free_string(text);
        }
        FAIL(code);
    }
    RETURN3(0, json_payload(text), NULL);
}

SEXP C_linkrs_install_extension(SEXP r_sess, SEXP r_source) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(source, r_source);
    if (source == NULL) {
        RETURN3(20, R_NilValue, "source must be a non-missing single string");
    }
    char *name = NULL;
    int code = linkrs_install_extension(s, source, &name);
    if (code != 0) {
        if (name != NULL) {
            linkrs_free_string(name);
        }
        FAIL(code);
    }
    if (name == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    RETURN3(0, json_payload(name), NULL);
}

/* -- busy handlers -- */

SEXP C_linkrs_busy_handler_create(SEXP r_timeout_ms) {
    int timeout = 0;
    if (!read_index(r_timeout_ms, &timeout)) {
        RETURN3(20, R_NilValue, "timeout_ms must be a number");
    }
    busy_handler_t *handler = linkrs_busy_handler_create(timeout);
    if (handler == NULL) {
        FAIL(7);
    }
    RETURN3(0, make_ptr(handler, tag_busy, free_busy), NULL);
}

SEXP C_linkrs_busy_handler_free(SEXP r_handler) {
    busy_handler_t *handler = (busy_handler_t *)checked_ptr(r_handler, tag_busy);
    if (handler == NULL) {
        RETURN3(0, R_NilValue, NULL);
    }
    int code = linkrs_busy_handler_free(handler);
    if (code != 0) {
        FAIL(code);
    }
    R_ClearExternalPtr(r_handler);
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_busy_handler_handle(SEXP r_handler) {
    NEED_HANDLE(handler, busy_handler_t, r_handler, tag_busy);
    RETURN3(0, ScalarLogical(linkrs_busy_handler_handle(handler) != 0), NULL);
}

SEXP C_linkrs_busy_handler_is_timeout(SEXP r_handler) {
    NEED_HANDLE(handler, busy_handler_t, r_handler, tag_busy);
    RETURN3(0, ScalarLogical(linkrs_busy_handler_is_timeout(handler) != 0), NULL);
}

SEXP C_linkrs_busy_handler_retry_count(SEXP r_handler) {
    NEED_HANDLE(handler, busy_handler_t, r_handler, tag_busy);
    RETURN3(0, ScalarReal((double)linkrs_busy_handler_retry_count(handler)), NULL);
}

SEXP C_linkrs_busy_handler_elapsed_ms(SEXP r_handler) {
    NEED_HANDLE(handler, busy_handler_t, r_handler, tag_busy);
    RETURN3(0, ScalarReal((double)linkrs_busy_handler_elapsed_ms(handler)), NULL);
}

SEXP C_linkrs_busy_handler_reset(SEXP r_handler) {
    NEED_HANDLE(handler, busy_handler_t, r_handler, tag_busy);
    int code = linkrs_busy_handler_reset(handler);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

/* -- callbacks and hooks (same-thread synchronous only) -- */

typedef struct RCallback {
    SEXP fn;
    SEXP final_fn;
    SEXP destroy;
    int kind;
} RCallback;

typedef struct RHookEntry {
    session_t *session;
    int kind;
    RCallback *callback;
    struct RHookEntry *next;
} RHookEntry;

enum {
    R_CALLBACK_SCALAR = 1,
    R_CALLBACK_AGGREGATE = 2,
    R_CALLBACK_TRACE = 3,
    R_CALLBACK_COMMIT = 4,
    R_CALLBACK_ROLLBACK = 5,
    R_CALLBACK_UPDATE = 6
};

static RHookEntry *hook_entries = NULL;

static RCallback *r_callback_new(SEXP fn, SEXP destroy, int kind) {
    if (fn == NULL || !Rf_isFunction(fn)) {
        return NULL;
    }
    if (destroy != NULL && !Rf_isNull(destroy) && !Rf_isFunction(destroy)) {
        return NULL;
    }
    RCallback *cb = (RCallback *)malloc(sizeof(RCallback));
    if (cb == NULL) {
        return NULL;
    }
    cb->fn = fn;
    cb->final_fn = R_NilValue;
    cb->destroy = Rf_isNull(destroy) ? R_NilValue : destroy;
    cb->kind = kind;
    R_PreserveObject(cb->fn);
    if (!Rf_isNull(cb->destroy)) {
        R_PreserveObject(cb->destroy);
    }
    return cb;
}

static void r_eval_no_args(SEXP fn) {
    if (!Rf_isFunction(fn)) {
        return;
    }
    SEXP call = PROTECT(Rf_lang1(fn));
    int err = 0;
    R_tryEval(call, R_GlobalEnv, &err);
    UNPROTECT(1);
}

static void r_callback_release(RCallback *cb, int run_destroy) {
    if (cb == NULL) {
        return;
    }
    if (run_destroy && !Rf_isNull(cb->destroy)) {
        r_eval_no_args(cb->destroy);
    }
    if (!Rf_isNull(cb->destroy)) {
        R_ReleaseObject(cb->destroy);
    }
    if (!Rf_isNull(cb->final_fn)) {
        R_ReleaseObject(cb->final_fn);
    }
    R_ReleaseObject(cb->fn);
    free(cb);
}

static void r_destroy_trampoline(void *user_data) {
    RCallback *cb = (RCallback *)user_data;
    r_callback_release(cb, 1);
}

static int r_value_type_supported(int type) {
    return type == LINKRS_NULL || type == LINKRS_BOOL || type == LINKRS_INT
        || type == LINKRS_FLOAT || type == LINKRS_STRING || type == LINKRS_BLOB;
}

static SEXP r_value_from_c(const linkrs_value_t *value) {
    if (value == NULL) {
        return R_NilValue;
    }
    switch ((int)value->type_) {
        case LINKRS_NULL:
            return R_NilValue;
        case LINKRS_BOOL:
            return ScalarLogical(value->data.boolean ? 1 : 0);
        case LINKRS_INT:
            return ScalarReal((double)value->data.integer);
        case LINKRS_FLOAT:
            return ScalarReal((double)value->data.floating);
        case LINKRS_STRING: {
            SEXP text = PROTECT(ScalarString(
                mkCharLenCE((const char *)value->data.string.data,
                            (int)value->data.string.len, CE_UTF8)));
            UNPROTECT(1);
            return text;
        }
        case LINKRS_BLOB: {
            SEXP raw = PROTECT(allocVector(RAWSXP, (R_xlen_t)value->data.blob.len));
            if (value->data.blob.len > 0) {
                memcpy(RAW(raw), value->data.blob.data, value->data.blob.len);
            }
            UNPROTECT(1);
            return raw;
        }
        default:
            return R_NilValue;
    }
}

static int r_set_result_from_c(linkrs_context_t *ctx, SEXP value) {
    if (Rf_isNull(value)) {
        return linkrs_context_set_result(ctx, NULL);
    }
    linkrs_value_t native;
    memset(&native, 0, sizeof(native));
    switch (TYPEOF(value)) {
        case LGLSXP:
            native.type_ = LINKRS_BOOL;
            native.data.boolean = LOGICAL(value)[0] != 0;
            return linkrs_context_set_result(ctx, &native);
        case INTSXP:
            native.type_ = LINKRS_INT;
            native.data.integer = (int64_t)INTEGER(value)[0];
            return linkrs_context_set_result(ctx, &native);
        case REALSXP:
            native.type_ = LINKRS_FLOAT;
            native.data.floating = (double)REAL(value)[0];
            return linkrs_context_set_result(ctx, &native);
        case STRSXP: {
            if (XLENGTH(value) < 1) {
                return linkrs_context_set_error(ctx, "R callback returned an empty string vector");
            }
            SEXP elt = STRING_ELT(value, 0);
            if (elt == NA_STRING) {
                return linkrs_context_set_error(ctx, "R callback returned NA");
            }
            const char *text = translateCharUTF8(elt);
            native.type_ = LINKRS_STRING;
            native.data.string.data = text;
            native.data.string.len = strlen(text);
            return linkrs_context_set_result(ctx, &native);
        }
        case RAWSXP:
            native.type_ = LINKRS_BLOB;
            native.data.blob.data = RAW(value);
            native.data.blob.len = (size_t)XLENGTH(value);
            return linkrs_context_set_result(ctx, &native);
        default:
            return linkrs_context_set_error(ctx, "unsupported R callback result type");
    }
}

static SEXP r_args_from_c(linkrs_context_t *ctx, int *ok) {
    int count = linkrs_context_arg_count(ctx);
    SEXP args = PROTECT(allocVector(VECSXP, count));
    *ok = 1;
    for (int i = 0; i < count; i++) {
        const linkrs_value_t *value = linkrs_context_get_arg(ctx, i);
        if (value != NULL && !r_value_type_supported((int)value->type_)) {
            char message[96];
            snprintf(message, sizeof(message),
                     "unsupported callback argument value type: %d",
                     (int)value->type_);
            linkrs_context_set_error(ctx, message);
            *ok = 0;
            UNPROTECT(1);
            return R_NilValue;
        }
        SEXP item = PROTECT(r_value_from_c(value));
        SET_VECTOR_ELT(args, i, item);
        UNPROTECT(1);
    }
    return args;
}

static void r_scalar_trampoline(linkrs_context_t *ctx, int argc,
                                linkrs_value_t *argv) {
    (void)argc;
    (void)argv;
    RCallback *cb = (RCallback *)linkrs_context_user_data(ctx);
    if (cb == NULL || !Rf_isFunction(cb->fn)) {
        linkrs_context_set_error(ctx, "R callback is not available");
        return;
    }
    int ok = 0;
    SEXP args = PROTECT(r_args_from_c(ctx, &ok));
    if (!ok) {
        UNPROTECT(1);
        return;
    }
    SEXP call = PROTECT(Rf_lang2(cb->fn, args));
    int err = 0;
    SEXP result = R_tryEval(call, R_GlobalEnv, &err);
    if (err) {
        linkrs_context_set_error(ctx, "R callback raised an error");
    } else {
        SEXP kept = PROTECT(result);
        r_set_result_from_c(ctx, kept);
        UNPROTECT(1);
    }
    UNPROTECT(2);
}

static void r_aggregate_step_trampoline(linkrs_context_t *ctx, int argc,
                                        linkrs_value_t *argv) {
    (void)argc;
    (void)argv;
    RCallback *cb = (RCallback *)linkrs_context_user_data(ctx);
    if (cb == NULL || !Rf_isFunction(cb->fn)) {
        linkrs_context_set_error(ctx, "R aggregate callback is not available");
        return;
    }
    int ok = 0;
    SEXP args = PROTECT(r_args_from_c(ctx, &ok));
    if (!ok) {
        UNPROTECT(1);
        return;
    }
    SEXP call = PROTECT(Rf_lang2(cb->fn, args));
    int err = 0;
    R_tryEval(call, R_GlobalEnv, &err);
    if (err) {
        linkrs_context_set_error(ctx, "R aggregate step raised an error");
    }
    UNPROTECT(2);
}

static void r_aggregate_final_trampoline(linkrs_context_t *ctx) {
    RCallback *cb = (RCallback *)linkrs_context_user_data(ctx);
    if (cb == NULL || !Rf_isFunction(cb->final_fn)) {
        linkrs_context_set_error(ctx, "R aggregate final callback is not available");
        return;
    }
    SEXP call = PROTECT(Rf_lang1(cb->final_fn));
    int err = 0;
    SEXP result = R_tryEval(call, R_GlobalEnv, &err);
    if (err) {
        linkrs_context_set_error(ctx, "R aggregate final raised an error");
    } else {
        SEXP kept = PROTECT(result);
        r_set_result_from_c(ctx, kept);
        UNPROTECT(1);
    }
    UNPROTECT(1);
}

static void r_trace_trampoline(const char *sql, void *user_data) {
    RCallback *cb = (RCallback *)user_data;
    if (cb == NULL || !Rf_isFunction(cb->fn)) {
        return;
    }
    SEXP text = PROTECT(ScalarString(mkCharCE(sql == NULL ? "" : sql, CE_UTF8)));
    SEXP call = PROTECT(Rf_lang2(cb->fn, text));
    int err = 0;
    R_tryEval(call, R_GlobalEnv, &err);
    UNPROTECT(2);
}

static int r_commit_trampoline(void *user_data) {
    RCallback *cb = (RCallback *)user_data;
    if (cb == NULL || !Rf_isFunction(cb->fn)) {
        return 0;
    }
    SEXP call = PROTECT(Rf_lang1(cb->fn));
    int err = 0;
    SEXP result = R_tryEval(call, R_GlobalEnv, &err);
    int veto = 0;
    if (!err) {
        if (TYPEOF(result) == LGLSXP && XLENGTH(result) > 0) {
            veto = LOGICAL(result)[0] != 0;
        } else if (TYPEOF(result) == INTSXP && XLENGTH(result) > 0) {
            veto = INTEGER(result)[0] != 0;
        } else if (TYPEOF(result) == REALSXP && XLENGTH(result) > 0) {
            veto = REAL(result)[0] != 0;
        }
    } else {
        veto = 1;
    }
    UNPROTECT(1);
    return veto;
}

static void r_rollback_trampoline(void *user_data) {
    RCallback *cb = (RCallback *)user_data;
    if (cb == NULL) {
        return;
    }
    r_eval_no_args(cb->fn);
}

static void r_update_trampoline(void *user_data, int operation,
                                const char *database, const char *table,
                                int64_t rowid) {
    RCallback *cb = (RCallback *)user_data;
    if (cb == NULL || !Rf_isFunction(cb->fn)) {
        return;
    }
    SEXP op = PROTECT(ScalarInteger(operation));
    SEXP db = PROTECT(database == NULL
        ? ScalarString(NA_STRING)
        : ScalarString(mkCharCE(database, CE_UTF8)));
    SEXP tb = PROTECT(table == NULL
        ? ScalarString(NA_STRING)
        : ScalarString(mkCharCE(table, CE_UTF8)));
    SEXP id = PROTECT(ScalarReal((double)rowid));
    SEXP call = PROTECT(Rf_lang5(cb->fn, op, db, tb, id));
    int err = 0;
    R_tryEval(call, R_GlobalEnv, &err);
    UNPROTECT(5);
}

static int read_argc(SEXP value, int *out) {
    if (!Rf_isNumeric(value) || XLENGTH(value) < 1) {
        return 0;
    }
    double raw = Rf_asReal(value);
    int argc = (int)raw;
    if (argc < -1 || (double)argc != raw) {
        return 0;
    }
    *out = argc;
    return 1;
}

static void hook_entry_remove(session_t *session, int kind) {
    RHookEntry **link = &hook_entries;
    while (*link != NULL) {
        RHookEntry *entry = *link;
        if (entry->session == session && entry->kind == kind) {
            *link = entry->next;
            r_callback_release(entry->callback, 1);
            free(entry);
            return;
        }
        link = &entry->next;
    }
}

static void hook_entry_put(session_t *session, int kind, RCallback *cb) {
    hook_entry_remove(session, kind);
    RHookEntry *entry = (RHookEntry *)malloc(sizeof(RHookEntry));
    if (entry == NULL) {
        r_callback_release(cb, 1);
        return;
    }
    entry->session = session;
    entry->kind = kind;
    entry->callback = cb;
    entry->next = hook_entries;
    hook_entries = entry;
}

static void hook_entries_release_session(session_t *session) {
    RHookEntry **link = &hook_entries;
    while (*link != NULL) {
        RHookEntry *entry = *link;
        if (entry->session == session) {
            *link = entry->next;
            r_callback_release(entry->callback, 1);
            free(entry);
        } else {
            link = &entry->next;
        }
    }
}

static RCallback *r_callback_from_pair(SEXP fn, SEXP destroy, int kind) {
    RCallback *cb = r_callback_new(fn, destroy, kind);
    if (cb == NULL) {
        return NULL;
    }
    return cb;
}

SEXP C_linkrs_create_function(SEXP r_sess, SEXP r_name, SEXP r_argc,
                              SEXP r_callback, SEXP r_destroy) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(name, r_name);
    if (name == NULL) {
        RETURN3(20, R_NilValue, "name must be a non-missing single string");
    }
    int argc = 0;
    if (!read_argc(r_argc, &argc)) {
        RETURN3(20, R_NilValue, "argc must be an integer >= -1");
    }
    if (!Rf_isFunction(r_callback)) {
        RETURN3(20, R_NilValue, "callback must be an R function");
    }
    if (!Rf_isNull(r_destroy) && !Rf_isFunction(r_destroy)) {
        RETURN3(20, R_NilValue, "destroy must be NULL or an R function");
    }
    RCallback *cb = r_callback_from_pair(r_callback, r_destroy, R_CALLBACK_SCALAR);
    if (cb == NULL) {
        RETURN3(7, R_NilValue, "failed to allocate callback state");
    }
    int code = linkrs_create_function(s, name, argc, cb, r_scalar_trampoline,
                                      r_destroy_trampoline);
    if (code != 0) {
        r_callback_release(cb, 0);
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_create_aggregate(SEXP r_sess, SEXP r_name, SEXP r_argc,
                               SEXP r_step, SEXP r_final, SEXP r_destroy) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(name, r_name);
    if (name == NULL) {
        RETURN3(20, R_NilValue, "name must be a non-missing single string");
    }
    int argc = 0;
    if (!read_argc(r_argc, &argc)) {
        RETURN3(20, R_NilValue, "argc must be an integer >= -1");
    }
    if (!Rf_isFunction(r_step) || !Rf_isFunction(r_final)) {
        RETURN3(20, R_NilValue, "step and final must be R functions");
    }
    if (!Rf_isNull(r_destroy) && !Rf_isFunction(r_destroy)) {
        RETURN3(20, R_NilValue, "destroy must be NULL or an R function");
    }
    /* Step and final share one callback state; both R closures stay preserved. */
    RCallback *cb = r_callback_new(r_step, r_destroy, R_CALLBACK_AGGREGATE);
    if (cb == NULL) {
        RETURN3(7, R_NilValue, "failed to allocate callback state");
    }
    cb->final_fn = r_final;
    R_PreserveObject(cb->final_fn);
    int code = linkrs_create_aggregate(s, name, argc, cb, r_aggregate_step_trampoline,
                                       r_aggregate_final_trampoline,
                                       r_destroy_trampoline);
    if (code != 0) {
        r_callback_release(cb, 0);
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_delete_function(SEXP r_sess, SEXP r_name) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    NEED_STR(name, r_name);
    if (name == NULL) {
        RETURN3(20, R_NilValue, "name must be a non-missing single string");
    }
    int code = linkrs_delete_function(s, name);
    if (code != 0) {
        FAIL(code);
    }
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_set_trace(SEXP r_sess, SEXP r_callback) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    if (Rf_isNull(r_callback)) {
        int code = linkrs_trace(s, NULL, NULL);
        if (code != 0) {
            FAIL(code);
        }
        hook_entry_remove(s, R_CALLBACK_TRACE);
        RETURN3(0, R_NilValue, NULL);
    }
    if (!Rf_isFunction(r_callback)) {
        RETURN3(20, R_NilValue, "callback must be NULL or an R function");
    }
    RCallback *cb = r_callback_new(r_callback, R_NilValue, R_CALLBACK_TRACE);
    if (cb == NULL) {
        RETURN3(7, R_NilValue, "failed to allocate callback state");
    }
    int code = linkrs_trace(s, r_trace_trampoline, cb);
    if (code != 0) {
        r_callback_release(cb, 0);
        FAIL(code);
    }
    hook_entry_put(s, R_CALLBACK_TRACE, cb);
    RETURN3(0, R_NilValue, NULL);
}

static SEXP set_hook_common(SEXP r_sess, SEXP r_callback, int kind) {
    NEED_HANDLE(s, session_t, r_sess, tag_session);
    if (Rf_isNull(r_callback)) {
        if (kind == R_CALLBACK_COMMIT) {
            linkrs_commit_hook(s, NULL, NULL);
        } else if (kind == R_CALLBACK_ROLLBACK) {
            linkrs_rollback_hook(s, NULL, NULL);
        } else {
            linkrs_update_hook(s, NULL, NULL);
        }
        hook_entry_remove(s, kind);
        RETURN3(0, R_NilValue, NULL);
    }
    if (!Rf_isFunction(r_callback)) {
        RETURN3(20, R_NilValue, "callback must be NULL or an R function");
    }
    RCallback *cb = r_callback_new(r_callback, R_NilValue, kind);
    if (cb == NULL) {
        RETURN3(7, R_NilValue, "failed to allocate callback state");
    }
    if (kind == R_CALLBACK_COMMIT) {
        linkrs_commit_hook(s, r_commit_trampoline, cb);
    } else if (kind == R_CALLBACK_ROLLBACK) {
        linkrs_rollback_hook(s, r_rollback_trampoline, cb);
    } else {
        linkrs_update_hook(s, r_update_trampoline, cb);
    }
    hook_entry_put(s, kind, cb);
    RETURN3(0, R_NilValue, NULL);
}

SEXP C_linkrs_set_commit_hook(SEXP r_sess, SEXP r_callback) {
    return set_hook_common(r_sess, r_callback, R_CALLBACK_COMMIT);
}

SEXP C_linkrs_set_rollback_hook(SEXP r_sess, SEXP r_callback) {
    return set_hook_common(r_sess, r_callback, R_CALLBACK_ROLLBACK);
}

SEXP C_linkrs_set_update_hook(SEXP r_sess, SEXP r_callback) {
    return set_hook_common(r_sess, r_callback, R_CALLBACK_UPDATE);
}
