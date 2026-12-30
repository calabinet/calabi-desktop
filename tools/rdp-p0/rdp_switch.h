#pragma once
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

// Only a shell supporting this request/reply pair sets the capability.
// Before credentials, the login helper has exclusive use of its parent pipe.
static inline int rdp_check_switch(void) {
    const char *value = getenv("CALABI_RDP_CHECK_SWITCH");
    return value && !strcmp(value, "1");
}

static inline int rdp_switch_disabled(unsigned port) {
    char reply[32];
    if (!port || printf("rdp-check-switch %u\n", port) < 0 || fflush(stdout) || !fgets(reply, sizeof(reply), stdin)) return 0;
    reply[strcspn(reply, "\r\n")] = 0;
    return !strcmp(reply, "rdp-disabled");
}
