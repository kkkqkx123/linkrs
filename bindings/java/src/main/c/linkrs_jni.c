/* Thin JNI bridge over the Linkrs C API.
 *
 * Every text parameter arrives as a UTF-8 byte array and every JSON output
 * leaves as a UTF-8 byte array, so standard UTF-8 is preserved end to end.
 * Null byte arrays map to NULL pointers. Outputs allocated by the library
 * are copied to Java and released with linkrs_free_string before returning.
 * Error mapping stays in Java: each entry returns the raw status code,
 * except the direct-pointer getters (current space, column name, schema
 * describe calls) which return null when absent, exactly like the C API.
 *
 * Query parameters cross as four parallel arrays (int types, long ints,
 * double floats, byte[] payloads); null, boolean, integer, float, string
 * (type 4) and binary blob (type 10) are accepted, mirroring the other
 * language bindings. String and blob payloads share the byte[] array.
 */
#include <jni.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#include "linkrs.h"

typedef struct linkrs_t db_t;
typedef struct linkrs_session_t session_t;
typedef struct linkrs_txn_t txn_t;
typedef struct linkrs_result_t result_t;
typedef struct linkrs_config_t config_t;
typedef struct linkrs_batch_t batch_t;
typedef struct linkrs_stmt_t stmt_t;
typedef struct linkrs_busy_handler_t busy_handler_t;

static const char *acquire_utf8(JNIEnv *env, jbyteArray arr, char **owned) {
    *owned = NULL;
    if (arr == NULL) {
        return NULL;
    }
    jsize len = (*env)->GetArrayLength(env, arr);
    char *buf = (char *)malloc((size_t)len + 1);
    if (buf == NULL) {
        return NULL;
    }
    (*env)->GetByteArrayRegion(env, arr, 0, len, (jbyte *)buf);
    buf[len] = '\0';
    *owned = buf;
    return buf;
}

#define ACQUIRE(name, arr)                          \
    char *name##_owned = NULL;                      \
    const char *name = acquire_utf8(env, arr, &name##_owned); \
    if ((arr) != NULL && (name) == NULL) return 7

#define ACQUIRE_PTR(name, arr)                      \
    char *name##_owned = NULL;                      \
    const char *name = acquire_utf8(env, arr, &name##_owned); \
    if ((arr) != NULL && (name) == NULL) return NULL

#define RELEASE(name) free(name##_owned)

static void emit_bytes(JNIEnv *env, jobjectArray out, char *s) {
    if (out == NULL) {
        if (s != NULL) {
            linkrs_free_string(s);
        }
        return;
    }
    if (s == NULL) {
        (*env)->SetObjectArrayElement(env, out, 0, NULL);
        return;
    }
    size_t len = strlen(s);
    jbyteArray bytes = (*env)->NewByteArray(env, (jsize)len);
    if (bytes != NULL) {
        (*env)->SetByteArrayRegion(env, bytes, 0, (jsize)len, (const jbyte *)s);
        (*env)->SetObjectArrayElement(env, out, 0, bytes);
    }
    linkrs_free_string(s);
}

static jbyteArray return_bytes(JNIEnv *env, char *s) {
    if (s == NULL) {
        return NULL;
    }
    size_t len = strlen(s);
    jbyteArray bytes = (*env)->NewByteArray(env, (jsize)len);
    if (bytes != NULL) {
        (*env)->SetByteArrayRegion(env, bytes, 0, (jsize)len, (const jbyte *)s);
    }
    linkrs_free_string(s);
    return bytes;
}

static void emit_int(JNIEnv *env, jintArray out, int value) {
    if (out == NULL) {
        return;
    }
    jint v = (jint)value;
    (*env)->SetIntArrayRegion(env, out, 0, 1, &v);
}

static void emit_long(JNIEnv *env, jlongArray out, int64_t value) {
    if (out == NULL) {
        return;
    }
    jlong v = (jlong)value;
    (*env)->SetLongArrayRegion(env, out, 0, 1, &v);
}

/* -- database lifecycle -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nOpen(JNIEnv *env, jclass cls,
        jbyteArray path, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cpath, path);
    db_t *db = NULL;
    jint code = (jint)linkrs_open(cpath, &db);
    RELEASE(cpath);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)db);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nOpenMemory(JNIEnv *env, jclass cls,
        jlongArray handleOut) {
    (void)env;
    (void)cls;
    db_t *db = NULL;
    jint code = (jint)linkrs_open_memory(&db);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)db);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nOpenWithConfig(JNIEnv *env, jclass cls,
        jlong config, jlongArray handleOut) {
    (void)env;
    (void)cls;
    db_t *db = NULL;
    jint code = (jint)linkrs_open_with_config((config_t *)(intptr_t)config, &db);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)db);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nClose(JNIEnv *env, jclass cls, jlong db) {
    (void)env;
    (void)cls;
    return (jint)linkrs_close((db_t *)(intptr_t)db);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nErrcode(JNIEnv *env, jclass cls, jlong db) {
    (void)env;
    (void)cls;
    return (jint)linkrs_errcode((db_t *)(intptr_t)db);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nLibversion(JNIEnv *env, jclass cls) {
    (void)cls;
    const char *v = linkrs_libversion();
    if (v == NULL) {
        return NULL;
    }
    size_t len = strlen(v);
    jbyteArray out = (*env)->NewByteArray(env, (jsize)len);
    if (out != NULL) {
        (*env)->SetByteArrayRegion(env, out, 0, (jsize)len, (const jbyte *)v);
    }
    return out;
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nLastErrorText(JNIEnv *env, jclass cls) {
    (void)cls;
    char buf[4096];
    int32_t n = linkrs_errmsg(buf, sizeof(buf));
    if (n <= 0) {
        return NULL;
    }
    if ((size_t)n >= sizeof(buf)) {
        n = (int32_t)sizeof(buf) - 1;
    }
    jbyteArray out = (*env)->NewByteArray(env, n);
    if (out != NULL) {
        (*env)->SetByteArrayRegion(env, out, 0, n, (const jbyte *)buf);
    }
    return out;
}

/* -- config -- */

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nConfigNew(JNIEnv *env, jclass cls) {
    (void)env;
    (void)cls;
    return (jlong)(intptr_t)linkrs_config_new();
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nConfigFile(JNIEnv *env, jclass cls,
        jbyteArray path) {
    (void)cls;
    ACQUIRE(cpath, path);
    config_t *cfg = linkrs_config_file(cpath);
    RELEASE(cpath);
    return (jlong)(intptr_t)cfg;
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nConfigMemory(JNIEnv *env, jclass cls) {
    (void)env;
    (void)cls;
    return (jlong)(intptr_t)linkrs_config_memory();
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigFree(JNIEnv *env, jclass cls, jlong cfg) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_free((config_t *)(intptr_t)cfg);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetCacheSize(JNIEnv *env, jclass cls,
        jlong cfg, jint sizeMb) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_set_cache_size((config_t *)(intptr_t)cfg, (int)sizeMb);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetTimeout(JNIEnv *env, jclass cls,
        jlong cfg, jint timeoutMs) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_set_timeout((config_t *)(intptr_t)cfg, (int)timeoutMs);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetReadOnly(JNIEnv *env, jclass cls,
        jlong cfg, jint readOnly) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_set_read_only((config_t *)(intptr_t)cfg, (int)readOnly);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetCreateIfMissing(JNIEnv *env, jclass cls,
        jlong cfg, jint create) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_set_create_if_missing((config_t *)(intptr_t)cfg, (int)create);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetEnableWal(JNIEnv *env, jclass cls,
        jlong cfg, jint enable) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_set_enable_wal((config_t *)(intptr_t)cfg, (int)enable);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetCheckpointOnClose(JNIEnv *env,
        jclass cls, jlong cfg, jint enable) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_set_checkpoint_on_close((config_t *)(intptr_t)cfg, (int)enable);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetSyncMode(JNIEnv *env, jclass cls,
        jlong cfg, jint mode) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_set_sync_mode((config_t *)(intptr_t)cfg, (int)mode);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetVectorEnabled(JNIEnv *env, jclass cls,
        jlong cfg, jint enable) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_set_vector_enabled((config_t *)(intptr_t)cfg, (int)enable);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetVectorLocalDir(JNIEnv *env, jclass cls,
        jlong cfg, jbyteArray dirUtf8) {
    (void)cls;
    ACQUIRE(cdir, dirUtf8);
    jint code = (jint)linkrs_config_set_vector_local_dir((config_t *)(intptr_t)cfg, cdir);
    RELEASE(cdir);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigSetVectorQdrant(JNIEnv *env, jclass cls,
        jlong cfg, jbyteArray clientJson) {
    (void)cls;
    ACQUIRE(cclient, clientJson);
    jint code = (jint)linkrs_config_set_vector_qdrant((config_t *)(intptr_t)cfg, cclient);
    RELEASE(cclient);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigIsMemory(JNIEnv *env, jclass cls,
        jlong cfg) {
    (void)env;
    (void)cls;
    return (jint)linkrs_config_is_memory((config_t *)(intptr_t)cfg);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nConfigGetPath(JNIEnv *env, jclass cls,
        jlong cfg) {
    (void)cls;
    return return_bytes(env, linkrs_config_get_path((config_t *)(intptr_t)cfg));
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nConfigGetValue(JNIEnv *env, jclass cls,
        jlong db, jbyteArray section, jbyteArray key) {
    (void)cls;
    ACQUIRE_PTR(csection, section);
    ACQUIRE_PTR(ckey, key);
    char *out = linkrs_config_get_value((db_t *)(intptr_t)db, csection, ckey);
    RELEASE(csection);
    RELEASE(ckey);
    return return_bytes(env, out);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigUpdateValue(JNIEnv *env, jclass cls,
        jlong db, jbyteArray section, jbyteArray key, jbyteArray value) {
    (void)cls;
    ACQUIRE(csection, section);
    ACQUIRE(ckey, key);
    ACQUIRE(cvalue, value);
    jint code = (jint)linkrs_config_update_value((db_t *)(intptr_t)db, csection, ckey, cvalue);
    RELEASE(csection);
    RELEASE(ckey);
    RELEASE(cvalue);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigResetValue(JNIEnv *env, jclass cls,
        jlong db, jbyteArray section, jbyteArray key) {
    (void)cls;
    ACQUIRE(csection, section);
    ACQUIRE(ckey, key);
    jint code = (jint)linkrs_config_reset_value((db_t *)(intptr_t)db, csection, ckey);
    RELEASE(csection);
    RELEASE(ckey);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConfigBulkUpdate(JNIEnv *env, jclass cls,
        jlong db, jbyteArray updatesJson) {
    (void)cls;
    ACQUIRE(cupdates, updatesJson);
    jint code = (jint)linkrs_config_bulk_update((db_t *)(intptr_t)db, cupdates);
    RELEASE(cupdates);
    return code;
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nDatabaseOverview(JNIEnv *env, jclass cls,
        jlong db) {
    (void)cls;
    return return_bytes(env, linkrs_database_overview((db_t *)(intptr_t)db));
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nExportToFile(JNIEnv *env, jclass cls, jlong db,
        jbyteArray query, jbyteArray path, jint format, jlongArray rowsOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    ACQUIRE(cpath, path);
    uint64_t rows = 0;
    jint code = (jint)linkrs_export_to_file((db_t *)(intptr_t)db, cquery, cpath, (int)format,
            &rows);
    RELEASE(cquery);
    RELEASE(cpath);
    if (code == 0) {
        emit_long(env, rowsOut, (int64_t)rows);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nExportResultToFile(JNIEnv *env, jclass cls,
        jlong session, jlong result, jbyteArray path, jint format, jlongArray rowsOut) {
    (void)cls;
    ACQUIRE(cpath, path);
    uint64_t rows = 0;
    jint code = (jint)linkrs_export_result_to_file((session_t *)(intptr_t)session,
            (result_t *)(intptr_t)result, cpath, (int)format, &rows);
    RELEASE(cpath);
    if (code == 0) {
        emit_long(env, rowsOut, (int64_t)rows);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nKillTransaction(JNIEnv *env, jclass cls,
        jlong db, jlong txnId) {
    (void)env;
    (void)cls;
    return (jint)linkrs_kill_transaction((db_t *)(intptr_t)db, (uint64_t)txnId);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTransactionCount(JNIEnv *env, jclass cls,
        jlong db) {
    (void)env;
    (void)cls;
    return (jint)linkrs_transaction_count((db_t *)(intptr_t)db);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nTransactionList(JNIEnv *env, jclass cls,
        jlong db) {
    (void)cls;
    return return_bytes(env, linkrs_transaction_list((db_t *)(intptr_t)db));
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nTransactionMetrics(JNIEnv *env, jclass cls,
        jlong db) {
    (void)cls;
    return return_bytes(env, linkrs_transaction_metrics((db_t *)(intptr_t)db));
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nLabelVersionHistory(JNIEnv *env,
        jclass cls, jlong db, jbyteArray space, jbyteArray label, jint isEdge) {
    (void)cls;
    ACQUIRE_PTR(cspace, space);
    ACQUIRE_PTR(clabel, label);
    char *out = linkrs_label_version_history((db_t *)(intptr_t)db, cspace, clabel, (int)isEdge);
    RELEASE(cspace);
    RELEASE(clabel);
    return return_bytes(env, out);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nAppliedVersions(JNIEnv *env, jclass cls,
        jlong db, jbyteArray space, jbyteArray label, jint isEdge) {
    (void)cls;
    ACQUIRE_PTR(cspace, space);
    ACQUIRE_PTR(clabel, label);
    char *out = linkrs_applied_versions((db_t *)(intptr_t)db, cspace, clabel, (int)isEdge);
    RELEASE(cspace);
    RELEASE(clabel);
    return return_bytes(env, out);
}

/* -- sessions -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionCreate(JNIEnv *env, jclass cls,
        jlong db, jlongArray handleOut) {
    (void)cls;
    session_t *session = NULL;
    jint code = (jint)linkrs_session_create((db_t *)(intptr_t)db, &session);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)session);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionClose(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return (jint)linkrs_session_close((session_t *)(intptr_t)session);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nUseSpace(JNIEnv *env, jclass cls,
        jlong session, jbyteArray space) {
    (void)cls;
    ACQUIRE(cspace, space);
    jint code = (jint)linkrs_session_use_space((session_t *)(intptr_t)session, cspace);
    RELEASE(cspace);
    return code;
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nCurrentSpace(JNIEnv *env, jclass cls,
        jlong session) {
    (void)cls;
    return return_bytes(env, linkrs_session_current_space((session_t *)(intptr_t)session));
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionStatistics(JNIEnv *env, jclass cls,
        jlong session, jlongArray out) {
    (void)cls;
    struct linkrs_session_statistics_t stats;
    jint code = (jint)linkrs_session_get_statistics((session_t *)(intptr_t)session, &stats);
    if (code == 0 && out != NULL) {
        jlong v[4];
        v[0] = (jlong)stats.last_changes;
        v[1] = (jlong)stats.total_changes;
        v[2] = (jlong)stats.last_insert_vertex_id;
        v[3] = (jlong)stats.last_insert_edge_id;
        (*env)->SetLongArrayRegion(env, out, 0, 4, v);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nErrorOffset(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return (jint)linkrs_error_offset((session_t *)(intptr_t)session);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nExtendedErrcode(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return (jint)linkrs_extended_errcode((session_t *)(intptr_t)session);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionSetAutocommit(JNIEnv *env, jclass cls,
        jlong session, jint autocommit) {
    (void)env;
    (void)cls;
    return (jint)linkrs_session_set_autocommit((session_t *)(intptr_t)session,
            autocommit != 0);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionGetAutocommit(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return linkrs_session_get_autocommit((session_t *)(intptr_t)session) ? 1 : 0;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBusyTimeout(JNIEnv *env, jclass cls,
        jlong session, jint timeoutMs) {
    (void)env;
    (void)cls;
    return (jint)linkrs_busy_timeout((session_t *)(intptr_t)session, (int)timeoutMs);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBusyTimeoutGet(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return (jint)linkrs_busy_timeout_get((session_t *)(intptr_t)session);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConnectionInterrupt(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return (jint)linkrs_connection_interrupt((session_t *)(intptr_t)session);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConnectionClearInterrupt(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return (jint)linkrs_connection_clear_interrupt((session_t *)(intptr_t)session);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nConnectionIsInterrupted(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return (jint)linkrs_connection_is_interrupted((session_t *)(intptr_t)session);
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nSessionChanges(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return (jlong)linkrs_session_changes((session_t *)(intptr_t)session);
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nSessionTotalChanges(JNIEnv *env, jclass cls,
        jlong session) {
    (void)env;
    (void)cls;
    return (jlong)linkrs_session_total_changes((session_t *)(intptr_t)session);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionLastInsertVertexId(JNIEnv *env,
        jclass cls, jlong session, jlongArray idOut) {
    (void)cls;
    uint64_t id = 0;
    jint code = (jint)linkrs_session_last_insert_vertex_id((session_t *)(intptr_t)session, &id);
    if (code == 0) {
        emit_long(env, idOut, (int64_t)id);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionLastInsertEdgeId(JNIEnv *env, jclass cls,
        jlong session, jlongArray idOut) {
    (void)cls;
    uint64_t id = 0;
    jint code = (jint)linkrs_session_last_insert_edge_id((session_t *)(intptr_t)session, &id);
    if (code == 0) {
        emit_long(env, idOut, (int64_t)id);
    }
    return code;
}

/* -- query parameters shared by session and transaction execution -- */

static linkrs_value_t *build_values(JNIEnv *env, jintArray types, jlongArray longs,
        jdoubleArray doubles, jobjectArray strings, jsize count, int *oom) {
    *oom = 0;
    if (count == 0) {
        return NULL;
    }
    linkrs_value_t *values = (linkrs_value_t *)calloc((size_t)count, sizeof(linkrs_value_t));
    if (values == NULL) {
        *oom = 1;
        return NULL;
    }
    jint *t = (*env)->GetIntArrayElements(env, types, NULL);
    jlong *l = longs != NULL ? (*env)->GetLongArrayElements(env, longs, NULL) : NULL;
    jdouble *d = doubles != NULL ? (*env)->GetDoubleArrayElements(env, doubles, NULL) : NULL;
    if (t == NULL || (longs != NULL && l == NULL) || (doubles != NULL && d == NULL)) {
        if (t != NULL) (*env)->ReleaseIntArrayElements(env, types, t, JNI_ABORT);
        if (l != NULL) (*env)->ReleaseLongArrayElements(env, longs, l, JNI_ABORT);
        if (d != NULL) (*env)->ReleaseDoubleArrayElements(env, doubles, d, JNI_ABORT);
        free(values);
        *oom = 1;
        return NULL;
    }
    for (jsize i = 0; i < count; i++) {
        values[i].type_ = (enum linkrs_value_type_t)t[i];
        switch (t[i]) {
        case 1: /* bool */
            values[i].data.boolean = l[i] != 0;
            break;
        case 2: /* int */
            values[i].data.integer = (int64_t)l[i];
            break;
        case 3: /* float */
            values[i].data.floating = (double)d[i];
            break;
        case 4: { /* string, borrowed view over a bridge-owned copy */
            jbyteArray arr = (jbyteArray)(*env)->GetObjectArrayElement(env, strings, i);
            if (arr == NULL) {
                break;
            }
            jsize len = (*env)->GetArrayLength(env, arr);
            char *copy = (char *)malloc((size_t)len > 0 ? (size_t)len : 1);
            if (copy == NULL) {
                break;
            }
            if (len > 0) {
                (*env)->GetByteArrayRegion(env, arr, 0, len, (jbyte *)copy);
            }
            values[i].data.string.data = copy;
            values[i].data.string.len = (uintptr_t)len;
            break;
        }
        case 10: { /* blob, borrowed view over a bridge-owned copy */
            jbyteArray arr = (jbyteArray)(*env)->GetObjectArrayElement(env, strings, i);
            if (arr == NULL) {
                break;
            }
            jsize len = (*env)->GetArrayLength(env, arr);
            uint8_t *copy = (uint8_t *)malloc((size_t)len > 0 ? (size_t)len : 1);
            if (copy == NULL) {
                break;
            }
            if (len > 0) {
                (*env)->GetByteArrayRegion(env, arr, 0, len, (jbyte *)copy);
            }
            values[i].data.blob.data = copy;
            values[i].data.blob.len = (uintptr_t)len;
            break;
        }
        default:
            break;
        }
    }
    (*env)->ReleaseIntArrayElements(env, types, t, JNI_ABORT);
    if (l != NULL) (*env)->ReleaseLongArrayElements(env, longs, l, JNI_ABORT);
    if (d != NULL) (*env)->ReleaseDoubleArrayElements(env, doubles, d, JNI_ABORT);
    return values;
}

static void free_values(linkrs_value_t *values, jintArray types, JNIEnv *env, jsize count) {
    if (values == NULL) {
        return;
    }
    jint *t = (*env)->GetIntArrayElements(env, types, NULL);
    if (t != NULL) {
        for (jsize i = 0; i < count; i++) {
            if (t[i] == 4) {
                free((void *)values[i].data.string.data);
            } else if (t[i] == 10) {
                free((void *)values[i].data.blob.data);
            }
        }
        (*env)->ReleaseIntArrayElements(env, types, t, JNI_ABORT);
    }
    free(values);
}

static char **build_names(JNIEnv *env, jobjectArray names, jsize count, int *oom) {
    *oom = 0;
    if (count == 0) {
        return NULL;
    }
    if (names == NULL) {
        *oom = 1;
        return NULL;
    }
    char **out = (char **)calloc((size_t)count, sizeof(char *));
    if (out == NULL) {
        *oom = 1;
        return NULL;
    }
    for (jsize i = 0; i < count; i++) {
        jbyteArray arr = (jbyteArray)(*env)->GetObjectArrayElement(env, names, i);
        if (arr == NULL) {
            *oom = 1;
            break;
        }
        jsize len = (*env)->GetArrayLength(env, arr);
        char *copy = (char *)malloc((size_t)len + 1);
        if (copy == NULL) {
            *oom = 1;
            break;
        }
        if (len > 0) {
            (*env)->GetByteArrayRegion(env, arr, 0, len, (jbyte *)copy);
        }
        copy[len] = '\0';
        out[i] = copy;
    }
    return out;
}

static void free_names(char **names, jsize count) {
    if (names == NULL) {
        return;
    }
    for (jsize i = 0; i < count; i++) {
        free(names[i]);
    }
    free(names);
}

/* -- queries -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nExecuteHandle(JNIEnv *env, jclass cls,
        jlong session, jbyteArray query, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    result_t *result = NULL;
    jint code = (jint)linkrs_execute((session_t *)(intptr_t)session, cquery, &result);
    RELEASE(cquery);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nExecuteParamsHandle(JNIEnv *env, jclass cls,
        jlong session, jbyteArray query, jintArray types, jlongArray longs, jdoubleArray doubles,
        jobjectArray strings, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    jsize count = (*env)->GetArrayLength(env, types);
    int oom = 0;
    linkrs_value_t *values = build_values(env, types, longs, doubles, strings, count, &oom);
    if (oom) {
        RELEASE(cquery);
        return 7;
    }
    result_t *result = NULL;
    jint code = (jint)linkrs_execute_params((session_t *)(intptr_t)session, cquery, values,
            (size_t)count, &result);
    free_values(values, types, env, count);
    RELEASE(cquery);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nExecuteNamedParamsHandle(JNIEnv *env, jclass cls,
        jlong session, jbyteArray query, jobjectArray names, jintArray types, jlongArray longs,
        jdoubleArray doubles, jobjectArray strings, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    jsize count = (*env)->GetArrayLength(env, types);
    int oom = 0;
    linkrs_value_t *values = build_values(env, types, longs, doubles, strings, count, &oom);
    char **cnames = build_names(env, names, count, &oom);
    if (oom) {
        free_names(cnames, count);
        free_values(values, types, env, count);
        RELEASE(cquery);
        return 7;
    }
    result_t *result = NULL;
    jint code = (jint)linkrs_execute_named_params((session_t *)(intptr_t)session, cquery,
            (const char *const *)cnames, values, (uintptr_t)count, &result);
    free_names(cnames, count);
    free_values(values, types, env, count);
    RELEASE(cquery);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nExecuteWithVariablesHandle(JNIEnv *env,
        jclass cls, jlong session, jbyteArray query, jobjectArray paramNames, jintArray paramTypes,
        jlongArray paramLongs, jdoubleArray paramDoubles, jobjectArray paramStrings,
        jobjectArray varNames, jintArray varTypes, jlongArray varLongs, jdoubleArray varDoubles,
        jobjectArray varStrings, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    jsize pCount = (*env)->GetArrayLength(env, paramTypes);
    jsize vCount = (*env)->GetArrayLength(env, varTypes);
    int oom = 0;
    linkrs_value_t *pValues = build_values(env, paramTypes, paramLongs, paramDoubles,
            paramStrings, pCount, &oom);
    char **pNames = build_names(env, paramNames, pCount, &oom);
    linkrs_value_t *vValues = build_values(env, varTypes, varLongs, varDoubles, varStrings,
            vCount, &oom);
    char **vNames = build_names(env, varNames, vCount, &oom);
    if (oom) {
        free_names(pNames, pCount);
        free_names(vNames, vCount);
        free_values(pValues, paramTypes, env, pCount);
        free_values(vValues, varTypes, env, vCount);
        RELEASE(cquery);
        return 7;
    }
    result_t *result = NULL;
    jint code = (jint)linkrs_execute_with_variables(
            (session_t *)(intptr_t)session, cquery,
            (const char *const *)pNames, pValues, (uintptr_t)pCount,
            (const char *const *)vNames, vValues, (uintptr_t)vCount, &result);
    free_names(pNames, pCount);
    free_names(vNames, vCount);
    free_values(pValues, paramTypes, env, pCount);
    free_values(vValues, varTypes, env, vCount);
    RELEASE(cquery);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nValidateQuery(JNIEnv *env, jclass cls,
        jlong session, jbyteArray query) {
    (void)cls;
    ACQUIRE(cquery, query);
    jint code = (jint)linkrs_validate_query((session_t *)(intptr_t)session, cquery);
    RELEASE(cquery);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nExplainQueryHandle(JNIEnv *env, jclass cls,
        jlong session, jbyteArray query, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    result_t *result = NULL;
    jint code = (jint)linkrs_explain_query((session_t *)(intptr_t)session, cquery, &result);
    RELEASE(cquery);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

/* -- results -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nResultFree(JNIEnv *env, jclass cls, jlong result) {
    (void)env;
    (void)cls;
    return (jint)linkrs_result_free((result_t *)(intptr_t)result);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nColumnCount(JNIEnv *env, jclass cls, jlong result) {
    (void)env;
    (void)cls;
    return (jint)linkrs_column_count((result_t *)(intptr_t)result);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nRowCount(JNIEnv *env, jclass cls, jlong result) {
    (void)env;
    (void)cls;
    return (jint)linkrs_row_count((result_t *)(intptr_t)result);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nColumnName(JNIEnv *env, jclass cls,
        jlong result, jint index) {
    (void)cls;
    return return_bytes(env, linkrs_column_name((result_t *)(intptr_t)result, (int)index));
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nColumnType(JNIEnv *env, jclass cls, jlong result,
        jint index) {
    (void)env;
    (void)cls;
    return (jint)linkrs_column_type((result_t *)(intptr_t)result, (int)index);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nResultExecutionTimeMs(JNIEnv *env, jclass cls,
        jlong result, jlongArray out) {
    (void)cls;
    uint64_t ms = 0;
    jint code = (jint)linkrs_result_execution_time_ms((result_t *)(intptr_t)result, &ms);
    if (code == 0) {
        emit_long(env, out, (int64_t)ms);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nResultRowsScanned(JNIEnv *env, jclass cls,
        jlong result, jlongArray out) {
    (void)cls;
    uint64_t rows = 0;
    jint code = (jint)linkrs_result_rows_scanned((result_t *)(intptr_t)result, &rows);
    if (code == 0) {
        emit_long(env, out, (int64_t)rows);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nRowToJson(JNIEnv *env, jclass cls,
        jlong result, jint row, jobjectArray out) {
    (void)cls;
    char *text = NULL;
    jint code = (jint)linkrs_row_to_json((result_t *)(intptr_t)result, (int)row, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nResultToJson(JNIEnv *env, jclass cls,
        jlong result, jobjectArray out) {
    (void)cls;
    char *text = NULL;
    jint code = (jint)linkrs_result_to_json((result_t *)(intptr_t)result, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    return code;
}

/* -- transactions -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnBegin(JNIEnv *env, jclass cls,
        jlong session, jlongArray handleOut) {
    (void)cls;
    txn_t *txn = NULL;
    jint code = (jint)linkrs_txn_begin((session_t *)(intptr_t)session, &txn);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)txn);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnBeginReadonly(JNIEnv *env, jclass cls,
        jlong session, jlongArray handleOut) {
    (void)cls;
    txn_t *txn = NULL;
    jint code = (jint)linkrs_txn_begin_readonly((session_t *)(intptr_t)session, &txn);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)txn);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnExecuteHandle(JNIEnv *env, jclass cls,
        jlong txn, jbyteArray query, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    result_t *result = NULL;
    jint code = (jint)linkrs_txn_execute((txn_t *)(intptr_t)txn, cquery, &result);
    RELEASE(cquery);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnExecuteParamsHandle(JNIEnv *env, jclass cls,
        jlong txn, jbyteArray query, jintArray types, jlongArray longs, jdoubleArray doubles,
        jobjectArray strings, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    jsize count = (*env)->GetArrayLength(env, types);
    int oom = 0;
    linkrs_value_t *values = build_values(env, types, longs, doubles, strings, count, &oom);
    if (oom) {
        RELEASE(cquery);
        return 7;
    }
    result_t *result = NULL;
    jint code = (jint)linkrs_txn_execute_params((txn_t *)(intptr_t)txn, cquery, values,
            (size_t)count, &result);
    free_values(values, types, env, count);
    RELEASE(cquery);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnCommit(JNIEnv *env, jclass cls, jlong txn) {
    (void)env;
    (void)cls;
    return (jint)linkrs_txn_commit((txn_t *)(intptr_t)txn);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnRollback(JNIEnv *env, jclass cls, jlong txn) {
    (void)env;
    (void)cls;
    return (jint)linkrs_txn_rollback((txn_t *)(intptr_t)txn);
}

JNIEXPORT void JNICALL Java_io_linkrs_NativeLib_nTxnFree(JNIEnv *env, jclass cls, jlong txn) {
    (void)env;
    (void)cls;
    linkrs_txn_free((txn_t *)(intptr_t)txn);
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nTxnSavepoint(JNIEnv *env, jclass cls,
        jlong txn, jbyteArray name) {
    (void)cls;
    ACQUIRE(cname, name);
    int64_t id = linkrs_txn_savepoint((txn_t *)(intptr_t)txn, cname);
    RELEASE(cname);
    return (jlong)id;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnReleaseSavepoint(JNIEnv *env, jclass cls,
        jlong txn, jlong id) {
    (void)env;
    (void)cls;
    return (jint)linkrs_txn_release_savepoint((txn_t *)(intptr_t)txn, (int64_t)id);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnRollbackToSavepoint(JNIEnv *env, jclass cls,
        jlong txn, jlong id) {
    (void)env;
    (void)cls;
    return (jint)linkrs_txn_rollback_to_savepoint((txn_t *)(intptr_t)txn, (int64_t)id);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnBeginWithConfig(JNIEnv *env, jclass cls,
        jlong session, jbyteArray configJson, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cconfig, configJson);
    txn_t *txn = NULL;
    jint code = (jint)linkrs_txn_begin_with_config((session_t *)(intptr_t)session, cconfig, &txn);
    RELEASE(cconfig);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)txn);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnExecuteNamedParamsHandle(JNIEnv *env,
        jclass cls, jlong txn, jbyteArray query, jobjectArray names, jintArray types,
        jlongArray longs, jdoubleArray doubles, jobjectArray strings, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    jsize count = (*env)->GetArrayLength(env, types);
    int oom = 0;
    linkrs_value_t *values = build_values(env, types, longs, doubles, strings, count, &oom);
    char **cnames = build_names(env, names, count, &oom);
    if (oom) {
        free_names(cnames, count);
        free_values(values, types, env, count);
        RELEASE(cquery);
        return 7;
    }
    result_t *result = NULL;
    jint code = (jint)linkrs_txn_execute_named_params((txn_t *)(intptr_t)txn, cquery,
            (const char *const *)cnames, values, (uintptr_t)count, &result);
    free_names(cnames, count);
    free_values(values, types, env, count);
    RELEASE(cquery);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnExecuteWithVariablesHandle(JNIEnv *env,
        jclass cls, jlong txn, jbyteArray query, jobjectArray paramNames, jintArray paramTypes,
        jlongArray paramLongs, jdoubleArray paramDoubles, jobjectArray paramStrings,
        jobjectArray varNames, jintArray varTypes, jlongArray varLongs, jdoubleArray varDoubles,
        jobjectArray varStrings, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(cquery, query);
    jsize pCount = (*env)->GetArrayLength(env, paramTypes);
    jsize vCount = (*env)->GetArrayLength(env, varTypes);
    int oom = 0;
    linkrs_value_t *pValues = build_values(env, paramTypes, paramLongs, paramDoubles,
            paramStrings, pCount, &oom);
    char **pNames = build_names(env, paramNames, pCount, &oom);
    linkrs_value_t *vValues = build_values(env, varTypes, varLongs, varDoubles, varStrings,
            vCount, &oom);
    char **vNames = build_names(env, varNames, vCount, &oom);
    if (oom) {
        free_names(pNames, pCount);
        free_names(vNames, vCount);
        free_values(pValues, paramTypes, env, pCount);
        free_values(vValues, varTypes, env, vCount);
        RELEASE(cquery);
        return 7;
    }
    result_t *result = NULL;
    jint code = (jint)linkrs_txn_execute_with_variables(
            (txn_t *)(intptr_t)txn, cquery,
            (const char *const *)pNames, pValues, (uintptr_t)pCount,
            (const char *const *)vNames, vValues, (uintptr_t)vCount, &result);
    free_names(pNames, pCount);
    free_names(vNames, vCount);
    free_values(pValues, paramTypes, env, pCount);
    free_values(vValues, varTypes, env, vCount);
    RELEASE(cquery);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnInfo(JNIEnv *env, jclass cls, jlong txn,
        jobjectArray out) {
    (void)cls;
    char *text = NULL;
    jint code = (jint)linkrs_txn_info((txn_t *)(intptr_t)txn, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nTxnListSavepoints(JNIEnv *env, jclass cls,
        jlong txn, jobjectArray out) {
    (void)cls;
    char *text = NULL;
    jint code = (jint)linkrs_txn_list_savepoints((txn_t *)(intptr_t)txn, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    return code;
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nTxnFindSavepoint(JNIEnv *env, jclass cls,
        jlong txn, jbyteArray name) {
    (void)cls;
    ACQUIRE(cname, name);
    int64_t id = linkrs_txn_find_savepoint((txn_t *)(intptr_t)txn, cname);
    RELEASE(cname);
    return (jlong)id;
}

/* -- schema: status-returning writes -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nCreateSpace(JNIEnv *env, jclass cls, jlong db,
        jbyteArray name, jint partitions, jint replicas, jbyteArray vidType, jbyteArray comment) {
    (void)cls;
    ACQUIRE(cname, name);
    ACQUIRE(cvid, vidType);
    ACQUIRE(ccomment, comment);
    jint code = (jint)linkrs_create_space((db_t *)(intptr_t)db, cname, (int)partitions,
            (int)replicas, cvid, ccomment);
    RELEASE(cname);
    RELEASE(cvid);
    RELEASE(ccomment);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nDropSpace(JNIEnv *env, jclass cls, jlong db,
        jbyteArray name) {
    (void)cls;
    ACQUIRE(cname, name);
    jint code = (jint)linkrs_drop_space((db_t *)(intptr_t)db, cname);
    RELEASE(cname);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nCreateTag(JNIEnv *env, jclass cls, jlong db,
        jbyteArray space, jbyteArray name, jbyteArray propertiesJson) {
    (void)cls;
    ACQUIRE(cspace, space);
    ACQUIRE(cname, name);
    ACQUIRE(cprops, propertiesJson);
    jint code = (jint)linkrs_create_tag((db_t *)(intptr_t)db, cspace, cname, cprops);
    RELEASE(cspace);
    RELEASE(cname);
    RELEASE(cprops);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nDropTag(JNIEnv *env, jclass cls, jlong db,
        jbyteArray space, jbyteArray name) {
    (void)cls;
    ACQUIRE(cspace, space);
    ACQUIRE(cname, name);
    jint code = (jint)linkrs_drop_tag((db_t *)(intptr_t)db, cspace, cname);
    RELEASE(cspace);
    RELEASE(cname);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nCreateEdgeType(JNIEnv *env, jclass cls, jlong db,
        jbyteArray space, jbyteArray name, jbyteArray propertiesJson) {
    (void)cls;
    ACQUIRE(cspace, space);
    ACQUIRE(cname, name);
    ACQUIRE(cprops, propertiesJson);
    jint code = (jint)linkrs_create_edge_type((db_t *)(intptr_t)db, cspace, cname, cprops);
    RELEASE(cspace);
    RELEASE(cname);
    RELEASE(cprops);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nDropEdgeType(JNIEnv *env, jclass cls, jlong db,
        jbyteArray space, jbyteArray name) {
    (void)cls;
    ACQUIRE(cspace, space);
    ACQUIRE(cname, name);
    jint code = (jint)linkrs_drop_edge_type((db_t *)(intptr_t)db, cspace, cname);
    RELEASE(cspace);
    RELEASE(cname);
    return code;
}

/* -- schema: direct-pointer lists and describes -- */

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nListSpaces(JNIEnv *env, jclass cls,
        jlong db) {
    (void)cls;
    return return_bytes(env, linkrs_list_spaces((db_t *)(intptr_t)db));
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nGetSpace(JNIEnv *env, jclass cls,
        jlong db, jbyteArray name) {
    (void)cls;
    ACQUIRE_PTR(cname, name);
    char *out = linkrs_get_space((db_t *)(intptr_t)db, cname);
    RELEASE(cname);
    return return_bytes(env, out);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nListTags(JNIEnv *env, jclass cls,
        jlong db, jbyteArray space) {
    (void)cls;
    ACQUIRE_PTR(cspace, space);
    char *out = linkrs_list_tags((db_t *)(intptr_t)db, cspace);
    RELEASE(cspace);
    return return_bytes(env, out);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nGetTag(JNIEnv *env, jclass cls, jlong db,
        jbyteArray space, jbyteArray name) {
    (void)cls;
    ACQUIRE_PTR(cspace, space);
    ACQUIRE_PTR(cname, name);
    char *out = linkrs_get_tag((db_t *)(intptr_t)db, cspace, cname);
    RELEASE(cspace);
    RELEASE(cname);
    return return_bytes(env, out);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nListEdgeTypes(JNIEnv *env, jclass cls,
        jlong db, jbyteArray space) {
    (void)cls;
    ACQUIRE_PTR(cspace, space);
    char *out = linkrs_list_edge_types((db_t *)(intptr_t)db, cspace);
    RELEASE(cspace);
    return return_bytes(env, out);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nGetEdgeType(JNIEnv *env, jclass cls,
        jlong db, jbyteArray space, jbyteArray name) {
    (void)cls;
    ACQUIRE_PTR(cspace, space);
    ACQUIRE_PTR(cname, name);
    char *out = linkrs_get_edge_type((db_t *)(intptr_t)db, cspace, cname);
    RELEASE(cspace);
    RELEASE(cname);
    return return_bytes(env, out);
}

/* -- batch inserters -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchCreate(JNIEnv *env, jclass cls,
        jlong session, jint batchSize, jlongArray handleOut) {
    (void)env;
    (void)cls;
    batch_t *batch = NULL;
    jint code = (jint)linkrs_batch_inserter_create((session_t *)(intptr_t)session,
            (int)batchSize, &batch);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)batch);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchFree(JNIEnv *env, jclass cls, jlong batch) {
    (void)env;
    (void)cls;
    return (jint)linkrs_batch_free((batch_t *)(intptr_t)batch);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchAddVertex(JNIEnv *env, jclass cls,
        jlong batch, jbyteArray tag, jintArray types, jlongArray longs, jdoubleArray doubles,
        jobjectArray strings) {
    (void)cls;
    ACQUIRE(ctag, tag);
    jsize count = (*env)->GetArrayLength(env, types);
    int oom = 0;
    linkrs_value_t *values = build_values(env, types, longs, doubles, strings, count, &oom);
    if (oom) {
        RELEASE(ctag);
        return 7;
    }
    jint code = (jint)linkrs_batch_add_vertex((batch_t *)(intptr_t)batch, values, ctag);
    free_values(values, types, env, count);
    RELEASE(ctag);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchAddVertices(JNIEnv *env, jclass cls,
        jlong batch, jbyteArray tag, jintArray types, jlongArray longs, jdoubleArray doubles,
        jobjectArray strings) {
    (void)cls;
    ACQUIRE(ctag, tag);
    jsize count = (*env)->GetArrayLength(env, types);
    int oom = 0;
    linkrs_value_t *values = build_values(env, types, longs, doubles, strings, count, &oom);
    if (oom) {
        RELEASE(ctag);
        return 7;
    }
    jint code = (jint)linkrs_batch_add_vertices((batch_t *)(intptr_t)batch, values,
            (uintptr_t)count, ctag);
    free_values(values, types, env, count);
    RELEASE(ctag);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchAddEdge(JNIEnv *env, jclass cls,
        jlong batch, jbyteArray edgeType, jintArray srcTypes, jlongArray srcLongs,
        jdoubleArray srcDoubles, jobjectArray srcStrings, jintArray dstTypes,
        jlongArray dstLongs, jdoubleArray dstDoubles, jobjectArray dstStrings) {
    (void)cls;
    ACQUIRE(ctype, edgeType);
    jsize srcCount = (*env)->GetArrayLength(env, srcTypes);
    jsize dstCount = (*env)->GetArrayLength(env, dstTypes);
    int oom = 0;
    linkrs_value_t *srcValues = build_values(env, srcTypes, srcLongs, srcDoubles,
            srcStrings, srcCount, &oom);
    linkrs_value_t *dstValues = build_values(env, dstTypes, dstLongs, dstDoubles,
            dstStrings, dstCount, &oom);
    if (oom) {
        free_values(srcValues, srcTypes, env, srcCount);
        free_values(dstValues, dstTypes, env, dstCount);
        RELEASE(ctype);
        return 7;
    }
    jint code = (jint)linkrs_batch_add_edge((batch_t *)(intptr_t)batch, srcValues,
            dstValues, ctype);
    free_values(srcValues, srcTypes, env, srcCount);
    free_values(dstValues, dstTypes, env, dstCount);
    RELEASE(ctype);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchAddEdges(JNIEnv *env, jclass cls,
        jlong batch, jbyteArray edgeType, jintArray srcTypes, jlongArray srcLongs,
        jdoubleArray srcDoubles, jobjectArray srcStrings, jintArray dstTypes,
        jlongArray dstLongs, jdoubleArray dstDoubles, jobjectArray dstStrings) {
    (void)cls;
    ACQUIRE(ctype, edgeType);
    jsize srcCount = (*env)->GetArrayLength(env, srcTypes);
    jsize dstCount = (*env)->GetArrayLength(env, dstTypes);
    int oom = 0;
    linkrs_value_t *srcValues = build_values(env, srcTypes, srcLongs, srcDoubles,
            srcStrings, srcCount, &oom);
    linkrs_value_t *dstValues = build_values(env, dstTypes, dstLongs, dstDoubles,
            dstStrings, dstCount, &oom);
    if (oom) {
        free_values(srcValues, srcTypes, env, srcCount);
        free_values(dstValues, dstTypes, env, dstCount);
        RELEASE(ctype);
        return 7;
    }
    jint code = (jint)linkrs_batch_add_edges((batch_t *)(intptr_t)batch, srcValues,
            dstValues, (uintptr_t)srcCount, ctype);
    free_values(srcValues, srcTypes, env, srcCount);
    free_values(dstValues, dstTypes, env, dstCount);
    RELEASE(ctype);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchExecute(JNIEnv *env, jclass cls,
        jlong batch) {
    (void)env;
    (void)cls;
    return (jint)linkrs_batch_execute((batch_t *)(intptr_t)batch);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchVerticesInserted(JNIEnv *env, jclass cls,
        jlong batch, jintArray out) {
    (void)cls;
    int count = 0;
    jint code = (jint)linkrs_batch_vertices_inserted((batch_t *)(intptr_t)batch, &count);
    if (code == 0) {
        emit_int(env, out, count);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchEdgesInserted(JNIEnv *env, jclass cls,
        jlong batch, jintArray out) {
    (void)cls;
    int count = 0;
    jint code = (jint)linkrs_batch_edges_inserted((batch_t *)(intptr_t)batch, &count);
    if (code == 0) {
        emit_int(env, out, count);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchBufferedVertices(JNIEnv *env, jclass cls,
        jlong batch) {
    (void)env;
    (void)cls;
    return (jint)linkrs_batch_buffered_vertices((batch_t *)(intptr_t)batch);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchBufferedEdges(JNIEnv *env, jclass cls,
        jlong batch) {
    (void)env;
    (void)cls;
    return (jint)linkrs_batch_buffered_edges((batch_t *)(intptr_t)batch);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBatchResultJson(JNIEnv *env, jclass cls,
        jlong batch, jobjectArray out) {
    (void)cls;
    char *text = NULL;
    jint code = (jint)linkrs_batch_result_json((batch_t *)(intptr_t)batch, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    return code;
}

/* -- prepared statements -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nPrepare(JNIEnv *env, jclass cls,
        jlong session, jbyteArray sql, jlongArray handleOut) {
    (void)cls;
    ACQUIRE(csql, sql);
    stmt_t *stmt = NULL;
    jint code = (jint)linkrs_prepare((session_t *)(intptr_t)session, csql, &stmt);
    RELEASE(csql);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)stmt);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nStmtBind(JNIEnv *env, jclass cls,
        jlong stmt, jbyteArray name, jintArray types, jlongArray longs, jdoubleArray doubles,
        jobjectArray strings) {
    (void)cls;
    ACQUIRE(cname, name);
    jsize count = (*env)->GetArrayLength(env, types);
    int oom = 0;
    linkrs_value_t *values = build_values(env, types, longs, doubles, strings, count, &oom);
    if (oom) {
        RELEASE(cname);
        return 7;
    }
    jint code = (jint)linkrs_stmt_bind((stmt_t *)(intptr_t)stmt, cname, values);
    free_values(values, types, env, count);
    RELEASE(cname);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nStmtBindMany(JNIEnv *env, jclass cls,
        jlong stmt, jobjectArray names, jintArray types, jlongArray longs, jdoubleArray doubles,
        jobjectArray strings) {
    (void)cls;
    jsize count = (*env)->GetArrayLength(env, types);
    int oom = 0;
    linkrs_value_t *values = build_values(env, types, longs, doubles, strings, count, &oom);
    char **cnames = build_names(env, names, count, &oom);
    if (oom) {
        free_names(cnames, count);
        free_values(values, types, env, count);
        return 7;
    }
    jint code = (jint)linkrs_stmt_bind_many((stmt_t *)(intptr_t)stmt,
            (const char *const *)cnames, values, (uintptr_t)count);
    free_names(cnames, count);
    free_values(values, types, env, count);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nStmtClearBindings(JNIEnv *env, jclass cls,
        jlong stmt) {
    (void)env;
    (void)cls;
    return (jint)linkrs_stmt_clear_bindings((stmt_t *)(intptr_t)stmt);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nStmtReset(JNIEnv *env, jclass cls,
        jlong stmt) {
    (void)env;
    (void)cls;
    return (jint)linkrs_stmt_reset((stmt_t *)(intptr_t)stmt);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nStmtExecute(JNIEnv *env, jclass cls,
        jlong stmt, jlongArray handleOut) {
    (void)cls;
    result_t *result = NULL;
    jint code = (jint)linkrs_stmt_execute((stmt_t *)(intptr_t)stmt, &result);
    if (code == 0) {
        emit_long(env, handleOut, (int64_t)(intptr_t)result);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nStmtExecuteUpdate(JNIEnv *env, jclass cls,
        jlong stmt, jlongArray out) {
    (void)cls;
    uint64_t changes = 0;
    jint code = (jint)linkrs_stmt_execute_update((stmt_t *)(intptr_t)stmt, &changes);
    if (code == 0) {
        emit_long(env, out, (int64_t)changes);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nStmtParamCount(JNIEnv *env, jclass cls,
        jlong stmt, jintArray out) {
    (void)cls;
    int count = 0;
    jint code = (jint)linkrs_stmt_param_count((stmt_t *)(intptr_t)stmt, &count);
    if (code == 0) {
        emit_int(env, out, count);
    }
    return code;
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nStmtParamName(JNIEnv *env, jclass cls,
        jlong stmt, jint index) {
    (void)cls;
    return return_bytes(env, linkrs_stmt_param_name((stmt_t *)(intptr_t)stmt, (int)index));
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nStmtExecuteRepeated(JNIEnv *env, jclass cls,
        jlong stmt, jbyteArray batchesJson, jlongArray out) {
    (void)cls;
    ACQUIRE(cbatches, batchesJson);
    uint64_t total = 0;
    jint code = (jint)linkrs_stmt_execute_repeated((stmt_t *)(intptr_t)stmt, cbatches, &total);
    RELEASE(cbatches);
    if (code == 0) {
        emit_long(env, out, (int64_t)total);
    }
    return code;
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nStmtQuery(JNIEnv *env, jclass cls,
        jlong stmt) {
    (void)cls;
    return return_bytes(env, linkrs_stmt_query((stmt_t *)(intptr_t)stmt));
}

JNIEXPORT void JNICALL Java_io_linkrs_NativeLib_nStmtFree(JNIEnv *env, jclass cls, jlong stmt) {
    (void)env;
    (void)cls;
    linkrs_stmt_free((stmt_t *)(intptr_t)stmt);
}

/* -- session variables -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionSetVariable(JNIEnv *env, jclass cls,
        jlong session, jbyteArray name, jintArray types, jlongArray longs, jdoubleArray doubles,
        jobjectArray strings) {
    (void)cls;
    ACQUIRE(cname, name);
    jsize count = (*env)->GetArrayLength(env, types);
    int oom = 0;
    linkrs_value_t *values = build_values(env, types, longs, doubles, strings, count, &oom);
    if (oom) {
        RELEASE(cname);
        return 7;
    }
    jint code = (jint)linkrs_session_set_variable((session_t *)(intptr_t)session, cname, values);
    free_values(values, types, env, count);
    RELEASE(cname);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionRemoveVariable(JNIEnv *env, jclass cls,
        jlong session, jbyteArray name) {
    (void)cls;
    ACQUIRE(cname, name);
    jint code = (jint)linkrs_session_remove_variable((session_t *)(intptr_t)session, cname);
    RELEASE(cname);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSessionGetVariable(JNIEnv *env, jclass cls,
        jlong session, jbyteArray name, jobjectArray out) {
    (void)cls;
    ACQUIRE(cname, name);
    char *text = NULL;
    jint code = (jint)linkrs_session_get_variable((session_t *)(intptr_t)session, cname, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    RELEASE(cname);
    return code;
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nSessionVariablesSnapshot(JNIEnv *env,
        jclass cls, jlong session) {
    (void)cls;
    return return_bytes(env, linkrs_session_variables_snapshot((session_t *)(intptr_t)session));
}

/* -- fulltext, hybrid and vector search -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nFulltextSearch(JNIEnv *env, jclass cls,
        jlong session, jbyteArray tag, jbyteArray field, jbyteArray query, jlong limit,
        jobjectArray out) {
    (void)cls;
    ACQUIRE(ctag, tag);
    ACQUIRE(cfield, field);
    ACQUIRE(cquery, query);
    char *text = NULL;
    jint code = (jint)linkrs_fulltext_search((session_t *)(intptr_t)session, ctag, cfield,
            cquery, (uint64_t)limit, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    RELEASE(ctag);
    RELEASE(cfield);
    RELEASE(cquery);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nHybridSearch(JNIEnv *env, jclass cls,
        jlong session, jbyteArray tag, jbyteArray field, jbyteArray strategy, jfloat alpha,
        jint rrfK, jlong perBranchLimit, jlong fusedLimit, jbyteArray yieldFieldsJson,
        jbyteArray queryText, jbyteArray vectorJson, jobjectArray out) {
    (void)cls;
    ACQUIRE(ctag, tag);
    ACQUIRE(cfield, field);
    ACQUIRE(cstrategy, strategy);
    ACQUIRE(cyield, yieldFieldsJson);
    ACQUIRE(cquerytext, queryText);
    ACQUIRE(cvector, vectorJson);
    char *text = NULL;
    jint code = (jint)linkrs_hybrid_search((session_t *)(intptr_t)session, ctag, cfield,
            cstrategy, (float)alpha, (uint32_t)rrfK, (uint64_t)perBranchLimit,
            (uint64_t)fusedLimit, cyield, cquerytext, cvector, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    RELEASE(ctag);
    RELEASE(cfield);
    RELEASE(cstrategy);
    RELEASE(cyield);
    RELEASE(cquerytext);
    RELEASE(cvector);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nVectorCreateIndex(JNIEnv *env, jclass cls,
        jlong session, jbyteArray tag, jbyteArray field, jlong vectorSize, jbyteArray distance,
        jobjectArray outCollection) {
    (void)cls;
    ACQUIRE(ctag, tag);
    ACQUIRE(cfield, field);
    ACQUIRE(cdistance, distance);
    char *collection = NULL;
    jint code = (jint)linkrs_vector_create_index((session_t *)(intptr_t)session, ctag, cfield,
            (uint64_t)vectorSize, cdistance, &collection);
    if (code == 0) {
        emit_bytes(env, outCollection, collection);
    } else if (collection != NULL) {
        linkrs_free_string(collection);
    }
    RELEASE(ctag);
    RELEASE(cfield);
    RELEASE(cdistance);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nVectorDropIndex(JNIEnv *env, jclass cls,
        jlong session, jbyteArray tag, jbyteArray field) {
    (void)cls;
    ACQUIRE(ctag, tag);
    ACQUIRE(cfield, field);
    jint code = (jint)linkrs_vector_drop_index((session_t *)(intptr_t)session, ctag, cfield);
    RELEASE(ctag);
    RELEASE(cfield);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nVectorSearch(JNIEnv *env, jclass cls,
        jlong session, jbyteArray tag, jbyteArray field, jbyteArray vectorJson, jlong limit,
        jfloat threshold, jobjectArray out) {
    (void)cls;
    ACQUIRE(ctag, tag);
    ACQUIRE(cfield, field);
    ACQUIRE(cvector, vectorJson);
    char *text = NULL;
    jint code = (jint)linkrs_vector_search((session_t *)(intptr_t)session, ctag, cfield,
            cvector, (uint64_t)limit, (float)threshold, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    RELEASE(ctag);
    RELEASE(cfield);
    RELEASE(cvector);
    return code;
}

/* -- migrations -- */

static void emit_owned_bytes(JNIEnv *env, jobjectArray out, char *buf) {
    if (out == NULL) {
        free(buf);
        return;
    }
    if (buf == NULL) {
        (*env)->SetObjectArrayElement(env, out, 0, NULL);
        return;
    }
    size_t len = strlen(buf);
    jbyteArray bytes = (*env)->NewByteArray(env, (jsize)len);
    if (bytes != NULL) {
        (*env)->SetByteArrayRegion(env, bytes, 0, (jsize)len, (const jbyte *)buf);
        (*env)->SetObjectArrayElement(env, out, 0, bytes);
    }
    free(buf);
}

static jint emit_migration_report(JNIEnv *env, jobjectArray out,
        struct linkrs_migration_report_t *report) {
    if (report == NULL) {
        return 1;
    }
    const char *errors = report->errors_json != NULL ? report->errors_json : "[]";
    size_t need = strlen(errors) + 160;
    char *buf = (char *)malloc(need);
    if (buf == NULL) {
        linkrs_migration_report_free(report);
        return 7;
    }
    snprintf(buf, need,
            "{\"success\":%s,\"steps_completed\":%llu,\"rows_migrated\":%llu,\"errors\":%s}",
            report->success != 0 ? "true" : "false",
            (unsigned long long)report->steps_completed,
            (unsigned long long)report->rows_migrated, errors);
    linkrs_migration_report_free(report);
    emit_owned_bytes(env, out, buf);
    return 0;
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nMigrationPlanJson(JNIEnv *env,
        jclass cls, jlong db, jbyteArray space, jbyteArray label, jint isEdge,
        jlong fromVersion, jlong toVersion, jint expandContract) {
    (void)cls;
    ACQUIRE_PTR(cspace, space);
    ACQUIRE_PTR(clabel, label);
    char *text = linkrs_migration_plan_json((db_t *)(intptr_t)db, cspace, clabel, (int)isEdge,
            (uint64_t)fromVersion, (uint64_t)toVersion, (int)expandContract);
    RELEASE(cspace);
    RELEASE(clabel);
    return return_bytes(env, text);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nMigrationExecute(JNIEnv *env, jclass cls,
        jlong db, jbyteArray planJson, jobjectArray out) {
    (void)cls;
    ACQUIRE(cplan, planJson);
    struct linkrs_migration_report_t *report =
            linkrs_migration_execute((db_t *)(intptr_t)db, cplan);
    RELEASE(cplan);
    return emit_migration_report(env, out, report);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nMigrationRollback(JNIEnv *env, jclass cls,
        jlong db, jbyteArray planJson, jobjectArray out) {
    (void)cls;
    ACQUIRE(cplan, planJson);
    struct linkrs_migration_report_t *report =
            linkrs_migration_rollback((db_t *)(intptr_t)db, cplan);
    RELEASE(cplan);
    return emit_migration_report(env, out, report);
}

/* -- typed cell accessors -- */

static void emit_double(JNIEnv *env, jdoubleArray out, double value) {
    if (out == NULL) {
        return;
    }
    jdouble v = (jdouble)value;
    (*env)->SetDoubleArrayRegion(env, out, 0, 1, &v);
}

static jbyteArray return_owned_string_bytes(JNIEnv *env, char *s, int len) {
    if (s == NULL) {
        return NULL;
    }
    jsize size = (jsize)(len >= 0 ? len : (int)strlen(s));
    jbyteArray bytes = (*env)->NewByteArray(env, size);
    if (bytes != NULL && size > 0) {
        (*env)->SetByteArrayRegion(env, bytes, 0, size, (const jbyte *)s);
    }
    linkrs_free_string(s);
    return bytes;
}

static jbyteArray return_blob_bytes(JNIEnv *env, const uint8_t *data, int len) {
    if (data == NULL || len < 0) {
        return NULL;
    }
    jbyteArray bytes = (*env)->NewByteArray(env, (jsize)len);
    if (bytes != NULL && len > 0) {
        (*env)->SetByteArrayRegion(env, bytes, 0, (jsize)len, (const jbyte *)data);
    }
    return bytes;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nCellIsNull(JNIEnv *env, jclass cls,
        jlong result, jint row, jint col) {
    (void)env;
    (void)cls;
    return (jint)linkrs_cell_is_null((result_t *)(intptr_t)result, (int)row, (int)col);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nGetInt(JNIEnv *env, jclass cls,
        jlong result, jint row, jbyteArray col, jlongArray out) {
    (void)cls;
    ACQUIRE(ccol, col);
    int64_t value = 0;
    jint code = (jint)linkrs_get_int((result_t *)(intptr_t)result, (int)row, ccol, &value);
    RELEASE(ccol);
    if (code == 0) {
        emit_long(env, out, value);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nGetIntByIndex(JNIEnv *env, jclass cls,
        jlong result, jint row, jint col, jlongArray out) {
    (void)cls;
    int64_t value = 0;
    jint code = (jint)linkrs_get_int_by_index((result_t *)(intptr_t)result, (int)row, (int)col,
            &value);
    if (code == 0) {
        emit_long(env, out, value);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nGetFloat(JNIEnv *env, jclass cls,
        jlong result, jint row, jbyteArray col, jdoubleArray out) {
    (void)cls;
    ACQUIRE(ccol, col);
    double value = 0.0;
    jint code = (jint)linkrs_get_float((result_t *)(intptr_t)result, (int)row, ccol, &value);
    RELEASE(ccol);
    if (code == 0) {
        emit_double(env, out, value);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nGetFloatByIndex(JNIEnv *env, jclass cls,
        jlong result, jint row, jint col, jdoubleArray out) {
    (void)cls;
    double value = 0.0;
    jint code = (jint)linkrs_get_float_by_index((result_t *)(intptr_t)result, (int)row,
            (int)col, &value);
    if (code == 0) {
        emit_double(env, out, value);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nGetBool(JNIEnv *env, jclass cls,
        jlong result, jint row, jbyteArray col, jintArray out) {
    (void)cls;
    ACQUIRE(ccol, col);
    bool value = false;
    jint code = (jint)linkrs_get_bool((result_t *)(intptr_t)result, (int)row, ccol, &value);
    RELEASE(ccol);
    if (code == 0) {
        emit_int(env, out, value ? 1 : 0);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nGetBoolByIndex(JNIEnv *env, jclass cls,
        jlong result, jint row, jint col, jintArray out) {
    (void)cls;
    bool value = false;
    jint code = (jint)linkrs_get_bool_by_index((result_t *)(intptr_t)result, (int)row, (int)col,
            &value);
    if (code == 0) {
        emit_int(env, out, value ? 1 : 0);
    }
    return code;
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nGetString(JNIEnv *env, jclass cls,
        jlong result, jint row, jbyteArray col) {
    (void)cls;
    ACQUIRE_PTR(ccol, col);
    int len = -1;
    char *s = linkrs_get_string((result_t *)(intptr_t)result, (int)row, ccol, &len);
    RELEASE(ccol);
    return return_owned_string_bytes(env, s, len);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nGetStringByIndex(JNIEnv *env, jclass cls,
        jlong result, jint row, jint col) {
    (void)cls;
    int len = -1;
    char *s = linkrs_get_string_by_index((result_t *)(intptr_t)result, (int)row, (int)col, &len);
    return return_owned_string_bytes(env, s, len);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nGetBlob(JNIEnv *env, jclass cls,
        jlong result, jint row, jbyteArray col) {
    (void)cls;
    ACQUIRE_PTR(ccol, col);
    int len = -1;
    const uint8_t *data = linkrs_get_blob((result_t *)(intptr_t)result, (int)row, ccol, &len);
    RELEASE(ccol);
    return return_blob_bytes(env, data, len);
}

JNIEXPORT jbyteArray JNICALL Java_io_linkrs_NativeLib_nGetBlobByIndex(JNIEnv *env, jclass cls,
        jlong result, jint row, jint col) {
    (void)cls;
    int len = -1;
    const uint8_t *data = linkrs_get_blob_by_index((result_t *)(intptr_t)result, (int)row,
            (int)col, &len);
    return return_blob_bytes(env, data, len);
}

/* -- extensions -- */

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nLoadExtension(JNIEnv *env, jclass cls,
        jlong session, jbyteArray path) {
    (void)cls;
    ACQUIRE(cpath, path);
    jint code = (jint)linkrs_load_extension((session_t *)(intptr_t)session, cpath);
    RELEASE(cpath);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nUnloadExtension(JNIEnv *env, jclass cls,
        jlong session, jbyteArray name) {
    (void)cls;
    ACQUIRE(cname, name);
    jint code = (jint)linkrs_unload_extension((session_t *)(intptr_t)session, cname);
    RELEASE(cname);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nReloadExtension(JNIEnv *env, jclass cls,
        jlong session, jbyteArray name, jintArray reloadedOut) {
    (void)cls;
    ACQUIRE(cname, name);
    int reloaded = 0;
    jint code = (jint)linkrs_reload_extension((session_t *)(intptr_t)session, cname, &reloaded);
    RELEASE(cname);
    if (code == 0) {
        emit_int(env, reloadedOut, reloaded);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nListExtensions(JNIEnv *env, jclass cls,
        jlong session, jobjectArray out) {
    (void)cls;
    char *text = NULL;
    jint code = (jint)linkrs_list_extensions((session_t *)(intptr_t)session, &text);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nInstallExtension(JNIEnv *env, jclass cls,
        jlong session, jbyteArray source, jobjectArray out) {
    (void)cls;
    ACQUIRE(csource, source);
    char *text = NULL;
    jint code = (jint)linkrs_install_extension((session_t *)(intptr_t)session, csource, &text);
    RELEASE(csource);
    if (code == 0) {
        emit_bytes(env, out, text);
    } else if (text != NULL) {
        linkrs_free_string(text);
    }
    return code;
}

/* -- busy handlers -- */

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nBusyHandlerCreate(JNIEnv *env, jclass cls,
        jint timeoutMs) {
    (void)env;
    (void)cls;
    return (jlong)(intptr_t)linkrs_busy_handler_create((int)timeoutMs);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBusyHandlerFree(JNIEnv *env, jclass cls,
        jlong handler) {
    (void)env;
    (void)cls;
    return (jint)linkrs_busy_handler_free((busy_handler_t *)(intptr_t)handler);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBusyHandlerHandle(JNIEnv *env, jclass cls,
        jlong handler) {
    (void)env;
    (void)cls;
    return (jint)linkrs_busy_handler_handle((busy_handler_t *)(intptr_t)handler);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBusyHandlerIsTimeout(JNIEnv *env, jclass cls,
        jlong handler) {
    (void)env;
    (void)cls;
    return (jint)linkrs_busy_handler_is_timeout((busy_handler_t *)(intptr_t)handler);
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nBusyHandlerRetryCount(JNIEnv *env, jclass cls,
        jlong handler) {
    (void)env;
    (void)cls;
    return (jlong)linkrs_busy_handler_retry_count((busy_handler_t *)(intptr_t)handler);
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nBusyHandlerElapsedMs(JNIEnv *env, jclass cls,
        jlong handler) {
    (void)env;
    (void)cls;
    return (jlong)linkrs_busy_handler_elapsed_ms((busy_handler_t *)(intptr_t)handler);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nBusyHandlerReset(JNIEnv *env, jclass cls,
        jlong handler) {
    (void)env;
    (void)cls;
    return (jint)linkrs_busy_handler_reset((busy_handler_t *)(intptr_t)handler);
}

/* -- callbacks and hooks -- */

static JavaVM *g_jvm = NULL;
static jclass g_callback_registry = NULL;
static jmethodID g_handle_scalar = NULL;
static jmethodID g_handle_aggregate_step = NULL;
static jmethodID g_handle_aggregate_final = NULL;
static jmethodID g_handle_trace = NULL;
static jmethodID g_handle_commit = NULL;
static jmethodID g_handle_rollback = NULL;
static jmethodID g_handle_update = NULL;
static jmethodID g_handle_destroy = NULL;
static jclass g_boolean_cls = NULL;
static jmethodID g_boolean_value_of = NULL;
static jmethodID g_boolean_value = NULL;
static jclass g_long_cls = NULL;
static jmethodID g_long_value_of = NULL;
static jmethodID g_number_cls_long_value = NULL;
static jclass g_double_cls = NULL;
static jmethodID g_double_value_of = NULL;
static jmethodID g_number_cls_double_value = NULL;
static jclass g_float_cls = NULL;
static jclass g_string_cls = NULL;
static jmethodID g_string_ctor = NULL;
static jmethodID g_string_get_bytes = NULL;
static jobject g_utf8_charset = NULL;
static int g_callback_classes_ready = 0;

JNIEXPORT jint JNICALL JNI_OnLoad(JavaVM *vm, void *reserved) {
    (void)reserved;
    g_jvm = vm;
    return JNI_VERSION_1_8;
}

static void clear_pending_exception(JNIEnv *env) {
    if ((*env)->ExceptionCheck(env)) {
        (*env)->ExceptionClear(env);
    }
}

static int ensure_callback_classes(JNIEnv *env) {
    if (g_callback_classes_ready) {
        return 0;
    }
    jclass registry = (*env)->FindClass(env, "io/linkrs/CallbackRegistry");
    if (registry == NULL) {
        return -1;
    }
    g_callback_registry = (jclass)(*env)->NewGlobalRef(env, registry);
    (*env)->DeleteLocalRef(env, registry);
    if (g_callback_registry == NULL) {
        return -1;
    }
    g_handle_scalar = (*env)->GetStaticMethodID(env, g_callback_registry,
            "handleScalar", "(JJ)V");
    g_handle_aggregate_step = (*env)->GetStaticMethodID(env, g_callback_registry,
            "handleAggregateStep", "(JJ)V");
    g_handle_aggregate_final = (*env)->GetStaticMethodID(env, g_callback_registry,
            "handleAggregateFinal", "(JJ)V");
    g_handle_trace = (*env)->GetStaticMethodID(env, g_callback_registry,
            "handleTrace", "(J[B)V");
    g_handle_commit = (*env)->GetStaticMethodID(env, g_callback_registry,
            "handleCommit", "(J)Z");
    g_handle_rollback = (*env)->GetStaticMethodID(env, g_callback_registry,
            "handleRollback", "(J)V");
    g_handle_update = (*env)->GetStaticMethodID(env, g_callback_registry,
            "handleUpdate", "(JI[B[BJ)V");
    g_handle_destroy = (*env)->GetStaticMethodID(env, g_callback_registry,
            "handleDestroy", "(J)V");

    jclass boolean_cls = (*env)->FindClass(env, "java/lang/Boolean");
    jclass long_cls = (*env)->FindClass(env, "java/lang/Long");
    jclass double_cls = (*env)->FindClass(env, "java/lang/Double");
    jclass float_cls = (*env)->FindClass(env, "java/lang/Float");
    jclass number_cls = (*env)->FindClass(env, "java/lang/Number");
    jclass string_cls = (*env)->FindClass(env, "java/lang/String");
    jclass charset_cls = (*env)->FindClass(env, "java/nio/charset/StandardCharsets");
    if (boolean_cls == NULL || long_cls == NULL || double_cls == NULL
            || float_cls == NULL || number_cls == NULL || string_cls == NULL
            || charset_cls == NULL) {
        clear_pending_exception(env);
        return -1;
    }
    g_boolean_cls = (jclass)(*env)->NewGlobalRef(env, boolean_cls);
    g_long_cls = (jclass)(*env)->NewGlobalRef(env, long_cls);
    g_double_cls = (jclass)(*env)->NewGlobalRef(env, double_cls);
    g_float_cls = (jclass)(*env)->NewGlobalRef(env, float_cls);
    jclass number_global = (jclass)(*env)->NewGlobalRef(env, number_cls);
    g_string_cls = (jclass)(*env)->NewGlobalRef(env, string_cls);

    g_boolean_value_of = (*env)->GetStaticMethodID(env, g_boolean_cls,
            "valueOf", "(Z)Ljava/lang/Boolean;");
    g_boolean_value = (*env)->GetMethodID(env, g_boolean_cls, "booleanValue", "()Z");
    g_long_value_of = (*env)->GetStaticMethodID(env, g_long_cls,
            "valueOf", "(J)Ljava/lang/Long;");
    g_double_value_of = (*env)->GetStaticMethodID(env, g_double_cls,
            "valueOf", "(D)Ljava/lang/Double;");
    g_number_cls_long_value = (*env)->GetMethodID(env, number_global, "longValue", "()J");
    g_number_cls_double_value = (*env)->GetMethodID(env, number_global, "doubleValue", "()D");
    g_string_ctor = (*env)->GetMethodID(env, g_string_cls, "<init>",
            "([BLjava/lang/String;)V");
    g_string_get_bytes = (*env)->GetMethodID(env, g_string_cls, "getBytes",
            "(Ljava/nio/charset/Charset;)[B");

    jfieldID utf8_field = (*env)->GetStaticFieldID(env, charset_cls,
            "UTF_8", "Ljava/nio/charset/Charset;");
    jobject utf8 = NULL;
    if (utf8_field != NULL) {
        utf8 = (*env)->GetStaticObjectField(env, charset_cls, utf8_field);
        if (utf8 != NULL) {
            g_utf8_charset = (*env)->NewGlobalRef(env, utf8);
        }
    }
    (*env)->DeleteLocalRef(env, boolean_cls);
    (*env)->DeleteLocalRef(env, long_cls);
    (*env)->DeleteLocalRef(env, double_cls);
    (*env)->DeleteLocalRef(env, float_cls);
    (*env)->DeleteLocalRef(env, number_cls);
    (*env)->DeleteLocalRef(env, string_cls);
    (*env)->DeleteLocalRef(env, charset_cls);
    if (g_handle_scalar == NULL || g_handle_aggregate_step == NULL
            || g_handle_aggregate_final == NULL || g_handle_trace == NULL
            || g_handle_commit == NULL || g_handle_rollback == NULL
            || g_handle_update == NULL || g_boolean_value_of == NULL
            || g_boolean_value == NULL || g_long_value_of == NULL
            || g_double_value_of == NULL || g_number_cls_long_value == NULL
            || g_number_cls_double_value == NULL || g_string_ctor == NULL
            || g_string_get_bytes == NULL || g_utf8_charset == NULL) {
        clear_pending_exception(env);
        return -1;
    }
    g_callback_classes_ready = 1;
    return 0;
}

static JNIEnv *callback_env(void) {
    if (g_jvm == NULL) {
        return NULL;
    }
    JNIEnv *env = NULL;
    jint rc = (*g_jvm)->GetEnv(g_jvm, (void **)&env, JNI_VERSION_1_8);
    if (rc == JNI_EDETACHED) {
        if ((*g_jvm)->AttachCurrentThread(g_jvm, (void **)&env, NULL) != JNI_OK) {
            return NULL;
        }
    }
    if (rc != JNI_OK && rc != JNI_EDETACHED) {
        return NULL;
    }
    return env;
}

static jbyteArray bytes_to_java(JNIEnv *env, const char *data, size_t len) {
    jbyteArray arr = (*env)->NewByteArray(env, (jsize)len);
    if (arr == NULL) {
        return NULL;
    }
    if (len > 0 && data != NULL) {
        (*env)->SetByteArrayRegion(env, arr, 0, (jsize)len, (const jbyte *)data);
    }
    return arr;
}

static jstring string_to_java(JNIEnv *env, const char *data, size_t len) {
    jbyteArray arr = bytes_to_java(env, data, len);
    if (arr == NULL) {
        return NULL;
    }
    jstring result = (jstring)(*env)->NewObject(env, g_string_cls, g_string_ctor,
            arr, g_utf8_charset);
    (*env)->DeleteLocalRef(env, arr);
    return result;
}

static jobject value_to_java(JNIEnv *env, const linkrs_value_t *value) {
    if (value == NULL) {
        return NULL;
    }
    switch ((int)value->type_) {
        case LINKRS_NULL:
            return NULL;
        case LINKRS_BOOL:
            return (*env)->CallStaticObjectMethod(env, g_boolean_cls,
                    g_boolean_value_of,
                    value->data.boolean ? JNI_TRUE : JNI_FALSE);
        case LINKRS_INT:
            return (*env)->CallStaticObjectMethod(env, g_long_cls,
                    g_long_value_of, (jlong)value->data.integer);
        case LINKRS_FLOAT:
            return (*env)->CallStaticObjectMethod(env, g_double_cls,
                    g_double_value_of, (jdouble)value->data.floating);
        case LINKRS_STRING:
            return string_to_java(env, value->data.string.data,
                    value->data.string.len);
        case LINKRS_BLOB:
            return bytes_to_java(env, (const char *)value->data.blob.data,
                    value->data.blob.len);
        default:
            return NULL;
    }
}

static void java_destroy_trampoline(void *user_data) {
    JNIEnv *env = callback_env();
    if (env == NULL || !g_callback_classes_ready) {
        return;
    }
    jlong id = (jlong)(intptr_t)user_data;
    (*env)->CallStaticVoidMethod(env, g_callback_registry, g_handle_destroy, id);
    clear_pending_exception(env);
}

static void java_scalar_trampoline(linkrs_context_t *context, int argc,
        linkrs_value_t *argv) {
    (void)argc;
    (void)argv;
    JNIEnv *env = callback_env();
    if (env == NULL || !g_callback_classes_ready) {
        return;
    }
    jlong id = (jlong)(intptr_t)linkrs_context_user_data(context);
    (*env)->CallStaticVoidMethod(env, g_callback_registry, g_handle_scalar,
            id, (jlong)(intptr_t)context);
    clear_pending_exception(env);
}

static void java_aggregate_step_trampoline(linkrs_context_t *context, int argc,
        linkrs_value_t *argv) {
    (void)argc;
    (void)argv;
    JNIEnv *env = callback_env();
    if (env == NULL || !g_callback_classes_ready) {
        return;
    }
    jlong id = (jlong)(intptr_t)linkrs_context_user_data(context);
    (*env)->CallStaticVoidMethod(env, g_callback_registry, g_handle_aggregate_step,
            id, (jlong)(intptr_t)context);
    clear_pending_exception(env);
}

static void java_aggregate_final_trampoline(linkrs_context_t *context) {
    JNIEnv *env = callback_env();
    if (env == NULL || !g_callback_classes_ready) {
        return;
    }
    jlong id = (jlong)(intptr_t)linkrs_context_user_data(context);
    (*env)->CallStaticVoidMethod(env, g_callback_registry, g_handle_aggregate_final,
            id, (jlong)(intptr_t)context);
    clear_pending_exception(env);
}

static void java_trace_trampoline(const char *sql, void *user_data) {
    JNIEnv *env = callback_env();
    if (env == NULL || !g_callback_classes_ready) {
        return;
    }
    jlong id = (jlong)(intptr_t)user_data;
    jbyteArray bytes = bytes_to_java(env, sql == NULL ? "" : sql,
            sql == NULL ? 0 : strlen(sql));
    (*env)->CallStaticVoidMethod(env, g_callback_registry, g_handle_trace, id, bytes);
    clear_pending_exception(env);
    if (bytes != NULL) {
        (*env)->DeleteLocalRef(env, bytes);
    }
}

static int java_commit_trampoline(void *user_data) {
    JNIEnv *env = callback_env();
    if (env == NULL || !g_callback_classes_ready) {
        return 0;
    }
    jlong id = (jlong)(intptr_t)user_data;
    jboolean veto = (*env)->CallStaticBooleanMethod(env, g_callback_registry,
            g_handle_commit, id);
    clear_pending_exception(env);
    return veto == JNI_TRUE ? 1 : 0;
}

static void java_rollback_trampoline(void *user_data) {
    JNIEnv *env = callback_env();
    if (env == NULL || !g_callback_classes_ready) {
        return;
    }
    jlong id = (jlong)(intptr_t)user_data;
    (*env)->CallStaticVoidMethod(env, g_callback_registry, g_handle_rollback, id);
    clear_pending_exception(env);
}

static void java_update_trampoline(void *user_data, int operation,
        const char *database, const char *table, int64_t rowid) {
    JNIEnv *env = callback_env();
    if (env == NULL || !g_callback_classes_ready) {
        return;
    }
    jlong id = (jlong)(intptr_t)user_data;
    jbyteArray db_bytes = bytes_to_java(env, database == NULL ? "" : database,
            database == NULL ? 0 : strlen(database));
    jbyteArray table_bytes = bytes_to_java(env, table == NULL ? "" : table,
            table == NULL ? 0 : strlen(table));
    (*env)->CallStaticVoidMethod(env, g_callback_registry, g_handle_update,
            id, (jint)operation, db_bytes, table_bytes, (jlong)rowid);
    clear_pending_exception(env);
    if (db_bytes != NULL) {
        (*env)->DeleteLocalRef(env, db_bytes);
    }
    if (table_bytes != NULL) {
        (*env)->DeleteLocalRef(env, table_bytes);
    }
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nCreateFunction(JNIEnv *env, jclass cls,
        jlong session, jbyteArray name, jint argc, jlong callback_id) {
    (void)cls;
    if (ensure_callback_classes(env) != 0) {
        return 7;
    }
    ACQUIRE(cname, name);
    jint code = (jint)linkrs_create_function((session_t *)(intptr_t)session, cname,
            (int)argc, (void *)(intptr_t)callback_id, java_scalar_trampoline,
            java_destroy_trampoline);
    RELEASE(cname);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nCreateAggregate(JNIEnv *env, jclass cls,
        jlong session, jbyteArray name, jint argc, jlong callback_id) {
    (void)cls;
    if (ensure_callback_classes(env) != 0) {
        return 7;
    }
    ACQUIRE(cname, name);
    jint code = (jint)linkrs_create_aggregate((session_t *)(intptr_t)session, cname,
            (int)argc, (void *)(intptr_t)callback_id,
            java_aggregate_step_trampoline, java_aggregate_final_trampoline,
            java_destroy_trampoline);
    RELEASE(cname);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nDeleteFunction(JNIEnv *env, jclass cls,
        jlong session, jbyteArray name) {
    (void)cls;
    ACQUIRE(cname, name);
    jint code = (jint)linkrs_delete_function((session_t *)(intptr_t)session, cname);
    RELEASE(cname);
    return code;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nSetTrace(JNIEnv *env, jclass cls,
        jlong session, jlong callback_id) {
    (void)env;
    (void)cls;
    if (callback_id == 0) {
        return (jint)linkrs_trace((session_t *)(intptr_t)session, NULL, NULL);
    }
    if (ensure_callback_classes(env) != 0) {
        return 7;
    }
    return (jint)linkrs_trace((session_t *)(intptr_t)session,
            java_trace_trampoline, (void *)(intptr_t)callback_id);
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nSetCommitHook(JNIEnv *env, jclass cls,
        jlong session, jlong callback_id) {
    (void)cls;
    if (callback_id != 0 && ensure_callback_classes(env) != 0) {
        return 0;
    }
    void *old = linkrs_commit_hook((session_t *)(intptr_t)session,
            callback_id == 0 ? NULL : java_commit_trampoline,
            (void *)(intptr_t)callback_id);
    return (jlong)(intptr_t)old;
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nSetRollbackHook(JNIEnv *env, jclass cls,
        jlong session, jlong callback_id) {
    (void)cls;
    if (callback_id != 0 && ensure_callback_classes(env) != 0) {
        return 0;
    }
    void *old = linkrs_rollback_hook((session_t *)(intptr_t)session,
            callback_id == 0 ? NULL : java_rollback_trampoline,
            (void *)(intptr_t)callback_id);
    return (jlong)(intptr_t)old;
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nSetUpdateHook(JNIEnv *env, jclass cls,
        jlong session, jlong callback_id) {
    (void)cls;
    if (callback_id != 0 && ensure_callback_classes(env) != 0) {
        return 0;
    }
    void *old = linkrs_update_hook((session_t *)(intptr_t)session,
            callback_id == 0 ? NULL : java_update_trampoline,
            (void *)(intptr_t)callback_id);
    return (jlong)(intptr_t)old;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nContextArgCount(JNIEnv *env, jclass cls,
        jlong context) {
    (void)env;
    (void)cls;
    return (jint)linkrs_context_arg_count((linkrs_context_t *)(intptr_t)context);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nContextResultType(JNIEnv *env, jclass cls,
        jlong context) {
    (void)env;
    (void)cls;
    return (jint)linkrs_context_result_type((linkrs_context_t *)(intptr_t)context);
}

JNIEXPORT jlong JNICALL Java_io_linkrs_NativeLib_nContextUserData(JNIEnv *env, jclass cls,
        jlong context) {
    (void)env;
    (void)cls;
    return (jlong)(intptr_t)linkrs_context_user_data((linkrs_context_t *)(intptr_t)context);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nContextArgType(JNIEnv *env, jclass cls,
        jlong context, jint index) {
    (void)env;
    (void)cls;
    const linkrs_value_t *value = linkrs_context_get_arg(
            (linkrs_context_t *)(intptr_t)context, (int)index);
    if (value == NULL) {
        return -1;
    }
    return (jint)value->type_;
}

JNIEXPORT jobject JNICALL Java_io_linkrs_NativeLib_nContextGetArg(JNIEnv *env, jclass cls,
        jlong context, jint index) {
    (void)cls;
    if (ensure_callback_classes(env) != 0) {
        return NULL;
    }
    const linkrs_value_t *value = linkrs_context_get_arg(
            (linkrs_context_t *)(intptr_t)context, (int)index);
    return value_to_java(env, value);
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nContextSetResult(JNIEnv *env, jclass cls,
        jlong context, jobject value) {
    (void)cls;
    if (ensure_callback_classes(env) != 0) {
        return 7;
    }
    linkrs_context_t *ctx = (linkrs_context_t *)(intptr_t)context;
    if (value == NULL) {
        return (jint)linkrs_context_set_result(ctx, NULL);
    }
    linkrs_value_t native;
    memset(&native, 0, sizeof(native));
    if ((*env)->IsInstanceOf(env, value, g_boolean_cls)) {
        jboolean flag = (*env)->CallBooleanMethod(env, value, g_boolean_value);
        native.type_ = LINKRS_BOOL;
        native.data.boolean = flag == JNI_TRUE;
        return (jint)linkrs_context_set_result(ctx, &native);
    }
    if ((*env)->IsInstanceOf(env, value, g_double_cls)
            || (*env)->IsInstanceOf(env, value, g_float_cls)) {
        jdouble number = (*env)->CallDoubleMethod(env, value,
                g_number_cls_double_value);
        native.type_ = LINKRS_FLOAT;
        native.data.floating = (double)number;
        return (jint)linkrs_context_set_result(ctx, &native);
    }
    jclass number_cls = (*env)->FindClass(env, "java/lang/Number");
    if (number_cls != NULL && (*env)->IsInstanceOf(env, value, number_cls)) {
        jlong number = (*env)->CallLongMethod(env, value, g_number_cls_long_value);
        (*env)->DeleteLocalRef(env, number_cls);
        native.type_ = LINKRS_INT;
        native.data.integer = (int64_t)number;
        return (jint)linkrs_context_set_result(ctx, &native);
    }
    if (number_cls != NULL) {
        (*env)->DeleteLocalRef(env, number_cls);
    }
    if ((*env)->IsInstanceOf(env, value, g_string_cls)) {
        jbyteArray bytes = (jbyteArray)(*env)->CallObjectMethod(env, value,
                g_string_get_bytes, g_utf8_charset);
        if (bytes == NULL) {
            clear_pending_exception(env);
            return 7;
        }
        jsize len = (*env)->GetArrayLength(env, bytes);
        jbyte *data = (*env)->GetByteArrayElements(env, bytes, NULL);
        if (data == NULL) {
            (*env)->DeleteLocalRef(env, bytes);
            return 7;
        }
        native.type_ = LINKRS_STRING;
        native.data.string.data = (const char *)data;
        native.data.string.len = (size_t)len;
        jint code = (jint)linkrs_context_set_result(ctx, &native);
        (*env)->ReleaseByteArrayElements(env, bytes, data, JNI_ABORT);
        (*env)->DeleteLocalRef(env, bytes);
        return code;
    }
    jclass byte_array_cls = (*env)->FindClass(env, "[B");
    if (byte_array_cls != NULL && (*env)->IsInstanceOf(env, value, byte_array_cls)) {
        (*env)->DeleteLocalRef(env, byte_array_cls);
        jbyteArray bytes = (jbyteArray)value;
        jsize len = (*env)->GetArrayLength(env, bytes);
        jbyte *data = (*env)->GetByteArrayElements(env, bytes, NULL);
        if (data == NULL) {
            return 7;
        }
        native.type_ = LINKRS_BLOB;
        native.data.blob.data = (const uint8_t *)data;
        native.data.blob.len = (size_t)len;
        jint code = (jint)linkrs_context_set_result(ctx, &native);
        (*env)->ReleaseByteArrayElements(env, bytes, data, JNI_ABORT);
        return code;
    }
    if (byte_array_cls != NULL) {
        (*env)->DeleteLocalRef(env, byte_array_cls);
    }
    return 20;
}

JNIEXPORT jint JNICALL Java_io_linkrs_NativeLib_nContextSetError(JNIEnv *env, jclass cls,
        jlong context, jbyteArray message) {
    (void)cls;
    ACQUIRE(cmessage, message);
    jint code = (jint)linkrs_context_set_error(
            (linkrs_context_t *)(intptr_t)context, cmessage == NULL ? "" : cmessage);
    RELEASE(cmessage);
    return code;
}
