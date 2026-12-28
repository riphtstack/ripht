/* The calls from Rust into PHP that can run user code, kept on the C side of
 * the bailout boundary (`ripht_bailout.h`).
 *
 * User code runs from four places a SAPI reaches:
 * - `sapi_send_headers()` calls the `header_register_callback()` callback.
 * - `php_output_end_all()` runs every active output handler.
 * - `php_register_variable_safe()` can warn, and a warning runs the user error
 *   handler: `$_SERVER` is registered just in time, while a script compiles.
 * - `zend_alter_ini_entry_chars()` can warn as well.
 * Exception constructors and argument conversions are guarded in
 * `ripht_throw.c`. */

#include <main/php.h>
#include <main/php_main.h>
#include <main/php_output.h>
#include <main/php_variables.h>
#include <main/SAPI.h>
#include <Zend/zend_fibers.h>

#include "ripht_bailout.h"

static bool ripht_bailed = false;

bool ripht_bailout_latched(void) {
    return ripht_bailed;
}

void ripht_bailout_latch(void) {
    ripht_bailed = true;
}

void ripht_bailout_clear(void) {
    ripht_bailed = false;
}

void ripht_bailout_resume(void) {
    if (ripht_bailed) {
        ripht_bailed = false;
        zend_bailout();
    }
}

/* The Rust callbacks (`src/sapi/callbacks.rs`). */
size_t ripht_sapi_ub_write(const char *str, size_t str_length);
size_t ripht_cli_shell_write(const char *str, size_t str_length);
void ripht_sapi_flush(void *server_context);
void ripht_sapi_log_message(const char *message, int syslog_type);
int ripht_sapi_send_headers(sapi_headers_struct *sapi_headers);
void ripht_sapi_register_server_variables(zval *track_vars_array);
int ripht_sapi_finish_request_begin(void);
int ripht_sapi_take_delivery_refusal(void);
int ripht_sapi_finish_request_end(void);

/* `ripht_sapi_take_delivery_refusal`'s answers (`DeliveryRefusal`,
 * src/sapi/server_context.rs). */
enum {
    RIPHT_REFUSAL_NONE = 0,
    RIPHT_REFUSAL_CLI = 1,
    RIPHT_REFUSAL_CLIENT_CLOSED = 2,
};

/* A request whose output was refused ends as its PHP SAPI's does:
 * `php_handle_aborted_connection`, which sets `connection_aborted()`, disables
 * output and bails out unless the script set `ignore_user_abort`.
 * - CLI, any refusal: php-cli's failed stdout (sapi/cli/php_cli.c). A failed
 *   write sets exit status 255 first (`sapi_cli_ub_write`); a failed flush
 *   leaves it (`sapi_cli_flush`).
 * - Web, client closed before the response finished: php-fpm's failed write
 *   to the web server (`sapi_cgibin_ub_write`, `sapi_cgibin_flush`).
 *
 * While the request starts, a startup diagnostic's write records the abort
 * without bailing out: a bailout there fails request startup, which retires
 * the engine. */
static void ripht_sapi_abort_connection(bool request_starting) {
    if (request_starting) {
        PG(connection_status) = PHP_CONNECTION_ABORTED;
        php_output_set_status(PHP_OUTPUT_DISABLED);
    } else {
        php_handle_aborted_connection();
    }
}

static void ripht_sapi_abort_refused_output(bool write_failed) {
    switch (ripht_sapi_take_delivery_refusal()) {
    case RIPHT_REFUSAL_CLI:
        if (write_failed) {
            EG(exit_status) = 255;
        }
        /* Set as `php_request_startup` ends. A write after that, for a warning
         * about one of the request's own settings, refuses the request. */
        ripht_sapi_abort_connection(!PG(modules_activated));
        break;
    case RIPHT_REFUSAL_CLIENT_CLOSED:
        /* PHP clears this as the script starts. */
        ripht_sapi_abort_connection(PG(during_request_startup));
        break;
    default:
        break;
    }
}

/* The registered `ub_write` and `flush`: the first write or flush sends the
 * headers here, before Rust runs. */
size_t ripht_sapi_ub_write_entry(const char *str, size_t str_length) {
    if (str == NULL || str_length == 0) {
        return 0;
    }
    if (!SG(headers_sent)) {
        sapi_send_headers();
    }
    size_t hooked = ripht_cli_shell_write(str, str_length);
    if (hooked != (size_t) -1) {
        return hooked;
    }
    size_t written = ripht_sapi_ub_write(str, str_length);
    ripht_bailout_resume();
    ripht_sapi_abort_refused_output(true);
    return written;
}

void ripht_sapi_flush_entry(void *server_context) {
    if (!SG(headers_sent)) {
        sapi_send_headers();
    }
    ripht_sapi_flush(server_context);
    ripht_bailout_resume();
    ripht_sapi_abort_refused_output(false);
}

/* The registered `send_headers`. When it fails, PHP disables output
 * (`php_output_header`, main/output.c), so no write follows to re-raise the
 * bailout. */
int ripht_sapi_send_headers_entry(sapi_headers_struct *sapi_headers) {
    int sent = ripht_sapi_send_headers(sapi_headers);
    ripht_bailout_resume();
    return sent;
}

/* The registered `log_message`. PHP drops every message while `in_error_log` is
 * set, and clears it only once this returns (main/main.c,
 * `php_log_err_with_severity`). */
void ripht_sapi_log_message_entry(const char *message, int syslog_type) {
    ripht_sapi_log_message(message, syslog_type);
    if (ripht_bailed) {
        PG(in_error_log) = 0;
    }
    ripht_bailout_resume();
}

/* Registers one variable for Rust; nothing once a bailout is latched. */
void ripht_sapi_register_variable(const char *name, const char *value, size_t value_len, zval *track_vars_array) {
    if (ripht_bailed) {
        return;
    }
    zend_try {
        php_register_variable_safe(name, value, value_len, track_vars_array);
    } zend_catch {
        ripht_bailed = true;
    } zend_end_try();
}

/* php-cli's first step for `$_SERVER`: the process environment. A variable
 * name can warn, and the user's error handler runs for it, so a fatal there
 * is latched. */
void ripht_sapi_import_environment(zval *track_vars_array) {
    if (ripht_bailed) {
        return;
    }
    zend_try {
        php_import_environment_variables(track_vars_array);
    } zend_catch {
        ripht_bailed = true;
    } zend_end_try();
}

/* The registered `register_server_variables`. */
void ripht_sapi_register_server_variables_entry(zval *track_vars_array) {
    ripht_sapi_register_server_variables(track_vars_array);
    ripht_bailout_resume();
}

/* Ends every output buffer and sends the headers, for a native finishing its
 * response. Returns false when a bailout is latched. */
bool ripht_sapi_finish_output(void) {
    if (ripht_bailed) {
        return false;
    }
    zend_fiber_switch_block();
    zend_try {
        php_output_end_all();
        if (!SG(headers_sent)) {
            sapi_send_headers();
        }
    } zend_catch {
        ripht_bailed = true;
    } zend_end_try();
    zend_fiber_switch_unblock();
    return !ripht_bailed;
}

/* Changes a setting for Rust. A fatal error is latched when PHP code called the
 * Rust code that changes it. Outside PHP code, as in a host hook after the
 * script or for a request's own settings, nothing would re-raise it, and the
 * change only fails. */
zend_result ripht_sapi_change_ini_entry(zend_string *name, const char *value, size_t value_len) {
    /* Written inside `zend_try` and read after a possible bailout. */
    volatile zend_result changed = FAILURE;
    /* Read first, because a bailout clears it. */
    bool under_php = EG(current_execute_data) != NULL;

    if (ripht_bailed) {
        return FAILURE;
    }
    zend_fiber_switch_block();
    zend_try {
        changed = zend_alter_ini_entry_chars(
            name, value, value_len, ZEND_INI_USER | ZEND_INI_SYSTEM, ZEND_INI_STAGE_RUNTIME
        );
    } zend_catch {
        ripht_bailed = under_php;
        changed = FAILURE;
    } zend_end_try();
    zend_fiber_switch_unblock();
    return changed;
}

/* `fastcgi_finish_request()`, as php-fpm defines it (sapi/fpm/fpm/fpm_main.c):
 * end the output buffers, send the headers, then finish the response while the
 * script keeps running. True once, false after.
 *
 * Ending the buffers writes through `ub_write`, so a client gone by then stops
 * the script there as any write does. The finish itself returns false when
 * delivery fails and never stops the script. */
ZEND_NAMED_FUNCTION(ripht_fastcgi_finish_request) {
    ZEND_PARSE_PARAMETERS_NONE();

    if (!ripht_sapi_finish_request_begin()) {
        RETURN_FALSE;
    }
    php_output_end_all();
    if (!SG(headers_sent)) {
        sapi_send_headers();
    }
    bool finished = ripht_sapi_finish_request_end();
    ripht_bailout_resume();
    RETURN_BOOL(finished);
}

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_ripht_fastcgi_finish_request, 0, 0, _IS_BOOL, 0)
ZEND_END_ARG_INFO()

static const zend_function_entry ripht_builtin_functions[] = {
    ZEND_NAMED_FE(fastcgi_finish_request, ripht_fastcgi_finish_request, arginfo_ripht_fastcgi_finish_request)
    ZEND_FE_END
};

/* The functions Ripht registers itself, ending in `ZEND_FE_END`. Defined here
 * because the handler is `__vectorcall` on MSVC, which Rust cannot name. */
const zend_function_entry *ripht_builtin_function_entries(void) {
    return ripht_builtin_functions;
}
