#ifndef LINKRS_GO_BRIDGE_H
#define LINKRS_GO_BRIDGE_H

#include <stddef.h>
#include <stdint.h>

#include "linkrs.h"

void *linkrsGoHandleNew(uint64_t id);
uint64_t linkrsGoHandleId(void *handle);

int linkrsGoCreateFunction(struct linkrs_session_t *session, const char *name,
                           int argc, void *user_data);
int linkrsGoCreateAggregate(struct linkrs_session_t *session, const char *name,
                            int argc, void *user_data);
int linkrsGoSetTrace(struct linkrs_session_t *session, void *user_data);
void *linkrsGoSetCommitHook(struct linkrs_session_t *session, void *user_data);
void *linkrsGoSetRollbackHook(struct linkrs_session_t *session, void *user_data);
void *linkrsGoSetUpdateHook(struct linkrs_session_t *session, void *user_data);

int linkrsGoValueType(const struct linkrs_value_t *value);
int linkrsGoValueBool(const struct linkrs_value_t *value);
int64_t linkrsGoValueInt(const struct linkrs_value_t *value);
double linkrsGoValueDouble(const struct linkrs_value_t *value);
const char *linkrsGoValueStringData(const struct linkrs_value_t *value);
size_t linkrsGoValueStringLen(const struct linkrs_value_t *value);
const void *linkrsGoValueBlobData(const struct linkrs_value_t *value);
size_t linkrsGoValueBlobLen(const struct linkrs_value_t *value);

#endif
