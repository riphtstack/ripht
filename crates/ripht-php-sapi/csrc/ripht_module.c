/* Ripht's PHP module entry.
 *
 * This owns process-lifetime Zend registrations: the function observer, the
 * private resource destructor that restores invocation-owned stdio before
 * resource shutdown, the internal classes the host configured, the host's
 * startup hook, the reserved function slot owned natives read their closures
 * from, the compile transforms' part of the system id, and, before PHP 8.5, the
 * SAPI name OPcache's startup reads.
 * `zend_observer_fcall_register()` may only be called from a module MINIT,
 * resource types belong to a module number, and internal classes are
 * registered only while modules start. In php-src
 * `main/main.c`: `zend_observer_startup()` at :2230, the additional module is
 * registered at :2342, MINITs run at :2354, and `zend_observer_post_startup()`
 * freezes handle offsets at :2380.
 *
 * The entry is defined in C rather than Rust, and that is not a style choice.
 * `STANDARD_MODULE_HEADER` expands to `ZEND_MODULE_API_NO`, `ZEND_DEBUG`,
 * `USING_ZTS` and `ZEND_MODULE_BUILD_ID` -- compile-time macros only the
 * compiler holding php-src's headers can produce. And a wrong layout does not
 * fail safely: `zend_register_module_ex` (Zend/zend_API.c) checks dependencies
 * and duplicate names, but the api/debug/zts/build-id comparison lives in
 * `php_load_extension` and fires only for dlopen'd modules. A hand-rolled Rust
 * struct with a shifted field would therefore be *accepted*, and
 * `zend_startup_module_ex` would then call `module->module_startup_func` read
 * from whatever offset Rust happened to place there -- an indirect jump through
 * a garbage pointer during boot, in every process, before any test runs.
 *
 * The entry is also deliberately non-const and file-scope: `zend_hash_add_ptr`
 * stores the pointer, and `zend_startup_module_ex` writes `module_started`,
 * `module_number` and `type` back through it.
 */

#include <stddef.h>

#include <main/php.h>
#include <main/SAPI.h>
#include <Zend/zend_extensions.h>

#include "ripht_bailout.h"
#include "ripht_tracer.h"

void ripht_cli_register_request_constants(void);
void ripht_sapi_publish_php_binary(void);
void ripht_sapi_watch_timeout(void);
void ripht_install_fatal_response_status(void);
void ripht_restore_fatal_response_status(void);
void ripht_compile_transform_minit(void);

/* Classes the host configured before startup (`native::Registrations::classes`
 * and owned classes). Internal classes may only be registered while modules
 * start, so MINIT is the window. The layout matches `RawClass` in
 * `src/sapi/native/class.rs`, and the table and every pointer in it have
 * process lifetime. `instantiable` is set for an owned class with a
 * constructor. */
typedef struct {
    const char *name;
    size_t name_len;
    const zend_function_entry *methods;
    int instantiable;
} ripht_class_def;

const ripht_class_def *ripht_pending_classes(size_t *count);

/* The host's startup hook (`native::configure_startup`), or NULL. */
typedef void (*ripht_startup_hook_fn)(void);
ripht_startup_hook_fn ripht_startup_hook(void);

/* The 1-based position of the class refused for a taken name; 0 when none was.
 * Rust reads it after `php_module_startup` and fails startup with
 * `SapiError::NativeClassCollision`. */
static size_t ripht_class_refused = 0;

/* Objects of an instantiable class: the Rust value its constructor stored,
 * then the engine's header. `state` is NULL until the constructor stores it,
 * and Rust drops it in `free_obj`. */
typedef struct {
    void *state;
    zend_object std;
} ripht_native_object;

static zend_object_handlers ripht_native_object_handlers;

/* Rust's destructor for a stored value (`src/sapi/native/class.rs`). */
void ripht_native_state_drop(void *state);

static ripht_native_object *ripht_native_object_from(zend_object *object) {
    return (ripht_native_object *) ((char *) object - offsetof(ripht_native_object, std));
}

static zend_object *ripht_native_object_create(zend_class_entry *ce) {
    ripht_native_object *object = zend_object_alloc(sizeof(ripht_native_object), ce);

    zend_object_std_init(&object->std, ce);
    object_properties_init(&object->std, ce);
    object->std.handlers = &ripht_native_object_handlers;

    return &object->std;
}

/* The engine calls this once per object (`IS_OBJ_FREE_CALLED`), at refcount
 * zero or when request shutdown frees what is left, so a latched bailout is
 * re-raised last. */
static void ripht_native_object_free(zend_object *std) {
    ripht_native_object *object = ripht_native_object_from(std);
    void *state = object->state;

    object->state = NULL;
    if (state != NULL) {
        ripht_native_state_drop(state);
    }
    zend_object_std_dtor(std);
    ripht_bailout_resume();
}

/* The state slot of `$this` in the active call when it is a native object, or
 * NULL. */
void **ripht_native_this_state(zend_execute_data *execute_data) {
    if (Z_TYPE(execute_data->This) != IS_OBJECT
        || Z_OBJ(execute_data->This)->handlers != &ripht_native_object_handlers) {
        return NULL;
    }

    return &ripht_native_object_from(Z_OBJ(execute_data->This))->state;
}

/* The name of the class declaring the active method, or NULL for a function. */
const char *ripht_call_scope_name(zend_execute_data *execute_data, size_t *len) {
    zend_class_entry *scope = execute_data->func->common.scope;

    if (scope == NULL) {
        return NULL;
    }
    *len = ZSTR_LEN(scope->name);

    return ZSTR_VAL(scope->name);
}

/* Registers the configured classes as final internal classes with no dynamic
 * properties and no serialization. An instantiable class creates
 * `ripht_native_object`s, which refuse `clone` (no `clone_obj`). Any other
 * class holds only static methods: it is also abstract, so `new` fails while
 * static calls work (the pairing is legal for internal classes).
 *
 * A name already in the class table stops registration:
 * `zend_register_internal_class_ex` (Zend/zend_API.c
 * `do_register_internal_class`) stores with `zend_hash_update_ptr`, so
 * registering it would silently replace a core or extension class. The table
 * holds what registered before this MINIT: the core and every statically built
 * extension, since Ripht's module is the additional module registered last. A
 * Zend extension or `dl()` that declares a class afterwards is not covered.
 * Rust rejects names repeated inside the table before startup, and this check
 * would catch them too. */
static void ripht_register_pending_classes(void) {
    size_t count = 0;
    const ripht_class_def *defs = ripht_pending_classes(&count);

    memcpy(&ripht_native_object_handlers, zend_get_std_object_handlers(), sizeof(zend_object_handlers));
    ripht_native_object_handlers.offset = offsetof(ripht_native_object, std);
    ripht_native_object_handlers.free_obj = ripht_native_object_free;
    ripht_native_object_handlers.clone_obj = NULL;

    for (size_t i = 0; i < count; i++) {
        if (zend_hash_str_find_ptr_lc(CG(class_table), defs[i].name, defs[i].name_len) != NULL) {
            ripht_class_refused = i + 1;
            return;
        }

        zend_class_entry ce;
        INIT_CLASS_ENTRY_EX(ce, defs[i].name, defs[i].name_len, defs[i].methods);
        zend_class_entry *registered = zend_register_internal_class_ex(&ce, NULL);
        registered->ce_flags |= ZEND_ACC_FINAL
            | ZEND_ACC_NO_DYNAMIC_PROPERTIES
            | ZEND_ACC_NOT_SERIALIZABLE;
        if (defs[i].instantiable) {
            registered->create_object = ripht_native_object_create;
        } else {
            registered->ce_flags |= ZEND_ACC_EXPLICIT_ABSTRACT_CLASS;
        }
    }
}

/* Owned natives: functions whose handler is a Rust closure. Every one shares
 * `ripht_owned_trampoline` as its `zif_handler` and finds its closure in the
 * `reserved[]` slot of its own `zend_internal_function`.
 *
 * The slot index comes from `zend_get_resource_handle` (Zend/zend_extensions.c),
 * which hands out ZEND_MAX_RESERVED_RESOURCES indices per process and -1 after
 * that. It is taken in MINIT, and only when Rust asked for it before
 * `php_module_startup`, so a host without owned natives leaves every slot to
 * the Zend extensions that start after module MINITs (`main/main.c`
 * `zend_startup_extensions`). */
static int ripht_native_slot_wanted = 0;
static int ripht_native_slot = -1;

void ripht_native_slot_request(int wanted) {
    ripht_native_slot_wanted = wanted;
}

/* The slot index, or -1 when none was requested or none was free. */
int ripht_native_slot_index(void) {
    return ripht_native_slot;
}

/* Rust's dispatcher (`src/sapi/native/owned.rs`); `closure` is NULL for a
 * function whose slot was never written. */
void ripht_owned_dispatch(const void *closure, zend_execute_data *execute_data, zval *return_value);

/* The `zif_handler` of every owned native: a load of `EX(func)` and one of the
 * slot, then Rust, then the bailout a throw latched while Rust ran. The index
 * is -1 only when no raw or owned native is configured or startup refused them, so a
 * registered owned native never takes either guard's false branch. */
ZEND_NAMED_FUNCTION(ripht_owned_trampoline) {
    const void *closure = NULL;

    if (execute_data != NULL && ripht_native_slot >= 0) {
        closure = execute_data->func->internal_function.reserved[ripht_native_slot];
    }

    ripht_owned_dispatch(closure, execute_data, return_value);
    ripht_bailout_resume();
}

/* Returns the trampoline through the header's `zif_handler` type. On MSVC,
 * `ZEND_NAMED_FUNCTION` is `__vectorcall`, so Rust cannot name its decorated
 * symbol or declare its calling convention directly. */
zif_handler ripht_owned_trampoline_handler(void) {
    return ripht_owned_trampoline;
}

/* A raw native's Rust handler (`native::Callback`), stored in the slot. */
typedef void (*ripht_raw_handler)(zend_execute_data *execute_data, zval *return_value);

/* The `zif_handler` of every raw native: the Rust handler from the slot, then
 * the bailout a fatal error latched while it ran. Re-raising here, after the
 * handler returned, keeps PHP's `longjmp` off every Rust frame: on MSVC a
 * `longjmp` unwinds the frames it crosses. */
ZEND_NAMED_FUNCTION(ripht_raw_trampoline) {
    ripht_raw_handler handler = NULL;

    if (execute_data != NULL && ripht_native_slot >= 0) {
        handler = (ripht_raw_handler) execute_data->func->internal_function.reserved[ripht_native_slot];
    }

    if (handler == NULL) {
        zend_throw_error(NULL, "Native function %s is not bound",
            execute_data != NULL ? ZSTR_VAL(execute_data->func->common.function_name) : "");
        return;
    }

    handler(execute_data, return_value);
    ripht_bailout_resume();
}

zif_handler ripht_raw_trampoline_handler(void) {
    return ripht_raw_trampoline;
}

/* Writes `closure` into the slot of the function named `name` (`len` bytes,
 * ASCII case-insensitive), a method of the class `class_name` when that is not
 * NULL. Returns 1 when written, 0 when PHP has no such function or class
 * (`disable_functions` removed it, or the class was refused), and -1 when no
 * slot was taken or the name belongs to a function that is not an owned
 * native.
 *
 * Called from `ripht_post_startup` below. It cannot run in MINIT:
 * `sapi_module.additional_functions` register after module MINITs
 * (`main/main.c`, `zend_register_functions` after `zend_startup_modules`), and
 * `zend_register_functions` zeroes `reserved[]` as it builds each function
 * (Zend/zend_API.c). `CG(function_table)` holds pointers to the persistent
 * `zend_internal_function`s themselves, and no later startup step copies
 * them. */
static int ripht_bind_slot(
    const char *class_name, size_t class_len, const char *name, size_t len,
    zif_handler trampoline, void *value
) {
    if (ripht_native_slot < 0) {
        return -1;
    }

    HashTable *functions = CG(function_table);

    if (class_name != NULL) {
        zend_class_entry *ce = zend_hash_str_find_ptr_lc(CG(class_table), class_name, class_len);

        if (ce == NULL) {
            return 0;
        }
        functions = &ce->function_table;
    }

    zend_function *function = zend_hash_str_find_ptr_lc(functions, name, len);

    if (function == NULL) {
        return 0;
    }

    if (function->type != ZEND_INTERNAL_FUNCTION
        || function->internal_function.handler != trampoline) {
        return -1;
    }

    function->internal_function.reserved[ripht_native_slot] = value;

    return 1;
}

int ripht_bind_owned_function(
    const char *class_name, size_t class_len, const char *name, size_t len, void *closure
) {
    return ripht_bind_slot(class_name, class_len, name, len, ripht_owned_trampoline, closure);
}

/* As `ripht_bind_owned_function`, for a raw native's Rust handler. */
int ripht_bind_raw_function(
    const char *class_name, size_t class_len, const char *name, size_t len, ripht_raw_handler handler
) {
    return ripht_bind_slot(class_name, class_len, name, len, ripht_raw_trampoline, (void *) handler);
}

/* Rust's binder (`src/sapi/native/owned.rs`): calls
 * `ripht_bind_owned_function` for every configured owned native. */
int ripht_bind_owned_natives(void);

/* Rust (`src/sapi/mod.rs`): 0 when startup must refuse an INI entry PHP
 * couldn't read. */
int ripht_startup_ini_accepted(void);

/* The `zend_post_startup_cb` this module replaced. */
static zend_result (*ripht_previous_post_startup)(void) = NULL;

/* The last step of `php_module_startup` before a preload script runs. Opcache
 * preloads from the same callback chain: `accel_startup`, a Zend extension
 * starting after module MINITs, saves this callback and installs
 * `accel_post_startup`, which calls the saved one before
 * `accel_finish_startup` preloads (ext/opcache/ZendAccelerator.c). So:
 *
 * - An INI entry PHP couldn't read fails startup here, since the entries PHP
 *   lost with it, such as `disable_functions`, would not bind the script.
 * - The owned natives are bound here, after `additional_functions` registered
 *   and `disable_functions` ran (`main/main.c`), so a first-class callable a
 *   preload script creates copies a bound `reserved[]`. */
static zend_result ripht_post_startup(void) {
    if (!ripht_startup_ini_accepted()) {
        return FAILURE;
    }

    if (ripht_previous_post_startup != NULL) {
        zend_result (*previous)(void) = ripht_previous_post_startup;

        ripht_previous_post_startup = NULL;
        if (previous() != SUCCESS) {
            return FAILURE;
        }
    }

    return ripht_bind_owned_natives() ? SUCCESS : FAILURE;
}

#if PHP_VERSION_ID < 80500
/* OPcache before 8.5 starts only under SAPI names on a fixed list, which
 * `embed` is not on (`accel_find_sapi`, ext/opcache/ZendAccelerator.c). Its
 * startup runs under "fastcgi", a listed name that, like `embed`, leaves
 * `opcache.huge_code_pages` off there. `PHP_SAPI` and the `php-embed.ini`
 * lookup are settled before Zend extensions start, and every other reader
 * runs after the name is restored (`main/main.c`). */
static startup_func_t ripht_opcache_startup = NULL;

static int ripht_opcache_startup_as_listed_sapi(zend_extension *extension) {
    char *name = sapi_module.name;

    sapi_module.name = (char *) "fastcgi";
    int result = ripht_opcache_startup(extension);
    sapi_module.name = name;

    return result;
}

/* Zend extensions are registered before module MINITs and start after them
 * (`zend_startup_extensions`). Other SAPI names keep OPcache's own rules. */
static void ripht_wrap_opcache_startup(void) {
    if (strcmp(sapi_module.name, "embed") != 0) {
        return;
    }

    for (zend_llist_element *element = zend_extensions.head; element != NULL; element = element->next) {
        zend_extension *extension = (zend_extension *) element->data;

        if (strcmp(extension->name, "Zend OPcache") == 0 && extension->startup != NULL) {
            ripht_opcache_startup = extension->startup;
            extension->startup = ripht_opcache_startup_as_listed_sapi;
            return;
        }
    }
}
#endif

/* Proof that MINIT ran. Rust asserts on this after `php_module_startup`
 * returns, which converts "the module was silently never registered" -- the
 * failure mode with no symptom -- into a loud one. */
static int ripht_minit_calls = 0;

static PHP_MINIT_FUNCTION(ripht) {
    (void) type;
    (void) module_number;
    ripht_minit_calls += 1;
    ripht_sapi_publish_php_binary();
    ripht_sapi_watch_timeout();
    ripht_install_fatal_response_status();
#if PHP_VERSION_ID < 80500
    ripht_wrap_opcache_startup();
#endif
    /* The only window in which `zend_observer_fcall_register` is legal. Whether
     * it actually registers depends on a capability the host set before
     * `php_module_startup`; declining is silent here and reported to Rust
     * afterwards. */
    ripht_tracer_minit();
    ripht_compile_transform_minit();
    /* A refused class is recorded, not returned as FAILURE: that would end the
     * process (see below), and a name collision is the host's error to report. */
    ripht_register_pending_classes();
    /* The host's hook runs after the classes, so it sees its own classes
     * registered. It is skipped when a class was refused: startup is failing
     * and the engine is about to shut down. */
    ripht_startup_hook_fn hook = ripht_startup_hook();
    if (hook != NULL && ripht_class_refused == 0) {
        hook();
    }
    /* The index is process-wide and enters the system id, which freezes when
     * module startup ends (`zend_finalize_system_id`), so it is taken here,
     * after the hook, which may claim slots of its own. -1 is recorded, not
     * returned as FAILURE: Rust refuses startup with
     * `SapiError::NativeSlotUnavailable`. */
    if (ripht_native_slot_wanted) {
        ripht_native_slot = zend_get_resource_handle("ripht");
    }
    ripht_previous_post_startup = zend_post_startup_cb;
    zend_post_startup_cb = ripht_post_startup;
    /* Returning FAILURE here kills the process. `zend_startup_module_ex`
     * (Zend/zend_API.c) answers it with `zend_error_noreturn(E_CORE_ERROR, ...)`,
     * and `zend_startup_modules` runs from `php_module_startup` under no
     * `zend_try` — Rust calls `php_module_startup` with no bailout target
     * installed either — so `_zend_bailout` (Zend/zend.c) takes its
     * `!EG(bailout)` branch and calls `exit(-1)`. The stdio resource type is a
     * required cleanup primitive, so its registration failure is fatal. The
     * optional tracer records refusal in a static and reports SUCCESS; Rust
     * reads that static after `php_module_startup` returns. */
    return SUCCESS;
}

static PHP_MSHUTDOWN_FUNCTION(ripht) {
    (void) type;
    (void) module_number;
    /* Where the tracer's arenas are released. Also reached on the engine's
     * error paths: a startup failure after `php_module_startup` succeeds runs
     * `php_module_shutdown`, not a teardown that assumes startup failed. */
    ripht_tracer_mshutdown();
    ripht_restore_fatal_response_status();
    return SUCCESS;
}

static PHP_RINIT_FUNCTION(ripht) {
    (void) type;
    (void) module_number;
    ripht_cli_register_request_constants();
    return SUCCESS;
}

/* `functions` is deliberately NULL. Native functions arrive through
 * `sapi_module.additional_functions`; registering them here would change their
 * registration order and module attribution. */
static zend_module_entry ripht_module = {
    STANDARD_MODULE_HEADER,
    "ripht",
    NULL,
    PHP_MINIT(ripht),
    PHP_MSHUTDOWN(ripht),
    PHP_RINIT(ripht),
    NULL,
    NULL,
    RIPHT_VERSION,
    STANDARD_MODULE_PROPERTIES,
};

zend_module_entry *ripht_sapi_module_entry(void) {
    return &ripht_module;
}

int ripht_sapi_minit_calls(void) {
    return ripht_minit_calls;
}

size_t ripht_native_class_refused(void) {
    return ripht_class_refused;
}

/* Whether `CG(class_table)` holds a class named `name` (`len` bytes, ASCII
 * case-insensitive, no leading `\`). The compiler's table is live from module
 * startup on, unlike `EG(class_table)`, which `init_executor` assigns only when
 * the first request starts, so this is safe inside a host startup hook. */
int ripht_class_declared(const char *name, size_t len) {
    return zend_hash_str_find_ptr_lc(CG(class_table), name, len) != NULL;
}
