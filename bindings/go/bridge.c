#include "bridge.h"

#include <stdlib.h>

extern void goLinkrsScalarCallback(void *context);
extern void goLinkrsAggregateStepCallback(void *context);
extern void goLinkrsAggregateFinalCallback(void *context);
extern void goLinkrsDestroyCallback(void *user_data);
extern void goLinkrsTraceCallback(void *sql, void *user_data);
extern int goLinkrsCommitCallback(void *user_data);
extern void goLinkrsRollbackCallback(void *user_data);
extern void goLinkrsUpdateCallback(void *user_data, int operation,
                                   void *database, void *table, int64_t rowid);

static void go_linkrs_scalar_trampoline(struct linkrs_context_t *context,
                                        int argc, struct linkrs_value_t *argv) {
    (void)argc;
    (void)argv;
    goLinkrsScalarCallback((void *)context);
}

static void go_linkrs_aggregate_step_trampoline(struct linkrs_context_t *context,
                                                int argc,
                                                struct linkrs_value_t *argv) {
    (void)argc;
    (void)argv;
    goLinkrsAggregateStepCallback((void *)context);
}

static void go_linkrs_aggregate_final_trampoline(struct linkrs_context_t *context) {
    goLinkrsAggregateFinalCallback((void *)context);
}

static void go_linkrs_destroy_trampoline(void *user_data) {
    goLinkrsDestroyCallback(user_data);
}

static void go_linkrs_trace_trampoline(const char *sql, void *user_data) {
    goLinkrsTraceCallback((void *)sql, user_data);
}

static int go_linkrs_commit_trampoline(void *user_data) {
    return goLinkrsCommitCallback(user_data);
}

static void go_linkrs_rollback_trampoline(void *user_data) {
    goLinkrsRollbackCallback(user_data);
}

static void go_linkrs_update_trampoline(void *user_data, int operation,
                                        const char *database, const char *table,
                                        int64_t rowid) {
    goLinkrsUpdateCallback(user_data, operation, (void *)database,
                           (void *)table, rowid);
}

void *linkrsGoHandleNew(uint64_t id) {
    uint64_t *box = (uint64_t *)malloc(sizeof(uint64_t));
    if (box == NULL) {
        return NULL;
    }
    *box = id;
    return (void *)box;
}

uint64_t linkrsGoHandleId(void *handle) {
    if (handle == NULL) {
        return 0;
    }
    return *(uint64_t *)handle;
}

int linkrsGoCreateFunction(struct linkrs_session_t *session, const char *name,
                           int argc, void *user_data) {
    return linkrs_create_function(session, name, argc, user_data,
                                  go_linkrs_scalar_trampoline,
                                  go_linkrs_destroy_trampoline);
}

int linkrsGoCreateAggregate(struct linkrs_session_t *session, const char *name,
                            int argc, void *user_data) {
    return linkrs_create_aggregate(session, name, argc, user_data,
                                   go_linkrs_aggregate_step_trampoline,
                                   go_linkrs_aggregate_final_trampoline,
                                   go_linkrs_destroy_trampoline);
}

int linkrsGoSetTrace(struct linkrs_session_t *session, void *user_data) {
    if (user_data == NULL) {
        return linkrs_trace(session, NULL, NULL);
    }
    return linkrs_trace(session, go_linkrs_trace_trampoline, user_data);
}

void *linkrsGoSetCommitHook(struct linkrs_session_t *session, void *user_data) {
    if (user_data == NULL) {
        return linkrs_commit_hook(session, NULL, NULL);
    }
    return linkrs_commit_hook(session, go_linkrs_commit_trampoline, user_data);
}

void *linkrsGoSetRollbackHook(struct linkrs_session_t *session, void *user_data) {
    if (user_data == NULL) {
        return linkrs_rollback_hook(session, NULL, NULL);
    }
    return linkrs_rollback_hook(session, go_linkrs_rollback_trampoline, user_data);
}

void *linkrsGoSetUpdateHook(struct linkrs_session_t *session, void *user_data) {
    if (user_data == NULL) {
        return linkrs_update_hook(session, NULL, NULL);
    }
    return linkrs_update_hook(session, go_linkrs_update_trampoline, user_data);
}

int linkrsGoValueType(const struct linkrs_value_t *value) {
    if (value == NULL) {
        return 0;
    }
    return (int)value->type_;
}

int linkrsGoValueBool(const struct linkrs_value_t *value) {
    if (value == NULL) {
        return 0;
    }
    return value->data.boolean ? 1 : 0;
}

int64_t linkrsGoValueInt(const struct linkrs_value_t *value) {
    if (value == NULL) {
        return 0;
    }
    return (int64_t)value->data.integer;
}

double linkrsGoValueDouble(const struct linkrs_value_t *value) {
    if (value == NULL) {
        return 0.0;
    }
    return (double)value->data.floating;
}

const char *linkrsGoValueStringData(const struct linkrs_value_t *value) {
    if (value == NULL) {
        return NULL;
    }
    return value->data.string.data;
}

size_t linkrsGoValueStringLen(const struct linkrs_value_t *value) {
    if (value == NULL) {
        return 0;
    }
    return value->data.string.len;
}

const void *linkrsGoValueBlobData(const struct linkrs_value_t *value) {
    if (value == NULL) {
        return NULL;
    }
    return (const void *)value->data.blob.data;
}

size_t linkrsGoValueBlobLen(const struct linkrs_value_t *value) {
    if (value == NULL) {
        return 0;
    }
    return value->data.blob.len;
}
