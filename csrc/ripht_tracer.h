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

/* Called from the module's MINIT. Allocates the arenas and registers the
 * observer, but only when the capability was requested — a library whose
 * consumers mostly run with tracing off should not carry the arenas.
 *
 * Never fails loudly: returning FAILURE from a MINIT is answered with
 * `zend_error_noreturn(E_CORE_ERROR, ...)`, and with no `zend_try` between
 * `php_module_startup` and its Rust caller the bailout has nowhere to jump, so
 * `_zend_bailout` calls `exit(-1)` and the process dies. A refusal — including
 * an allocation failure — is recorded here and read by Rust after
 * `php_module_startup` returns. */
void ripht_tracer_minit(void);

/* Called from the module's MSHUTDOWN. Releases the arenas. */
void ripht_tracer_mshutdown(void);

/* Non-zero once the observer is registered.
 *
 * Narrower than it looks, and worth stating: `zend_observer_fcall_register`
 * returns void, so this is set unconditionally after calling it. The flag
 * distinguishes "MINIT never ran", "the capability never reached C" and "the
 * arenas could not be allocated" — all genuinely catchable — from a successful
 * registration. It cannot detect an engine-side refusal, because the engine
 * does not report one. */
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
    uint64_t elapsed_ns; /* inclusive wall time */
    uint32_t depth;      /* 0 at a root */
} ripht_trace_node;

/* A name's extent within the contiguous byte arena. Names are interned once per
 * distinct function per request, so this table stays small even when the node
 * count does not. */
typedef struct {
    uint32_t offset;
    uint32_t len;
} ripht_trace_name;

/* Borrow the node array. Valid until the next `ripht_tracer_reset`. */
int32_t ripht_tracer_nodes(const ripht_trace_node **out);

/* Borrow the name arena and its offset table. Same lifetime as the nodes. */
int32_t ripht_tracer_names(const char **arena, const ripht_trace_name **table);

/* Calls the tracer could not record — node arena full, depth cap exceeded, or
 * the name table full. Reported rather than silently dropped. */
uint64_t ripht_tracer_dropped(void);

/* Calls recorded this request. */
uint64_t ripht_tracer_calls(void);

/* Ends that arrived with no matching begin. Exact frame accounting leaves this
 * at zero; a non-zero value means a pop closed a frame it did not own, which no
 * structural property of the tree would reveal. */
uint64_t ripht_tracer_unbalanced(void);

/* Closes any frame still open, so no node reports its raw start timestamp as a
 * duration. Call once at the request boundary, before draining. */
void ripht_tracer_finalize(void);

/* Discards the current request's tree. O(1): a generation counter, not a
 * `memset` of the arenas. That also makes a *missed* reset harmless — stale
 * `zend_function*` keys cannot match in a later generation — which matters
 * because `php_request_shutdown` can bail out past the drain. */
void ripht_tracer_reset(void);

/* Lowers the ceiling on interned names, so the exhaustion path is reachable
 * without a fixture declaring thousands of functions. Values outside
 * `1..capacity` restore the default. Test seam: nothing in normal operation
 * calls this. */
void ripht_tracer_set_name_limit(uint32_t limit);

/* Capacity self-check, so Rust's mirror of the pattern ceiling cannot drift
 * from the one the matcher actually enforces. */
uint32_t ripht_tracer_max_patterns(void);

/* Layout self-check, so a Rust unit test can assert its mirror of
 * `ripht_trace_node` agrees without booting PHP. */
size_t ripht_tracer_node_size(void);
size_t ripht_tracer_name_size(void);

#endif /* RIPHT_TRACER_H */
