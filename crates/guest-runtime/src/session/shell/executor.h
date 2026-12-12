#ifndef LASPER_SHELL_EXECUTOR_H
#define LASPER_SHELL_EXECUTOR_H

#include <stdint.h>

/* Private argv: name, status fd, request fd. The sealed request contains
 * NUL-terminated account, NAME=VALUE entries, empty separator, [path, argv...]. */
#include "executor_limits.h"
/* Private status pipe: two little-endian 32-bit words, shared with status.rs. */
enum failure_stage {
    STAGE_DESCRIPTORS = 1,
    STAGE_SESSION = 2,
    STAGE_ACCOUNT = 4,
    STAGE_EXEC = 6,
    STAGE_SIGNALS = 7,
    STAGE_SUPPLEMENTARY_GROUPS = 10,
    STAGE_GROUP = 11,
    STAGE_USER = 12,
    STAGE_HOME = 13,
    STAGE_SHELL = 14,
    STAGE_TERMINAL_OWNERSHIP = 16,
    STAGE_ENVIRONMENT = 17,
    STAGE_MEMORY = 18,
    STAGE_EXECUTOR = 19,
    STAGE_PAM = 20,
};

#define STATUS_EXECUTED (UINT32_MAX - 1)
#define STATUS_EXITED (UINT32_MAX - 2)
#define STATUS_SIGNALED (UINT32_MAX - 3)

struct status_record {
    uint32_t stage;
    int32_t value;
};

_Static_assert(sizeof(struct status_record) == 8, "invalid worker status record size");

#endif
