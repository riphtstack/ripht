/* Exceptions a native handler raises into PHP.
 *
 * Every function here runs inside an active internal-function call: Rust calls
 * them from `native::invoke_throwing` while it holds the callback's engine
 * entry, so `EG(current_execute_data)` is the native's own frame. That frame
 * names the function and its parameters, so an argument error reads
 * `Class::method(): Argument #n ($name) …`, exactly as a built-in function's
 * `zend_parse_parameters` failure does.
 *
 * A frame must exist. `zend_throw_exception_internal` (Zend/zend_exceptions.c)
 * with no current frame reports the exception as a fatal error and bails out,
 * which would longjmp across Rust frames.
 *
 * Every exception goes through `zend_throw_exception_ex` or
 * `zend_throw_exception_object`, never `zend_argument_error`: that one returns
 * without throwing while an exception is pending (Zend/zend_API.c,
 * `zend_argument_error_variadic`). Through `zend_throw_exception_internal` a
 * pending exception becomes the new one's `previous` instead. The one pending
 * exception nothing may replace is the unwind or graceful exit `exit()` throws:
 * the engine would drop a new exception (Zend/zend_exceptions.c), so these
 * functions throw nothing and say so.
 *
 * Each returns a `RIPHT_THROW_*` status, mirrored in
 * `src/sapi/native/exception.rs`. Messages arrive as pointer and length and are
 * formatted with `%.*s`, so Rust never allocates a C string; PHP's formatter
 * stops at an embedded nul. */

#include <main/php.h>
#include <Zend/zend_exceptions.h>
#include <Zend/zend_fibers.h>
#include <Zend/zend_interfaces.h>
#include <Zend/zend_objects_API.h>

#include "ripht_bailout.h"

/* Nothing was thrown: `exit()` is unwinding the request. */
#define RIPHT_THROW_NOT_RAISED 0
/* The requested exception was thrown. */
#define RIPHT_THROW_RAISED 1
/* The named class is not an instantiable `Throwable`; `Error` was thrown. */
#define RIPHT_THROW_NOT_THROWABLE 2
/* The named class's constructor cannot take `(string, int)`; `Error` was thrown. */
#define RIPHT_THROW_CONSTRUCTOR_INCOMPATIBLE 3
/* The named class's constructor threw; its exception was thrown instead. */
#define RIPHT_THROW_CONSTRUCTOR_THREW 4
/* The named class's constructor is not public; `Error` was thrown. */
#define RIPHT_THROW_CONSTRUCTOR_NOT_PUBLIC 5
/* The named class's constructor raised a fatal error; the bailout is latched
 * (`ripht_bailout.h`). Rust reads it as nothing raised. */
#define RIPHT_THROW_BAILED 6

/* Clamps a Rust length to the `int` precision `%.*s` takes. */
static int ripht_throw_len(size_t len) {
    return len > INT_MAX ? INT_MAX : (int) len;
}

/* An exit is unwinding the request, so a new exception would be dropped; or a
 * fatal error has ended PHP code, leaving no frame to throw into. */
static bool ripht_throw_blocked(void) {
    if (ripht_bailout_latched()) {
        return true;
    }
    const zend_object *pending = EG(exception);
    return pending != NULL && (zend_is_unwind_exit(pending) || zend_is_graceful_exit(pending));
}

/* `<ce>`: `…(): Argument #n ($name) <message>`, PHP's argument-error wording. */
static int ripht_throw_for_argument(
    zend_class_entry *ce,
    uint32_t arg_num,
    zend_long code,
    const char *message,
    int message_len
) {
    if (ripht_throw_blocked()) {
        return RIPHT_THROW_NOT_RAISED;
    }

    const zend_function *function = EG(current_execute_data)->func;
    zend_string *function_name = get_function_or_method_name(function);
    const char *arg_name = get_function_arg_name(function, arg_num);

    zend_throw_exception_ex(
        ce,
        code,
        "%s(): Argument #%d%s%s%s %.*s",
        ZSTR_VAL(function_name),
        (int) arg_num,
        arg_name ? " ($" : "",
        arg_name ? arg_name : "",
        arg_name ? ")" : "",
        message_len,
        message
    );
    zend_string_release(function_name);

    return RIPHT_THROW_RAISED;
}

/* `ArgumentCountError`: `…() expects exactly N arguments, M given`, the wording
 * of `zend_wrong_parameters_count_error`. */
static int ripht_throw_count(uint32_t min_args, uint32_t max_args, zend_long code) {
    if (ripht_throw_blocked()) {
        return RIPHT_THROW_NOT_RAISED;
    }

    uint32_t given = ZEND_CALL_NUM_ARGS(EG(current_execute_data));
    uint32_t bound = given < min_args ? min_args : max_args;
    zend_string *function_name = get_active_function_or_method_name();

    zend_throw_exception_ex(
        zend_ce_argument_count_error,
        code,
        "%s() expects %s %d argument%s, %d given",
        ZSTR_VAL(function_name),
        min_args == max_args ? "exactly" : given < min_args ? "at least" : "at most",
        (int) bound,
        bound == 1 ? "" : "s",
        (int) given
    );
    zend_string_release(function_name);

    return RIPHT_THROW_RAISED;
}

/* `TypeError`: `…(): Argument #n ($name) must be of type <expected>, <given>
 * given`. `zend_zval_value_name` names the given value the way PHP's own
 * argument checks do (`true`, `null`, a class name). */
int ripht_throw_argument_type_error(
    uint32_t arg_num,
    const char *expected,
    size_t expected_len,
    const zval *arg,
    zend_long code
) {
    zend_string *message = zend_strpprintf(
        0,
        "must be of type %.*s, %s given",
        ripht_throw_len(expected_len),
        expected,
        zend_zval_value_name(arg)
    );
    int status = ripht_throw_for_argument(
        zend_ce_type_error,
        arg_num,
        code,
        ZSTR_VAL(message),
        ripht_throw_len(ZSTR_LEN(message))
    );
    zend_string_release(message);

    return status;
}

/* `ValueError`: `…(): Argument #n ($name) <message>`. */
int ripht_throw_argument_value_error(
    uint32_t arg_num,
    const char *message,
    size_t len,
    zend_long code
) {
    return ripht_throw_for_argument(zend_ce_value_error, arg_num, code, message, ripht_throw_len(len));
}

/* `ArgumentCountError` for exactly `expected` arguments. */
int ripht_throw_argument_count_error(uint32_t expected, zend_long code) {
    return ripht_throw_count(expected, expected, code);
}

/* Argument `arg_num` was read but not passed. Fewer arguments than the
 * function requires reads as a count error over its arginfo bounds; a missing
 * optional argument reads `…(): Argument #n ($name) not passed`, PHP's own
 * wording for a skipped argument. */
int ripht_throw_missing_argument(uint32_t arg_num, zend_long code) {
    if (ripht_throw_blocked()) {
        return RIPHT_THROW_NOT_RAISED;
    }

    const zend_function *function = EG(current_execute_data)->func;
    uint32_t given = ZEND_CALL_NUM_ARGS(EG(current_execute_data));

    if (given < function->common.required_num_args) {
        return ripht_throw_count(function->common.required_num_args, function->common.num_args, code);
    }

    return ripht_throw_for_argument(zend_ce_argument_count_error, arg_num, code, "not passed", 10);
}

/* `TypeError`, `ValueError`, or `Error` (`kind` 0, 1, 2) with `message`. */
int ripht_throw_message(int kind, const char *message, size_t len, zend_long code) {
    if (ripht_throw_blocked()) {
        return RIPHT_THROW_NOT_RAISED;
    }

    zend_class_entry *ce = kind == 0 ? zend_ce_type_error : kind == 1 ? zend_ce_value_error : zend_ce_error;
    zend_throw_exception_ex(ce, code, "%.*s", ripht_throw_len(len), message);

    return RIPHT_THROW_RAISED;
}

/* Whether parameter `position` (0-based) of `function` accepts a value whose
 * type bit is `may_be`: untyped, `mixed`, or a type naming it. A position past
 * the declared parameters accepts it only through a variadic parameter. */
static bool ripht_parameter_accepts(const zend_function *function, uint32_t position, uint32_t may_be) {
    uint32_t declared = function->common.num_args;
    if (position >= declared) {
        if (!(function->common.fn_flags & ZEND_ACC_VARIADIC)) {
            return false;
        }
        position = declared;
    }

    zend_type type = function->common.arg_info[position].type;
    return !ZEND_TYPE_IS_SET(type) || (ZEND_TYPE_FULL_MASK(type) & may_be) != 0;
}

/* The fiber-switch blocks the named throw below holds; a constructor can throw
 * a named exception of its own, so they nest. PHP resets the block count only
 * when the next request starts (`zend_fiber_init`), so a fatal error inside a
 * block releases it before the bailout continues: the request's shutdown
 * functions still switch fibers. */
static uint32_t ripht_throw_fiber_blocks = 0;

static void ripht_throw_block_fibers(void) {
    zend_fiber_switch_block();
    ripht_throw_fiber_blocks++;
}

static void ripht_throw_unblock_fibers(void) {
    ripht_throw_fiber_blocks--;
    zend_fiber_switch_unblock();
}

/* An instance of the named class, constructed with `(message, code)`.
 *
 * The lookup never autoloads: running PHP code from inside a native's error
 * path would be a surprise, so the class must be declared already (every
 * built-in is). The object is built with `object_init_ex` and its constructor
 * is called, so promoted and readonly properties are initialized as `new`
 * would initialize them. Each refusal throws `Error` instead and says so in
 * its status:
 *
 * - the name resolves to no instantiable `Throwable` class;
 * - the constructor is not public, or cannot take `(string $message,
 *   int $code)`: more than two required parameters, fewer than two parameters
 *   without a variadic, or a first or second parameter whose type excludes
 *   `string` or `int`;
 * - the constructor throws, in which case its exception is the one thrown.
 *
 * The constructor runs inside the native's open call, so two engine rules
 * hold around it:
 *
 * - Fiber switches are blocked (`zend_fiber_switch_block`) from before the
 *   object is built (property defaults can autoload) until it is thrown or
 *   freed. Ripht's engine entries end in the reverse order they began; PHP code
 *   suspending its fiber mid-call would let two calls finish out of order. A
 *   suspend there throws `FiberError` instead.
 * - `zend_call_function` refuses to run while an exception is pending, so a
 *   pending exception is set aside before the object is built and restored on
 *   every path, where it becomes `previous` of whatever is thrown.
 *
 * A constructor that throws leaves the object as `new` would: its destructor
 * never runs (`zend_object_store_ctor_failed`).
 *
 * A constructor that exits (`exit()`, or fiber destruction's graceful exit)
 * leaves that exit pending in place of every other exception and reports
 * nothing raised: `zend_throw_exception_object` would turn the exit object
 * into a catchable `Error`. */
static int ripht_throw_named_unguarded(
    const char *class_name,
    size_t class_len,
    const char *message,
    size_t len,
    zend_long code
) {
    if (ripht_throw_blocked()) {
        return RIPHT_THROW_NOT_RAISED;
    }

    zend_string *name = zend_string_init(class_name, class_len, 0);
    zend_class_entry *ce = zend_lookup_class_ex(name, NULL, ZEND_FETCH_CLASS_NO_AUTOLOAD);
    zend_string_release(name);

    const uint32_t uninstantiable = ZEND_ACC_INTERFACE
        | ZEND_ACC_TRAIT
        | ZEND_ACC_ENUM
        | ZEND_ACC_IMPLICIT_ABSTRACT_CLASS
        | ZEND_ACC_EXPLICIT_ABSTRACT_CLASS;

    if (ce == NULL || (ce->ce_flags & uninstantiable) || !instanceof_function(ce, zend_ce_throwable)) {
        zend_throw_exception_ex(
            zend_ce_error,
            code,
            "%.*s is not an instantiable Throwable class: %.*s",
            ripht_throw_len(class_len),
            class_name,
            ripht_throw_len(len),
            message
        );
        return RIPHT_THROW_NOT_THROWABLE;
    }

    zend_function *constructor = ce->constructor;
    if (constructor != NULL && !(constructor->common.fn_flags & ZEND_ACC_PUBLIC)) {
        zend_throw_exception_ex(
            zend_ce_error,
            code,
            "%s::__construct() is not public: %.*s",
            ZSTR_VAL(ce->name),
            ripht_throw_len(len),
            message
        );
        return RIPHT_THROW_CONSTRUCTOR_NOT_PUBLIC;
    }
    if (constructor != NULL
        && (constructor->common.required_num_args > 2
            || !ripht_parameter_accepts(constructor, 0, MAY_BE_STRING)
            || !ripht_parameter_accepts(constructor, 1, MAY_BE_LONG))) {
        zend_throw_exception_ex(
            zend_ce_error,
            code,
            "%s::__construct() cannot take (string $message, int $code): %.*s",
            ZSTR_VAL(ce->name),
            ripht_throw_len(len),
            message
        );
        return RIPHT_THROW_CONSTRUCTOR_INCOMPATIBLE;
    }

    zend_object *pending = EG(exception);
    EG(exception) = NULL;
    ripht_throw_block_fibers();

    zval exception;
    bool built = object_init_ex(&exception, ce) == SUCCESS;

    if (built && constructor != NULL) {
        zval message_zv;
        zval code_zv;
        ZVAL_STRINGL(&message_zv, message, len);
        ZVAL_LONG(&code_zv, code);
        zend_call_known_instance_method_with_2_params(constructor, Z_OBJ(exception), NULL, &message_zv, &code_zv);
        zval_ptr_dtor(&message_zv);
    }

    zend_object *thrown = EG(exception);

    if (built && thrown == NULL) {
        EG(exception) = pending;
        ripht_throw_unblock_fibers();
        zend_throw_exception_object(&exception);
        return RIPHT_THROW_RAISED;
    }

    if (built) {
        /* As `new` does after a failed constructor: the object's own
         * destructor never runs, and it is freed with the constructor's
         * exception pending, so a destructor inside it chains onto that
         * exception, never onto the one set aside. */
        zend_object_store_ctor_failed(Z_OBJ(exception));
        zval_ptr_dtor(&exception);
        thrown = EG(exception);
    }

    EG(exception) = pending;
    ripht_throw_unblock_fibers();

    if (thrown == NULL) {
        /* `object_init_ex` failed without throwing; nothing reached PHP. */
        return RIPHT_THROW_NOT_RAISED;
    }

    if (zend_is_unwind_exit(thrown) || zend_is_graceful_exit(thrown)) {
        if (pending != NULL) {
            OBJ_RELEASE(pending);
        }
        EG(exception) = thrown;
        return RIPHT_THROW_NOT_RAISED;
    }

    zval thrown_zv;
    ZVAL_OBJ(&thrown_zv, thrown);
    zend_throw_exception_object(&thrown_zv);
    return RIPHT_THROW_CONSTRUCTOR_THREW;
}

/* `ripht_throw_named_unguarded` with the constructor's fatal errors caught.
 * The constructor, the property defaults, and the destructors of what a
 * failed object held are user PHP; a fatal among them is latched and the
 * native's trampoline re-raises it once Rust has returned. */
int ripht_throw_named(
    const char *class_name,
    size_t class_len,
    const char *message,
    size_t len,
    zend_long code
) {
    if (ripht_bailout_latched()) {
        return RIPHT_THROW_BAILED;
    }

    const uint32_t blocks = ripht_throw_fiber_blocks;
    volatile int status = RIPHT_THROW_BAILED;
    zend_try {
        status = ripht_throw_named_unguarded(class_name, class_len, message, len, code);
    } zend_catch {
        while (ripht_throw_fiber_blocks > blocks) {
            ripht_throw_unblock_fibers();
        }
        ripht_bailout_latch();
    } zend_end_try();
    return status;
}


static bool ripht_parse_native_argument(zval *arg, uint32_t mask, uint32_t number) {
    if (Z_ISREF_P(arg)) {
        zval value;
        ZVAL_COPY_DEREF(&value, arg);
        zval_ptr_dtor(arg);
        ZVAL_COPY_VALUE(arg, &value);
    }

    bool nullable = (mask & MAY_BE_NULL) != 0;
    bool is_null = false;
    bool parsed;
    zend_expected_type expected;
    zval scalar;
    ZVAL_UNDEF(&scalar);

    switch (mask & ~MAY_BE_NULL) {
        case MAY_BE_BOOL: {
            bool value;
            expected = nullable ? Z_EXPECTED_BOOL_OR_NULL : Z_EXPECTED_BOOL;
            parsed = zend_parse_arg_bool(arg, &value, &is_null, nullable, number);
            if (parsed && !is_null) {
                ZVAL_BOOL(&scalar, value);
            }
            break;
        }
        case MAY_BE_LONG: {
            zend_long value;
            expected = nullable ? Z_EXPECTED_LONG_OR_NULL : Z_EXPECTED_LONG;
            parsed = zend_parse_arg_long(arg, &value, &is_null, nullable, number);
            if (parsed && !is_null) {
                ZVAL_LONG(&scalar, value);
            }
            break;
        }
        case MAY_BE_DOUBLE: {
            double value;
            expected = nullable ? Z_EXPECTED_DOUBLE_OR_NULL : Z_EXPECTED_DOUBLE;
            parsed = zend_parse_arg_double(arg, &value, &is_null, nullable, number);
            if (parsed && !is_null) {
                ZVAL_DOUBLE(&scalar, value);
            }
            break;
        }
        case MAY_BE_STRING: {
            zend_string *value;
            expected = nullable ? Z_EXPECTED_STRING_OR_NULL : Z_EXPECTED_STRING;
            parsed = zend_parse_arg_str(arg, &value, nullable, number);
            break;
        }
        default:
            return true;
    }

    if (!parsed) {
        if (!EG(exception)) {
            zend_wrong_parameter_type_error(number, expected, arg);
        }
        return false;
    }
    if (!Z_ISUNDEF(scalar)) {
        zval_ptr_dtor(arg);
        ZVAL_COPY_VALUE(arg, &scalar);
    }
    return true;
}

bool ripht_parse_native_arguments(
    zend_execute_data *execute_data,
    const zend_internal_arg_info *parameters,
    uint32_t count
) {
    if (ripht_bailout_latched() || EG(exception)) {
        return false;
    }

    bool parsed = false;
    zend_try {
        uint32_t given = ZEND_CALL_NUM_ARGS(execute_data);
        uint32_t required = execute_data->func->common.required_num_args;
        if (given < required || given > count) {
            zend_wrong_parameters_count_error(required, count);
        } else {
            parsed = true;
            for (uint32_t index = 0; index < given; index++) {
                zval *arg = ZEND_CALL_ARG(execute_data, index + 1);
                uint32_t mask = ZEND_TYPE_PURE_MASK(parameters[index].type);
                if (!ripht_parse_native_argument(arg, mask, index + 1) || EG(exception)) {
                    parsed = false;
                    break;
                }
            }
        }
    } zend_catch {
        ripht_bailout_latch();
        parsed = false;
    } zend_end_try();
    return parsed;
}
