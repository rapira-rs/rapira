#ifndef RAPIRA_TEMPORAL_H
#define RAPIRA_TEMPORAL_H

#include "../../sapi/rapira_sapi.h"

typedef struct {
    void *ptr;
    zend_object std;
} temporal_obj;

static_assert(offsetof(temporal_obj, ptr) == 0,
              "temporal_obj.ptr must be at offset 0");

static inline temporal_obj *temporal_obj_from(zend_object *std) {
    return (temporal_obj *)((char *)std - offsetof(temporal_obj, std));
}

void rapira_temporal_register_classes(void);

extern void *rapira_temporal_rs_runtime_default(char *err_buf, size_t err_cap);
extern void *rapira_temporal_rs_runtime_create(char *err_buf, size_t err_cap);
extern bool rapira_temporal_rs_runtime_is_shutdown_requested(const void *ptr);
extern void rapira_temporal_rs_runtime_drop(void *ptr);

#endif // RAPIRA_TEMPORAL_H
