#ifndef RIPHT_CLI_STATUS_H
#define RIPHT_CLI_STATUS_H

typedef enum ripht_cli_command_status {
    RIPHT_CLI_OK = 0,
    RIPHT_CLI_FAILURE = -1,
    RIPHT_CLI_INPUT_UNAVAILABLE = -2,
    RIPHT_CLI_PREPARATION_FAILED = -3,
    RIPHT_CLI_SOURCE_OPEN_FAILED = -4,
    RIPHT_CLI_INTERACTIVE_UNAVAILABLE = -5,
} ripht_cli_command_status;

#endif
