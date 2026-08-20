/* Ripht's per-function tracer.
 *
 * The mechanism was proved in `ripht-spikes/tracer-rig` and measured across
 * `observer-findings-2026-08-07` Q1-Q14. Findings that shape lines here rather
 * than merely informing them:
 *
 *   A function is *declined* by returning `{NULL, NULL}` from the init handler,
 *   which the engine caches for the rest of the request. Installing real
 *   handlers and testing a flag inside them costs roughly 25 times as much for
 *   the same nothing, because the engine has already paid full dispatch by the
 *   time the handler runs. Every gate in this file is therefore in `rt_init`.
 *
 *   The init handler runs once per distinct function *per request*, and
 *   allocating in it was the single largest cost increment measured. Nothing on
 *   that path allocates: patterns are parsed at set time into fixed segments and
 *   compared against the engine's own `zend_string` bytes in place.
 *
 *   Functions are keyed by `zend_function*`, never by name. A first pass keyed
 *   on names reported one "get" for a whole framework -- 1,015 calls across
 *   every container, collection and repository in the request.
 *
 *   Names are copied inside the request. `php_request_shutdown` frees the
 *   op_arrays of non-cached functions, so reading `common.scope` at report time
 *   dereferences freed memory.
 */

#include <main/php.h>
#include <Zend/zend_observer.h>

#include <stdlib.h>
#include <string.h>
#include <time.h>

#include "ripht_tracer.h"

#define RT_MAX_PATTERNS RIPHT_TRACE_MAX_PATTERNS
#define RT_SEGMENT_CAP 160
#define RT_NAME_SLOTS 8192
/* Bytes reserved per interned name. A realistic one --
 * `Illuminate\Database\Query\Builder::where` -- is around 40, so a smaller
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

/* ---- capability ---------------------------------------------------------- */

/* Written before `php_module_startup`; read by MINIT from inside it. */
static int rt_capability = 0;

/* Written by MINIT; read by Rust after `php_module_startup` returns. */
static int rt_registered = 0;

/* ---- clock ---------------------------------------------------------------
 *
 * CLOCK_MONOTONIC_RAW, not CLOCK_MONOTONIC: the latter is NTP-slewed, and a
 * slew mid-request shows up as a per-call timing that never happened.
 */
static uint64_t rt_now_ns(void) {
    /* Zero-initialised because the fields are read unconditionally below. The
     * call cannot fail here — the only documented errors are an invalid clock
     * id and an unwritable buffer, and both are fixed at compile time — but a
     * failure that left `ts` indeterminate would be undefined behaviour rather
     * than a wrong duration, so the initialiser is not optional. */
    struct timespec ts = {0};

    (void) clock_gettime(CLOCK_MONOTONIC_RAW, &ts);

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
}

void ripht_tracer_set_enabled(int enabled) {
    rt_enabled = (enabled != 0);
}

/* ---- interned names ------------------------------------------------------
 *
 * Only *selected* functions reach this table, so it stays small even though the
 * engine consults the init handler about every function in the request. Open
 * addressing on the function pointer.
 *
 * Slots carry a generation rather than being cleared per request. A `memset` of
 * the table would be 8,192 slots of 16 bytes — 128 KB of writes per request on
 * a path where two nanoseconds per call was worth arguing about, and every byte
 * of it spent on slots the request never touched. It also makes a *missed* reset
 * harmless: a stale `zend_function*` from generation N cannot match in N+1, and
 * `php_request_shutdown` can bail out past the drain.
 */
typedef struct {
    const void *key;
    uint32_t generation;
    uint32_t name; /* index into rt_name_table */
} rt_name_slot;

static rt_name_slot *rt_names = NULL;
static ripht_trace_name *rt_name_table = NULL;
static char *rt_name_arena = NULL;
static uint32_t rt_name_count = 0;
static uint32_t rt_arena_used = 0;

/* Effective ceiling on interned names, defaulting to the table's capacity.
 *
 * Lowerable so the exhaustion path is reachable from a test. Filling 8,192
 * slots for real needs a fixture declaring 8,192 functions, and a capacity path
 * that cannot be exercised is a capacity path nobody has checked — this one
 * carries the tree's shape when a frame goes unrecorded. */
static uint32_t rt_name_limit = RT_NAME_SLOTS;

static ripht_trace_node *rt_nodes = NULL;
static int32_t rt_node_count = 0;

/* A Fiber owns the frames it entered. A Swoole coroutine can suspend while
 * another coroutine runs, so one process-global stack would make the second
 * coroutine a child of the first one's suspended call. Nodes, names, and
 * limits remain request-wide; only the transient frame bookkeeping is local to
 * the active Fiber. */
typedef struct rt_fiber_state {
    zend_fiber_context *context; /* NULL only for PHP's main Fiber. */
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
    struct rt_fiber_state *next;
} rt_fiber_state;

static rt_fiber_state rt_main_fiber;
static rt_fiber_state *rt_fibers = NULL;
/* NULL means an observer callback named an unknown non-main Fiber. Recording
 * that Fiber as the main one would fabricate parentage, so calls are dropped
 * until the next known switch instead. */
static rt_fiber_state *rt_active_fiber = &rt_main_fiber;

/* Ends with no matching begin. Correct accounting leaves this at zero; it is
 * the observable that makes a mispaired pop testable at all. */
static uint64_t rt_unbalanced = 0;

static uint32_t rt_generation = 1;
static uint64_t rt_calls = 0;
static uint64_t rt_dropped = 0;

static void rt_fiber_reset(rt_fiber_state *state) {
    state->top = -1;
    state->overflow = 0;
}

static void rt_fiber_finalize(rt_fiber_state *state, uint64_t now) {
    while (state->top >= 0) {
        int32_t index = state->stack[state->top--];

        if (index >= 0) {
            rt_nodes[index].elapsed_ns = now - rt_nodes[index].elapsed_ns;
        }
    }
    state->overflow = 0;
}

static void rt_fiber_release(rt_fiber_state *state) {
    free(state->stack);
    free(state->ancestor);
    state->stack = NULL;
    state->ancestor = NULL;
}

static rt_fiber_state *rt_fiber_find(zend_fiber_context *context) {
    rt_fiber_state *state;

    for (state = rt_fibers; state != NULL; state = state->next) {
        if (state->context == context) {
            return state;
        }
    }
    return NULL;
}

static rt_fiber_state *rt_fiber_add(zend_fiber_context *context) {
    rt_fiber_state *state = rt_fiber_find(context);

    if (state != NULL) {
        return state;
    }
    state = calloc(1, sizeof(*state));
    if (state == NULL) {
        return NULL;
    }
    state->stack = calloc(RT_MAX_DEPTH, sizeof(*state->stack));
    state->ancestor = calloc(RT_MAX_DEPTH, sizeof(*state->ancestor));
    if (state->stack == NULL || state->ancestor == NULL) {
        rt_fiber_release(state);
        free(state);
        return NULL;
    }
    state->context = context;
    rt_fiber_reset(state);
    state->next = rt_fibers;
    rt_fibers = state;
    return state;
}

static rt_fiber_state *rt_fiber_for(zend_fiber_context *context) {
    /* The request's main Fiber has no observer init callback. Every other
     * Fiber must have registered itself first; falling back would cross-nest
     * a failed allocation or an unknown engine context into the main tree. */
    if (context == NULL || context == EG(main_fiber_context)) {
        return &rt_main_fiber;
    }
    return rt_fiber_find(context);
}

static void rt_fiber_init(zend_fiber_context *initializing) {
    (void) rt_fiber_add(initializing);
}

static void rt_fiber_switch(zend_fiber_context *from, zend_fiber_context *to) {
    (void) from;
    rt_active_fiber = rt_fiber_for(to);
}

static void rt_fiber_destroy(zend_fiber_context *destroying) {
    rt_fiber_state **link = &rt_fibers;

    while (*link != NULL) {
        rt_fiber_state *state = *link;

        if (state->context == destroying) {
            *link = state->next;
            if (rt_active_fiber == state) {
                rt_active_fiber = &rt_main_fiber;
            }
            rt_fiber_finalize(state, rt_now_ns());
            rt_fiber_release(state);
            free(state);
            return;
        }
        link = &state->next;
    }
}

/* Copies the name into the arena and returns its table index, or -1 when either
 * is full. `Class::method`, because a bare method name is not an identity. */
static int32_t rt_intern(const zend_function *func) {
    size_t index = ((uintptr_t) func >> 4) % RT_NAME_SLOTS;
    size_t probe;

    for (probe = 0; probe < RT_NAME_SLOTS; probe++) {
        size_t at = (index + probe) % RT_NAME_SLOTS;
        rt_name_slot *slot = &rt_names[at];

        if (slot->generation == rt_generation && slot->key == func) {
            return (int32_t) slot->name;
        }
        if (slot->generation != rt_generation) {
            const zend_string *scope = func->common.scope != NULL
                                           ? func->common.scope->name
                                           : NULL;
            const zend_string *method = func->common.function_name;
            size_t need = ZSTR_LEN(method) + (scope != NULL ? ZSTR_LEN(scope) + 2 : 0);
            char *out;

            if (rt_name_count >= rt_name_limit
                || rt_arena_used + need > RT_NAME_ARENA) {
                return -1;
            }
            out = rt_name_arena + rt_arena_used;
            if (scope != NULL) {
                memcpy(out, ZSTR_VAL(scope), ZSTR_LEN(scope));
                memcpy(out + ZSTR_LEN(scope), "::", 2);
                memcpy(out + ZSTR_LEN(scope) + 2, ZSTR_VAL(method), ZSTR_LEN(method));
            } else {
                memcpy(out, ZSTR_VAL(method), ZSTR_LEN(method));
            }

            rt_name_table[rt_name_count].offset = rt_arena_used;
            rt_name_table[rt_name_count].len = (uint32_t) need;
            rt_arena_used += (uint32_t) need;

            slot->key = func;
            slot->generation = rt_generation;
            slot->name = rt_name_count;
            return (int32_t) rt_name_count++;
        }
    }
    return -1;
}

static void rt_begin(zend_execute_data *execute_data) {
    rt_fiber_state *fiber = rt_active_fiber;
    int32_t name;
    int32_t index = -1;
    int32_t parent;
    ripht_trace_node *node;

    rt_calls++;

    /* An observer init can fail to allocate a Fiber state. Keep the failure
     * visible as truncation, but never borrow another Fiber's stack just to
     * keep recording. */
    if (fiber == NULL) {
        rt_dropped++;
        return;
    }

    /* Past the depth cap there is no stack slot to push, so the frame is
     * tracked in a counter instead and its end is absorbed there. */
    if (fiber->top + 1 >= RT_MAX_DEPTH) {
        fiber->overflow++;
        rt_dropped++;
        return;
    }

    /* The nearest recorded ancestor, which is not necessarily the frame
     * directly above: any number of frames between them may have gone
     * unrecorded. */
    parent = fiber->top >= 0 ? fiber->ancestor[fiber->top] : -1;

    if (rt_node_count < RT_MAX_NODES) {
        name = rt_intern(execute_data->func);
        if (name >= 0) {
            node = &rt_nodes[rt_node_count];
            node->parent = parent;
            node->name = name;
            /* Depth counts recorded frames, so it stays exactly one below the
             * parent's. Using the stack level would count unrecorded frames
             * too and break `depth == parent.depth + 1`. */
            node->depth = parent >= 0 ? rt_nodes[parent].depth + 1 : 0;
            node->elapsed_ns = rt_now_ns(); /* start; a span after rt_end */
            index = rt_node_count++;
        }
    }
    if (index < 0) {
        rt_dropped++;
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
 * An earlier version compared the top node's interned name against the ending
 * function's. That is a weaker approximation and it is wrong for recursion: a
 * recursive frame whose begin was dropped has the *same* name as the node on
 * top, so the guard matched and closed the outer frame early. It also meant
 * every end paid a hash probe -- tens of thousands per request -- on the one
 * path the whole design exists to keep cheap. Exact accounting needs neither.
 */
static void rt_end(zend_execute_data *execute_data, zval *retval) {
    rt_fiber_state *fiber = rt_active_fiber;
    int32_t index;

    (void) execute_data;
    (void) retval;

    if (fiber == NULL) {
        return;
    }
    if (fiber->overflow > 0) {
        fiber->overflow--;
        return;
    }
    if (fiber->top < 0) {
        rt_unbalanced++;
        return;
    }
    index = fiber->stack[fiber->top--];
    if (index >= 0) {
        rt_nodes[index].elapsed_ns = rt_now_ns() - rt_nodes[index].elapsed_ns;
    }
}

/* Runs once per distinct function per request, which is why the match happens
 * here: a selected function pays the pattern scan once, and an unselected one
 * pays it once and is then free for the rest of the request. */
static zend_observer_fcall_handlers rt_init(zend_execute_data *execute_data) {
    zend_observer_fcall_handlers declined = {NULL, NULL};
    zend_observer_fcall_handlers observed = {rt_begin, rt_end};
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
    return observed;
}

/* ---- lifecycle ----------------------------------------------------------- */

static int rt_arenas_alloc(void) {
    rt_names = calloc(RT_NAME_SLOTS, sizeof(*rt_names));
    rt_name_table = calloc(RT_NAME_SLOTS, sizeof(*rt_name_table));
    rt_name_arena = calloc(RT_NAME_ARENA, 1);
    rt_nodes = calloc(RT_MAX_NODES, sizeof(*rt_nodes));
    rt_main_fiber.stack = calloc(RT_MAX_DEPTH, sizeof(*rt_main_fiber.stack));
    rt_main_fiber.ancestor = calloc(RT_MAX_DEPTH, sizeof(*rt_main_fiber.ancestor));

    if (rt_names == NULL || rt_name_table == NULL || rt_name_arena == NULL
        || rt_nodes == NULL || rt_main_fiber.stack == NULL || rt_main_fiber.ancestor == NULL) {
        return 0;
    }
    rt_fiber_reset(&rt_main_fiber);
    rt_active_fiber = &rt_main_fiber;
    return 1;
}

void ripht_tracer_set_capability(int enabled) {
    rt_capability = (enabled != 0);
}

void ripht_tracer_minit(void) {
    if (!rt_capability) {
        return;
    }
    if (!rt_arenas_alloc()) {
        ripht_tracer_mshutdown();
        return; /* rt_registered stays 0; Rust turns that into a typed error */
    }
    zend_observer_fcall_register(rt_init);
    zend_observer_fiber_init_register(rt_fiber_init);
    zend_observer_fiber_switch_register(rt_fiber_switch);
    zend_observer_fiber_destroy_register(rt_fiber_destroy);
    rt_registered = 1;
}

void ripht_tracer_mshutdown(void) {
    while (rt_fibers != NULL) {
        rt_fiber_state *state = rt_fibers;

        rt_fibers = state->next;
        rt_fiber_release(state);
        free(state);
    }
    free(rt_names);
    free(rt_name_table);
    free(rt_name_arena);
    free(rt_nodes);
    rt_fiber_release(&rt_main_fiber);
    rt_names = NULL;
    rt_name_table = NULL;
    rt_name_arena = NULL;
    rt_nodes = NULL;
    rt_main_fiber.context = NULL;
    rt_main_fiber.next = NULL;
    rt_active_fiber = &rt_main_fiber;
    rt_registered = 0;
}

int ripht_tracer_registered(void) {
    return rt_registered;
}

void ripht_tracer_finalize(void) {
    uint64_t now = rt_now_ns();
    rt_fiber_state *state;

    /* Anything still open when the request ended -- a bailout, or an engine
     * path that skipped an end -- would otherwise report its raw start
     * timestamp as a duration. Close them at the boundary so a duration is
     * always a duration. */
    rt_fiber_finalize(&rt_main_fiber, now);
    for (state = rt_fibers; state != NULL; state = state->next) {
        rt_fiber_finalize(state, now);
    }
}

void ripht_tracer_reset(void) {
    rt_fiber_state *state;

    /* Wrapping to 0 would collide with the value `calloc` left in every
     * never-used slot, so those slots would read as current-generation with a
     * NULL key: `rt_intern` would neither match them nor claim them, and would
     * walk the whole table on every call. Clearing restores the invariant that
     * an unused slot is claimable. This costs one memset per 2^32 resets. */
    if (++rt_generation == 0) {
        if (rt_names != NULL) {
            memset(rt_names, 0, RT_NAME_SLOTS * sizeof(rt_name_slot));
        }
        rt_generation = 1;
    }

    rt_node_count = 0;
    rt_fiber_reset(&rt_main_fiber);
    for (state = rt_fibers; state != NULL; state = state->next) {
        rt_fiber_reset(state);
    }
    rt_active_fiber = &rt_main_fiber;
    rt_name_count = 0;
    rt_arena_used = 0;
    rt_calls = 0;
    rt_dropped = 0;
    rt_unbalanced = 0;
}

int32_t ripht_tracer_nodes(const ripht_trace_node **out) {
    *out = rt_nodes;
    return rt_node_count;
}

int32_t ripht_tracer_names(const char **arena, const ripht_trace_name **table) {
    *arena = rt_name_arena;
    *table = rt_name_table;
    return (int32_t) rt_name_count;
}

uint64_t ripht_tracer_dropped(void) {
    return rt_dropped;
}

uint64_t ripht_tracer_calls(void) {
    return rt_calls;
}

uint64_t ripht_tracer_unbalanced(void) {
    return rt_unbalanced;
}

void ripht_tracer_set_name_limit(uint32_t limit) {
    rt_name_limit = limit > 0 && limit < RT_NAME_SLOTS ? limit : RT_NAME_SLOTS;
}

uint32_t ripht_tracer_max_patterns(void) {
    return RIPHT_TRACE_MAX_PATTERNS;
}

size_t ripht_tracer_node_size(void) {
    return sizeof(ripht_trace_node);
}

size_t ripht_tracer_name_size(void) {
    return sizeof(ripht_trace_name);
}
