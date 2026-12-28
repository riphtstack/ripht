/* Compile transforms: Rust sees each PHP file's source before PHP compiles it
 * (`src/sapi/compile_transform.rs`).
 *
 * `ripht_compile_file` stands in for `compile_file` in `zend_compile_file`, and
 * only when a transform is configured. It reads the file as `compile_file`
 * would, then leaves the source to be compiled in the handle's buffer, which
 * `zend_stream_fixup` returns as it is when `compile_file` asks for the source
 * (Zend/zend_stream.c).
 *
 * It is installed before any module starts, so every other wrapper goes around
 * it: phar's, which swaps a zip or tar archive's handle for its stub's
 * (ext/phar/phar.c), and OPcache's, which calls on only for a file it has not
 * cached. */

#include <main/php.h>
#include <Zend/zend_compile.h>
#include <Zend/zend_exceptions.h>
#include <Zend/zend_stream.h>
#include <Zend/zend_system_id.h>

#include "ripht_bailout.h"

/* The transforms' names and cache keys, or NULL when none is configured. */
const char *ripht_compile_transform_identity(size_t *len);

/* What the transforms made of a file: `text` is the source to compile, and `by`
 * names who rewrote it; or, when `by` is NULL, `text` says why the file is
 * rejected, at `line`. Everything points into the value
 * `ripht_transform_source` returned. */
typedef struct {
    const char *text;
    size_t text_len;
    const char *by;
    size_t by_len;
    uint32_t line;
} ripht_transformed_file;

/* NULL when the source stays as it is; otherwise a value to release with
 * `ripht_transformed_release`. */
void *ripht_transform_source(
    const char *path, size_t path_len,
    const char *source, size_t source_len,
    ripht_transformed_file *file
);
void ripht_transformed_release(void *transformed);

static zend_op_array *(*ripht_php_compile_file)(zend_file_handle *file_handle, int type) = NULL;

/* `compile_file`'s own answer to a file it cannot read
 * (Zend/zend_language_scanner.l). Calling it here would open the file again and
 * warn twice. */
static void ripht_unreadable_file(zend_file_handle *file_handle, int type) {
    zend_llist_add_element(&CG(open_files), file_handle);
    file_handle->in_list = 1;
    if (!EG(exception)) {
        zend_message_dispatcher(
            type == ZEND_REQUIRE ? ZMSG_FAILED_REQUIRE_FOPEN : ZMSG_FAILED_INCLUDE_FOPEN,
            ZSTR_VAL(file_handle->filename)
        );
    }
}

/* PHP's scanner reads up to ZEND_MMAP_AHEAD zero bytes past the source. */
static void ripht_replace_source(zend_file_handle *file_handle, const char *source, size_t len) {
    char *buf = safe_emalloc(1, len, ZEND_MMAP_AHEAD);

    memcpy(buf, source, len);
    memset(buf + len, 0, ZEND_MMAP_AHEAD);
    efree(file_handle->buf);
    file_handle->buf = buf;
    file_handle->len = len;
}

/* Reports the file and line as a `ParseError` in the file would, not those of
 * the statement that includes it. */
static void ripht_reject_file(zend_string *path, const ripht_transformed_file *file) {
    zval error;

    object_init_ex(&error, zend_ce_compile_error);
    zend_update_property_stringl(
        zend_ce_error, Z_OBJ(error), ZEND_STRL("message"), file->text, file->text_len
    );
    zend_update_property_str(zend_ce_error, Z_OBJ(error), ZEND_STRL("file"), path);
    zend_update_property_long(zend_ce_error, Z_OBJ(error), ZEND_STRL("line"), file->line);
    zend_throw_exception_object(&error);
}

static void ripht_name_rewriter(zend_object *error, const zend_string *by) {
    zval read;
    zval *message = zend_read_property_ex(zend_ce_error, error, ZSTR_KNOWN(ZEND_STR_MESSAGE), true, &read);
    zend_string *named = zend_strpprintf(0, "%s (source rewritten by %s)", Z_STRVAL_P(message), ZSTR_VAL(by));

    zend_update_property_str(zend_ce_error, error, ZEND_STRL("message"), named);
    zend_string_release(named);
}

static zend_op_array *ripht_compile_file(zend_file_handle *file_handle, int type) {
    char *source;
    size_t source_len;

    if (zend_stream_fixup(file_handle, &source, &source_len) == FAILURE) {
        ripht_unreadable_file(file_handle, type);
        return NULL;
    }

    zend_string *path = file_handle->opened_path != NULL ? file_handle->opened_path : file_handle->filename;
    ripht_transformed_file file;
    void *transformed = ripht_transform_source(ZSTR_VAL(path), ZSTR_LEN(path), source, source_len, &file);

    if (ripht_bailout_latched()) {
        if (transformed != NULL) {
            ripht_transformed_release(transformed);
        }
        ripht_bailout_resume();
    }

    if (transformed == NULL) {
        return ripht_php_compile_file(file_handle, type);
    }

    /* Nothing before the release can end the request and leak Rust's value: past
     * `memory_limit`, `emalloc` still returns memory and PHP reports the fatal
     * error later (`zend_mm_delayed_error`, Zend/zend_alloc.c). */
    if (file.by == NULL) {
        ripht_reject_file(path, &file);
        ripht_transformed_release(transformed);
        return NULL;
    }
    zend_string *by = zend_string_init(file.by, file.by_len, false);
    ripht_replace_source(file_handle, file.text, file.text_len);
    ripht_transformed_release(transformed);

    zend_op_array *op_array = ripht_php_compile_file(file_handle, type);
    if (EG(exception) != NULL && EG(exception)->ce == zend_ce_parse_error) {
        ripht_name_rewriter(EG(exception), by);
    }
    zend_string_release(by);

    return op_array;
}

/* Called once PHP's compiler is in place and before any module starts
 * (`ripht_sapi_ini_defaults`). */
void ripht_compile_transform_install(void) {
    size_t len;

    if (ripht_compile_transform_identity(&len) != NULL) {
        ripht_php_compile_file = zend_compile_file;
        zend_compile_file = ripht_compile_file;
    }
}

/* Keeps files compiled under other transforms out of OPcache's file cache,
 * which is keyed by the system id. The id takes additions only while modules
 * start (Zend/zend_system_id.c). */
void ripht_compile_transform_minit(void) {
    size_t len;
    const char *identity = ripht_compile_transform_identity(&len);

    if (identity != NULL) {
        zend_add_system_entropy("ripht", "compile_transform", identity, len);
    }
}
