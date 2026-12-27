//! Per-function tracing: pattern selection, call trees, timestamps, and
//! optional argument/return type profiles without Xdebug.
//!
//! Enable tracing at engine boot with
//! [`SapiConfig::function_tracing`](crate::SapiConfig::function_tracing) (PHP
//! only permits registering its function observer during module startup).
//! Once booted, you can change which functions are traced between requests
//! using [`Engine::set_trace_patterns`](crate::Engine::set_trace_patterns)
//! without restarting: PHP evaluates your [`TracePatterns`] once per distinct
//! function per request and caches the decision for the rest of that request.

use std::collections::HashMap;
#[cfg(feature = "tracer-test-hooks")]
use std::marker::PhantomData;
use std::num::NonZeroU32;
#[cfg(feature = "tracer-test-hooks")]
use std::rc::Rc;
use std::sync::Arc;

use thiserror::Error;

use crate::native::Call;
use crate::sapi::ffi;

#[allow(clippy::items_after_statements)]
mod limits {
    include!(concat!(env!("OUT_DIR"), "/trace_limits.rs"));
}

/// Maximum number of call nodes a single trace session can record.
///
/// Matches the limit compiled into the C tracer; requesting a larger bound via
/// [`SapiConfig::automatic_trace_node_limit`](crate::SapiConfig::automatic_trace_node_limit)
/// or [`Call::begin_trace_session_limited`] fails with an error.
pub const MAX_TRACE_NODES: u32 = limits::MAX_TRACE_NODES;

/// Maximum number of include patterns or exclude patterns (each counted
/// separately) allowed in one [`TracePatterns`] selection.
///
/// Exceeding this ceiling returns [`TraceError::TooManyPatterns`].
pub const MAX_TRACE_PATTERNS: usize = 32;

/// Bytes available to one parsed pattern segment, including its terminator.
const TRACE_PATTERN_SEGMENT_CAPACITY: usize = 160;

/// Restores the default name-table ceiling when dropped.
///
/// The ceiling is process-global, whichever thread runs the next execution, so
/// a lowered value that outlives its exclusive test scope silently
/// truncates later traces. Restoring on drop means a failing assertion cannot
/// leak it.
#[doc(hidden)]
#[must_use = "the ceiling is restored when this is dropped"]
#[cfg(feature = "tracer-test-hooks")]
pub struct NameLimit {
    _not_send_or_sync: PhantomData<Rc<()>>,
}

#[cfg(feature = "tracer-test-hooks")]
impl Drop for NameLimit {
    fn drop(&mut self) {
        // SAFETY: construction requires exclusive tracer access for this
        // guard's lifetime, and the marker keeps destruction on its owner.
        unsafe { ffi::ripht_tracer_set_name_limit(0) };
    }
}

/// A single recorded PHP function or method call inside a [`FunctionTrace`].
///
/// [`parent`](Self::parent) points to the nearest *recorded* ancestor rather
/// than the raw PHP caller: unselected functions are skipped, and if the node
/// arena or name table fills up, any recorded child beneath an unrecorded call
/// still attaches to the nearest recorded ancestor so the tree stays valid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceNode {
    /// Index of the nearest recorded ancestor in [`FunctionTrace::nodes`], or
    /// `None` for a root call.
    pub parent: Option<usize>,
    /// Function name: `Class::method` for methods, or the plain function name
    /// (shared across calls to the same function via `Arc<str>`).
    pub name: Arc<str>,
    /// Inclusive wall-clock duration in nanoseconds, including nested calls.
    pub elapsed_ns: u64,
    /// Nesting depth counting only recorded calls (`0` for root calls, always
    /// `parent.depth + 1` for child calls).
    pub depth: u32,
    /// Opaque process-local identifier of the Zend Fiber that ran this call.
    pub fiber: u32,
}

/// Active trace session token and logical Zend Fiber identifier for the
/// currently executing PHP stack, returned by [`Call::current_trace_context`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceContext {
    /// Opaque token identifying the active trace session.
    pub session: u64,
    /// Process-local logical Fiber identifier for the active PHP call stack.
    pub fiber: u32,
}

/// Per-function call tree recorded during a single PHP request or manual trace
/// session.
///
/// Retrieve it from [`ExecutionResult::trace`](crate::ExecutionResult::trace),
/// [`ExecutionReport::trace`](crate::ExecutionReport::trace), or
/// [`Call::finish_trace_session`]. Use [`nodes`](Self::nodes) for call names
/// and inclusive durations, [`started_ns`](Self::started_ns) plus
/// [`started_unix_ns`](Self::started_unix_ns) for absolute span timestamps,
/// and [`types`](Self::types) for argument and return value profiles when
/// [`TracePatterns::capture_types`] was enabled.
#[derive(Clone, Debug, Default)]
pub struct FunctionTrace {
    nodes: Vec<TraceNode>,
    started_ns: Vec<u64>,
    started_unix_ns: u64,
    types: Vec<FunctionTypes>,
    calls: u64,
    dropped: u64,
    unbalanced: u64,
}

impl FunctionTrace {
    /// Returns all recorded calls in call-entry order. Every node's parent
    /// appears at a lower index than the node itself.
    #[must_use]
    pub fn nodes(&self) -> &[TraceNode] {
        &self.nodes
    }

    /// Returns the monotonic start offset in nanoseconds for `node_index`,
    /// measured from when the trace started.
    ///
    /// Add this to [`started_unix_ns`](Self::started_unix_ns) to get the
    /// Unix timestamp when the call began. Comparing one sibling's end
    /// (`started_ns + elapsed_ns`) with the next sibling's `started_ns` shows
    /// time spent between calls, which span exporters need.
    #[must_use]
    pub fn started_ns(&self, node_index: usize) -> Option<u64> {
        self.started_ns
            .get(node_index)
            .copied()
    }

    /// Returns the Unix wall-clock timestamp in nanoseconds when the trace
    /// began (taken at the same instant [`started_ns`](Self::started_ns)
    /// offsets count from), or `0` if the system clock was unavailable.
    #[must_use]
    pub fn started_unix_ns(&self) -> u64 {
        self.started_unix_ns
    }

    /// Returns per-function argument and return value type profiles when
    /// [`TracePatterns::capture_types`] was enabled; empty otherwise.
    #[must_use]
    pub fn types(&self) -> &[FunctionTypes] {
        &self.types
    }

    /// Returns the total number of matched calls PHP executed, including any
    /// calls that could not be stored (see [`dropped`](Self::dropped)).
    #[must_use]
    pub fn calls(&self) -> u64 {
        self.calls
    }

    /// Returns how many matched calls were not stored because the node limit,
    /// nesting depth limit, or name table filled up.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Returns `true` if any matched calls were omitted ([`dropped`](Self::dropped) `> 0`).
    #[must_use]
    pub fn is_truncated(&self) -> bool {
        self.dropped > 0
    }

    /// Returns the count of function exits observed without a matching entry.
    /// Always `0` during normal execution.
    #[must_use]
    pub fn unbalanced(&self) -> u64 {
        self.unbalanced
    }

    /// Returns the indices in [`nodes`](Self::nodes) of all top-level calls
    /// (`parent.is_none()`).
    #[must_use]
    pub fn roots(&self) -> Vec<usize> {
        self.nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| {
                node.parent
                    .is_none()
                    .then_some(index)
            })
            .collect()
    }

    /// Copies one completed trace session before the C side releases it.
    ///
    /// Two bulk copies, not one call per node: a real request produces tens of
    /// thousands, and per-node FFI plus per-node formatting is the largest
    /// avoidable cost on this path.
    pub(crate) fn drain_session(session: u64) -> Self {
        // SAFETY: every call below reads one completed session on the engine
        // thread. The borrowed slices are valid until that session is released,
        // and everything is copied before returning.
        unsafe {
            let calls = ffi::ripht_tracer_session_calls(session);
            let dropped = ffi::ripht_tracer_session_dropped(session);
            let unbalanced = ffi::ripht_tracer_session_unbalanced(session);
            let started_unix_ns =
                ffi::ripht_tracer_session_started_unix_ns(session);

            let mut node_ptr = std::ptr::null();
            let count = ffi::ripht_tracer_session_nodes(session, &mut node_ptr);
            if count <= 0 || node_ptr.is_null() {
                return Self {
                    nodes: Vec::new(),
                    started_ns: Vec::new(),
                    started_unix_ns,
                    types: Vec::new(),
                    calls,
                    dropped,
                    unbalanced,
                };
            }

            let mut arena_ptr = std::ptr::null();
            let mut table_ptr = std::ptr::null();
            let name_count = ffi::ripht_tracer_session_names(
                session,
                &mut arena_ptr,
                &mut table_ptr,
            );

            // One `Arc<str>` per *distinct* function, built once here; every
            // node then costs a refcount bump rather than an allocation.
            let mut names: Vec<Arc<str>> = Vec::new();
            if name_count > 0 && !arena_ptr.is_null() && !table_ptr.is_null() {
                let table =
                    std::slice::from_raw_parts(table_ptr, name_count as usize);
                let arena = std::slice::from_raw_parts(
                    arena_ptr.cast::<u8>(),
                    arena_len(table_ptr, name_count),
                );
                names = table
                    .iter()
                    .map(|entry| {
                        let start = entry.offset as usize;
                        arena
                            .get(start..start + entry.len as usize)
                            .map_or_else(
                                || Arc::from(""),
                                |bytes| {
                                    Arc::from(
                                        String::from_utf8_lossy(bytes).as_ref(),
                                    )
                                },
                            )
                    })
                    .collect();
            }
            let unknown: Arc<str> = Arc::from("<unknown>");

            let raw = std::slice::from_raw_parts(node_ptr, count as usize);
            let mut started_ns = Vec::with_capacity(raw.len());
            let nodes = raw
                .iter()
                .map(|node| {
                    started_ns.push(node.started_ns);

                    TraceNode {
                        parent: usize::try_from(node.parent).ok(),
                        name: names
                            .get(node.name as usize)
                            .map_or_else(|| Arc::clone(&unknown), Arc::clone),
                        elapsed_ns: node.elapsed_ns,
                        depth: node.depth,
                        fiber: node.fiber,
                    }
                })
                .collect();

            let types = drain_types(session, &names);

            Self {
                nodes,
                started_ns,
                started_unix_ns,
                types,
                calls,
                dropped,
                unbalanced,
            }
        }
    }

    /// Finalizes, copies, and releases one C-owned session without checking
    /// engine state. The caller has already established that it is on the
    /// engine thread.
    pub(crate) fn finish_session(session: u64) -> Option<Self> {
        // SAFETY: the caller holds the engine-thread precondition. C refuses
        // unknown or completed tokens before exposing any borrowed storage.
        if unsafe { ffi::ripht_tracer_session_finish(session) } == 0 {
            return None;
        }
        let release = TraceSessionRelease(session);
        let trace = Self::drain_session(session);
        drop(release);
        Some(trace)
    }

    /// Lowers the ceiling on interned names, so a test can reach the path
    /// where a frame goes unrecorded because the table is full.
    ///
    /// Filling the table honestly needs a fixture declaring thousands of
    /// functions. The path this reaches decides whether a call nested beneath
    /// an unrecorded one still joins the tree, which is otherwise unchecked.
    ///
    /// Not part of the supported surface. Dropping the returned guard restores
    /// the default.
    ///
    /// # Safety
    ///
    /// Until the returned guard is dropped, the caller must exclude every
    /// concurrent tracer callback and every other call to this function. The C
    /// ceiling is process-global and non-atomic. The guard is neither `Send`
    /// nor `Sync`, so the serialized scope must remain on the calling thread.
    #[doc(hidden)]
    #[cfg(feature = "tracer-test-hooks")]
    pub unsafe fn set_name_limit(limit: u32) -> NameLimit {
        // SAFETY: the caller owns exclusive access to the process-global test
        // seam for the full lifetime of the returned guard.
        unsafe { ffi::ripht_tracer_set_name_limit(limit) };

        NameLimit {
            _not_send_or_sync: PhantomData,
        }
    }

    /// Deduplicates function names for the first `count` nodes into a compact
    /// `(names, indices)` table.
    ///
    /// Useful when serializing or streaming a trace prefix so each function
    /// name is sent once and each node references it by index. Entries appear
    /// in first-seen order and are deduplicated by distinct PHP function
    /// (so two closures with identical text can have distinct entries).
    #[must_use]
    pub fn interned(&self, count: usize) -> (Vec<Arc<str>>, Vec<u32>) {
        let count = count.min(self.nodes.len());
        let mut names: Vec<Arc<str>> = Vec::new();
        let mut seen: HashMap<*const u8, u32> = HashMap::new();
        let mut indices = Vec::with_capacity(count);

        for node in &self.nodes[..count] {
            // Keyed on the allocation, not the text: `drain` already made one
            // `Arc` per distinct function, so pointer identity is exact here
            // and avoids hashing a string per node.
            let key = Arc::as_ptr(&node.name).cast::<u8>();
            let index = *seen
                .entry(key)
                .or_insert_with(|| {
                    names.push(Arc::clone(&node.name));
                    (names.len() - 1) as u32
                });
            indices.push(index);
        }
        (names, indices)
    }
}

/// Total bytes the name table spans, so the arena is borrowed at exactly the
/// length that is populated rather than at its capacity.
///
/// # Safety
///
/// `table` must point to `count` initialized entries.
unsafe fn arena_len(table: *const ffi::ripht_trace_name, count: i32) -> usize {
    if count <= 0 {
        return 0;
    }
    // SAFETY: delegated to the caller; the last entry bounds the used region
    // because names are appended in order.
    let last = unsafe { &*table.add(count as usize - 1) };
    last.offset as usize + last.len as usize
}

struct TraceSessionRelease(u64);

impl Drop for TraceSessionRelease {
    fn drop(&mut self) {
        // SAFETY: release accepts an opaque C-owned token and is idempotent for
        // an already-released value. Keeping it in Drop means a Rust allocation
        // panic while copying cannot retain a session.
        let _ = unsafe { ffi::ripht_tracer_session_release(self.0) };
    }
}

impl<'frame> Call<'frame> {
    /// Starts a manual trace session attached to the active Zend Fiber,
    /// reserving up to [`MAX_TRACE_NODES`] nodes.
    ///
    /// Intended for hosts that disable
    /// [`SapiConfig::automatic_trace_sessions`](crate::SapiConfig::automatic_trace_sessions)
    /// and manage per-request boundaries inside a long-lived PHP script (such
    /// as a Fiber event loop). Finish the returned opaque token on the same
    /// thread with [`finish_trace_session`](Self::finish_trace_session), or
    /// abandon it on an error path with
    /// [`discard_trace_session`](Self::discard_trace_session). Child Fibers
    /// inherit the active session token; sibling root Fibers start unbound.
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::NotRegistered`] if tracing was not enabled at
    /// startup, or [`TraceError::SessionUnavailable`] if the active Fiber
    /// already owns a session or the session buffer could not be allocated.
    pub fn begin_trace_session(&self) -> Result<u64, TraceError> {
        self.begin_trace_session_limited(
            NonZeroU32::new(MAX_TRACE_NODES)
                .expect("trace node maximum is non-zero"),
        )
    }

    /// Starts a manual trace session capped at `max_nodes` recorded calls.
    ///
    /// All internal session buffers scale to `max_nodes` rather than reserving
    /// the full [`MAX_TRACE_NODES`].
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::NodeLimitExceedsMaximum`] if `max_nodes` exceeds
    /// [`MAX_TRACE_NODES`], plus the same errors as
    /// [`begin_trace_session`](Self::begin_trace_session).
    pub fn begin_trace_session_limited(
        &self,
        max_nodes: NonZeroU32,
    ) -> Result<u64, TraceError> {
        validate_trace_node_limit(max_nodes)?;

        // SAFETY: this `Call` owns callback-scoped engine authority while the
        // method reads and mutates process-global tracer state.
        if unsafe { ffi::ripht_tracer_registered() } == 0 {
            return Err(TraceError::NotRegistered);
        }

        // SAFETY: the owned callback entry serializes this engine access. C
        // records no Rust pointer and returns an opaque integer only.
        let session =
            unsafe { ffi::ripht_tracer_session_begin_limited(max_nodes.get()) };
        if session == 0 {
            return Err(TraceError::SessionUnavailable);
        }
        Ok(session)
    }

    /// Finishes `session`, detaches any Fibers that inherited it, copies the
    /// recorded [`FunctionTrace`], and releases the session buffer.
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::NotRegistered`] if tracing was not enabled at
    /// startup, or [`TraceError::UnknownSession`] if `session` was already
    /// finished, discarded, or never existed.
    pub fn finish_trace_session(
        &self,
        session: u64,
    ) -> Result<FunctionTrace, TraceError> {
        // SAFETY: `Call` holds callback-scoped engine authority.
        if unsafe { ffi::ripht_tracer_registered() } == 0 {
            return Err(TraceError::NotRegistered);
        }

        FunctionTrace::finish_session(session)
            .ok_or(TraceError::UnknownSession(session))
    }

    /// Closes and discards `session` without building a [`FunctionTrace`].
    ///
    /// Use on error paths when you do not need the captured calls; normal
    /// completion should call [`finish_trace_session`](Self::finish_trace_session).
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::NotRegistered`] if tracing was not enabled at
    /// startup, or [`TraceError::UnknownSession`] if `session` is invalid or
    /// already closed.
    pub fn discard_trace_session(
        &self,
        session: u64,
    ) -> Result<(), TraceError> {
        // SAFETY: `Call` holds callback-scoped engine authority.
        if unsafe { ffi::ripht_tracer_registered() } == 0 {
            return Err(TraceError::NotRegistered);
        }
        if session == 0 {
            return Err(TraceError::UnknownSession(session));
        }
        // SAFETY: as above. Release closes an unfinished session before freeing it.
        if unsafe { ffi::ripht_tracer_session_release(session) } == 0 {
            return Err(TraceError::UnknownSession(session));
        }

        Ok(())
    }

    /// Returns the [`TraceContext`] (session token and logical Fiber ID) bound
    /// to the currently running Zend Fiber, or `None` if no session is active.
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::NotRegistered`] if tracing was not enabled at
    /// startup.
    pub fn current_trace_context(
        &self,
    ) -> Result<Option<TraceContext>, TraceError> {
        // SAFETY: `Call` holds callback-scoped engine authority.
        if unsafe { ffi::ripht_tracer_registered() } == 0 {
            return Err(TraceError::NotRegistered);
        }
        // SAFETY: as above. Both fields belong to the active Fiber and are read
        // together without retaining a C pointer.
        let context = unsafe {
            TraceContext {
                session: ffi::ripht_tracer_active_session(),
                fiber: ffi::ripht_tracer_active_fiber(),
            }
        };

        Ok((context.session != 0 && context.fiber != 0).then_some(context))
    }
}

fn validate_trace_node_limit(max_nodes: NonZeroU32) -> Result<(), TraceError> {
    if max_nodes.get() > MAX_TRACE_NODES {
        return Err(TraceError::NodeLimitExceedsMaximum {
            requested: max_nodes.get(),
            maximum: MAX_TRACE_NODES,
        });
    }

    Ok(())
}

/// Pattern filter selecting which PHP functions and methods to trace.
///
/// Each pattern is either a function name (`curl_*`), a class/namespace prefix
/// (`App\*`), or `Class::method` (`PDO::*`), where either side may end with a
/// single `*` wildcard. A pattern without `::` matches the class name for
/// methods and the function name for plain functions; `::func` matches only a
/// standalone function, never a method.
///
/// - **Excludes win over includes**, and an empty include list traces nothing.
/// - **Matching is case-sensitive** (write names as they appear in PHP source).
/// - **Built-in PHP functions are supported** (`PDO::query`, `curl_exec`,
///   `json_*`), not just userland PHP code.
///
/// # Examples
///
/// ```
/// use ripht_php_sapi::TracePatterns;
///
/// let patterns = TracePatterns::new()
///     .include("App\\*")
///     .include("PDO::*")
///     .include("curl_*")
///     .exclude("App\\Internal\\*")
///     .capture_types(true);
///
/// assert!(patterns.validate().is_ok());
/// assert!(patterns.captures_types());
/// ```
#[derive(Clone, Debug, Default)]
pub struct TracePatterns {
    include: Vec<String>,
    exclude: Vec<String>,
    capture_types: bool,
}

impl TracePatterns {
    /// Creates an empty pattern set that records nothing.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a pattern for functions or methods to record.
    #[must_use]
    pub fn include(mut self, pattern: impl Into<String>) -> Self {
        self.include
            .push(pattern.into());
        self
    }

    /// Adds a pattern for functions or methods to skip even if they match an
    /// include pattern.
    #[must_use]
    pub fn exclude(mut self, pattern: impl Into<String>) -> Self {
        self.exclude
            .push(pattern.into());
        self
    }

    /// Enables or disables recording the argument and return value types seen
    /// by each matched function (available on [`FunctionTrace::types`]).
    ///
    /// Off by default. When enabled, Ripht aggregates value kinds and up to
    /// four object class names per position across the request (first eight
    /// argument positions kept; later arguments fold into the eighth). Adds
    /// roughly 1 ns per call (about 2 ns when passing an object).
    #[must_use]
    pub fn capture_types(mut self, capture: bool) -> Self {
        self.capture_types = capture;
        self
    }

    /// Returns `true` if argument and return type capture is enabled.
    #[must_use]
    pub fn captures_types(&self) -> bool {
        self.capture_types
    }

    /// Returns the include patterns in the order they were added.
    #[must_use]
    pub fn includes(&self) -> &[String] {
        &self.include
    }

    /// Returns the exclude patterns in the order they were added.
    #[must_use]
    pub fn excludes(&self) -> &[String] {
        &self.exclude
    }

    /// Checks every pattern against the engine's syntax and count limits
    /// without needing a running PHP engine.
    ///
    /// # Errors
    ///
    /// Returns [`TraceError::InvalidPattern`] for an empty, over-long, or
    /// NUL-containing pattern, or [`TraceError::TooManyPatterns`] if either
    /// list exceeds [`MAX_TRACE_PATTERNS`].
    pub fn validate(&self) -> Result<(), TraceError> {
        validate_pattern_list(&self.include)?;
        validate_pattern_list(&self.exclude)
    }
}

fn validate_pattern_list(patterns: &[String]) -> Result<(), TraceError> {
    for (index, pattern) in patterns.iter().enumerate() {
        validate_pattern(pattern)?;
        if index >= MAX_TRACE_PATTERNS {
            return Err(TraceError::TooManyPatterns {
                max: MAX_TRACE_PATTERNS,
            });
        }
    }
    Ok(())
}

fn validate_pattern(pattern: &str) -> Result<(), TraceError> {
    if pattern.is_empty() || pattern.contains('\0') {
        return Err(TraceError::InvalidPattern(pattern.to_owned()));
    }

    if let Some((scope, method)) = pattern.split_once("::") {
        validate_pattern_segment(scope, pattern)?;
        validate_pattern_segment(method, pattern)
    } else {
        validate_pattern_segment(pattern, pattern)
    }
}

fn validate_pattern_segment(
    segment: &str,
    pattern: &str,
) -> Result<(), TraceError> {
    if segment.is_empty() {
        return Ok(());
    }

    let parsed = segment
        .strip_suffix('*')
        .unwrap_or(segment);
    if parsed.len() >= TRACE_PATTERN_SEGMENT_CAPACITY {
        return Err(TraceError::InvalidPattern(pattern.to_owned()));
    }
    Ok(())
}

/// Error returned when configuring patterns or managing a trace session fails.
#[derive(Clone, Debug, Error)]
#[non_exhaustive]
pub enum TraceError {
    /// The engine booted without tracing registered.
    ///
    /// Enable [`SapiConfig::function_tracing`](crate::SapiConfig::function_tracing)
    /// before starting PHP; this cannot be turned on in an already-started
    /// process.
    #[error(
        "function tracing was not registered at engine startup; \
         set SapiConfig::function_tracing before the first start or execution"
    )]
    NotRegistered,

    /// A pattern was empty, exceeded the per-segment byte limit, or contained
    /// a NUL byte.
    #[error("pattern rejected: {0:?}")]
    InvalidPattern(String),

    /// More than [`MAX_TRACE_PATTERNS`] patterns were supplied in the include
    /// or exclude list.
    #[error("too many patterns; the engine accepts at most {max} per list")]
    TooManyPatterns {
        /// Maximum entries allowed per list.
        max: usize,
    },

    /// Requested per-session node limit exceeds [`MAX_TRACE_NODES`].
    #[error(
        "trace node limit {requested} exceeds the engine maximum {maximum}"
    )]
    NodeLimitExceedsMaximum {
        /// Requested per-session limit.
        requested: u32,
        /// Maximum limit supported by the engine.
        maximum: u32,
    },

    /// The active Fiber already has a trace session, or the session buffer
    /// could not be allocated.
    #[error("trace session unavailable on the active Fiber")]
    SessionUnavailable,

    /// The given session token is not currently active.
    #[error("trace session {0} is not active")]
    UnknownSession(u64),

    /// Underlying engine error (for example, engine not started or busy on
    /// another thread).
    #[error(transparent)]
    Engine(#[from] crate::SapiError),
}

/// PHP runtime value kind recorded by [`TracePatterns::capture_types`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ValueKind {
    /// PHP `null`.
    Null,
    /// PHP `bool` (`true` or `false`).
    Bool,
    /// PHP `int`.
    Int,
    /// PHP `float`.
    Float,
    /// PHP `string`.
    String,
    /// PHP `array`.
    Array,
    /// PHP object; [`TypeSet::classes`] lists up to four observed class names.
    Object,
    /// PHP `resource`.
    Resource,
}

impl ValueKind {
    /// Kinds by the zval type bit each is recorded under.
    const BY_ZVAL_TYPE: [(u16, ValueKind); 9] = [
        (1 << 1, ValueKind::Null),
        (1 << 2, ValueKind::Bool),
        (1 << 3, ValueKind::Bool),
        (1 << 4, ValueKind::Int),
        (1 << 5, ValueKind::Float),
        (1 << 6, ValueKind::String),
        (1 << 7, ValueKind::Array),
        (1 << 8, ValueKind::Object),
        (1 << 9, ValueKind::Resource),
    ];
}

/// Summary of PHP value kinds (and up to four object classes) observed at one
/// argument position or return slot across a trace.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TypeSet {
    kinds: Vec<ValueKind>,
    classes: Vec<Arc<str>>,
    overflowed: bool,
}

impl TypeSet {
    /// Returns the distinct value kinds observed, in [`ValueKind`] order.
    #[must_use]
    pub fn kinds(&self) -> &[ValueKind] {
        &self.kinds
    }

    /// Returns the distinct object class names observed (up to four), in
    /// first-seen order.
    #[must_use]
    pub fn classes(&self) -> &[Arc<str>] {
        &self.classes
    }

    /// Returns `true` if more than four distinct object classes were seen at
    /// this position.
    #[must_use]
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// Returns `true` if no values were recorded here (an argument never
    /// passed, or a return slot for a function whose every call threw).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.kinds.is_empty()
    }

    fn from_mask(
        mask: u16,
        class_slots: &[u16],
        class_names: &[Arc<str>],
    ) -> Self {
        let mut kinds = Vec::new();
        for (bit, kind) in ValueKind::BY_ZVAL_TYPE {
            if mask & bit != 0 && !kinds.contains(&kind) {
                kinds.push(kind);
            }
        }
        let classes = class_slots
            .iter()
            .filter_map(|slot| slot.checked_sub(1))
            .filter_map(|index| {
                class_names
                    .get(usize::from(index))
                    .cloned()
            })
            .collect();

        Self {
            kinds,
            classes,
            overflowed: mask & ffi::RIPHT_TRACE_TYPE_OVERFLOWED != 0,
        }
    }
}

/// Aggregated argument and return value types observed for one PHP function
/// across a [`FunctionTrace`].
///
/// Populated when [`TracePatterns::capture_types`] is `true`. Keeps the first
/// eight argument positions separately and folds any later arguments into the
/// eighth.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionTypes {
    /// `Class::method`, or the bare function name.
    pub name: Arc<str>,
    /// Observed types per argument position, up to the highest position passed.
    pub arguments: Vec<TypeSet>,
    /// Observed return types (empty if every call threw an exception).
    pub returns: TypeSet,
}

/// Copies a finished session's type profile.
///
/// # Safety
///
/// The caller holds the engine and `session` is finished and unreleased.
unsafe fn drain_types(session: u64, names: &[Arc<str>]) -> Vec<FunctionTypes> {
    const SLOTS: usize = ffi::RIPHT_TRACE_TYPE_ARGUMENTS + 1;
    const CLASSES: usize = ffi::RIPHT_TRACE_TYPE_CLASSES;

    // SAFETY: the caller's contract; the borrowed arrays live until release.
    unsafe {
        let mut kinds_ptr = std::ptr::null();
        let mut classes_ptr = std::ptr::null();
        let count = ffi::ripht_tracer_session_types(
            session,
            &mut kinds_ptr,
            &mut classes_ptr,
        );
        let Ok(count) = usize::try_from(count) else {
            return Vec::new();
        };
        if count == 0 || kinds_ptr.is_null() || classes_ptr.is_null() {
            return Vec::new();
        }
        let kinds = std::slice::from_raw_parts(kinds_ptr, count * SLOTS);
        let classes =
            std::slice::from_raw_parts(classes_ptr, count * SLOTS * CLASSES);

        let mut arena_ptr = std::ptr::null();
        let mut table_ptr = std::ptr::null();
        let class_count = ffi::ripht_tracer_session_classes(
            session,
            &mut arena_ptr,
            &mut table_ptr,
        );
        let class_names: Vec<Arc<str>> = if class_count > 0
            && !arena_ptr.is_null()
            && !table_ptr.is_null()
        {
            let table =
                std::slice::from_raw_parts(table_ptr, class_count as usize);
            let arena = std::slice::from_raw_parts(
                arena_ptr.cast::<u8>(),
                arena_len(table_ptr, class_count),
            );
            table
                .iter()
                .map(|entry| {
                    let start = entry.offset as usize;
                    arena
                        .get(start..start + entry.len as usize)
                        .map_or_else(
                            || Arc::from(""),
                            |bytes| {
                                Arc::from(
                                    String::from_utf8_lossy(bytes).as_ref(),
                                )
                            },
                        )
                })
                .collect()
        } else {
            Vec::new()
        };

        (0..count)
            .filter_map(|name| {
                let set = |at: usize| {
                    let entry = name * SLOTS + at;
                    TypeSet::from_mask(
                        kinds[entry],
                        &classes[entry * CLASSES..(entry + 1) * CLASSES],
                        &class_names,
                    )
                };
                let passed = (0..SLOTS - 1)
                    .rposition(|at| kinds[name * SLOTS + at] != 0)
                    .map_or(0, |last| last + 1);
                Some(FunctionTypes {
                    name: Arc::clone(names.get(name)?),
                    arguments: (0..passed).map(set).collect(),
                    returns: set(SLOTS - 1),
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;

    use super::*;

    #[test]
    fn patterns_accumulate_in_order() {
        let patterns = TracePatterns::new()
            .include("App\\*")
            .include("Illuminate\\Database\\*")
            .exclude("Illuminate\\Support\\Str::*");

        assert_eq!(patterns.includes(), ["App\\*", "Illuminate\\Database\\*"]);
        assert_eq!(patterns.excludes(), ["Illuminate\\Support\\Str::*"]);
    }

    #[test]
    fn pattern_lists_enforce_their_limits_independently() {
        let mut full = TracePatterns::new();
        for index in 0..MAX_TRACE_PATTERNS {
            full = full
                .include(format!("Include{index}"))
                .exclude(format!("Exclude{index}"));
        }
        full.validate()
            .expect("each list accepts exactly its own capacity");

        let include_error = full
            .clone()
            .include("IncludeOverflow")
            .validate()
            .expect_err("a thirty-third include must be refused");
        assert!(matches!(
            include_error,
            TraceError::TooManyPatterns {
                max: MAX_TRACE_PATTERNS
            }
        ));

        let exclude_error = full
            .clone()
            .exclude("ExcludeOverflow")
            .validate()
            .expect_err("a thirty-third exclude must be refused");
        assert!(matches!(
            exclude_error,
            TraceError::TooManyPatterns {
                max: MAX_TRACE_PATTERNS
            }
        ));

        let malformed_error = full
            .include("")
            .validate()
            .expect_err("the engine parses a pattern before checking capacity");
        assert!(
            matches!(malformed_error, TraceError::InvalidPattern(text) if text.is_empty())
        );
    }

    #[test]
    fn pattern_validation_matches_segment_boundaries() {
        TracePatterns::new()
            .include("x".repeat(159))
            .include(format!("{}*", "x".repeat(159)))
            .include(format!("Scope::{}", "x".repeat(159)))
            .validate()
            .expect("a parsed 159-byte segment fits");

        for pattern in [
            "x".repeat(160),
            format!("{}*", "x".repeat(160)),
            format!("Scope::{}", "x".repeat(160)),
            format!("{}**", "x".repeat(159)),
            format!("{}*{}", "x".repeat(79), "x".repeat(80)),
        ] {
            let error = TracePatterns::new()
                .include(pattern.clone())
                .validate()
                .expect_err("a parsed 160-byte segment must be refused");
            assert!(
                matches!(error, TraceError::InvalidPattern(text) if text == pattern)
            );
        }
    }

    #[test]
    fn pattern_validation_accepts_optional_halves_and_literal_stars() {
        TracePatterns::new()
            .include("::")
            .include("Scope::")
            .include("::method")
            .include("Scope::method*")
            .include("Scope::*middle*")
            .include("Scope::method::tail")
            .include("**")
            .validate()
            .expect("optional halves and interior stars follow engine grammar");
    }

    #[test]
    fn pattern_validation_rejects_empty_nul_and_unicode_byte_overflow() {
        for pattern in [String::new(), "Scope\0::method".to_owned()] {
            let error = TracePatterns::new()
                .include(pattern.clone())
                .validate()
                .expect_err("empty and NUL patterns must be refused");
            assert!(
                matches!(error, TraceError::InvalidPattern(text) if text == pattern)
            );
        }

        TracePatterns::new()
            .include("路".repeat(53))
            .validate()
            .expect("fifty-three three-byte characters occupy 159 bytes");

        let pattern = "路".repeat(54);
        let error = TracePatterns::new()
            .include(pattern.clone())
            .validate()
            .expect_err("the segment limit is bytes, not characters");
        assert!(
            matches!(error, TraceError::InvalidPattern(text) if text == pattern)
        );
    }

    #[test]
    fn an_empty_trace_reports_nothing_lost() {
        let trace = FunctionTrace::default();

        assert!(trace.nodes().is_empty());
        assert_eq!(trace.started_ns(0), None);
        assert_eq!(trace.calls(), 0);
        assert!(!trace.is_truncated());
        assert!(trace.roots().is_empty());
    }

    #[test]
    fn host_node_limit_refuses_values_past_the_compiled_ceiling() {
        let requested = NonZeroU32::new(MAX_TRACE_NODES + 1)
            .expect("the compiled ceiling has headroom for this test");

        assert!(matches!(
            validate_trace_node_limit(requested),
            Err(TraceError::NodeLimitExceedsMaximum {
                requested: value,
                maximum: MAX_TRACE_NODES,
            }) if value == requested.get()
        ));
    }

    /// The Rust mirror of the C node must agree byte for byte.
    ///
    /// Unlike `zend_module_entry`, this layout is ours — declared in our own
    /// header with no upstream drift — so mirroring it is safe *provided* the
    /// two stay the same size. A padding difference would silently misread
    /// every node after the first.
    #[test]
    fn the_node_layout_matches_c() {
        // SAFETY: both read a compile-time `sizeof`.
        unsafe {
            assert_eq!(
                ffi::ripht_tracer_node_size(),
                std::mem::size_of::<ffi::ripht_trace_node>(),
                "TraceNode's C mirror disagrees with the C definition"
            );
            assert_eq!(
                ffi::ripht_tracer_name_size(),
                std::mem::size_of::<ffi::ripht_trace_name>(),
                "the name table's C mirror disagrees with the C definition"
            );
        }
    }

    /// The whole selection contract, with no PHP boot.
    ///
    /// This is the part of the tracer most likely to be subtly wrong and the
    /// only part that can be tested fast, which is why the matcher's signature
    /// deliberately omits `zend_string`.
    #[test]
    fn selection_contract() {
        fn selects(scope: Option<&str>, method: &str) -> bool {
            let scope_ptr =
                scope.map_or(std::ptr::null(), |s| s.as_ptr().cast());
            let scope_len = scope.map_or(0, str::len);
            // SAFETY: both pointers are borrowed for the duration of the call
            // and the lengths match them; the matcher copies nothing.
            unsafe {
                ffi::ripht_tracer_selects(
                    scope_ptr,
                    scope_len,
                    method.as_ptr().cast(),
                    method.len(),
                ) != 0
            }
        }
        fn set(include: &[&str], exclude: &[&str]) {
            // SAFETY: process-global tracer state, single-threaded in tests.
            unsafe {
                ffi::ripht_tracer_clear_patterns();
                for pattern in include {
                    let text = CString::new(*pattern).expect("pattern");
                    assert_eq!(
                        ffi::ripht_tracer_add_pattern(0, text.as_ptr()),
                        1,
                        "include {pattern} refused"
                    );
                }
                for pattern in exclude {
                    let text = CString::new(*pattern).expect("pattern");
                    assert_eq!(
                        ffi::ripht_tracer_add_pattern(1, text.as_ptr()),
                        1,
                        "exclude {pattern} refused"
                    );
                }
            }
        }

        // An empty include list selects nothing, whatever it is asked about.
        set(&[], &[]);
        assert!(!selects(Some("App\\Foo"), "bar"));
        assert!(!selects(None, "strlen"));

        // A bare pattern addresses the class for a method and the function
        // itself otherwise.
        set(&["App\\*"], &[]);
        assert!(selects(Some("App\\Http\\Controllers\\Home"), "index"));
        assert!(!selects(Some("Illuminate\\Foo"), "index"));
        set(&["app_helper"], &[]);
        assert!(selects(None, "app_helper"));
        assert!(!selects(None, "app_helper_extra"), "exact means exact");

        // `Scope::method`, both halves, with and without wildcards.
        set(&["Illuminate\\Support\\Str::snake"], &[]);
        assert!(selects(Some("Illuminate\\Support\\Str"), "snake"));
        assert!(!selects(Some("Illuminate\\Support\\Str"), "camel"));
        set(&["Illuminate\\*::get*"], &[]);
        assert!(selects(
            Some("Illuminate\\Container\\Container"),
            "getInstance"
        ));
        assert!(!selects(Some("Illuminate\\Container\\Container"), "make"));

        // `::method` addresses a plain function, not any method of any class.
        set(&["::array_map"], &[]);
        assert!(selects(None, "array_map"));
        assert!(!selects(Some("Some\\Klass"), "array_map"));

        // Exclude wins over include.
        set(&["Illuminate\\*"], &["Illuminate\\Support\\Str::*"]);
        assert!(selects(Some("Illuminate\\Database\\Connection"), "select"));
        assert!(!selects(Some("Illuminate\\Support\\Str"), "snake"));

        // Case-sensitive, as documented.
        set(&["App\\*"], &[]);
        assert!(!selects(Some("app\\Foo"), "bar"));

        // Malformed and over-long patterns are refused, never truncated into
        // something that would match more than intended.
        // SAFETY: process-global tracer state, single-threaded in tests.
        unsafe {
            ffi::ripht_tracer_clear_patterns();
            let empty = CString::new("").expect("pattern");
            assert_eq!(ffi::ripht_tracer_add_pattern(0, empty.as_ptr()), 0);
            let long = CString::new("A".repeat(400)).expect("pattern");
            assert_eq!(ffi::ripht_tracer_add_pattern(0, long.as_ptr()), 0);
            ffi::ripht_tracer_clear_patterns();
        }
    }
}

/// Rust's mirror of the pattern ceiling matches what the matcher enforces.
///
/// The constant exists so a host can report the limit it hit; a mirror that
/// drifts would report a number the engine does not use. Same reasoning as
/// the layout self-checks above, and no PHP boot needed for either.
#[test]
fn the_pattern_ceiling_matches_the_engine() {
    // SAFETY: reads a compile-time constant from the shim, touching no
    // engine state and no request-scoped memory.
    let engine = unsafe { ffi::ripht_tracer_max_patterns() };

    assert_eq!(engine as usize, MAX_TRACE_PATTERNS);
}

/// Rust's mirror of the segment capacity matches the C parser.
#[test]
fn the_pattern_segment_capacity_matches_the_engine() {
    // SAFETY: reads a compile-time constant from the shim, touching no
    // engine state and no request-scoped memory.
    let engine = unsafe { ffi::ripht_tracer_pattern_segment_capacity() };

    assert_eq!(engine as usize, TRACE_PATTERN_SEGMENT_CAPACITY);
}
