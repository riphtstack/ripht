#include "ripht_cli_status.h"
#include <stdarg.h>
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <fcntl.h>
#ifndef PHP_WIN32
#include <strings.h>
#include <sys/time.h>
#include <unistd.h>
#endif
#include <main/php.h>
#include <main/php_main.h>
#include <main/php_network.h>
#include <main/php_streams.h>
#include <main/php_variables.h>
/* Windows has no build-defs.h; main/config.w32.h defines PHP_CONFIG_FILE_PATH. */
#ifndef PHP_WIN32
#include <main/build-defs.h>
#endif
#include <ext/standard/info.h>
#include <Zend/zend_call_stack.h>
#include <Zend/zend_execute.h>
#include <Zend/zend_extensions.h>
#include <Zend/zend_highlight.h>
#include <ext/standard/basic_functions.h>
#include <Zend/zend_ini.h>
#include <Zend/zend_ini_scanner.h>
#include <Zend/zend_signal.h>
/* After the PHP headers: they include winsock2.h ahead of windows.h, and a
 * windows.h included first would pull in the conflicting winsock.h. */
#ifdef PHP_WIN32
#include <io.h>
#include <windows.h>
#endif

#ifdef ZTS
#error "RIPHT_PHP_ZTS_UNSUPPORTED: the engine requires a non-thread-safe PHP build"
#endif
#if PHP_VERSION_ID < 80400 || PHP_VERSION_ID >= 80700
#error "RIPHT_PHP_VERSION_OUT_OF_RANGE: PHP 8.4, 8.5 or 8.6 is required"
#endif

/* The MSVC CRT spells the POSIX descriptor calls with a leading underscore. */
#ifdef PHP_WIN32
#define ripht_dup _dup
#define ripht_fdopen _fdopen
#define ripht_close _close
#else
#define ripht_dup(fd) fcntl((fd), F_DUPFD_CLOEXEC, 0)
#define ripht_fdopen fdopen
#define ripht_close close
#endif

/* The lexbor URL and IDNA entry points are reached only through data tables,
 * so the MSVC linker drops their objects from the static PHP library unless
 * the image names them. A `rustc-link-arg` does not reach the final binary of
 * a dependent crate; a linker directive in this object does. */
#if defined(PHP_WIN32) && PHP_VERSION_ID >= 80500
#pragma comment(linker, "/include:lxb_url_parse")
#pragma comment(linker, "/include:lxb_unicode_idna_init")
#endif

/* Allocation and interning through the engine's own call sites. Both engine
 * functions are declared ZEND_FASTCALL, which is `__vectorcall` under MSVC: no
 * `extern "C"` declaration in Rust can call them there, and the decorated
 * symbol does not even link. The C compiler holding the headers applies the
 * right convention on every platform.
 *
 * The interning pointer is NULL until `zend_startup` installs it; a NULL
 * result is what every caller already treats as failure. */
void *ripht_sapi_emalloc(size_t size) {
    return emalloc(size);
}

/* The release for a block from `ripht_sapi_emalloc`, or any other `emalloc`
 * block of the same request. `_efree` takes four more arguments in a debug
 * engine, so a host cannot declare it itself without probing the build; this
 * entry resolves the right signature in the one place that includes the
 * headers. A NULL pointer is a no-op, as for `efree`. */
void ripht_sapi_efree(void *ptr) {
    if (ptr == NULL) {
        return;
    }

    efree(ptr);
}

zend_string *ripht_sapi_string_init_interned(
    const char *str,
    size_t size,
    bool permanent
) {
    if (zend_string_init_interned == NULL) {
        return NULL;
    }

    return zend_string_init_interned(str, size, permanent);
}

/* Selectors for `ripht_sapi_layout`. Mirrored by the `RIPHT_LAYOUT_*`
 * constants in `src/sapi/ffi.rs`. */
#define RIPHT_LAYOUT_SAPI_GLOBALS_SIZE 0
#define RIPHT_LAYOUT_GLOBAL_STAT_OFFSET 1
#define RIPHT_LAYOUT_DEFAULT_MIMETYPE_OFFSET 2
#define RIPHT_LAYOUT_STAT_SIZE 3
#define RIPHT_LAYOUT_STAT_ALIGN 4
#define RIPHT_LAYOUT_FUNCTION_ENTRY_SIZE 5
#define RIPHT_LAYOUT_FUNCTION_ENTRY_HANDLER_OFFSET 6
#define RIPHT_LAYOUT_FUNCTION_ENTRY_ARG_INFO_OFFSET 7
#define RIPHT_LAYOUT_FUNCTION_ENTRY_NUM_ARGS_OFFSET 8
#define RIPHT_LAYOUT_FUNCTION_ENTRY_FLAGS_OFFSET 9
#define RIPHT_LAYOUT_FUNCTION_ENTRY_FRAMELESS_OFFSET 10
#define RIPHT_LAYOUT_FUNCTION_ENTRY_DOC_COMMENT_OFFSET 11

/* `_Alignof` needs C11, which MSVC's default C mode does not enable; the
 * offset of a member placed after one byte is its alignment everywhere. */
typedef struct {
    char before;
    zend_stat_t stat;
} ripht_stat_align_probe;

/* The compiler's view of the structures Rust mirrors by hand. `zend_stat_t`
 * is `struct stat` on Unix and PHP's own `php_win32_ioutil_stat_t` on Windows,
 * and it sits inside `sapi_globals_struct`, so a wrong mirror shifts every
 * `SG()` field after it. `zend_function_entry` is here because on MSVC its
 * `handler` is a `ZEND_FASTCALL` (`__vectorcall`) function pointer, and only
 * the compiler that builds PHP lays that out authoritatively. Returns 0 for an
 * unknown selector. */
size_t ripht_sapi_layout(int which) {
    switch (which) {
        case RIPHT_LAYOUT_SAPI_GLOBALS_SIZE:
            return sizeof(sapi_globals_struct);
        case RIPHT_LAYOUT_GLOBAL_STAT_OFFSET:
            return offsetof(sapi_globals_struct, global_stat);
        case RIPHT_LAYOUT_DEFAULT_MIMETYPE_OFFSET:
            return offsetof(sapi_globals_struct, default_mimetype);
        case RIPHT_LAYOUT_STAT_SIZE:
            return sizeof(zend_stat_t);
        case RIPHT_LAYOUT_STAT_ALIGN:
            return offsetof(ripht_stat_align_probe, stat);
        case RIPHT_LAYOUT_FUNCTION_ENTRY_SIZE:
            return sizeof(zend_function_entry);
        case RIPHT_LAYOUT_FUNCTION_ENTRY_HANDLER_OFFSET:
            return offsetof(zend_function_entry, handler);
        case RIPHT_LAYOUT_FUNCTION_ENTRY_ARG_INFO_OFFSET:
            return offsetof(zend_function_entry, arg_info);
        case RIPHT_LAYOUT_FUNCTION_ENTRY_NUM_ARGS_OFFSET:
            return offsetof(zend_function_entry, num_args);
        case RIPHT_LAYOUT_FUNCTION_ENTRY_FLAGS_OFFSET:
            return offsetof(zend_function_entry, flags);
        case RIPHT_LAYOUT_FUNCTION_ENTRY_FRAMELESS_OFFSET:
            return offsetof(zend_function_entry, frameless_function_infos);
        case RIPHT_LAYOUT_FUNCTION_ENTRY_DOC_COMMENT_OFFSET:
            return offsetof(zend_function_entry, doc_comment);
        default:
            return 0;
    }
}

int ripht_sapi_execute_inline(const char *source, size_t length) {
    /* Written inside `zend_try` and read after a possible bailout. */
    volatile zend_result result = FAILURE;

    PG(during_request_startup) = 0;
    zend_try {
        result = zend_eval_stringl_ex(
            source,
            length,
            NULL,
            "Command line code",
            true
        );
    } zend_catch {
        result = FAILURE;
    } zend_end_try();

    return result;
}

/* What a source runner does with its source, as php-cli's modes do. */
typedef enum {
    RIPHT_SOURCE_EXECUTE,
    RIPHT_SOURCE_LINT,
    RIPHT_SOURCE_STRIP,
    RIPHT_SOURCE_HIGHLIGHT,
} ripht_source_action;

/* Runs `action` on `input` named `name`, then closes it. Zend owns `input` once
 * the file handle is initialized and closes it when the handle is destroyed. */
static int ripht_sapi_run_source(FILE *input, const char *name, ripht_source_action action) {
    zend_file_handle *file_handle;
    volatile zend_result result = FAILURE;
    volatile bool initialized = false;

    file_handle = calloc(1, sizeof(*file_handle));
    if (file_handle == NULL) {
        fclose(input);
        return RIPHT_CLI_PREPARATION_FAILED;
    }

    zend_try {
        zend_stream_init_fp(file_handle, input, name);
        initialized = true;
        file_handle->primary_script = 1;
        PG(during_request_startup) = 0;

        switch (action) {
        case RIPHT_SOURCE_EXECUTE:
            result = php_execute_script(file_handle) ? SUCCESS : FAILURE;
            break;
        case RIPHT_SOURCE_LINT:
            result = php_lint_script(file_handle);
            if (result == SUCCESS) {
                zend_printf("No syntax errors detected in %s\n", name);
            } else {
                zend_printf("Errors parsing %s\n", name);
                EG(exit_status) = 255;
            }
            break;
        case RIPHT_SOURCE_STRIP:
            if (open_file_for_scanning(file_handle) == SUCCESS) {
                zend_strip();
            }
            result = SUCCESS;
            break;
        case RIPHT_SOURCE_HIGHLIGHT:
            if (open_file_for_scanning(file_handle) == SUCCESS) {
                zend_syntax_highlighter_ini highlight;
                php_get_highlight_struct(&highlight);
                zend_highlight(&highlight);
            }
            result = SUCCESS;
            break;
        }
    } zend_catch {
        result = FAILURE;
    } zend_end_try();

    if (initialized) {
        zend_try {
            zend_destroy_file_handle(file_handle);
        } zend_catch {
            result = FAILURE;
        } zend_end_try();
    } else {
        fclose(input);
    }
    free(file_handle);
    return result;
}

/* The source reader gets a duplicate of fd 0, which a process the script starts
 * does not inherit. Zend owns and closes that duplicate; the host's stdin remains
 * open after execution or a parse error. */
static int ripht_sapi_run_stdin(ripht_source_action action) {
    int input_fd = ripht_dup(STDIN_FILENO);
    FILE *input;

    if (input_fd < 0) {
        return RIPHT_CLI_INPUT_UNAVAILABLE;
    }

#ifdef PHP_WIN32
    /* A duplicate keeps the source descriptor's text mode, which would turn
     * CRLF into LF and stop at a Ctrl-Z byte in the script source. */
    (void) _setmode(input_fd, _O_BINARY);
    (void) SetHandleInformation((HANDLE) _get_osfhandle(input_fd), HANDLE_FLAG_INHERIT, 0);
#endif

    input = ripht_fdopen(input_fd, "rb");
    if (input == NULL) {
        ripht_close(input_fd);
        return RIPHT_CLI_INPUT_UNAVAILABLE;
    }

    return ripht_sapi_run_source(input, "Standard input code", action);
}

/* `path` from the file system; RIPHT_CLI_SOURCE_OPEN_FAILED when it cannot be opened. */
static int ripht_sapi_run_file(const char *path, ripht_source_action action) {
    FILE *input = VCWD_FOPEN(path, "rb");

    if (input == NULL) {
        return RIPHT_CLI_SOURCE_OPEN_FAILED;
    }
    return ripht_sapi_run_source(input, path, action);
}

int ripht_sapi_execute_stdin(void) {
    return ripht_sapi_run_stdin(RIPHT_SOURCE_EXECUTE);
}

int ripht_sapi_lint_stdin(void) {
    return ripht_sapi_run_stdin(RIPHT_SOURCE_LINT);
}

int ripht_sapi_lint_file(const char *path) {
    return ripht_sapi_run_file(path, RIPHT_SOURCE_LINT);
}

/* php -w: the source without comments and redundant whitespace; stdin when
 * `path` is NULL. */
int ripht_sapi_strip(const char *path) {
    return path == NULL
        ? ripht_sapi_run_stdin(RIPHT_SOURCE_STRIP)
        : ripht_sapi_run_file(path, RIPHT_SOURCE_STRIP);
}

/* php -s: the source as highlighted HTML; stdin when `path` is NULL. */
int ripht_sapi_highlight(const char *path) {
    return path == NULL
        ? ripht_sapi_run_stdin(RIPHT_SOURCE_HIGHLIGHT)
        : ripht_sapi_run_file(path, RIPHT_SOURCE_HIGHLIGHT);
}

int ripht_sapi_print_info(void) {
    zend_result result = SUCCESS;

    zend_try {
        php_print_info(PHP_INFO_ALL & ~PHP_INFO_CREDITS);
    } zend_catch {
        result = FAILURE;
    } zend_end_try();

    return result;
}

/* `php -v`: php-cli prints the version through the same function. */
int ripht_sapi_print_version(void) {
    zend_result result = SUCCESS;

    zend_try {
        php_print_version(&sapi_module);
    } zend_catch {
        result = FAILURE;
    } zend_end_try();

    return result;
}

/* Defined by main/php_ini.c, declared by no installed header; php-cli declares
 * them the same way. */
extern PHPAPI char *php_ini_opened_path;
extern PHPAPI char *php_ini_scanned_path;
extern PHPAPI char *php_ini_scanned_files;

/* `php --ini`, as sapi/cli/php_cli.c `PHP_CLI_MODE_SHOW_INI_CONFIG` prints it:
 * from PHP 8.5 with the paths quoted, before it without. */
int ripht_sapi_print_ini_config(void) {
    zend_result result = SUCCESS;

#if PHP_VERSION_ID < 80500
    zend_try {
        zend_printf("Configuration File (php.ini) Path: %s\n", PHP_CONFIG_FILE_PATH);
        zend_printf("Loaded Configuration File:         %s\n", php_ini_opened_path ? php_ini_opened_path : "(none)");
        zend_printf("Scan for additional .ini files in: %s\n", php_ini_scanned_path ? php_ini_scanned_path : "(none)");
        zend_printf("Additional .ini files parsed:      %s\n", php_ini_scanned_files ? php_ini_scanned_files : "(none)");
    } zend_catch {
        result = FAILURE;
    } zend_end_try();
#else
    zend_try {
        zend_printf("Configuration File (php.ini) Path: \"%s\"\n", PHP_CONFIG_FILE_PATH);
        if (php_ini_opened_path) {
            zend_printf("Loaded Configuration File:         \"%s\"\n", php_ini_opened_path);
        } else {
            zend_printf("Loaded Configuration File:         (none)\n");
        }
        if (php_ini_scanned_path) {
            zend_printf("Scan for additional .ini files in: \"%s\"\n", php_ini_scanned_path);
        } else {
            zend_printf("Scan for additional .ini files in: (none)\n");
        }
        zend_printf("Additional .ini files parsed:      %s\n", php_ini_scanned_files ? php_ini_scanned_files : "(none)");
    } zend_catch {
        result = FAILURE;
    } zend_end_try();
#endif

    return result;
}

#if PHP_VERSION_ID >= 80500
static int ripht_sapi_ini_entry_cmp(Bucket *a, Bucket *b) {
    zend_ini_entry *left = Z_PTR(a->val);
    zend_ini_entry *right = Z_PTR(b->val);

    return zend_binary_strcasecmp(ZSTR_VAL(left->name), ZSTR_LEN(left->name), ZSTR_VAL(right->name), ZSTR_LEN(right->name));
}

#endif

/* `php --ini=diff` (PHP 8.5 and later), as php-cli's
 * `PHP_CLI_MODE_SHOW_INI_DIFF` prints it. PHP 8.4 keeps no built-in default
 * per entry (`zend_ini_entry.def`), so there only the heading prints. */
int ripht_sapi_print_ini_diff(void) {
    zend_result result = SUCCESS;

    zend_try {
        zend_printf("Non-default INI settings:\n");
#if PHP_VERSION_ID >= 80500
        zend_ini_entry *ini_entry;
        HashTable *sorted = zend_array_dup(EG(ini_directives));
        zend_array_sort(sorted, ripht_sapi_ini_entry_cmp, 1);
        ZEND_HASH_PACKED_FOREACH_PTR(sorted, ini_entry) {
            if (ini_entry->value == NULL && ini_entry->def->value == NULL) {
                continue;
            }
            if (ini_entry->value != NULL && ini_entry->def->value != NULL
                && zend_string_equals_cstr(ini_entry->value, ini_entry->def->value, ini_entry->def->value_length)) {
                continue;
            }

            zend_printf(
                "%s: %s%s%s -> %s%s%s\n",
                ZSTR_VAL(ini_entry->name),
                ini_entry->def->value ? "\"" : "",
                ini_entry->def->value ? ini_entry->def->value : "(none)",
                ini_entry->def->value ? "\"" : "",
                ini_entry->value ? "\"" : "",
                ini_entry->value ? ZSTR_VAL(ini_entry->value) : "(none)",
                ini_entry->value ? "\"" : ""
            );
        } ZEND_HASH_FOREACH_END();
        zend_array_destroy(sorted);
#endif
    } zend_catch {
        result = FAILURE;
    } zend_end_try();

    return result;
}

int ripht_sapi_print_module_info(const char *name, size_t length) {
    zend_result result = SUCCESS;

    zend_try {
        zend_module_entry *module = zend_hash_str_find_ptr_lc(
            &module_registry,
            name,
            length
        );

        if (module != NULL) {
            php_info_print_module(module);
        } else if (length == 4 && memcmp(name, "main", 4) == 0) {
            display_ini_entries(NULL);
        } else {
            zend_printf("Extension '");
            zend_write(name, length);
            zend_printf("' not present.\n");
            EG(exit_status) = 1;
        }
    } zend_catch {
        result = FAILURE;
    } zend_end_try();

    return result;
}

static int ripht_sapi_module_name_cmp(Bucket *left, Bucket *right) {
    zend_module_entry *a = Z_PTR(left->val);
    zend_module_entry *b = Z_PTR(right->val);
    return strcasecmp(a->name, b->name);
}

static int ripht_sapi_extension_name_cmp(
    const zend_llist_element **left,
    const zend_llist_element **right
) {
    zend_extension *a = (zend_extension *) (*left)->data;
    zend_extension *b = (zend_extension *) (*right)->data;
    return strcmp(a->name, b->name);
}

static void ripht_sapi_print_extension(zend_extension *extension) {
    zend_printf("%s\n", extension->name);
}

int ripht_sapi_print_modules(void) {
    zend_result result = SUCCESS;

    zend_try {
        HashTable sorted_modules;
        zend_llist sorted_extensions;
        zend_module_entry *module;

        zend_printf("[PHP Modules]\n");
        zend_hash_init(&sorted_modules, 50, NULL, NULL, 0);
        zend_hash_copy(&sorted_modules, &module_registry, NULL);
        zend_hash_sort(&sorted_modules, ripht_sapi_module_name_cmp, 0);
        ZEND_HASH_MAP_FOREACH_PTR(&sorted_modules, module) {
            zend_printf("%s\n", module->name);
        } ZEND_HASH_FOREACH_END();
        zend_hash_destroy(&sorted_modules);

        zend_printf("\n[Zend Modules]\n");
        zend_llist_copy(&sorted_extensions, &zend_extensions);
        sorted_extensions.dtor = NULL;
        zend_llist_sort(&sorted_extensions, ripht_sapi_extension_name_cmp);
        zend_llist_apply(
            &sorted_extensions,
            (llist_apply_func_t) ripht_sapi_print_extension
        );
        zend_llist_destroy(&sorted_extensions);
        zend_printf("\n");
    } zend_catch {
        result = FAILURE;
    } zend_end_try();

    return result;
}

/* Initializes Zend's signal state, as the embed and CLI SAPIs do before
 * sapi_startup. Without it the deferred-signal queue is empty: a signal that
 * arrives while PHP blocks interruptions is dropped, and unblocking then reads
 * the empty queue. `reset` stays off so a request leaves the host's own
 * SIGINT/SIGTERM handlers in place instead of restoring a startup snapshot. */
void ripht_sapi_signal_startup(void) {
#ifdef ZEND_SIGNALS
    zend_signal_startup();
    SIGG(reset) = 0;
#endif
}

#ifdef RIPHT_ENGINE_TEST_HOOKS
static volatile sig_atomic_t ripht_test_signal_hits = 0;

static void ripht_test_count_signal(int signo) {
    (void) signo;
    ripht_test_signal_hits++;
}

/* Raises `signo` while PHP blocks interruptions, as OPcache does around its
 * shared-memory critical sections, and reports how many times the deferred
 * handler then ran. */
int ripht_test_signal_in_critical_section(int signo) {
    ripht_test_signal_hits = 0;
    zend_signal(signo, ripht_test_count_signal);
    HANDLE_BLOCK_INTERRUPTIONS();
    raise(signo);
    HANDLE_UNBLOCK_INTERRUPTIONS();
    return ripht_test_signal_hits;
}
#endif

#ifdef PHP_WIN32
/* Sets `name` to `value` (NULL removes it) in the C runtime's environment,
 * which PHP's `getenv` reads; `_wputenv_s` updates the process environment
 * too. Rust's `std::env` changes only the process environment, which the
 * static CRT copied at startup. Returns 0 on success. */
int ripht_sapi_crt_setenv(const wchar_t *name, const wchar_t *value) {
    return (int) _wputenv_s(name, value != NULL ? value : L"");
}
#endif

/* False without the session extension. Reads the value as that extension does;
 * `zend_ini_long` takes a quoted "On" for 0. */
bool ripht_sapi_session_upload_progress_enabled(void) {
    zend_string *value = zend_ini_str(ZEND_STRL("session.upload_progress.enabled"), false);

    return value != NULL && zend_ini_parse_bool(value);
}

typedef struct {
    bool section; /* a section heading was read */
    bool next;    /* the entry read last is the one after the line */
} ripht_ini_line;

static void ripht_ini_line_read(zval *name, zval *value, zval *offset, int kind, void *line) {
    ripht_ini_line *read = line;
    (void) offset;
    read->section |= kind == ZEND_INI_PARSER_SECTION;
    read->next = value != NULL && zend_string_equals_literal(Z_STR_P(name), "ripht.next");
}

static void ripht_ignore_error(int type, zend_string *file, const uint32_t line, zend_string *message) {
    (void) type;
    (void) file;
    (void) line;
    (void) message;
}

/* Whether PHP reads `line`, one `name=value` startup entry, and then the entry
 * after it; call once `php_module_startup` has read the configuration.
 *
 * Looking the entry up by name cannot tell. A syntax error keeps what PHP read
 * before it, so `error_log=/a~1` stores "/a"; an open double quote can take in
 * the lines after it, and a lone single quote can end the text, both without
 * an error; and after a section heading in a value, as in `a=''\t[PATH=/x]`,
 * the next entries apply to that section alone. This reads the line again with
 * a known entry after it, and ignores the syntax error PHP printed when it
 * started. PHP reads nothing after an error, so the known entry is then
 * missing. */
bool ripht_sapi_reads_ini_entry(const char *line, size_t length) {
    ripht_ini_line read = {false, false};
    zend_string *text = zend_string_concat2(line, length, ZEND_STRL("\nripht.next=1\n"));

    void (*report_error)(int, zend_string *, const uint32_t, zend_string *) = zend_error_cb;
    zend_error_cb = ripht_ignore_error;
    zend_parse_ini_string(
        ZSTR_VAL(text), false, ZEND_INI_SCANNER_NORMAL, ripht_ini_line_read, &read
    );
    zend_error_cb = report_error;
    zend_string_release(text);

    return read.next && !read.section;
}

/* Shuts down a request whose startup failed. The startup may have published
 * request state it never finished initializing, so a bailout in this shutdown
 * stays here; the engine is retired afterwards and runs no further request. */
void ripht_sapi_shutdown_failed_request(void) {
    zend_try {
        php_request_shutdown(NULL);
    } zend_end_try();
}

int ripht_sapi_exit_status(void) {
    return EG(exit_status);
}

void ripht_sapi_reset_exit_status(void) {
    EG(exit_status) = 0;
}

/* The SAPI's error callback: SAPI.c reports through it, as the late-`header()`
 * warning does. php-cli and php-fpm wire `php_error`; this formats the message
 * the same way and raises it, so a warning reaches the script's handler and a
 * fatal one ends the script. Every caller is in C. */
void ripht_sapi_error_shim(int type, const char *format, ...) {
    va_list args;
    va_start(args, format);
    zend_string *message = zend_vstrpprintf(0, format, args);
    va_end(args);

    zend_error_zstr(type, message);
    zend_string_release(message);
}

/* Rust (`callbacks.rs`): the host's defaults below php.ini, each through
 * `ripht_sapi_ini_default`. */
void ripht_sapi_apply_ini_defaults(HashTable *configuration_hash);

void ripht_compile_transform_install(void);

void ripht_sapi_ini_default(
    HashTable *configuration_hash,
    const char *key,
    size_t key_len,
    const char *value,
    size_t value_len
) {
    zval entry;
    ZVAL_NEW_STR(&entry, zend_string_init(value, value_len, true));
    zend_hash_str_update(configuration_hash, key, key_len, &entry);
}

/* The SAPI's INI defaults, which `php_init_config` stores before it parses
 * php.ini, the scan directory and the SAPI's own entries, so each of those
 * overrides them.
 *
 * `error_reporting` defaults to the E_ALL of the headers built against. A
 * fiber takes its level from this entry when it starts. On PHP 8.6 an entry
 * nobody set reads as the empty string rather than NULL, so the fiber's E_ALL
 * fallback never fires and it runs at level 0, silencing every warning and
 * fatal raised inside it. The value is written as a number because constant
 * names are expanded only in parsed INI text, never in these defaults; the
 * host's defaults are stored the same way, as written. */
void ripht_sapi_ini_defaults(HashTable *configuration_hash) {
    char digits[24];
    int length = snprintf(digits, sizeof(digits), "%d", E_ALL);
    zval value;

    if (length <= 0 || (size_t) length >= sizeof(digits)) {
        return;
    }

    ZVAL_NEW_STR(&value, zend_string_init(digits, (size_t) length, true));
    zend_hash_str_update(
        configuration_hash,
        "error_reporting",
        sizeof("error_reporting") - 1,
        &value
    );

    /* PHP 8.5's built-in default. Before 8.5 a web request would otherwise
     * derive $_SERVER['argv'] from its query string; a CLI request registers
     * its own argv. */
    ZVAL_NEW_STR(&value, zend_string_init("0", 1, true));
    zend_hash_str_update(
        configuration_hash,
        "register_argc_argv",
        sizeof("register_argc_argv") - 1,
        &value
    );

    ripht_sapi_apply_ini_defaults(configuration_hash);

    /* `php_module_startup` runs this callback, `php_init_config`'s, after
     * `zend_startup` set `zend_compile_file` and before any module's MINIT. */
    ripht_compile_transform_install();
}

/* The executable location as given, for `ripht_sapi_publish_php_binary`; a
 * process-lifetime string set before module startup. */
static const char *ripht_php_binary;

void ripht_sapi_set_php_binary(const char *path) {
    ripht_php_binary = path;
}

/* `PHP_BINARY` and `PG(php_binary)` take the executable location as given. PHP
 * resolves its symlinks (`php_binary_init`); a php-named symlink to the host
 * must keep its name, so that running PHP_BINARY reaches the host as php again.
 *
 * Called from the Ripht module's MINIT: after `register_main_symbols` and the
 * php.ini search, which keeps looking beside the resolved file, and before
 * opcache's preload, which compiles against the final value. The string is
 * interned for the process, as PHP's own is. Applied only when PHP accepted the
 * location: on Unix `php_binary_init` leaves `PG(php_binary)` NULL for a
 * location that is not an executable file; on Windows it ignores the location,
 * so the file must exist. */
void ripht_sapi_publish_php_binary(void) {
    const char *path = ripht_php_binary;
    if (path == NULL || PG(php_binary) == NULL) {
        return;
    }
#ifdef PHP_WIN32
    if (VCWD_ACCESS(path, F_OK) != 0) {
        return;
    }
#endif
    zend_constant *constant = zend_hash_str_find_ptr(EG(zend_constants), ZEND_STRL("PHP_BINARY"));
    if (constant == NULL || Z_TYPE(constant->value) != IS_STRING) {
        return;
    }
    zend_string *previous = Z_STR(constant->value);
    ZVAL_INTERNED_STR(&constant->value, zend_string_init_interned(path, strlen(path), true));
    zend_string_release_ex(previous, true);
    pefree(PG(php_binary), true);
    PG(php_binary) = pestrdup(path, true);
}

void ripht_sapi_set_skip_shebang(uint8_t skip) {
    CG(skip_shebang) = skip != 0;
}

/* Rust (`working_directory.rs`) changes the directory instead: PHP goes back by
 * path, and a directory can lose its path while the script runs. */
void ripht_sapi_disable_script_chdir(void) {
    SG(options) |= SAPI_OPTION_NO_CHDIR;
}

/* Recomputes the engine's stack bounds when they no longer describe the calling
 * thread, or when a setting they come from changed. On Linux's main thread PHP
 * reads them from /proc/self/maps, which is too slow to do for every request.
 * No-op when the engine was built without ZEND_CHECK_STACK_LIMIT. */
void ripht_sapi_refresh_stack_limits(bool thread_changed) {
#ifdef ZEND_CHECK_STACK_LIMIT
    static zend_long allowed_size = 0;
    static zend_ulong reserved_size = 0;

    if (!thread_changed && allowed_size == EG(max_allowed_stack_size)
        && reserved_size == EG(reserved_stack_size)) {
        return;
    }
    allowed_size = EG(max_allowed_stack_size);
    reserved_size = EG(reserved_stack_size);
    zend_call_stack_init();
#else
    (void) thread_changed;
#endif
}

/* A duplicate the request opened must not outlive the request in a process PHP
 * spawns. Descriptors 0, 1, and 2 are the process's own and keep their flags.
 * A failed call leaves the descriptor inheritable and nothing else changed.
 * Windows has no close-on-exec flag: the OS handle behind the CRT descriptor
 * is made non-inheritable instead. */
static void ripht_stdio_set_cloexec(php_socket_t fd) {
#ifdef PHP_WIN32
    intptr_t handle;

    if (fd <= STDERR_FILENO) {
        return;
    }

    handle = _get_osfhandle((int) fd);
    if (handle != -1) {
        (void) SetHandleInformation((HANDLE) handle, HANDLE_FLAG_INHERIT, 0);
    }
#else
    int flags;

    if (fd <= STDERR_FILENO) {
        return;
    }

    flags = fcntl(fd, F_GETFD);
    if (flags != -1) {
        (void) fcntl(fd, F_SETFD, flags | FD_CLOEXEC);
    }
#endif
}

/* The MSVC CRT starts every descriptor in text mode, and a duplicate inherits
 * it: each LF a script writes to STDOUT would reach the host as CRLF. php-cli
 * sets binary mode on its standard descriptors at startup
 * (sapi/cli/php_cli.c); these streams need the same on the descriptor they
 * actually hold. A no-op elsewhere. */
static void ripht_stdio_set_binary(php_socket_t fd) {
#ifdef PHP_WIN32
    (void) _setmode((int) fd, _O_BINARY);
#else
    (void) fd;
#endif
}

/* A rejected constant owns and destroys its value, so the stream must not be
 * read after registration fails. */
static void ripht_register_stream_constant(
    php_stream *stream,
    const char *name,
    size_t name_length
) {
    zend_constant constant;

    php_stream_to_zval(stream, &constant.value);
    Z_CONSTANT_FLAGS(constant.value) = 0;
    constant.name = zend_string_init_interned(name, name_length, 0);
    (void) zend_register_constant(&constant);
}

void ripht_sapi_register_cli_file_handles(void) {
    php_stream *stream_in;
    php_stream *stream_out;
    php_stream *stream_err;
    php_socket_t in_fd;
    php_socket_t out_fd;
    php_socket_t err_fd;

    stream_in = php_stream_open_wrapper_ex("php://stdin", "rb", 0, NULL, NULL);
    stream_out = php_stream_open_wrapper_ex("php://stdout", "wb", 0, NULL, NULL);
    stream_err = php_stream_open_wrapper_ex("php://stderr", "wb", 0, NULL, NULL);

    /* php-cli sets PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE on all three here. That is
     * correct there and wrong here, and the difference is which descriptor the
     * stream is holding.
     *
     * `php_stream_url_wrap_php` branches on the SAPI name. Under `cli`, and
     * under the staged PHP 8.5 `micro` patch, the first open wraps the process
     * standard descriptor directly and later opens return duplicates. Under
     * every other name -- ours is `embed` -- each open returns a `dup()`
     * (measured: an interposed `dup` sees three calls per request, `dup(0)`,
     * `dup(1)`, `dup(2)`, all from `php_stream_url_wrap_php` by way of this
     * function).
     *
     * When the wrapper returns a duplicate, the stream owns a handle that
     * nothing else refers to, and the flag only prevents that duplicate from
     * ever being released. php-cli can afford the leak because it serves one
     * script and exits. This engine serves a worker's whole lifetime: three
     * descriptors per request, linear, no plateau, and a 245,760-entry table
     * gone in roughly 80,000 requests -- surfacing as an EMFILE a long way from
     * here.
     *
     * Without the flag the request's resource destructor closes each stream,
     * which closes the duplicate and nothing else. A script that calls
     * `fclose(STDOUT)` still closes its own copy; the next request opens a
     * fresh one.
     *
     * A stream that holds the process descriptor itself (0, 1, or 2, as the
     * cli and micro paths hand out for the first stream) is marked
     * PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE instead, so the request's resource
     * destructor leaves the process descriptor open for the next request and
     * for the host.
     *
     * Each duplicate is close-on-exec, so a process the script spawns inherits
     * the process's descriptors 0, 1, and 2 and none of the request's copies.
     */

    if (stream_in == NULL || stream_out == NULL || stream_err == NULL) {
        if (stream_in) {
            php_stream_close(stream_in);
        }
        if (stream_out) {
            php_stream_close(stream_out);
        }
        if (stream_err) {
            php_stream_close(stream_err);
        }
        return;
    }

    /* PHP 8.5's cli and staged micro paths use the process descriptor for the
     * first stream, then duplicates for later streams. Inspect the exact handle
     * while each stream is live instead of inferring ownership from the SAPI
     * name. AS_FD with INTERNAL neither changes stream ops nor creates a FILE*
     * cast. */
    if (
        php_stream_cast(
            stream_in,
            PHP_STREAM_AS_FD | PHP_STREAM_CAST_INTERNAL,
            (void **) &in_fd,
            0
        ) == FAILURE
    ) {
        in_fd = STDIN_FILENO;
    }
    if (
        php_stream_cast(
            stream_out,
            PHP_STREAM_AS_FD | PHP_STREAM_CAST_INTERNAL,
            (void **) &out_fd,
            0
        ) == FAILURE
    ) {
        out_fd = STDOUT_FILENO;
    }
    if (
        php_stream_cast(
            stream_err,
            PHP_STREAM_AS_FD | PHP_STREAM_CAST_INTERNAL,
            (void **) &err_fd,
            0
        ) == FAILURE
    ) {
        err_fd = STDERR_FILENO;
    }

    ripht_stdio_set_cloexec(in_fd);
    ripht_stdio_set_cloexec(out_fd);
    ripht_stdio_set_cloexec(err_fd);
    ripht_stdio_set_binary(in_fd);
    ripht_stdio_set_binary(out_fd);
    ripht_stdio_set_binary(err_fd);

    if (in_fd == STDIN_FILENO) {
        stream_in->flags |= PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE;
    }
    if (out_fd == STDOUT_FILENO) {
        stream_out->flags |= PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE;
    }
    if (err_fd == STDERR_FILENO) {
        stream_err->flags |= PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE;
    }

    ripht_register_stream_constant(stream_in, "STDIN", sizeof("STDIN") - 1);
    ripht_register_stream_constant(stream_out, "STDOUT", sizeof("STDOUT") - 1);
    ripht_register_stream_constant(stream_err, "STDERR", sizeof("STDERR") - 1);
}

static bool ripht_web_request;
static void (*ripht_previous_error_cb)(int, zend_string *, uint32_t, zend_string *);
static zend_result (*ripht_previous_stream_open)(zend_file_handle *);

/* Whether a web response is still to be sent with status 200. */
static bool ripht_response_status_is_200(void) {
    return ripht_web_request && SG(server_context) != NULL && !SG(headers_sent)
        && SG(sapi_headers).http_response_code == 200;
}

static void ripht_fatal_response_status(
    int type, zend_string *filename, uint32_t line, zend_string *message
) {
    /* PHP can send the displayed fatal before updating the status itself. */
    if ((type & E_FATAL_ERRORS) != 0 && ripht_response_status_is_200()) {
        sapi_header_op(SAPI_HEADER_SET_STATUS, (void *)(intptr_t)500);
    }

    ripht_previous_error_cb(type, filename, line, message);
}

/* A script PHP cannot open is a fatal error, but PHP warns first, and showing or
 * handling that warning can send the headers. The status is therefore 500 until
 * the script is open. A file that PHP code includes has a caller. */
static zend_result ripht_open_script(zend_file_handle *file) {
    bool is_script = EG(current_execute_data) == NULL && ripht_response_status_is_200();

    if (is_script) {
        SG(sapi_headers).http_response_code = 500;
    }
    zend_result opened = ripht_previous_stream_open(file);
    if (is_script && opened == SUCCESS && SG(sapi_headers).http_response_code == 500) {
        SG(sapi_headers).http_response_code = 200;
    }
    return opened;
}

/* OPcache keeps the opener it finds when startup ends, and opens through it. */
void ripht_install_fatal_response_status(void) {
    ripht_previous_error_cb = zend_error_cb;
    zend_error_cb = ripht_fatal_response_status;
    ripht_previous_stream_open = zend_stream_open_function;
    zend_stream_open_function = ripht_open_script;
}

void ripht_restore_fatal_response_status(void) {
    if (zend_error_cb == ripht_fatal_response_status) {
        zend_error_cb = ripht_previous_error_cb;
    }
}

void ripht_cli_set_shell_writes(int cli);

/* Sets up how the next request registers `$argv` and `$_SERVER`, before it
 * starts. php-cli builds `$_SERVER` while the request starts; a web request
 * builds it when a script first names it (the auto-global's `jit` flag, read
 * when the request activates its globals). Before PHP 8.5, PHP registers argv
 * only while `register_argc_argv` is on, and php-cli runs with it on; from 8.5
 * a SAPI-supplied argv is registered either way. A CLI request's output also
 * passes php-cli's shell write hooks. */
void ripht_sapi_prepare_request_globals(int cli) {
    ripht_web_request = cli == 0;
    ripht_cli_set_shell_writes(cli);
    zend_auto_global *server = zend_hash_str_find_ptr(CG(auto_globals), "_SERVER", sizeof("_SERVER") - 1);
    if (server != NULL) {
        server->jit = cli == 0;
    }
#if PHP_VERSION_ID < 80500
    if (cli != 0) {
        PG(register_argc_argv) = true;
    } else {
        zend_string *configured = zend_ini_str("register_argc_argv", sizeof("register_argc_argv") - 1, false);
        PG(register_argc_argv) = configured != NULL && zend_ini_parse_bool(configured);
    }
#endif
}

typedef int (*ripht_array_visit_func)(
    uint8_t key_kind,
    const char *key,
    size_t key_len,
    int64_t index,
    const zval *value,
    void *ctx
);

typedef int (*ripht_data_map_visit_func)(
    const char *key,
    size_t key_len,
    const zval *value,
    void *ctx
);

static zend_object *ripht_exact_stdclass(const zval *value) {
    if (value == NULL) {
        return NULL;
    }

    ZVAL_DEREF(value);

    if (
        Z_TYPE_P(value) != IS_OBJECT
        || Z_OBJCE_P(value) != zend_standard_class_def
    ) {
        return NULL;
    }

    return Z_OBJ_P(value);
}

uint32_t ripht_zval_type(const zval *value) {
    if (value == NULL) {
        return IS_UNDEF;
    }

    ZVAL_DEREF(value);

    return Z_TYPE_P(value);
}

int64_t ripht_zval_long(const zval *value) {
    ZVAL_DEREF(value);

    return Z_LVAL_P(value);
}

double ripht_zval_double(const zval *value) {
    ZVAL_DEREF(value);

    return Z_DVAL_P(value);
}

const char *ripht_zval_string_ptr(const zval *value) {
    ZVAL_DEREF(value);

    return Z_STRVAL_P(value);
}

size_t ripht_zval_string_len(const zval *value) {
    ZVAL_DEREF(value);

    return Z_STRLEN_P(value);
}

uint32_t ripht_array_len(const zval *value) {
    ZVAL_DEREF(value);

    if (Z_TYPE_P(value) != IS_ARRAY) {
        return 0;
    }

    return zend_hash_num_elements(Z_ARRVAL_P(value));
}

int ripht_array_is_list(const zval *value) {
    ZVAL_DEREF(value);

    if (Z_TYPE_P(value) != IS_ARRAY) {
        return 0;
    }

    return zend_array_is_list(Z_ARRVAL_P(value)) ? 1 : 0;
}

int ripht_array_visit(const zval *value, ripht_array_visit_func visit, void *ctx) {
    zend_string *key;
    zend_ulong index;
    zval *item;

    if (value == NULL || visit == NULL) {
        return 0;
    }

    ZVAL_DEREF(value);

    if (Z_TYPE_P(value) != IS_ARRAY) {
        return 0;
    }

    ZEND_HASH_FOREACH_KEY_VAL(Z_ARRVAL_P(value), index, key, item) {
        ZVAL_DEREF(item);

        if (key != NULL) {
            if (!visit(1, ZSTR_VAL(key), ZSTR_LEN(key), 0, item, ctx)) {
                return 0;
            }
        } else if (!visit(0, NULL, 0, (zend_long) index, item, ctx)) {
            return 0;
        }
    } ZEND_HASH_FOREACH_END();

    return 1;
}

int ripht_data_map_is_exact(const zval *value) {
    return ripht_exact_stdclass(value) != NULL ? 1 : 0;
}

uint32_t ripht_data_map_len(const zval *value) {
    zend_object *object = ripht_exact_stdclass(value);

    if (object == NULL || object->properties == NULL) {
        return 0;
    }

    return zend_hash_num_elements(object->properties);
}

int ripht_data_map_visit(
    const zval *value,
    ripht_data_map_visit_func visit,
    void *ctx
) {
    zend_object *object = ripht_exact_stdclass(value);
    zend_string *key;
    zval *item;

    if (object == NULL || visit == NULL) {
        return 0;
    }

    if (object->properties == NULL) {
        return 1;
    }

    ZEND_HASH_FOREACH_STR_KEY_VAL(object->properties, key, item) {
        if (key == NULL) {
            return 0;
        }

        ZVAL_DEREF(item);

        if (!visit(ZSTR_VAL(key), ZSTR_LEN(key), item, ctx)) {
            return 0;
        }
    } ZEND_HASH_FOREACH_END();

    return 1;
}

int ripht_array_init(zval *value, uint32_t capacity) {
    if (value == NULL) {
        return 0;
    }

    array_init_size(value, capacity);

    return 1;
}

int ripht_data_map_init(zval *value, uint32_t capacity) {
    if (value == NULL) {
        return 0;
    }

    (void) capacity;
    object_init(value);

    return ripht_exact_stdclass(value) != NULL ? 1 : 0;
}

void ripht_zval_set_null(zval *value) {
    if (value != NULL) {
        ZVAL_NULL(value);
    }
}

void ripht_zval_set_bool(zval *value, uint8_t enabled) {
    if (value != NULL) {
        ZVAL_BOOL(value, enabled != 0);
    }
}

void ripht_zval_set_long(zval *value, int64_t number) {
    if (value != NULL) {
        ZVAL_LONG(value, number);
    }
}

void ripht_zval_set_double(zval *value, double number) {
    if (value != NULL) {
        ZVAL_DOUBLE(value, number);
    }
}

void ripht_zval_set_stringl(zval *value, const char *bytes, size_t len) {
    if (value != NULL) {
        ZVAL_STRINGL(value, bytes, len);
    }
}

int ripht_array_add_next_zval(zval *array, zval *value) {
    if (array == NULL || value == NULL || Z_TYPE_P(array) != IS_ARRAY) {
        return 0;
    }

    return zend_hash_next_index_insert(Z_ARRVAL_P(array), value) != NULL;
}

int ripht_array_add_index_zval(zval *array, int64_t index, zval *value) {
    if (array == NULL || value == NULL || Z_TYPE_P(array) != IS_ARRAY) {
        return 0;
    }

    return zend_hash_index_update(Z_ARRVAL_P(array), (zend_ulong) index, value) != NULL;
}

/* A decimal integer key such as "42" is stored as the integer, as PHP does for
 * `$array["42"]`. PHP's test for one reads the byte after the key, so `key`,
 * which has no NUL after it, is copied into a PHP string first. */
int ripht_array_add_assoc_zval(zval *array, const char *key, size_t key_len, zval *value) {
    zend_string *name;
    bool added;

    if (array == NULL || key == NULL || value == NULL || Z_TYPE_P(array) != IS_ARRAY) {
        return 0;
    }

    name = zend_string_init(key, key_len, false);
    added = zend_symtable_update(Z_ARRVAL_P(array), name, value) != NULL;
    zend_string_release(name);

    return added;
}

int ripht_data_map_add_zval(
    zval *map,
    const char *key,
    size_t key_len,
    zval *value
) {
    zend_object *object = ripht_exact_stdclass(map);
    HashTable *properties;

    if (object == NULL || key == NULL || value == NULL) {
        return 0;
    }

    properties = zend_std_get_properties(object);
    if (properties == NULL) {
        return 0;
    }

    return zend_hash_str_update(properties, key, key_len, value) != NULL;
}

#ifdef PHP_WIN32
/* PHP arms a timer-queue timer on Windows, and those cannot be read back. This
 * is taken just before PHP arms it. */
static ULONGLONG ripht_timeout_armed_at;

void ripht_sapi_timeout_arming(void);

static ZEND_INI_MH((*ripht_php_on_update_timeout));

static ZEND_INI_MH(ripht_on_update_timeout) {
    ripht_sapi_timeout_arming();
    return ripht_php_on_update_timeout(entry, new_value, mh_arg1, mh_arg2, mh_arg3, stage);
}
#endif

/* PHP arms the timeout right after `ripht_sapi_activate`, and on each change of
 * `max_execution_time`. */
void ripht_sapi_timeout_arming(void) {
#ifdef PHP_WIN32
    ripht_timeout_armed_at = GetTickCount64();
#endif
}

/* Called before each script: with `max_input_time` set, PHP arms the timeout
 * again for it. */
void ripht_sapi_script_arming(void) {
    if (PG(max_input_time) != -1) {
        ripht_sapi_timeout_arming();
    }
}

/* The Rust callback (`src/sapi/callbacks.rs`). */
const char *ripht_sapi_authorization(void);

/* The registered `activate`. PHP reads PHP_AUTH_USER, PHP_AUTH_PW and
 * PHP_AUTH_DIGEST from the `Authorization` header here, as php-fpm does before
 * the request starts (sapi/fpm/fpm/fpm_main.c). It keeps them in request
 * memory, which `sapi_deactivate_module` frees when the request ends. */
int ripht_sapi_activate(void) {
    ripht_sapi_timeout_arming();
    php_handle_auth_data(ripht_sapi_authorization());
    return SUCCESS;
}

/* Called from the Ripht module's MINIT, once PHP has its own directives. */
void ripht_sapi_watch_timeout(void) {
#ifdef PHP_WIN32
    zend_ini_entry *limit = zend_hash_str_find_ptr(EG(ini_directives), ZEND_STRL("max_execution_time"));

    if (limit != NULL) {
        ripht_php_on_update_timeout = limit->on_modify;
        limit->on_modify = ripht_on_update_timeout;
    }
#endif
}

/* Outcomes of `ripht_sapi_execution_time_remaining`. Mirrored by the
 * `RIPHT_EXECUTION_TIME_*` constants in `src/sapi/ffi.rs`. */
#define RIPHT_EXECUTION_TIME_UNLIMITED 0
#define RIPHT_EXECUTION_TIME_LIMITED 1

/* What is left of the timeout timer PHP actually armed, in microseconds.
 *
 * `max_execution_time` is not a deadline stored anywhere: `zend_set_timeout_ex`
 * (Zend/zend_execute_API.c) arms an interval timer, and every
 * `ini_set('max_execution_time')`, `set_time_limit()` and per-request INI
 * override re-arms it from zero. Reading the timer is the only answer that
 * stays true after any of those, where "INI value minus elapsed" does not.
 *
 * The `#if` ladder below repeats the one in `zend_set_timeout_ex` so this
 * reads the same timer that function armed: ITIMER_REAL (wall clock) on Apple
 * Silicon, Cygwin and PASE; ITIMER_PROF (process CPU time) everywhere else. On
 * Windows it is wall clock too, counted from `ripht_timeout_armed_at`.
 * Under ITIMER_PROF a blocked native consumes none of the remaining time, so
 * the value is an upper bound on how long a wait can safely last, never a
 * measure of wall time.
 *
 * Returns UNLIMITED when no timer is armed. `EG(timeout_seconds)` keeps the
 * INI value as written, and `zend_set_timeout_ex` arms no timer for zero, nor,
 * on the setitimer path, for a negative value or one above 999999999 (its
 * EINVAL guard). Returns LIMITED with the reading otherwise; zero means
 * expired, and it is also what every configuration this ladder does not cover
 * reports (ZTS, per-thread execution timers, no setitimer). Callers bound
 * waits by this value, so an unknown state must look like an expired one. */
int ripht_sapi_execution_time_remaining(uint64_t *microseconds) {
    *microseconds = 0;

#if defined(PHP_WIN32) && !defined(ZTS)
    if (EG(timeout_seconds) == 0) {
#else
    if (EG(timeout_seconds) <= 0) {
#endif
        return RIPHT_EXECUTION_TIME_UNLIMITED;
    }

    if (zend_atomic_bool_load_ex(&EG(timed_out))) {
        return RIPHT_EXECUTION_TIME_LIMITED;
    }

#if defined(PHP_WIN32) && !defined(ZTS)
    {
        /* The same truncation as `zend_set_timeout_ex`. */
        uint64_t limit = (DWORD) (EG(timeout_seconds) * 1000);
        uint64_t spent = GetTickCount64() - ripht_timeout_armed_at;

        if (spent < limit) {
            *microseconds = (limit - spent) * 1000u;
        }

        return RIPHT_EXECUTION_TIME_LIMITED;
    }
#elif defined(ZTS) || defined(ZEND_MAX_EXECUTION_TIMERS) || !defined(HAVE_SETITIMER)
    return RIPHT_EXECUTION_TIME_LIMITED;
#else
    {
        struct itimerval current;
# if defined(__CYGWIN__) || defined(__PASE__) || (defined(__aarch64__) && defined(__APPLE__))
        int which = ITIMER_REAL;
# else
        int which = ITIMER_PROF;
# endif

        if (EG(timeout_seconds) > 999999999) {
            return RIPHT_EXECUTION_TIME_UNLIMITED;
        }

        if (getitimer(which, &current) == 0) {
            uint64_t limit = (uint64_t) EG(timeout_seconds) * 1000000u;

            *microseconds = (uint64_t) current.it_value.tv_sec * 1000000u
                + (uint64_t) current.it_value.tv_usec;
            /* Linux arms a CPU-time timer one tick past the value set
             * (`set_cpu_itimer`), so a reading can exceed the limit. */
            if (*microseconds > limit) {
                *microseconds = limit;
            }
        }

        return RIPHT_EXECUTION_TIME_LIMITED;
    }
#endif
}

/* The handler PHP registered under `name`, or NULL when no internal function
 * carries that name. Reads CG(function_table), which exists from module
 * startup; EG(function_table) is only assigned at request init. The lookup is
 * ASCII case-insensitive, matching how PHP keys function names. */
zif_handler ripht_sapi_function_handler(const char *name, size_t len) {
    zend_function *function = zend_hash_str_find_ptr_lc(
        CG(function_table),
        name,
        len
    );

    if (function == NULL || function->type != ZEND_INTERNAL_FUNCTION) {
        return NULL;
    }

    return function->internal_function.handler;
}
