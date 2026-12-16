/* Ripht's per-function tracer — the C surface Rust consumes.
 *
 * Everything needing php-src macros or struct layout lives on the C side of
 * this header; Rust holds policy, rendering, and ownership of drained data.
 */

#ifndef RIPHT_TRACER_H
#define RIPHT_TRACER_H

#include <stddef.h>
#include <stdint.h>

/* ---- boot ---------------------------------------------------------------
 *
 * `zend_observer_fcall_register` is legal only from a module MINIT, and MINIT
 * runs *inside* `php_module_startup`. So the capability decision has to be
 * visible to C before that call is made, and cannot be revisited after it.
 */

/* Set before `php_module_startup`. Non-zero asks MINIT to register. */
void ripht_tracer_set_capability(int enabled);

/* Called from the module's MINIT. Registers the observer only when the
 * capability was requested. Trace and per-Fiber depth storage remain absent
 * until a host starts a session.
 *
 * Never fails loudly: returning FAILURE from a MINIT is answered with
 * `zend_error_noreturn(E_CORE_ERROR, ...)`, and with no `zend_try` between
 * `php_module_startup` and its Rust caller the bailout has nowhere to jump, so
 * `_zend_bailout` calls `exit(-1)` and the process dies. A registration refusal
 * is recorded here and read by Rust after `php_module_startup` returns. */
void ripht_tracer_minit(void);

/* Called from the module's MSHUTDOWN. Releases the arenas. */
void ripht_tracer_mshutdown(void);

/* Non-zero once the observer is registered.
 *
 * Narrower than it looks, and worth stating: `zend_observer_fcall_register`
 * returns void, so this is set unconditionally after calling it. The flag
 * distinguishes "MINIT never ran" and "the capability never reached C" from a
 * successful registration. It cannot detect an engine-side refusal, because
 * the engine does not report one. */
int ripht_tracer_registered(void);

/* ---- selection ----------------------------------------------------------
 *
 * A pattern is `Scope::method`, either half optional, either half allowed a
 * single trailing `*`. Written without `::` it matches the scope when the
 * function has one and the bare function name when it does not — so `App\*`
 * catches every method of every App class *and* a plain `app_helper()`.
 *
 * Matching is case-sensitive. PHP class names are not, but every pattern comes
 * from source the author is reading, and folding case would cost a per-character
 * branch inside the engine's per-function budget. Recorded as a limit, not
 * hidden.
 */

#define RIPHT_TRACE_INCLUDE 0
#define RIPHT_TRACE_EXCLUDE 1

/* How many patterns each list holds. Exported because a host that hits the
 * ceiling needs to say so, and the number is the only useful thing to say. */
#define RIPHT_TRACE_MAX_PATTERNS 32

/* Bytes available to either parsed pattern segment, including its terminator. */
#define RIPHT_TRACE_SEGMENT_CAPACITY 160

/* Outcomes of `ripht_tracer_add_pattern`. Malformed and full are distinct
 * because they are different problems with different fixes, and reporting a
 * full table as a malformed pattern blames a pattern that is fine. */
#define RIPHT_TRACE_PATTERN_MALFORMED 0
#define RIPHT_TRACE_PATTERN_ADDED 1
#define RIPHT_TRACE_PATTERN_FULL 2

/* Refused, never silently truncated into something matching more than intended. */
int ripht_tracer_add_pattern(int kind, const char *text);

void ripht_tracer_clear_patterns(void);

/* Arms or disarms recording. Read in the init handler, never in `begin`:
 * declining there costs nothing, whereas installing handlers and testing a flag
 * inside them pays full dispatch to do nothing. */
void ripht_tracer_set_enabled(int enabled);

/* The matcher, with `zend_string` deliberately absent so the entire selection
 * contract is testable without booting PHP. `scope` may be NULL for a plain
 * function. */
int ripht_tracer_selects(const char *scope, size_t scope_len, const char *method,
                         size_t method_len);

/* ---- the tree -----------------------------------------------------------
 *
 * Nodes are appended in call order and carry a parent index, so the tree is an
 * array with no allocation on the hot path. The parent is the nearest
 * *recorded* ancestor rather than the true caller — unselected frames install
 * no handlers, so the engine never mentions them, and a selected frame still
 * goes unrecorded when the name table or the node arena is full. Recorded
 * rather than selected is what keeps the tree contiguous across that second
 * case; an unrecorded frame passes its own ancestor down.
 */
typedef struct {
    int32_t parent;      /* index of the nearest recorded ancestor, or -1 */
    int32_t name;        /* index into the name table below */
    uint64_t started_ns; /* offset from the session's monotonic start */
    uint64_t elapsed_ns; /* inclusive wall time */
    uint32_t depth;      /* 0 at a root */
    uint32_t fiber;      /* logical Zend Fiber that entered the call */
} ripht_trace_node;

/* A name's extent within the contiguous byte arena. Names are interned once per
 * distinct function per request, so this table stays small even when the node
 * count does not. */
typedef struct {
    uint32_t offset;
    uint32_t len;
} ripht_trace_name;

/* Starts a trace session on the active Fiber and returns its opaque token.
 *
 * A child Fiber created while this session is active inherits it. A sibling
 * root Fiber must start its own session. Zero means the current Fiber was
 * already bound, observer storage was unavailable, or observer registration
 * was not completed. */
uint64_t ripht_tracer_session_begin(void);

/* Starts a session whose node, name, and arena storage all share this bound.
 * Zero is refused, as is a value above the engine maximum. */
uint64_t ripht_tracer_session_begin_limited(uint32_t max_nodes);

/* Closes all frames bound to this session, detaches every participating Fiber,
 * and makes its data available to the reads below. Returns zero for an unknown
 * or already-finished token. */
int ripht_tracer_session_finish(uint64_t id);

/* Frees a session after its data has been copied. Releasing an unfinished
 * session closes and detaches it first, so a host's error path cannot leave a
 * Fiber pointing into freed storage. Returns non-zero only when it released
 * a live session. */
int32_t ripht_tracer_session_release(uint64_t id);

/* Borrow completed-session data. Every pointer remains valid until release;
 * calls before finish or after release report zero and null output pointers. */
int32_t ripht_tracer_session_nodes(uint64_t id, const ripht_trace_node **out);
int32_t ripht_tracer_session_names(uint64_t id, const char **arena,
                                   const ripht_trace_name **table);
uint64_t ripht_tracer_session_dropped(uint64_t id);
uint64_t ripht_tracer_session_calls(uint64_t id);
uint64_t ripht_tracer_session_unbalanced(uint64_t id);
/* Unix time in nanoseconds when the session started, or zero when unknown. */
uint64_t ripht_tracer_session_started_unix_ns(uint64_t id);

/* Type capture: per interned function, one kind mask per argument position
 * and one for the return, and up to RIPHT_TRACE_TYPE_CLASSES class names per
 * position. A mask sets bit `1 << Z_TYPE` for each kind seen; positions past
 * the last argument slot fold into it. */
#define RIPHT_TRACE_TYPE_ARGUMENTS 8
#define RIPHT_TRACE_TYPE_SLOTS (RIPHT_TRACE_TYPE_ARGUMENTS + 1)
#define RIPHT_TRACE_TYPE_CLASSES 4
/* Set on a position that saw more classes than it keeps. */
#define RIPHT_TRACE_TYPE_OVERFLOWED 0x8000

/* Arms type capture for sessions that begin after it, with the selection. */
void ripht_tracer_set_capture_types(int enabled);

/* Borrows a finished session's type profile, RIPHT_TRACE_TYPE_SLOTS entries
 * per name in name-table order: kinds, and per entry RIPHT_TRACE_TYPE_CLASSES
 * class-table indexes plus one, zero when unused. Returns the name count, or
 * zero with null outputs when the session captured no types. */
int32_t ripht_tracer_session_types(uint64_t id, const uint16_t **kinds,
                                   const uint16_t **classes);

/* Borrows a finished session's class names, as the name table does. */
int32_t ripht_tracer_session_classes(uint64_t id, const char **arena,
                                     const ripht_trace_name **table);

/* The active session and logical Fiber are host correlation points. Both are
 * zero outside an active trace, so a host can bind its own request or task
 * identifier without owning observer state. */
uint64_t ripht_tracer_active_session(void);
uint32_t ripht_tracer_active_fiber(void);

/* Releases every live session and detaches every Fiber. The normal boundary
 * releases one completed session; this is the recovery path after a request
 * shutdown bailout skipped ordinary cleanup. */
void ripht_tracer_reset(void);
void ripht_tracer_forget_request_fibers(void);

#ifdef RIPHT_TRACER_TEST_HOOKS
/* Lowers the ceiling on interned names in test-hook builds. Values outside
 * `1..capacity` restore the default. */
void ripht_tracer_set_name_limit(uint32_t limit);
#endif

/* Capacity self-check, so Rust's mirror of the pattern ceiling cannot drift
 * from the one the matcher actually enforces. */
uint32_t ripht_tracer_max_patterns(void);
uint32_t ripht_tracer_pattern_segment_capacity(void);

/* Layout self-check, so a Rust unit test can assert its mirror of
 * `ripht_trace_node` agrees without booting PHP. */
size_t ripht_tracer_node_size(void);
size_t ripht_tracer_name_size(void);

#endif /* RIPHT_TRACER_H */
