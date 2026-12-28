/* Ripht's per-function tracer.
 *
 * Measured engine behavior that shapes lines here:
 *
 *   A function is *declined* by returning `{NULL, NULL}` from the init handler,
 *   which the engine caches for the rest of the request. Installing real
 *   handlers and testing a flag inside them costs roughly 25 times as much for
 *   the same nothing, because the engine has already paid full dispatch by the
 *   time the handler runs. Every gate in this file is therefore in `rt_init`.
 *
 *   The init handler runs once per distinct function *per request*, and
 *   allocating in it is the single largest cost increment (measured). Nothing on
 *   that path allocates: patterns are parsed at set time into fixed segments and
 *   compared against the engine's own `zend_string` bytes in place.
 *
 *   Functions are keyed by class and name. A bare name merges the "get" of
 *   every class into one entry, and a closure's `zend_function` is freed with
 *   the closure, so another closure can take its address.
 *
 *   Names are copied inside the request. `php_request_shutdown` frees the
 *   op_arrays of non-cached functions, so reading `common.scope` at report time
 *   dereferences freed memory.
 */

#include <main/php.h>
#include <Zend/zend_extensions.h>
#include <Zend/zend_fibers.h>
#include <Zend/zend_hrtime.h>
#include <Zend/zend_observer.h>

#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "ripht_tracer.h"

#define RT_MAX_PATTERNS RIPHT_TRACE_MAX_PATTERNS
#define RT_SEGMENT_CAP RIPHT_TRACE_SEGMENT_CAPACITY
#define RT_NAME_SLOTS 8192
/* Bytes reserved per interned name. A realistic one --
 * `App\Persistence\Query\Builder::where` -- is around 40, so a smaller
 * budget would make the arena fill before the slot table and cap names at a
 * number nobody declared. Sized so slots are the binding constraint. */
#define RT_NAME_BYTES 64
#define RT_NAME_ARENA (RT_NAME_SLOTS * RT_NAME_BYTES)
/* RT_MAX_NODES arrives as a -D from build.rs, which is also where the Rust
 * surface gets it. One definition, so the two cannot disagree about whether a
 * given trace is complete. */
#ifndef RT_MAX_NODES
#error "RT_MAX_NODES must be defined by the build script"
#endif
#define RT_MAX_DEPTH 512
#define RT_TYPE_SLOTS RIPHT_TRACE_TYPE_SLOTS
#define RT_TYPE_CLASSES RIPHT_TRACE_TYPE_CLASSES
/* Distinct classes one session names, and the bytes reserved per name. */
#define RT_CLASS_SLOTS 1024
#define RT_CLASS_BYTES 64

/* ---- capability ---------------------------------------------------------- */

/* Written before `php_module_startup`; read by MINIT from inside it. */
static int rt_capability = 0;

/* Written by MINIT; read by Rust after `php_module_startup` returns. */
static int rt_registered = 0;

/* Index of the `reserved[]` slot that holds a Fiber context's state. */
static int rt_fiber_slot = -1;

/* ---- clock ---------------------------------------------------------------
 *
 * CLOCK_MONOTONIC_RAW, not CLOCK_MONOTONIC: the latter is NTP-slewed, and a
 * slew mid-request shows up as a per-call timing that never happened.
 *
 * Windows has no clock_gettime. The engine's own `zend_hrtime` reads
 * QueryPerformanceCounter there, which is monotonic and never slewed; its scale
 * is set by `zend_startup_hrtime` during engine startup, before any request
 * this tracer can observe.
 */
#ifdef PHP_WIN32
static uint64_t rt_now_ns(void) {
    return (uint64_t) zend_hrtime();
}
#else
static uint64_t rt_now_ns(void) {
    /* Zero-initialized because the fields are read unconditionally below. The
     * call cannot fail here — the only documented errors are an invalid clock
     * id and an unwritable buffer, and both are fixed at compile time — but a
     * failure that left `ts` indeterminate would be undefined behavior rather
     * than a wrong duration, so the initializer is not optional. */
    struct timespec ts = {0};

    (void) clock_gettime(CLOCK_MONOTONIC_RAW, &ts);

    return (uint64_t) ts.tv_sec * 1000000000ULL + (uint64_t) ts.tv_nsec;
}
#endif

/* Wall clock, read once per session beside its monotonic start so a consumer
 * can place the session's offsets in real time. */
static uint64_t rt_unix_now_ns(void) {
    struct timespec ts = {0};

    if (timespec_get(&ts, TIME_UTC) != TIME_UTC) {
        return 0;
    }
    return (uint64_t) ts.tv_sec * 1000000000ULL + (uint64_t) ts.tv_nsec;
}

/* ---- patterns ------------------------------------------------------------ */

typedef struct {
    char scope[RT_SEGMENT_CAP];
    char method[RT_SEGMENT_CAP];
    uint8_t has_scope;
    uint8_t has_method;
    uint8_t scope_wild;
    uint8_t method_wild;
    uint8_t bare; /* no "::" -- match scope-or-function, not both */
} rt_pattern;

static rt_pattern rt_include[RT_MAX_PATTERNS];
static rt_pattern rt_exclude[RT_MAX_PATTERNS];
static int rt_include_count = 0;
static int rt_exclude_count = 0;
static int rt_enabled = 0;
static int rt_capture_types = 0;

/* Consumes a single trailing `*`. Returns 0 if the segment does not fit, so an
 * over-long pattern is refused rather than truncated into something broader. */
static int rt_parse_segment(const char *text, size_t len, char *out, uint8_t *wild) {
    *wild = 0;
    if (len > 0 && text[len - 1] == '*') {
        *wild = 1;
        len--;
    }
    if (len >= RT_SEGMENT_CAP) {
        return 0;
    }
    memcpy(out, text, len);
    out[len] = '\0';
    return 1;
}

static int rt_parse_pattern(const char *text, rt_pattern *out) {
    const char *sep = strstr(text, "::");

    memset(out, 0, sizeof(*out));
    if (sep == NULL) {
        out->bare = 1;
        out->has_scope = 1;
        return rt_parse_segment(text, strlen(text), out->scope, &out->scope_wild);
    }
    out->has_scope = (sep != text);
    out->has_method = (sep[2] != '\0');
    if (out->has_scope
        && !rt_parse_segment(text, (size_t) (sep - text), out->scope, &out->scope_wild)) {
        return 0;
    }
    if (out->has_method
        && !rt_parse_segment(sep + 2, strlen(sep + 2), out->method, &out->method_wild)) {
        return 0;
    }
    return 1;
}

static int rt_segment_match(const char *pattern, uint8_t wild, const char *value,
                            size_t value_len) {
    size_t pattern_len = strlen(pattern);

    if (wild) {
        return value_len >= pattern_len && memcmp(value, pattern, pattern_len) == 0;
    }
    return value_len == pattern_len && memcmp(value, pattern, pattern_len) == 0;
}

static int rt_pattern_match(const rt_pattern *pattern, const char *scope, size_t scope_len,
                            const char *method, size_t method_len) {
    if (pattern->bare) {
        /* Written without `::`, so it addresses whatever names the function:
         * the class for a method, the function itself otherwise. */
        if (scope != NULL) {
            return rt_segment_match(pattern->scope, pattern->scope_wild, scope, scope_len);
        }
        return rt_segment_match(pattern->scope, pattern->scope_wild, method, method_len);
    }
    if (pattern->has_scope) {
        if (scope == NULL
            || !rt_segment_match(pattern->scope, pattern->scope_wild, scope, scope_len)) {
            return 0;
        }
    } else if (scope != NULL) {
        /* "::method" addresses a plain function, not any method of any class. */
        return 0;
    }
    if (pattern->has_method) {
        if (!rt_segment_match(pattern->method, pattern->method_wild, method, method_len)) {
            return 0;
        }
    }
    return 1;
}

/* Exclude wins, and an empty include list selects nothing. Selecting everything
 * by default would make the first run against a real application produce a
 * 46,000-node tree, which is not a usable default. */
int ripht_tracer_selects(const char *scope, size_t scope_len, const char *method,
                         size_t method_len) {
    int i;

    if (method == NULL) {
        return 0;
    }
    for (i = 0; i < rt_exclude_count; i++) {
        if (rt_pattern_match(&rt_exclude[i], scope, scope_len, method, method_len)) {
            return 0;
        }
    }
    for (i = 0; i < rt_include_count; i++) {
        if (rt_pattern_match(&rt_include[i], scope, scope_len, method, method_len)) {
            return 1;
        }
    }
    return 0;
}

int ripht_tracer_add_pattern(int kind, const char *text) {
    rt_pattern parsed;

    if (text == NULL || *text == '\0' || !rt_parse_pattern(text, &parsed)) {
        return RIPHT_TRACE_PATTERN_MALFORMED;
    }
    if (kind == RIPHT_TRACE_INCLUDE) {
        if (rt_include_count >= RT_MAX_PATTERNS) {
            return RIPHT_TRACE_PATTERN_FULL;
        }
        rt_include[rt_include_count++] = parsed;
    } else {
        if (rt_exclude_count >= RT_MAX_PATTERNS) {
            return RIPHT_TRACE_PATTERN_FULL;
        }
        rt_exclude[rt_exclude_count++] = parsed;
    }
    return RIPHT_TRACE_PATTERN_ADDED;
}

void ripht_tracer_clear_patterns(void) {
    rt_include_count = 0;
    rt_exclude_count = 0;
    rt_capture_types = 0;
}

void ripht_tracer_set_capture_types(int enabled) {
    rt_capture_types = (enabled != 0);
}

void ripht_tracer_set_enabled(int enabled) {
    rt_enabled = (enabled != 0);
}

/* ---- trace sessions ------------------------------------------------------
 *
 * A normal Ripht execution maps PHP's one request onto one trace session. A
 * host that serves several requests inside one PHP execution, each on its own
 * Fiber, does not: several request trees are alive at once. The observer
 * therefore never owns a process-wide tree. A host starts a session on a root
 * Fiber, and a newly-created child Fiber inherits that session from the Fiber
 * that created it.
 *
 * Fiber depth storage is allocated when a Fiber binds to a live session, never
 * from a function observer callback. An inactive Fiber therefore carries
 * identity only. A bound Fiber either owns both fixed-size depth arrays or
 * records every selected callback as dropped when that allocation failed;
 * neither path reallocates in `rt_begin`.
 */
typedef struct {
    zend_ulong hash;
    uint32_t name; /* index into the session's name table */
    uint8_t used;
} rt_name_slot;

/* A class the session's type profile names, keyed by its name: a class entry's
 * address can be reused once its class is freed, and a session can outlive
 * one. `used` marks a filled slot; the name is compared byte for byte. */
typedef struct {
    zend_ulong hash;
    uint16_t index;
    uint8_t used;
} rt_class_slot;

#ifdef RIPHT_TRACER_TEST_HOOKS
/* Test builds can lower the name ceiling to reach exhaustion without declaring
 * thousands of functions. Production always uses the full session capacity. */
static uint32_t rt_name_limit = RT_NAME_SLOTS;
#endif

typedef struct rt_trace_session rt_trace_session;

/* A Fiber owns the frames it entered. A Fiber can suspend mid-call while
 * another runs, so one process-global stack would make the second Fiber's
 * calls children of the first one's suspended frame. A Fiber belongs to at
 * most one live trace session; sibling request Fibers stay unbound until their
 * own host callback starts one.
 *
 * State is structural: no session and no arrays is unbound; a session and both
 * arrays is recording; a session and two NULL arrays is failed storage. */
typedef struct rt_fiber_state {
    uint32_t id; /* stable while this Fiber is alive */
    /* One entry per entered frame, holding its node index or -1 when it could
     * not be recorded. The sentinel makes each end an exact pop. */
    int32_t *stack;
    /* Nearest recorded ancestor at each stack level. An unrecorded frame
     * forwards its ancestor so the recorded tree remains contiguous. */
    int32_t *ancestor;
    int32_t top;
    /* Frames past the depth cap have no stack slot; their ends are absorbed
     * here rather than popping a frame that belongs to this Fiber. */
    uint32_t overflow;
    rt_trace_session *session;
    struct rt_fiber_state *previous;
    struct rt_fiber_state *next;
} rt_fiber_state;

struct rt_trace_session {
    uint64_t id;
    uint64_t started_ns;
    uint64_t started_unix_ns;
    int finished;
    rt_name_slot *names;
    ripht_trace_name *name_table;
    char *name_arena;
    ripht_trace_node *nodes;
    uint32_t node_capacity;
    uint32_t name_capacity;
    uint32_t name_slots;
    uint32_t arena_capacity;
    uint32_t name_count;
    uint32_t arena_used;
    int32_t node_count;
    uint64_t calls;
    uint64_t dropped;
    uint64_t unbalanced;
    /* Type capture, allocated only when armed at session begin. */
    uint16_t *type_kinds;
    uint16_t *type_classes;
    rt_class_slot *class_slots;
    ripht_trace_name *class_table;
    char *class_arena;
    uint32_t class_count;
    uint32_t class_arena_used;
    struct rt_trace_session *next;
};

static rt_fiber_state rt_main_fiber;
/* Every live Fiber's state but the main one's. */
static rt_fiber_state *rt_fibers = NULL;
/* NULL means an observer callback named an unknown non-main Fiber. Recording
 * that Fiber as the main one would fabricate parentage, so calls are dropped
 * until the next known switch instead. */
static rt_fiber_state *rt_active_fiber = &rt_main_fiber;
static rt_trace_session *rt_sessions = NULL;
static uint64_t rt_next_session = 1;
static uint32_t rt_next_fiber = 2;

#ifdef RIPHT_TRACER_TEST_HOOKS
/* Private instrumentation compiled only for native allocation fixtures. */
static uint64_t rt_test_storage_allocations = 0;
static uint64_t rt_test_storage_releases = 0;
static uint64_t rt_test_storage_bind_failures = 0;
static uint64_t rt_test_storage_live_blocks = 0;
static uint32_t rt_test_fail_storage_stage = 0;
#endif

static void rt_fiber_reset(rt_fiber_state *state) {
    state->top = -1;
    state->overflow = 0;
}

static void rt_fiber_finalize(rt_fiber_state *state, rt_trace_session *session,
                              uint64_t now) {
    while (state->top >= 0) {
        int32_t index = state->stack[state->top--];

        if (index >= 0) {
            session->nodes[index].elapsed_ns = now - session->nodes[index].elapsed_ns;
        }
    }
    state->overflow = 0;
}

static void rt_fiber_release(rt_fiber_state *state) {
#ifdef RIPHT_TRACER_TEST_HOOKS
    int complete = state->stack != NULL && state->ancestor != NULL;
#endif

    if (state->stack != NULL) {
        free(state->stack);
#ifdef RIPHT_TRACER_TEST_HOOKS
        rt_test_storage_live_blocks--;
#endif
    }
    if (state->ancestor != NULL) {
        free(state->ancestor);
#ifdef RIPHT_TRACER_TEST_HOOKS
        rt_test_storage_live_blocks--;
#endif
    }
    state->stack = NULL;
    state->ancestor = NULL;
#ifdef RIPHT_TRACER_TEST_HOOKS
    if (complete) {
        rt_test_storage_releases++;
    }
#endif
}

static void *rt_fiber_storage_allocate(size_t count, size_t size,
                                       uint32_t stage) {
    void *storage;

#ifdef RIPHT_TRACER_TEST_HOOKS
    if (rt_test_fail_storage_stage == stage) {
        rt_test_fail_storage_stage = 0;
        return NULL;
    }
#else
    (void) stage;
#endif
    storage = calloc(count, size);
#ifdef RIPHT_TRACER_TEST_HOOKS
    if (storage != NULL) {
        rt_test_storage_live_blocks++;
    }
#endif
    return storage;
}

static int rt_fiber_bind(rt_fiber_state *state, rt_trace_session *session) {
    if (state == NULL || session == NULL || state->session != NULL
        || state->stack != NULL || state->ancestor != NULL) {
        return 0;
    }

    state->stack = rt_fiber_storage_allocate(
        RT_MAX_DEPTH, sizeof(*state->stack), 1);
    state->ancestor = rt_fiber_storage_allocate(
        RT_MAX_DEPTH, sizeof(*state->ancestor), 2);
    if (state->stack == NULL || state->ancestor == NULL) {
        rt_fiber_release(state);
        rt_fiber_reset(state);
        /* Binding still succeeds: the session pointer keeps callback loss
         * attributable to this session and remains valid until unbind. */
        state->session = session;
#ifdef RIPHT_TRACER_TEST_HOOKS
        rt_test_storage_bind_failures++;
#endif
        return 1;
    }

    state->session = session;
    rt_fiber_reset(state);
#ifdef RIPHT_TRACER_TEST_HOOKS
    rt_test_storage_allocations++;
#endif
    return 1;
}

static void rt_fiber_unbind(rt_fiber_state *state, uint64_t now) {
    if (state->session != NULL) {
        rt_fiber_finalize(state, state->session, now);
    }
    state->session = NULL;
    rt_fiber_reset(state);
    rt_fiber_release(state);
}

static rt_fiber_state *rt_fiber_add(zend_fiber_context *context) {
    rt_fiber_state *state = context->reserved[rt_fiber_slot];

    if (state != NULL) {
        return state;
    }
    state = calloc(1, sizeof(*state));
    if (state == NULL) {
        return NULL;
    }
    state->id = rt_next_fiber++;
    if (state->id == 0) {
        state->id = rt_next_fiber++;
    }
    rt_fiber_reset(state);
    state->next = rt_fibers;
    if (rt_fibers != NULL) {
        rt_fibers->previous = state;
    }
    rt_fibers = state;
    context->reserved[rt_fiber_slot] = state;
    return state;
}

static rt_fiber_state *rt_fiber_for(zend_fiber_context *context) {
    /* The request's main Fiber has no observer init callback. Every other
     * Fiber must have registered itself first; falling back would cross-nest
     * a failed allocation or an unknown engine context into the main tree.
     * PHP zeroes a context's `reserved[]` (`zend_fiber_object_create`). */
    if (context == NULL || context == EG(main_fiber_context)) {
        return &rt_main_fiber;
    }
    return context->reserved[rt_fiber_slot];
}

static void rt_fiber_init(zend_fiber_context *initializing) {
    rt_fiber_state *state = rt_fiber_add(initializing);

    /* Zend notifies while the creating Fiber is still active, making this the
     * only point at which a child can inherit the request session without any
     * host-specific knowledge. A sibling created from the unbound main Fiber
     * deliberately receives NULL. */
    if (state != NULL && rt_active_fiber != NULL
        && rt_active_fiber->session != NULL) {
        (void) rt_fiber_bind(state, rt_active_fiber->session);
    }
}

static void rt_fiber_switch(zend_fiber_context *from, zend_fiber_context *to) {
    (void) from;
    rt_active_fiber = rt_fiber_for(to);
}

static void rt_fiber_destroy(zend_fiber_context *destroying) {
    rt_fiber_state *state = destroying->reserved[rt_fiber_slot];

    if (state == NULL) {
        return;
    }
    destroying->reserved[rt_fiber_slot] = NULL;
    if (state->previous != NULL) {
        state->previous->next = state->next;
    } else {
        rt_fibers = state->next;
    }
    if (state->next != NULL) {
        state->next->previous = state->previous;
    }
    if (rt_active_fiber == state) {
        rt_active_fiber = &rt_main_fiber;
    }
    rt_fiber_unbind(state, rt_now_ns());
    free(state);
}

static rt_trace_session *rt_session_find(uint64_t id) {
    rt_trace_session *session;

    for (session = rt_sessions; session != NULL; session = session->next) {
        if (session->id == id) {
            return session;
        }
    }
    return NULL;
}

static void rt_session_free(rt_trace_session *session) {
    free(session->names);
    free(session->name_table);
    free(session->name_arena);
    free(session->nodes);
    free(session->type_kinds);
    free(session->type_classes);
    free(session->class_slots);
    free(session->class_table);
    free(session->class_arena);
    free(session);
}

/* Whether `stored`, as long as `Class::method` or `function`, spells it. */
static int rt_name_equals(const char *stored, const zend_string *scope,
                          const zend_string *method) {
    if (scope != NULL) {
        if (memcmp(stored, ZSTR_VAL(scope), ZSTR_LEN(scope)) != 0
            || memcmp(stored + ZSTR_LEN(scope), "::", 2) != 0) {
            return 0;
        }
        stored += ZSTR_LEN(scope) + 2;
    }
    return memcmp(stored, ZSTR_VAL(method), ZSTR_LEN(method)) == 0;
}

/* The function's index in the session's name table, where its first call copies
 * `Class::method`, or -1 when the table or the arena is full. */
static int32_t rt_intern(rt_trace_session *session, const zend_function *func) {
    zend_string *scope = func->common.scope != NULL ? func->common.scope->name : NULL;
    zend_string *method = func->common.function_name;
    zend_ulong hash = zend_string_hash_val(method)
                      + (scope != NULL ? 31 * zend_string_hash_val(scope) : 0);
    size_t need = ZSTR_LEN(method) + (scope != NULL ? ZSTR_LEN(scope) + 2 : 0);
    size_t probe;

    for (probe = 0; probe < session->name_slots; probe++) {
        rt_name_slot *slot = &session->names[(hash + probe) % session->name_slots];
        char *out;

        if (slot->used) {
            const ripht_trace_name *known = &session->name_table[slot->name];

            if (slot->hash == hash && known->len == need
                && rt_name_equals(session->name_arena + known->offset, scope, method)) {
                return (int32_t) slot->name;
            }
            continue;
        }
        if (
#ifdef RIPHT_TRACER_TEST_HOOKS
            session->name_count >= rt_name_limit ||
#endif
            session->name_count >= session->name_capacity
            || session->arena_used + need > session->arena_capacity) {
            return -1;
        }
        out = session->name_arena + session->arena_used;
        if (scope != NULL) {
            memcpy(out, ZSTR_VAL(scope), ZSTR_LEN(scope));
            memcpy(out + ZSTR_LEN(scope), "::", 2);
            out += ZSTR_LEN(scope) + 2;
        }
        memcpy(out, ZSTR_VAL(method), ZSTR_LEN(method));

        session->name_table[session->name_count].offset = session->arena_used;
        session->name_table[session->name_count].len = (uint32_t) need;
        session->arena_used += (uint32_t) need;

        slot->hash = hash;
        slot->used = 1;
        slot->name = session->name_count;
        return (int32_t) session->name_count++;
    }
    return -1;
}

static void rt_begin(zend_execute_data *execute_data) {
    rt_fiber_state *fiber = rt_active_fiber;
    rt_trace_session *session;
    int32_t name;
    int32_t index = -1;
    int32_t parent;
    ripht_trace_node *node;

    /* An observer init can fail to allocate a Fiber state, and boot code may
     * run outside a host-started trace session. Neither may borrow another
     * Fiber's session just to keep recording. */
    if (fiber == NULL || fiber->session == NULL) {
        return;
    }
    session = fiber->session;
    session->calls++;

    /* A Fiber whose bounded depth storage could not be acquired remains bound
     * to the session. Every selected callback is therefore counted, and every
     * begin records exactly one lost call. */
    if (fiber->stack == NULL || fiber->ancestor == NULL) {
        session->dropped++;
        return;
    }

    /* Past the depth cap there is no stack slot to push, so the frame is
     * tracked in a counter instead and its end is absorbed there. */
    if (fiber->top + 1 >= RT_MAX_DEPTH) {
        fiber->overflow++;
        session->dropped++;
        return;
    }

    /* The nearest recorded ancestor, which is not necessarily the frame
     * directly above: any number of frames between them may have gone
     * unrecorded. */
    parent = fiber->top >= 0 ? fiber->ancestor[fiber->top] : -1;

    if (session->node_count < (int32_t) session->node_capacity) {
        name = rt_intern(session, execute_data->func);
        if (name >= 0) {
            node = &session->nodes[session->node_count];
            node->parent = parent;
            node->name = name;
            /* Depth counts recorded frames, so it stays exactly one below the
             * parent's. Using the stack level would count unrecorded frames
             * too and break `depth == parent.depth + 1`. */
            node->depth = parent >= 0 ? session->nodes[parent].depth + 1 : 0;
            node->fiber = fiber->id;
            node->elapsed_ns = rt_now_ns(); /* start; a span after rt_end */
            node->started_ns = node->elapsed_ns - session->started_ns;
            index = session->node_count++;
        }
    }
    if (index < 0) {
        session->dropped++;
    }
    /* Pushed either way. A frame that could not be recorded still occupies a
     * level, and its end still fires. It carries its own ancestor forward so
     * anything nested below still attaches to the recorded tree. */
    fiber->top++;
    fiber->stack[fiber->top] = index;
    fiber->ancestor[fiber->top] = index >= 0 ? index : parent;
}

/* Pops exactly the frame this end belongs to.
 *
 * Exact accounting, not a name comparison. Comparing the top node's interned
 * name against the ending function's is wrong for recursion: a recursive frame
 * whose begin was dropped has the *same* name as the node on top, so the guard
 * would match and close the outer frame early. It would also make every end pay
 * a hash probe -- tens of thousands per request -- on the one path the whole
 * design exists to keep cheap.
 */
static void rt_end(zend_execute_data *execute_data, zval *retval) {
    rt_fiber_state *fiber = rt_active_fiber;
    rt_trace_session *session;
    int32_t index;

    (void) execute_data;
    (void) retval;

    if (fiber == NULL || fiber->session == NULL) {
        return;
    }
    session = fiber->session;
    if (fiber->stack == NULL || fiber->ancestor == NULL) {
        return;
    }
    if (fiber->overflow > 0) {
        fiber->overflow--;
        return;
    }
    if (fiber->top < 0) {
        session->unbalanced++;
        return;
    }
    index = fiber->stack[fiber->top--];
    if (index >= 0) {
        session->nodes[index].elapsed_ns = rt_now_ns() - session->nodes[index].elapsed_ns;
    }
}

/* ---- type capture --------------------------------------------------------
 *
 * Its own handler pair, chosen in `rt_init` only when capture is armed, so a
 * trace without it runs exactly the code above. Types are kept for recorded
 * calls: a call past the node or name capacity has no name index to key them
 * by. */

static int32_t rt_class_intern(rt_trace_session *session, const zend_class_entry *ce) {
    zend_ulong hash = zend_string_hash_val(ce->name);
    size_t index = hash % RT_CLASS_SLOTS;
    size_t probe;

    for (probe = 0; probe < RT_CLASS_SLOTS; probe++) {
        rt_class_slot *slot = &session->class_slots[(index + probe) % RT_CLASS_SLOTS];

        if (slot->used && slot->hash == hash) {
            const ripht_trace_name *known = &session->class_table[slot->index];

            if (known->len == ZSTR_LEN(ce->name)
                && memcmp(session->class_arena + known->offset, ZSTR_VAL(ce->name), known->len)
                       == 0) {
                return slot->index;
            }
            continue;
        }
        if (!slot->used) {
            size_t need = ZSTR_LEN(ce->name);

            if (session->class_count >= RT_CLASS_SLOTS
                || session->class_arena_used + need > RT_CLASS_SLOTS * RT_CLASS_BYTES) {
                return -1;
            }
            memcpy(session->class_arena + session->class_arena_used, ZSTR_VAL(ce->name), need);
            session->class_table[session->class_count].offset = session->class_arena_used;
            session->class_table[session->class_count].len = (uint32_t) need;
            session->class_arena_used += (uint32_t) need;
            slot->hash = hash;
            slot->used = 1;
            slot->index = (uint16_t) session->class_count;
            return (int32_t) session->class_count++;
        }
    }
    return -1;
}

static void rt_type_note(rt_trace_session *session, uint32_t name, uint32_t at, zval *value) {
    size_t entry = (size_t) name * RT_TYPE_SLOTS + at;
    uint16_t *classes;
    uint16_t key;
    int32_t class_index;
    int k;

    ZVAL_DEREF(value);
    if (Z_TYPE_P(value) == IS_UNDEF) {
        return;
    }
    session->type_kinds[entry] |= (uint16_t) (1u << Z_TYPE_P(value));
    if (Z_TYPE_P(value) != IS_OBJECT) {
        return;
    }
    class_index = rt_class_intern(session, Z_OBJCE_P(value));
    if (class_index < 0) {
        session->type_kinds[entry] |= RIPHT_TRACE_TYPE_OVERFLOWED;
        return;
    }
    key = (uint16_t) (class_index + 1);
    classes = &session->type_classes[entry * RT_TYPE_CLASSES];
    for (k = 0; k < RT_TYPE_CLASSES; k++) {
        if (classes[k] == key) {
            return;
        }
        if (classes[k] == 0) {
            classes[k] = key;
            return;
        }
    }
    session->type_kinds[entry] |= RIPHT_TRACE_TYPE_OVERFLOWED;
}

/* Argument `i` of a call, counted from zero. A user function keeps the
 * arguments past its declared parameters after its compiled variables and
 * temporaries, as `func_get_args` reads them. */
static zval *rt_arg(zend_execute_data *execute_data, uint32_t i) {
    const zend_function *func = execute_data->func;

    if (ZEND_USER_CODE(func->type) && i >= func->op_array.num_args) {
        return ZEND_CALL_VAR_NUM(execute_data, func->op_array.last_var + func->op_array.T
                                                   + (i - func->op_array.num_args));
    }
    return ZEND_CALL_ARG(execute_data, i + 1);
}

/* The node index of the frame on top of the active Fiber's stack, or -1. */
static int32_t rt_top_recorded(rt_fiber_state *fiber) {
    if (fiber == NULL || fiber->session == NULL || fiber->session->type_kinds == NULL
        || fiber->stack == NULL || fiber->overflow > 0 || fiber->top < 0) {
        return -1;
    }
    return fiber->stack[fiber->top];
}

static void rt_begin_typed(zend_execute_data *execute_data) {
    rt_fiber_state *fiber = rt_active_fiber;
    int32_t index;
    uint32_t name;
    uint32_t count;
    uint32_t i;

    rt_begin(execute_data);
    index = rt_top_recorded(fiber);
    if (index < 0) {
        return;
    }
    name = (uint32_t) fiber->session->nodes[index].name;
    count = ZEND_CALL_NUM_ARGS(execute_data);
    for (i = 0; i < count; i++) {
        uint32_t at = i < RIPHT_TRACE_TYPE_ARGUMENTS ? i : RIPHT_TRACE_TYPE_ARGUMENTS - 1;
        rt_type_note(fiber->session, name, at, rt_arg(execute_data, i));
    }
}

static void rt_end_typed(zend_execute_data *execute_data, zval *retval) {
    rt_fiber_state *fiber = rt_active_fiber;
    int32_t index = rt_top_recorded(fiber);

    /* A call that throws ends with no return value, and records none. */
    if (index >= 0 && retval != NULL && EG(exception) == NULL) {
        rt_type_note(fiber->session, (uint32_t) fiber->session->nodes[index].name,
                     RIPHT_TRACE_TYPE_ARGUMENTS, retval);
    }
    rt_end(execute_data, retval);
}

/* Runs once per distinct function per request, which is why the match happens
 * here: a selected function pays the pattern scan once, and an unselected one
 * pays it once and is then free for the rest of the request. */
static zend_observer_fcall_handlers rt_init(zend_execute_data *execute_data) {
    zend_observer_fcall_handlers declined = {NULL, NULL};
    zend_observer_fcall_handlers observed = {rt_begin, rt_end};
    zend_observer_fcall_handlers typed = {rt_begin_typed, rt_end_typed};
    const zend_function *func;
    const zend_string *scope;
    const zend_string *method;

    if (!rt_enabled) {
        return declined;
    }
    func = execute_data->func;
    method = func->common.function_name;
    if (method == NULL) {
        return declined; /* file-scope pseudo-main */
    }
    scope = func->common.scope != NULL ? func->common.scope->name : NULL;

    if (!ripht_tracer_selects(scope != NULL ? ZSTR_VAL(scope) : NULL,
                              scope != NULL ? ZSTR_LEN(scope) : 0, ZSTR_VAL(method),
                              ZSTR_LEN(method))) {
        return declined;
    }
    /* A generator ends each resume with the value it yields, and starts each
     * with whatever its parameters hold by then. */
    return rt_capture_types && !(func->common.fn_flags & ZEND_ACC_GENERATOR) ? typed
                                                                             : observed;
}

/* ---- lifecycle ----------------------------------------------------------- */

static void rt_main_fiber_init(void) {
    rt_fiber_reset(&rt_main_fiber);
    rt_main_fiber.id = 1;
    rt_active_fiber = &rt_main_fiber;
}

void ripht_tracer_set_capability(int enabled) {
    rt_capability = (enabled != 0);
}

void ripht_tracer_minit(void) {
    if (!rt_capability) {
        return;
    }
    rt_fiber_slot = zend_get_resource_handle("ripht tracer");
    if (rt_fiber_slot < 0) {
        return;
    }
    rt_main_fiber_init();
    zend_observer_fcall_register(rt_init);
    zend_observer_fiber_init_register(rt_fiber_init);
    zend_observer_fiber_switch_register(rt_fiber_switch);
    zend_observer_fiber_destroy_register(rt_fiber_destroy);
    rt_registered = 1;
}

void ripht_tracer_mshutdown(void) {
    ripht_tracer_reset();
    while (rt_fibers != NULL) {
        rt_fiber_state *state = rt_fibers;

        rt_fibers = state->next;
        rt_fiber_release(state);
        free(state);
    }
    rt_fiber_release(&rt_main_fiber);
    rt_active_fiber = &rt_main_fiber;
    rt_registered = 0;
}

int ripht_tracer_registered(void) {
    return rt_registered;
}

uint64_t ripht_tracer_session_begin_limited(uint32_t max_nodes) {
    /* A host starts a session from inside its native callback, after Zend has
     * switched into that callback's Fiber. Observer switch notifications happen
     * before Zend updates EG(current_fiber_context), so they remain the hot-path
     * source of truth; at this explicit boundary the current context is settled
     * and lets a persistent host attach the root Fiber if an extension omitted
     * its observer init notification. */
    zend_fiber_context *context = EG(current_fiber_context);
    rt_fiber_state *fiber = rt_fiber_for(context);
    rt_trace_session *session;

    if (fiber == NULL) {
        fiber = rt_fiber_add(context);
    }

    rt_active_fiber = fiber;
    if (max_nodes == 0 || max_nodes > RT_MAX_NODES
        || fiber == NULL || fiber->session != NULL) {
        return 0;
    }
    session = calloc(1, sizeof(*session));
    if (session == NULL) {
        return 0;
    }
    session->node_capacity = max_nodes;
    session->name_capacity = max_nodes < RT_NAME_SLOTS ? max_nodes : RT_NAME_SLOTS;
    session->name_slots = session->name_capacity;
    session->arena_capacity = session->name_capacity * RT_NAME_BYTES;
    session->started_ns = rt_now_ns();
    session->started_unix_ns = rt_unix_now_ns();
    session->names = calloc(session->name_slots, sizeof(*session->names));
    session->name_table = calloc(session->name_capacity, sizeof(*session->name_table));
    session->name_arena = calloc(session->arena_capacity, 1);
    session->nodes = calloc(session->node_capacity, sizeof(*session->nodes));
    if (session->names == NULL || session->name_table == NULL
        || session->name_arena == NULL || session->nodes == NULL) {
        rt_session_free(session);
        return 0;
    }
    if (rt_capture_types) {
        session->type_kinds = calloc((size_t) session->name_capacity * RT_TYPE_SLOTS,
                                     sizeof(*session->type_kinds));
        session->type_classes = calloc(
            (size_t) session->name_capacity * RT_TYPE_SLOTS * RT_TYPE_CLASSES,
            sizeof(*session->type_classes));
        session->class_slots = calloc(RT_CLASS_SLOTS, sizeof(*session->class_slots));
        session->class_table = calloc(RT_CLASS_SLOTS, sizeof(*session->class_table));
        session->class_arena = calloc((size_t) RT_CLASS_SLOTS * RT_CLASS_BYTES, 1);
        if (session->type_kinds == NULL || session->type_classes == NULL
            || session->class_slots == NULL || session->class_table == NULL
            || session->class_arena == NULL) {
            rt_session_free(session);
            return 0;
        }
    }

    if (!rt_fiber_bind(fiber, session)) {
        rt_session_free(session);
        return 0;
    }

    session->id = rt_next_session++;
    if (session->id == 0) {
        session->id = rt_next_session++;
    }
    session->next = rt_sessions;
    rt_sessions = session;
    return session->id;
}

int ripht_tracer_session_finish(uint64_t id) {
    rt_trace_session *session = rt_session_find(id);
    rt_fiber_state *state;
    uint64_t now;

    if (session == NULL || session->finished) {
        return 0;
    }
    now = rt_now_ns();
    if (rt_main_fiber.session == session) {
        rt_fiber_unbind(&rt_main_fiber, now);
    }
    for (state = rt_fibers; state != NULL; state = state->next) {
        if (state->session == session) {
            rt_fiber_unbind(state, now);
        }
    }
    session->finished = 1;
    return 1;
}

int32_t ripht_tracer_session_release(uint64_t id) {
    rt_trace_session **link = &rt_sessions;

    while (*link != NULL) {
        rt_trace_session *session = *link;

        if (session->id == id) {
            if (!session->finished) {
                (void) ripht_tracer_session_finish(id);
            }
            *link = session->next;
            rt_session_free(session);
            return 1;
        }
        link = &session->next;
    }

    return 0;
}

int32_t ripht_tracer_session_nodes(uint64_t id, const ripht_trace_node **out) {
    rt_trace_session *session = rt_session_find(id);

    *out = NULL;
    if (session == NULL || !session->finished) {
        return 0;
    }
    *out = session->nodes;
    return session->node_count;
}

int32_t ripht_tracer_session_names(uint64_t id, const char **arena,
                                   const ripht_trace_name **table) {
    rt_trace_session *session = rt_session_find(id);

    *arena = NULL;
    *table = NULL;
    if (session == NULL || !session->finished) {
        return 0;
    }
    *arena = session->name_arena;
    *table = session->name_table;
    return (int32_t) session->name_count;
}

uint64_t ripht_tracer_session_dropped(uint64_t id) {
    rt_trace_session *session = rt_session_find(id);
    return session != NULL && session->finished ? session->dropped : 0;
}

uint64_t ripht_tracer_session_calls(uint64_t id) {
    rt_trace_session *session = rt_session_find(id);
    return session != NULL && session->finished ? session->calls : 0;
}

int32_t ripht_tracer_session_types(uint64_t id, const uint16_t **kinds,
                                   const uint16_t **classes) {
    rt_trace_session *session = rt_session_find(id);

    *kinds = NULL;
    *classes = NULL;
    if (session == NULL || !session->finished || session->type_kinds == NULL) {
        return 0;
    }
    *kinds = session->type_kinds;
    *classes = session->type_classes;
    return (int32_t) session->name_count;
}

int32_t ripht_tracer_session_classes(uint64_t id, const char **arena,
                                     const ripht_trace_name **table) {
    rt_trace_session *session = rt_session_find(id);

    *arena = NULL;
    *table = NULL;
    if (session == NULL || !session->finished || session->class_table == NULL) {
        return 0;
    }
    *arena = session->class_arena;
    *table = session->class_table;
    return (int32_t) session->class_count;
}

uint64_t ripht_tracer_session_started_unix_ns(uint64_t id) {
    rt_trace_session *session = rt_session_find(id);
    return session != NULL && session->finished ? session->started_unix_ns : 0;
}

uint64_t ripht_tracer_session_unbalanced(uint64_t id) {
    rt_trace_session *session = rt_session_find(id);
    return session != NULL && session->finished ? session->unbalanced : 0;
}

/* Every Fiber of a request is dead once its shutdown returns, but a Fiber
 * abandoned by a fatal error never reaches the destroy observer, which frees
 * its state. */
void ripht_tracer_forget_request_fibers(void) {
    uint64_t now = rt_now_ns();

    while (rt_fibers != NULL) {
        rt_fiber_state *state = rt_fibers;

        rt_fibers = state->next;
        if (rt_active_fiber == state) {
            rt_active_fiber = &rt_main_fiber;
        }
        rt_fiber_unbind(state, now);
        free(state);
    }
}

void ripht_tracer_reset(void) {
    rt_fiber_state *state;

    rt_fiber_unbind(&rt_main_fiber, rt_now_ns());
    for (state = rt_fibers; state != NULL; state = state->next) {
        rt_fiber_unbind(state, rt_now_ns());
    }

    while (rt_sessions != NULL) {
        rt_trace_session *session = rt_sessions;

        rt_sessions = session->next;
        rt_session_free(session);
    }
    rt_active_fiber = &rt_main_fiber;
}

#ifdef RIPHT_TRACER_TEST_HOOKS
void ripht_tracer_test_reset_fiber_storage_metrics(void) {
    rt_test_storage_allocations = 0;
    rt_test_storage_releases = 0;
    rt_test_storage_bind_failures = 0;
}

void ripht_tracer_test_fail_fiber_storage_allocation(uint32_t stage) {
    rt_test_fail_storage_stage = stage == 1 || stage == 2 ? stage : 0;
}

uint64_t ripht_tracer_test_fiber_storage_allocations(void) {
    return rt_test_storage_allocations;
}

uint64_t ripht_tracer_test_fiber_storage_releases(void) {
    return rt_test_storage_releases;
}

uint64_t ripht_tracer_test_fiber_storage_bind_failures(void) {
    return rt_test_storage_bind_failures;
}

uint64_t ripht_tracer_test_fiber_entries(void) {
    uint64_t count = 0;
    rt_fiber_state *state;

    for (state = rt_fibers; state != NULL; state = state->next) {
        count++;
    }
    return count;
}

uint64_t ripht_tracer_test_fiber_storage_live_blocks(void) {
    return rt_test_storage_live_blocks;
}

void ripht_tracer_set_name_limit(uint32_t limit) {
    rt_name_limit = limit > 0 && limit < RT_NAME_SLOTS ? limit : RT_NAME_SLOTS;
}
#endif

uint32_t ripht_tracer_max_patterns(void) {
    return RIPHT_TRACE_MAX_PATTERNS;
}

uint32_t ripht_tracer_pattern_segment_capacity(void) {
    return RIPHT_TRACE_SEGMENT_CAPACITY;
}

size_t ripht_tracer_node_size(void) {
    return sizeof(ripht_trace_node);
}

size_t ripht_tracer_name_size(void) {
    return sizeof(ripht_trace_name);
}
