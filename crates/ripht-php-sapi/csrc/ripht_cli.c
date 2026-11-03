/* php-cli's own functions (sapi/cli/php_cli.c `additional_functions`): `dl`,
 * and the process title over php-src's ps_title.c. The function bodies follow
 * sapi/cli/php_cli_process_title.c, under the PHP License 3.01
 * (vendor/LICENSE.PHP-3.01). vendor/php-8.4 and vendor/php-8.5 hold
 * sapi/cli/ps_title.{c,h} from php-src's php-8.4.27 and php-8.5.12 tags,
 * unchanged. */

#include "php.h"
#include "ext/standard/dl.h"
#include "ext/standard/dl_arginfo.h"

#include <stdbool.h>

#if defined(__APPLE__)
#include <crt_externs.h>
#endif

/* Some static PHP builds archive php-cli's own ps_title.o into libphp.a. */
#define save_ps_args ripht_save_ps_args
#define set_ps_title ripht_set_ps_title
#define get_ps_title ripht_get_ps_title
#define ps_title_errno ripht_ps_title_errno
#define is_ps_title_available ripht_is_ps_title_available
#define cleanup_ps_args ripht_cleanup_ps_args

#if PHP_VERSION_ID >= 80500
#include "vendor/php-8.5/ps_title.c"
#else
#include "vendor/php-8.4/ps_title.c"
#endif

PHP_FUNCTION(ripht_cli_set_process_title)
{
    char *title = NULL;
    size_t title_len;

    if (zend_parse_parameters(ZEND_NUM_ARGS(), "s", &title, &title_len) == FAILURE) {
        RETURN_THROWS();
    }

#if PHP_VERSION_ID >= 80500
    ps_title_status rc = set_ps_title(title, title_len);
#else
    int rc = set_ps_title(title);
#endif
    if (rc == PS_TITLE_SUCCESS) {
        RETURN_TRUE;
    }

    php_error_docref(NULL, E_WARNING, "cli_set_process_title had an error: %s", ps_title_errno(rc));
    RETURN_FALSE;
}

PHP_FUNCTION(ripht_cli_get_process_title)
{
    size_t length = 0;
    const char *title = NULL;

    if (zend_parse_parameters_none() == FAILURE) {
        RETURN_THROWS();
    }

#if PHP_VERSION_ID >= 80500
    ps_title_status rc = get_ps_title(&length, &title);
#else
    int rc = get_ps_title(&length, &title);
#endif
    if (rc != PS_TITLE_SUCCESS) {
        php_error_docref(NULL, E_WARNING, "cli_get_process_title had an error: %s", ps_title_errno(rc));
        RETURN_NULL();
    }

    RETURN_STRINGL(title, length);
}

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_ripht_cli_set_process_title, 0, 1, _IS_BOOL, 0)
    ZEND_ARG_TYPE_INFO(0, title, IS_STRING, 0)
ZEND_END_ARG_INFO()

ZEND_BEGIN_ARG_WITH_RETURN_TYPE_INFO_EX(arginfo_ripht_cli_get_process_title, 0, 0, IS_STRING, 1)
ZEND_END_ARG_INFO()

static const zend_function_entry ripht_cli_functions[] = {
    ZEND_FE(dl, arginfo_dl)
    ZEND_NAMED_FE(cli_set_process_title, zif_ripht_cli_set_process_title, arginfo_ripht_cli_set_process_title)
    ZEND_NAMED_FE(cli_get_process_title, zif_ripht_cli_get_process_title, arginfo_ripht_cli_get_process_title)
    ZEND_FE_END
};

/* php-cli's functions, ending in `ZEND_FE_END`. */
const zend_function_entry *ripht_cli_function_entries(void) {
    return ripht_cli_functions;
}

static bool ripht_cli_constants;

/* Whether each request defines `PHP_CLI_PROCESS_TITLE`, as php-cli does. Set
 * before the engine starts. */
void ripht_cli_request_constants(int enabled) {
    ripht_cli_constants = enabled != 0;
}

/* Called from the Ripht module's RINIT. */
void ripht_cli_register_request_constants(void) {
    if (ripht_cli_constants) {
        zend_register_bool_constant(
            ZEND_STRL("PHP_CLI_PROCESS_TITLE"),
            is_ps_title_available() == PS_TITLE_SUCCESS,
            0, 0);
    }
}

#if defined(__linux__) && defined(__GLIBC__)
static int ripht_main_argc;
static char **ripht_main_argv;

/* glibc passes every `.init_array` entry the argc, argv and envp it hands
 * `main`. */
static void ripht_record_main_arguments(int argc, char **argv, char **envp) {
    (void) envp;
    ripht_main_argc = argc;
    ripht_main_argv = argv;
}

__attribute__((section(".init_array"), used))
static void (*const ripht_record_main_arguments_entry)(int, char **, char **) = ripht_record_main_arguments;
#endif

static bool ripht_title_captured;

/* Hands php-src's ps_title.c the process's own argv, as php-cli's `main` does
 * before it reads its arguments: argv and the environment are copied, and the
 * area their strings occupied becomes the title buffer. Runs once; returns
 * whether the title can be set. */
bool ripht_sapi_capture_process_title(void) {
    if (!ripht_title_captured) {
        ripht_title_captured = true;
#if defined(__APPLE__)
        int argc = *_NSGetArgc();
        char **argv = *_NSGetArgv();
#elif defined(__linux__) && defined(__GLIBC__)
        int argc = ripht_main_argc;
        char **argv = ripht_main_argv;
#elif defined(PHP_WIN32)
        int argc = __argc;
        char **argv = __argv;
#else
        int argc = 0;
        char **argv = NULL;
#endif
        if (argc > 0 && argv != NULL) {
            save_ps_args(argc, argv);
        }
    }
    return is_ps_title_available() == PS_TITLE_SUCCESS;
}
