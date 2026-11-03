/* The calls from Rust into PHP that can run user code, kept on the C side of
 * the bailout boundary (`ripht_bailout.h`).
 *
 * User code runs from three places a SAPI reaches:
 * - `sapi_send_headers()` calls the `header_register_callback()` callback.
 * - `php_output_end_all()` runs every active output handler.
 * - `php_register_variable_safe()` can warn, and a warning runs the user error
 *   handler: `$_SERVER` is registered just in time, while a script compiles.
 * Exception constructors are guarded in `ripht_throw.c`. */

#include <main/php.h>
#include <main/php_main.h>
#include <main/php_output.h>
#include <main/php_variables.h>
#include <main/SAPI.h>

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

/* The Rust callbacks (`src/sapi/callbacks.rs`), which never call PHP. */
size_t ripht_sapi_ub_write(const char *str, size_t str_length);
size_t ripht_cli_shell_write(const char *str, size_t str_length);
void ripht_sapi_flush(void *server_context);
void ripht_sapi_register_server_variables(zval *track_vars_array);
int ripht_sapi_finish_request_begin(void);
int ripht_sapi_take_cli_delivery_refusal(void);
int ripht_sapi_finish_request_end(void);

/* A CLI request whose output was refused ends as php-cli's does when stdout
 * fails (sapi/cli/php_cli.c): `php_handle_aborted_connection`, which disables
 * output and bails out unless the script set `ignore_user_abort`. A failed
 * write sets exit status 255 first (`sapi_cli_ub_write`); a failed flush
 * leaves it (`sapi_cli_flush`). */
static void ripht_sapi_abort_refused_cli_output(bool write_failed) {
    if (ripht_sapi_take_cli_delivery_refusal()) {
        if (write_failed) {
            EG(exit_status) = 255;
        }
        php_handle_aborted_connection();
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
    ripht_sapi_abort_refused_cli_output(true);
    return written;
}

void ripht_sapi_flush_entry(void *server_context) {
    if (!SG(headers_sent)) {
        sapi_send_headers();
    }
    ripht_sapi_flush(server_context);
    ripht_sapi_abort_refused_cli_output(false);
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
    zend_try {
        php_output_end_all();
        if (!SG(headers_sent)) {
            sapi_send_headers();
        }
    } zend_catch {
        ripht_bailed = true;
    } zend_end_try();
    return !ripht_bailed;
}

/* `fastcgi_finish_request()`, as php-fpm defines it (sapi/fpm/fpm/fpm_main.c):
 * end the output buffers, send the headers, then finish the response while the
 * script keeps running. True once, false after. */
ZEND_NAMED_FUNCTION(ripht_fastcgi_finish_request) {
    ZEND_PARSE_PARAMETERS_NONE();

    if (!ripht_sapi_finish_request_begin()) {
        RETURN_FALSE;
    }
    php_output_end_all();
    if (!SG(headers_sent)) {
        sapi_send_headers();
    }
    RETURN_BOOL(ripht_sapi_finish_request_end());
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
