/* php-cli's own functions (sapi/cli/php_cli.c `additional_functions`): `dl`,
 * and the process title over php-src's ps_title.c. The function bodies follow
 * sapi/cli/php_cli_process_title.c, under the PHP License 3.01
 * (../LICENSE-PHP). vendor/php-8.4 and vendor/php-8.5 hold
 * sapi/cli/ps_title.{c,h} from php-src's php-8.4.27 and php-8.5.12 tags,
 * unchanged. */

#include "php.h"
#include "ripht_cli_status.h"
#include "ext/standard/dl.h"
#include "ext/standard/dl_arginfo.h"
#include "main/php_main.h"
#include "sapi/cli/cli.h"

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
void ripht_cli_set_request_constants(int enabled) {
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

/* php-cli's `cli_seek_file_begin`: opens `path` as the primary script, or says
 * it cannot. */
static zend_result ripht_cli_seek_file_begin(zend_file_handle *file_handle, const char *path) {
    FILE *input = VCWD_FOPEN(path, "rb");
    if (input == NULL) {
        fprintf(stderr, "Could not open input file: %s\n", path);
        return FAILURE;
    }
    zend_stream_init_fp(file_handle, input, path);
    file_handle->primary_script = 1;
    return SUCCESS;
}

/* Whether `resource` is still an open stream. */
static bool ripht_cli_stream_open(const zend_resource *resource) {
    return resource->ptr != NULL
        && (resource->type == php_file_le_stream() || resource->type == php_file_le_pstream());
}

/* php -B/-R/-F/-E (sapi/cli/php_cli.c, PHP_CLI_MODE_PROCESS_STDIN): `begin`,
 * then for each line of the request's STDIN stream, with `$argn` and `$argi`
 * set, `run` or the script at `file`, while the exit status stays 0, then
 * `end`. Absent parts are NULL. Reading the request's own STDIN means the
 * code's reads from it interleave with the loop's, as in php-cli; the loop
 * ends once the code closes it, where php-cli reads the freed stream. A line keeps
 * php's own trimming: trailing CR and LF go, and an empty line reads "\0". */
int ripht_sapi_process_stdin(
    const char *begin, size_t begin_len,
    const char *run, size_t run_len,
    const char *file,
    const char *end, size_t end_len
) {
    int result = SUCCESS;

    PG(during_request_startup) = 0;
    zend_try {
        zval *constant = zend_get_constant_str(ZEND_STRL("STDIN"));
        /* The constant holds a reference, so the resource outlives an
         * `fclose(STDIN)`, which only clears its type and stream. */
        zend_resource *input = constant != NULL && Z_TYPE_P(constant) == IS_RESOURCE
            ? Z_RES_P(constant)
            : NULL;
        char *line;
        size_t len, index = 0;
        zval argn, argi;

        if (begin != NULL) {
            zend_eval_stringl_ex(begin, begin_len, NULL, "Command line begin code", true);
        }
        while (input != NULL && ripht_cli_stream_open(input) && EG(exit_status) == SUCCESS
            && (line = php_stream_gets((php_stream *) input->ptr, NULL, 0)) != NULL) {
            len = strlen(line);
            while (len > 0 && len-- && (line[len] == '\n' || line[len] == '\r')) {
                line[len] = '\0';
            }
            ZVAL_STRINGL(&argn, line, len + 1);
            zend_hash_str_update(&EG(symbol_table), "argn", sizeof("argn") - 1, &argn);
            ZVAL_LONG(&argi, ++index);
            zend_hash_str_update(&EG(symbol_table), "argi", sizeof("argi") - 1, &argi);
            if (run != NULL) {
                zend_eval_stringl_ex(run, run_len, NULL, "Command line run code", true);
            } else if (file != NULL) {
                zend_file_handle file_handle;
                if (ripht_cli_seek_file_begin(&file_handle, file) == FAILURE) {
                    EG(exit_status) = 1;
                } else {
                    CG(skip_shebang) = 1;
                    php_execute_script(&file_handle);
                    zend_destroy_file_handle(&file_handle);
                }
            }
            efree(line);
        }
        if (end != NULL) {
            zend_eval_stringl_ex(end, end_len, NULL, "Command line end code", true);
        }
    } zend_catch {
        result = FAILURE;
    } zend_end_try();

    return result;
}

/* php -e: compile with extended statement information for debuggers and
 * profilers, from here on. */
void ripht_sapi_extended_info(void) {
    CG(compiler_options) |= ZEND_COMPILE_EXTENDED_INFO;
}

/* php's interactive shell lives in the readline extension. Its MINIT looks
 * this function up by name (`dlsym(RTLD_DEFAULT, ...)`, as for a php-cli it was
 * built apart from) and fills the callbacks in, so the binary has to export it;
 * where it does not, the callbacks stay empty and there is no shell. */
#ifdef RIPHT_LIBPHP_HAS_CLI_SAPI
/* This libphp archives php-cli's own php_cli.o, which defines the callbacks. */
#define ripht_cli_shell_callbacks (*php_cli_get_shell_callbacks())
#else
static cli_shell_callbacks_t ripht_cli_shell_callbacks;

PHP_CLI_API cli_shell_callbacks_t *php_cli_get_shell_callbacks(void) {
    return &ripht_cli_shell_callbacks;
}
#endif

static bool ripht_cli_shell_writes;

/* Whether the next request's output passes the shell's write callbacks first,
 * as every php-cli write does; CLI requests only. */
void ripht_cli_set_shell_writes(int cli) {
    ripht_cli_shell_writes = cli != 0;
}

/* php-cli's `sapi_cli_ub_write` and `sapi_cli_single_write` hooks: readline
 * notes the last character written, for the newline it adds before the next
 * prompt, and copies output to `cli.pager`. (size_t)-1 means the write goes on
 * to stdout. */
size_t ripht_cli_shell_write(const char *str, size_t str_length) {
    if (!ripht_cli_shell_writes) {
        return (size_t) -1;
    }
    if (ripht_cli_shell_callbacks.cli_shell_ub_write != NULL) {
        size_t written = ripht_cli_shell_callbacks.cli_shell_ub_write(str, str_length);
        if (written != (size_t) -1) {
            return written;
        }
    }
    if (ripht_cli_shell_callbacks.cli_shell_write != NULL) {
        ripht_cli_shell_callbacks.cli_shell_write(str, str_length);
    }
    return (size_t) -1;
}

/* Whether readline installed php's interactive shell. */
bool ripht_sapi_has_interactive_shell(void) {
    return ripht_cli_shell_callbacks.cli_shell_run != NULL;
}

/* php -a: php's own interactive shell, in this request;
 * RIPHT_CLI_INTERACTIVE_UNAVAILABLE without one. */
int ripht_sapi_interactive(void) {
    int result = SUCCESS;

    if (ripht_cli_shell_callbacks.cli_shell_run == NULL) {
        return RIPHT_CLI_INTERACTIVE_UNAVAILABLE;
    }
    PG(during_request_startup) = 0;
    zend_try {
        EG(exit_status) = ripht_cli_shell_callbacks.cli_shell_run();
    } zend_catch {
        result = FAILURE;
    } zend_end_try();
    return result;
}

/* php -S's router (sapi/cli/php_cli_server.c `php_cli_server_dispatch_router`):
 * runs `router` as the primary script; true when it returned false. A fatal
 * error in the destructor of a returned object is caught here. The router's own
 * `chdir()` ends with it. */
bool ripht_sapi_execute_router(const char *router) {
    /* Written inside `zend_try` and read after a possible bailout. */
    volatile bool declined = false;
    zend_file_handle file_handle;
    char folder[MAXPATHLEN];

    if (VCWD_GETCWD(folder, sizeof(folder)) == NULL) {
        folder[0] = '\0';
    }
    zend_stream_init_filename(&file_handle, router);
    file_handle.primary_script = 1;
    CG(skip_shebang) = true;

    zend_try {
        zval retval;

        ZVAL_UNDEF(&retval);
        if (php_execute_script_ex(&file_handle, &retval) && Z_TYPE(retval) != IS_UNDEF) {
            declined = Z_TYPE(retval) == IS_FALSE;
            zval_ptr_dtor(&retval);
        }
    } zend_end_try();

    zend_destroy_file_handle(&file_handle);
    if (folder[0] != '\0') {
        php_ignore_value(VCWD_CHDIR(folder));
    }
    return declined;
}
