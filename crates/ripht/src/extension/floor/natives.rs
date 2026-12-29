//! The 27 `ripht_*` native PHP functions registered by
//! [`RuntimeFloorExtension`](super::RuntimeFloorExtension), grouped into ten
//! families:
//!
//! - **fd reactor** (`ripht_fd_*`): non-blocking readiness poller over opaque
//!   integer handles ([`super::reactor`]).
//! - **standard streams** (`ripht_std_stream`): non-blocking reactor handle for
//!   stdin (`0`), stdout (`1`), or stderr (`2`).
//! - **outbound TCP** (`ripht_net_connect`, `ripht_net_connect_result`):
//!   non-blocking TCP connect resolved through the reactor.
//! - **process-events reactor** (`ripht_reactor_*`): Unix process-event waits
//!   using opaque string tokens bound to the creating OS thread.
//! - **PHP children** (`ripht_process_run`): re-executes the current
//!   binary as a child PHP process over an inherited socket (`{ok, handle, pid}`).
//! - **child control** (`ripht_process_kill`, `ripht_process_reap`,
//!   `ripht_process_hard_exit`): kill/reap tracked children and immediate
//!   self-termination without teardown ([`super::children::running`]).
//! - **duplex channels** (`ripht_duplex_open`): opens a named bidirectional byte
//!   channel to a registered Rust handler thread ([`super::duplex`]).
//! - **HMAC fingerprinting** (`ripht_fingerprint_mint`, `ripht_fingerprint_verify`):
//!   HMAC-SHA256 tag minting and constant-time verification over a process-local
//!   secret ([`super::mac`]).
//! - **process memory** (`ripht_process_memory`): OS resident memory (`rss`,
//!   `peak_rss`, plus optional Rust allocator counters from
//!   [`CountingAllocator`](crate::alloc::CountingAllocator)) ([`super::memory`]).
//! - **offload jobs** (`ripht_offload_call`): runs a registered Rust function on
//!   the worker-local thread pool and streams its status-prefixed reply back on
//!   a reactor handle ([`super::offload`]).
//!
//! Every handler runs inside [`native::invoke`] (or its owned-closure
//! equivalent), catching panics and returning structured PHP array values
//! (`['ok' => true, ...]` or `['protocol' => 1, 'kind' => 'refused', 'reason' => ...]`)
//! without throwing exceptions across FFI. All names and Zend arginfo tables
//! are `'static` for the process lifetime.
//!
//! The 24 functions that access floor state are registered as closure-backed
//! owned natives in [`register`]; the remaining 3 stateless functions are
//! static entries in [`FUNCTIONS`].

use std::ffi::{CStr, c_void};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

#[cfg(unix)]
use ripht_host::process::ProcessIdentity;
#[cfg(unix)]
use ripht_host::process::capabilities::CapabilityRuntime;
#[cfg(unix)]
use ripht_host::process::events::WakeStatus;
use ripht_php_sapi::ExecutionControl;
use ripht_php_sapi::native::{
    self, ArgInfo, Call, Callback, Function, NativeResult, NativeType, PhpValue, ReturnValue,
};

use super::children::{
    self,
    running::{self, Exit},
};
use super::duplex::DuplexEndpoints;
use super::mac::{FingerprintState, VerifyOutcome};
use super::memory;
use super::offload::OffloadPool;
use super::protocol;
use super::reactor::Reactor;
use super::{Floor, ProcessFacts};
use crate::extension::error::ExtensionError;
use crate::extension::php::PhpRegistry;

/// Static native PHP functions registered by the runtime floor that do not
/// capture per-floor state (`ripht_process_kill`, `ripht_process_reap`, and
/// `ripht_process_memory`).
pub static FUNCTIONS: [Function; 3] = [
    // --- spawned children: kill and reap exactly one pid ripht_process_run
    //     spawned ---
    native(
        c"ripht_process_kill",
        zif_process_kill,
        &PROCESS_PID_ARGINFO,
    ),
    native(
        c"ripht_process_reap",
        zif_process_reap,
        &PROCESS_PID_ARGINFO,
    ),
    // --- process memory: resident set size and its peak, read from the kernel ---
    native(
        c"ripht_process_memory",
        zif_process_memory,
        &PROCESS_MEMORY_ARGINFO,
    ),
];

/// Builds one registration entry from `'static` metadata, deriving `num_args`
/// from the arginfo table so the declared parameter count can never drift from
/// the rows PHP reads. Row 0 of `arginfo` is the return-type row; every row
/// after it is one parameter.
const fn native(name: &'static CStr, handler: Callback, arginfo: &'static [ArgInfo]) -> Function {
    assert!(!arginfo.is_empty(), "arginfo needs its return-type row");

    // SAFETY: `name` and `arginfo` are `'static`, so PHP may keep both pointers
    // for the life of the process. `ArgInfo` is `#[repr(C)]` Zend arginfo, and the
    // assert above guarantees the return-type row PHP reads first. `handler` has
    // the `Callback` type, which is PHP's `zif_handler` signature. `num_args` is
    // the parameter-row count of that same table. The required count in row 0 is
    // the caller's to keep at or below that parameter-row count, since `ArgInfo` has
    // no public fields to check it here.
    unsafe {
        Function::new_unchecked(
            name.as_ptr(),
            handler,
            arginfo.as_ptr().cast(),
            (arginfo.len() - 1) as u32,
        )
    }
}

// Row 0 is the return-type row; its second field is the count of *required*
// parameters.
static WAIT_ARGINFO: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"waiter".as_ptr(), NativeType::String),
    ArgInfo::default_null(c"timeout_ns".as_ptr(), NativeType::Int),
];

static WATCH_ARGINFO: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Array, 2),
    ArgInfo::required(c"waiter".as_ptr(), NativeType::String),
    ArgInfo::required(c"pid".as_ptr(), NativeType::Int),
];

static WAITER_TOKEN_ARGINFO: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Array, 2),
    ArgInfo::required(c"waiter".as_ptr(), NativeType::String),
    ArgInfo::required(c"token".as_ptr(), NativeType::String),
];

static NOTIFY_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"sender".as_ptr(), NativeType::String),
];

static ONE_HANDLE_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"handle".as_ptr(), NativeType::String),
];

// --- outbound-connect arginfo ---
static NET_CONNECT_ARGINFO: [ArgInfo; 4] = [
    ArgInfo::return_type(NativeType::Array, 3),
    ArgInfo::required(c"host".as_ptr(), NativeType::String),
    ArgInfo::required(c"port".as_ptr(), NativeType::Int),
    ArgInfo::required(c"tls".as_ptr(), NativeType::Bool),
];

static NET_CONNECT_RESULT_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"handle".as_ptr(), NativeType::Int),
];

// --- PHP child arginfo (PHP writes the task over the returned handle) ---
static PROCESS_RUN_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 0),
    ArgInfo::optional(c"options".as_ptr(), NativeType::Array, c"[]"),
];

// --- spawned-children arginfo (one required child pid; hard exit takes none and
//     never returns) ---
static PROCESS_PID_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"pid".as_ptr(), NativeType::Int),
];

static PROCESS_HARD_EXIT_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Never, 0)];

// --- duplex-open arginfo (one required endpoint name) ---
static DUPLEX_OPEN_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"endpoint".as_ptr(), NativeType::String),
];

// --- operation-fingerprint arginfo. The body is bytes (a canonical JSON
//     document); read as bytes so the MAC is over the exact bytes PHP handed us ---
static FP_MINT_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"canonical_body".as_ptr(), NativeType::String),
];

static FP_VERIFY_ARGINFO: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Array, 2),
    ArgInfo::required(c"canonical_body".as_ptr(), NativeType::String),
    ArgInfo::required(c"fp".as_ptr(), NativeType::String),
];

// --- process-memory arginfo (no args) ---
static PROCESS_MEMORY_ARGINFO: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Array, 0)];

// --- offload-call arginfo. The input is bytes, copied before the call returns ---
static OFFLOAD_CALL_ARGINFO: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Array, 2),
    ArgInfo::required(c"job".as_ptr(), NativeType::String),
    ArgInfo::required(c"input".as_ptr(), NativeType::String),
];

// --- fd-readiness arginfo (int handles) ---
static FD_NOARG: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Array, 0)];

static FD_ONE_INT_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"handle".as_ptr(), NativeType::Int),
];

static FD_ARM_ARGINFO: [ArgInfo; 4] = [
    ArgInfo::return_type(NativeType::Array, 3),
    ArgInfo::required(c"handle".as_ptr(), NativeType::Int),
    ArgInfo::required(c"readable".as_ptr(), NativeType::Bool),
    ArgInfo::required(c"writable".as_ptr(), NativeType::Bool),
];

static FD_POLL_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 0),
    ArgInfo::default_null(c"timeout_ns".as_ptr(), NativeType::Int),
];

static FD_READ_ARGINFO: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Array, 2),
    ArgInfo::required(c"handle".as_ptr(), NativeType::Int),
    ArgInfo::required(c"max".as_ptr(), NativeType::Int),
];

static FD_WRITE_ARGINFO: [ArgInfo; 3] = [
    ArgInfo::return_type(NativeType::Array, 2),
    ArgInfo::required(c"handle".as_ptr(), NativeType::Int),
    ArgInfo::required(c"data".as_ptr(), NativeType::String),
];

// --- std-streaming arginfo (which: 0=stdin, 1=stdout, 2=stderr) ---
static STD_STREAM_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"which".as_ptr(), NativeType::Int),
];

/// How long a wait outlasts the run's time: long enough that PHP's timer has fired, so
/// PHP raises its error when the native returns, and that the host answered the client
/// itself, and far shorter than the hard timeout that ends the process.
const TIMER_MARGIN: Duration = Duration::from_millis(50);

/// How long a wait in this run may take: until `max_execution_time` ran out or until
/// the deadline the host set, whichever comes first. PHP cannot interrupt a native
/// function, so each native with a timeout stays within it.
fn time_remaining(call: &Call<'_>) -> Option<Duration> {
    let deadline = call
        .request_state::<Weak<ExecutionControl>>()
        .and_then(Weak::upgrade)
        .and_then(|control| control.deadline_remaining(Instant::now()));

    [call.execution_time_remaining(), deadline]
        .into_iter()
        .flatten()
        .min()
        .map(|left| left + TIMER_MARGIN)
}

fn capability_wait(facts: &ProcessFacts, call: &Call<'_>) -> NativeResult<PhpValue> {
    let waiter = call.arg_value(1)?.string()?;
    let requested = optional_int(call, 2)?;
    let timeout = protocol::clamp_timeout(requested, time_remaining(call));

    #[cfg(unix)]
    return Ok(reactor_wait(
        &facts.capabilities,
        &facts.clock,
        waiter,
        timeout,
    ));
    #[cfg(windows)]
    return Ok(reactor_wait(&facts.clock, waiter, timeout));
}

fn capability_watch(_facts: &ProcessFacts, call: &Call<'_>) -> NativeResult<PhpValue> {
    let waiter = call.arg_value(1)?.string()?;
    let raw_pid = call.arg_value(2)?.int()?;

    #[cfg(unix)]
    return Ok(reactor_watch(&_facts.capabilities, waiter, raw_pid));
    #[cfg(windows)]
    return Ok(reactor_watch(waiter, raw_pid));
}

fn capability_unwatch(_facts: &ProcessFacts, call: &Call<'_>) -> NativeResult<PhpValue> {
    let waiter = call.arg_value(1)?.string()?;
    let token = call.arg_value(2)?.string()?;

    #[cfg(unix)]
    return Ok(reactor_unwatch(&_facts.capabilities, waiter, token));
    #[cfg(windows)]
    return Ok(reactor_unwatch(waiter, token));
}

fn capability_notify(_facts: &ProcessFacts, call: &Call<'_>) -> NativeResult<PhpValue> {
    let sender = call.arg_value(1)?.string()?;

    #[cfg(unix)]
    return Ok(reactor_notify(&_facts.capabilities, sender));
    #[cfg(windows)]
    return Ok(reactor_notify(sender));
}

fn capability_consume_work(_facts: &ProcessFacts, call: &Call<'_>) -> NativeResult<PhpValue> {
    let waiter = call.arg_value(1)?.string()?;
    let token = call.arg_value(2)?.string()?;

    #[cfg(unix)]
    return Ok(reactor_consume_work(&_facts.capabilities, waiter, token));
    #[cfg(windows)]
    return Ok(reactor_consume_work(waiter, token));
}

fn capability_close(_facts: &ProcessFacts, call: &Call<'_>) -> NativeResult<PhpValue> {
    let handle = call.arg_value(1)?.string()?;

    #[cfg(unix)]
    return Ok(reactor_close(&_facts.capabilities, handle));
    #[cfg(windows)]
    return Ok(reactor_close(handle));
}

#[cfg(unix)]
fn reactor_wait(
    runtime: &CapabilityRuntime,
    clock: &protocol::ProtocolClock,
    waiter: &str,
    timeout: Option<i64>,
) -> PhpValue {
    match runtime.wait(waiter, timeout) {
        Ok(events) => protocol::batch_value(clock, &events),
        Err(error) => protocol::refused_value(error.reason()),
    }
}

#[cfg(windows)]
fn reactor_wait(
    _clock: &protocol::ProtocolClock,
    _waiter: &str,
    _timeout: Option<i64>,
) -> PhpValue {
    protocol::unsupported_platform()
}

#[cfg(unix)]
fn reactor_watch(runtime: &CapabilityRuntime, waiter: &str, raw_pid: i64) -> PhpValue {
    let Ok(pid) = u32::try_from(raw_pid) else {
        return protocol::refused_value("bad_pid");
    };

    match ProcessIdentity::read(pid) {
        Ok(Some(identity)) => match runtime.watch(waiter, identity) {
            Ok(token) => protocol::ok_value([("token", PhpValue::from(token.as_str()))]),
            Err(error) => protocol::refused_value(error.reason()),
        },
        Ok(None) => protocol::refused_value("process_gone"),
        Err(_) => protocol::refused_value("identity_unavailable"),
    }
}

#[cfg(windows)]
fn reactor_watch(_waiter: &str, _raw_pid: i64) -> PhpValue {
    protocol::unsupported_platform()
}

#[cfg(unix)]
fn reactor_unwatch(runtime: &CapabilityRuntime, waiter: &str, token: &str) -> PhpValue {
    match runtime.unwatch(waiter, token) {
        Ok(()) => protocol::ok_value([]),
        Err(error) => protocol::refused_value(error.reason()),
    }
}

#[cfg(windows)]
fn reactor_unwatch(_waiter: &str, _token: &str) -> PhpValue {
    protocol::unsupported_platform()
}

/// A sender is not a waiter: the capability layer lets any thread notify through
/// one.
#[cfg(unix)]
fn reactor_notify(runtime: &CapabilityRuntime, sender: &str) -> PhpValue {
    match runtime.notify(sender) {
        Ok(status) => protocol::ok_value([(
            "status",
            PhpValue::from(match status {
                WakeStatus::Signaled => "signaled",
                WakeStatus::AlreadyPending => "already_pending",
            }),
        )]),
        Err(error) => protocol::refused_value(error.reason()),
    }
}

#[cfg(windows)]
fn reactor_notify(_sender: &str) -> PhpValue {
    protocol::unsupported_platform()
}

#[cfg(unix)]
fn reactor_consume_work(runtime: &CapabilityRuntime, waiter: &str, token: &str) -> PhpValue {
    match runtime.consume_work(waiter, token) {
        Ok(()) => protocol::ok_value([]),
        Err(error) => protocol::refused_value(error.reason()),
    }
}

#[cfg(windows)]
fn reactor_consume_work(_waiter: &str, _token: &str) -> PhpValue {
    protocol::unsupported_platform()
}

#[cfg(unix)]
fn reactor_close(runtime: &CapabilityRuntime, handle: &str) -> PhpValue {
    match runtime.close(handle) {
        Ok(()) => protocol::ok_value([]),
        Err(error) => protocol::refused_value(error.reason()),
    }
}

#[cfg(windows)]
fn reactor_close(_handle: &str) -> PhpValue {
    protocol::unsupported_platform()
}

/// Reads an optional integer argument at 1-based position `n`: absent or PHP
/// `null` → `None`.
fn optional_int(call: &Call<'_>, n: usize) -> native::NativeResult<Option<i64>> {
    if call.num_args() < n as u32 {
        return Ok(None);
    }

    let value = call.arg_value(n)?;
    if value.is_null() {
        Ok(None)
    } else {
        Ok(Some(value.int()?))
    }
}

// ---------------------------------------------------------------------------
// Owned natives: each closure captures the floor part it reaches
// ---------------------------------------------------------------------------

/// Registers the floor's natives on `php`: the plain [`FUNCTIONS`], then the owned
/// natives, each closure capturing the exact part or process fact it uses.
pub(super) fn register(php: &mut PhpRegistry<'_>, floor: &Floor) -> Result<(), ExtensionError> {
    php.register_functions(&FUNCTIONS)?;

    let reactor = floor.reactor();
    let facts = floor.facts();

    // --- fd-readiness reactor (ripht_fd_*): int handles, distinct from the
    //     capability ripht_reactor_* family ---
    // SAFETY: `FD_NOARG` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe { owned(php, c"ripht_fd_open", &FD_NOARG, with(&reactor, fd_open)) }?;
    // SAFETY: `FD_NOARG` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fd_socketpair",
            &FD_NOARG,
            with(&reactor, fd_socketpair),
        )
    }?;
    // SAFETY: `FD_ARM_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fd_arm",
            &FD_ARM_ARGINFO,
            with(&reactor, fd_arm),
        )
    }?;
    // SAFETY: `FD_ONE_INT_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fd_disarm",
            &FD_ONE_INT_ARGINFO,
            with(&reactor, fd_disarm),
        )
    }?;
    // SAFETY: `FD_POLL_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fd_poll",
            &FD_POLL_ARGINFO,
            with(&reactor, fd_poll),
        )
    }?;
    // SAFETY: `FD_READ_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fd_read",
            &FD_READ_ARGINFO,
            with(&reactor, fd_read),
        )
    }?;
    // SAFETY: `FD_WRITE_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fd_write",
            &FD_WRITE_ARGINFO,
            with(&reactor, fd_write),
        )
    }?;
    // SAFETY: `FD_ONE_INT_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fd_close",
            &FD_ONE_INT_ARGINFO,
            with(&reactor, fd_close),
        )
    }?;
    // SAFETY: `FD_ONE_INT_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fd_shutdown_write",
            &FD_ONE_INT_ARGINFO,
            with(&reactor, fd_shutdown_write),
        )
    }?;
    // --- std-streaming: a DUP of a process std fd (0/1/2) as a reactor handle ---
    // SAFETY: `STD_STREAM_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_std_stream",
            &STD_STREAM_ARGINFO,
            with(&reactor, std_stream),
        )
    }?;
    // --- process-events capabilities: every callback captures this floor's one
    //     execution-owned runtime ---
    // SAFETY: each arginfo table is static and built only from valid `ArgInfo` rows.
    unsafe {
        owned(
            php,
            c"ripht_reactor_wait",
            &WAIT_ARGINFO,
            with_facts(&facts, capability_wait),
        )
    }?;
    // SAFETY: as above.
    unsafe {
        owned(
            php,
            c"ripht_reactor_watch",
            &WATCH_ARGINFO,
            with_facts(&facts, capability_watch),
        )
    }?;
    // SAFETY: as above.
    unsafe {
        owned(
            php,
            c"ripht_reactor_unwatch",
            &WAITER_TOKEN_ARGINFO,
            with_facts(&facts, capability_unwatch),
        )
    }?;
    // SAFETY: as above.
    unsafe {
        owned(
            php,
            c"ripht_reactor_notify",
            &NOTIFY_ARGINFO,
            with_facts(&facts, capability_notify),
        )
    }?;
    // SAFETY: as above.
    unsafe {
        owned(
            php,
            c"ripht_reactor_consume_work",
            &WAITER_TOKEN_ARGINFO,
            with_facts(&facts, capability_consume_work),
        )
    }?;
    // SAFETY: as above.
    unsafe {
        owned(
            php,
            c"ripht_reactor_close",
            &ONE_HANDLE_ARGINFO,
            with_facts(&facts, capability_close),
        )
    }?;
    // --- outbound network: connect in Rust, hand PHP an opaque reactor handle ---
    // SAFETY: `NET_CONNECT_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_net_connect",
            &NET_CONNECT_ARGINFO,
            with(&reactor, net_connect),
        )
    }?;
    // SAFETY: `NET_CONNECT_RESULT_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_net_connect_result",
            &NET_CONNECT_RESULT_ARGINFO,
            with(&reactor, net_connect_result),
        )
    }?;
    // --- PHP children, and the self-kill that closes the reactor first on
    //     Windows ---
    let process_facts = Arc::clone(&facts);
    let process_reactor = Arc::clone(&reactor);
    // SAFETY: `PROCESS_RUN_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_process_run",
            &PROCESS_RUN_ARGINFO,
            move |call: &Call<'_>| process_run(&process_facts, &process_reactor, call),
        )
    }?;
    // SAFETY: `PROCESS_HARD_EXIT_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_process_hard_exit",
            &PROCESS_HARD_EXIT_ARGINFO,
            with(&reactor, process_hard_exit),
        )
    }?;

    // --- duplex: a persistent channel to a NAMED Rust endpoint ---
    let endpoints = floor.duplex();
    let opener = Arc::clone(&reactor);
    // SAFETY: `DUPLEX_OPEN_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_duplex_open",
            &DUPLEX_OPEN_ARGINFO,
            move |call: &Call<'_>| duplex_open(&endpoints, &opener, call),
        )
    }?;

    // --- operation fingerprint: the secret is owned by this floor's process
    //     facts and captured by both natives ---
    let mint_state = Arc::clone(&facts);
    // SAFETY: `FP_MINT_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fingerprint_mint",
            &FP_MINT_ARGINFO,
            move |call: &Call<'_>| fingerprint_mint(&mint_state.fingerprints, call),
        )
    }?;
    // SAFETY: `FP_VERIFY_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_fingerprint_verify",
            &FP_VERIFY_ARGINFO,
            move |call: &Call<'_>| fingerprint_verify(&facts.fingerprints, call),
        )
    }?;

    // --- offload jobs: a NAMED Rust job on the floor's pool ---
    let pool = floor.offload();
    // SAFETY: `OFFLOAD_CALL_ARGINFO` is a static of this module built only from
    // `ArgInfo` constructors.
    unsafe {
        owned(
            php,
            c"ripht_offload_call",
            &OFFLOAD_CALL_ARGINFO,
            move |call: &Call<'_>| offload_call(&pool, &reactor, call),
        )
    }
}

/// A body that runs `native` against the captured reactor.
fn with<N>(
    reactor: &Arc<Reactor>,
    native: N,
) -> impl for<'f> Fn(&'f Call<'f>) -> NativeResult<PhpValue> + Send + Sync + 'static
where
    N: Fn(&Reactor, &Call<'_>) -> NativeResult<PhpValue> + Send + Sync + 'static,
{
    let reactor = Arc::clone(reactor);

    move |call: &Call<'_>| native(&reactor, call)
}

fn with_facts<N>(
    facts: &Arc<ProcessFacts>,
    native: N,
) -> impl for<'f> Fn(&'f Call<'f>) -> NativeResult<PhpValue> + Send + Sync + 'static
where
    N: Fn(&ProcessFacts, &Call<'_>) -> NativeResult<PhpValue> + Send + Sync + 'static,
{
    let facts = Arc::clone(facts);

    move |call: &Call<'_>| native(&facts, call)
}

/// Registers `body` as the owned native `name`, answering `internal_error` when the
/// body fails or panics.
///
/// # Safety
///
/// `arginfo` must meet the contract of [`PhpRegistry::register_function`]: the
/// return-type row first, then parameter rows with process-lifetime names, every row
/// built by an `ArgInfo` constructor.
unsafe fn owned(
    php: &mut PhpRegistry<'_>,
    name: &'static CStr,
    arginfo: &'static [ArgInfo],
    body: impl for<'f> Fn(&'f Call<'f>) -> NativeResult<PhpValue> + Send + Sync + 'static,
) -> Result<(), ExtensionError> {
    let parameters = u32::try_from(arginfo.len().saturating_sub(1)).unwrap_or(u32::MAX);

    // SAFETY: the caller guarantees `arginfo` meets the contract; `parameters` is
    // its parameter-row count, so PHP reads no row past the table.
    unsafe {
        php.register_function(
            name,
            arginfo,
            parameters,
            protocol::refused_value("internal_error"),
            body,
        )
    }
}

/// Reads argument `n` as a non-negative handle id, or the refusal `bad_handle`.
fn handle_arg(call: &Call<'_>, n: usize) -> NativeResult<Result<u64, PhpValue>> {
    let handle = call.arg_value(n)?.int()?;

    Ok(u64::try_from(handle).map_err(|_| protocol::refused_value("bad_handle")))
}

/// `Ok(())` as `{ok}`, a refusal reason as its refusal value.
fn answered(result: Result<(), String>) -> PhpValue {
    match result {
        Ok(()) => protocol::ok_value([]),
        Err(reason) => protocol::refused_value(&reason),
    }
}

/// A new handle as `{ok, handle}`, a refusal reason as its refusal value.
fn handle_value(result: Result<u64, String>) -> PhpValue {
    match result {
        Ok(handle) => protocol::ok_value([("handle", PhpValue::from(handle as i64))]),
        Err(reason) => protocol::refused_value(&reason),
    }
}

/// `ripht_fd_open(): array` — opens the floor's poller (idempotent).
fn fd_open(reactor: &Reactor, _call: &Call<'_>) -> NativeResult<PhpValue> {
    Ok(answered(reactor.open()))
}

/// `ripht_fd_socketpair(): array` → `{ok, read, write}` opaque int handles.
fn fd_socketpair(reactor: &Reactor, _call: &Call<'_>) -> NativeResult<PhpValue> {
    Ok(match reactor.socketpair() {
        Ok((read, write)) => protocol::ok_value([
            ("read", PhpValue::from(read as i64)),
            ("write", PhpValue::from(write as i64)),
        ]),
        Err(reason) => protocol::refused_value(&reason),
    })
}

/// `ripht_fd_arm(int $handle, bool $readable, bool $writable): array`
fn fd_arm(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    let handle = handle_arg(call, 1)?;
    let readable = call.arg_value(2)?.bool()?;
    let writable = call.arg_value(3)?.bool()?;

    Ok(match handle {
        Ok(id) => answered(reactor.arm(id, readable, writable)),
        Err(refused) => refused,
    })
}

/// `ripht_fd_disarm(int $handle): array`
fn fd_disarm(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    Ok(match handle_arg(call, 1)? {
        Ok(id) => answered(reactor.disarm(id)),
        Err(refused) => refused,
    })
}

/// `ripht_fd_poll(?int $timeout_ns = null): array` → `{ok, events:[{handle,readable,writable}]}`,
/// with no events once the timeout or the time this run may take is over.
fn fd_poll(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    let requested = optional_int(call, 1)?;
    let timeout = protocol::clamp_timeout(requested, time_remaining(call))
        .map(|ns| Duration::from_nanos(ns.max(0) as u64));

    Ok(match reactor.poll(timeout) {
        Ok(events) => {
            let list = events
                .iter()
                .map(|readiness| {
                    PhpValue::assoc([
                        ("handle", PhpValue::from(readiness.id as i64)),
                        ("readable", PhpValue::from(readiness.readable)),
                        ("writable", PhpValue::from(readiness.writable)),
                    ])
                })
                .collect::<Vec<_>>();

            protocol::ok_value([("events", PhpValue::List(list))])
        }
        Err(reason) => protocol::refused_value(&reason),
    })
}

/// `ripht_fd_read(int $handle, int $max): array` → `{ok, data}`
///
/// A child's handle blocks until its data arrives, and only on macOS does the run's
/// time limit end that wait, so PHP reads after `ripht_fd_poll` reported the handle
/// readable.
fn fd_read(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    let handle = handle_arg(call, 1)?;
    let max = call.arg_value(2)?.int()?;
    let id = match handle {
        Ok(id) => id,
        Err(refused) => return Ok(refused),
    };
    let Ok(max) = usize::try_from(max) else {
        return Ok(protocol::refused_value("bad_max"));
    };

    Ok(match reactor.read(id, max, time_remaining(call)) {
        Ok(bytes) => protocol::ok_value([("data", PhpValue::string(bytes))]),
        Err(reason) => protocol::refused_value(&reason),
    })
}

/// `ripht_fd_write(int $handle, string $data): array` → `{ok, written}`
fn fd_write(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    let handle = handle_arg(call, 1)?;
    let data = call.arg_value(2)?.bytes()?;
    let id = match handle {
        Ok(id) => id,
        Err(refused) => return Ok(refused),
    };

    Ok(match reactor.write(id, data) {
        Ok(written) => protocol::ok_value([("written", PhpValue::from(written as i64))]),
        Err(reason) => protocol::refused_value(&reason),
    })
}

/// `ripht_fd_close(int $handle): array`
fn fd_close(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    Ok(match handle_arg(call, 1)? {
        Ok(id) => answered(reactor.close(id)),
        Err(refused) => refused,
    })
}

/// `ripht_fd_shutdown_write(int $handle): array`
///
/// Half-closes a socket handle's write side; a std-stream handle refuses with
/// `not_socket`.
fn fd_shutdown_write(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    Ok(match handle_arg(call, 1)? {
        Ok(id) => answered(reactor.shutdown_write(id)),
        Err(refused) => refused,
    })
}

/// `ripht_std_stream(int $which): array` → `{ok, handle}`
///
/// The request's reactor handle over a standard descriptor — `0`=stdin, `1`=stdout,
/// `2`=stderr — so PHP reads and writes it non-blocking and backpressured like any
/// socketpair handle. The first ask DUPs the std fd (never touching 0/1/2 themselves),
/// sets the duplicate non-blocking + CLOEXEC, and registers it; repeated asks return
/// that handle until it is closed or the request ends ([`Reactor::adopt_std`]). An
/// invalid `which`, or a dup/fcntl failure, is a refusal value (`bad_which` / the
/// syscall reason), never a throw across the boundary.
fn std_stream(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    let raw_which = call.arg_value(1)?.int()?;
    let Ok(which) = i32::try_from(raw_which) else {
        return Ok(protocol::refused_value("bad_which"));
    };

    Ok(handle_value(reactor.adopt_std(which)))
}

/// `ripht_net_connect(string $host, int $port, bool $tls): array` → `{ok, handle}`
///
/// Opens a non-blocking outbound TCP connection in Rust and returns an opaque
/// reactor handle. The addresses of `$host` are tried one after another while PHP
/// polls ([`Reactor::connect`]). An address that does not answer is given up only
/// after the system's own connect timeout. TLS is not supported and is refused with
/// `tls_unsupported`; an out-of-range port is refused with `bad_port`.
fn net_connect(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    let host = call.arg_value(1)?.string()?;
    let raw_port = call.arg_value(2)?.int()?;
    let tls = call.arg_value(3)?.bool()?;

    if tls {
        return Ok(protocol::refused_value("tls_unsupported"));
    }

    let Ok(port) = u16::try_from(raw_port) else {
        return Ok(protocol::refused_value("bad_port"));
    };

    Ok(handle_value(reactor.connect(host, port)))
}

/// `ripht_net_connect_result(int $handle): array` → `{ok: true}` once the connection
/// `ripht_net_connect` started is open.
///
/// PHP calls it after `ripht_fd_poll` reported the handle writable, and is refused
/// with `connect_pending` before that. `connect_failed: ` is followed by each
/// address and why it failed. A bad handle is refused with `bad_handle`.
fn net_connect_result(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    Ok(match handle_arg(call, 1)? {
        Ok(id) => answered(reactor.connect_result(id)),
        Err(refused) => refused,
    })
}

/// `ripht_process_run(array $options = []): array` → `{ok: true, handle: int, pid: int}` or a refusal.
///
/// Leases a booted child or starts one on demand. A child that still boots is waited
/// for, at most 5 seconds and never past `timeout_ms`, `max_execution_time` or the
/// host's deadline; then a new one starts. PHP exchanges one task and
/// reply over the handle and calls `ripht_process_reap` with the pid. A supplied
/// `timeout_ms` (1 through 3,600,000) counts from this call. When the deadline
/// kills the child, reaping it returns `timed_out: true`. `ripht_process_reap` waits
/// until the child ended, and only `timeout_ms` bounds that wait.
fn process_run(
    facts: &super::ProcessFacts,
    reactor: &Reactor,
    call: &Call<'_>,
) -> NativeResult<PhpValue> {
    let deadline = match call.num_args() {
        0 => None,
        1 => match call.arg_value(1)?.owned_value()? {
            PhpValue::List(items) if items.is_empty() => None,
            PhpValue::Array(items) => match items.as_slice() {
                [(native::PhpKey::String(key), PhpValue::Int(ms))]
                    if key == b"timeout_ms" && (1..=3_600_000).contains(ms) =>
                {
                    Some(Instant::now() + Duration::from_millis(ms.unsigned_abs()))
                }
                _ => return Ok(protocol::refused_value("invalid_options")),
            },
            _ => return Ok(protocol::refused_value("invalid_options")),
        },
        _ => return Ok(protocol::refused_value("invalid_options")),
    };
    let control = call.request_state::<Weak<ExecutionControl>>().cloned();
    Ok(
        match children::spawn_child(
            &facts.children,
            &facts.fingerprints,
            reactor,
            deadline,
            time_remaining(call),
            control,
        ) {
            Ok((handle, pid)) => protocol::ok_value([
                ("handle", PhpValue::from(handle as i64)),
                ("pid", PhpValue::from(pid)),
            ]),
            Err(refusal) => protocol::refused_with(refusal.reason(), refusal.message()),
        },
    )
}

/// `ripht_process_hard_exit(): never` ends this process at once: `SIGKILL` to
/// itself on Unix, `TerminateProcess` on itself on Windows, which closes the
/// reactor's handles first. No engine teardown, shutdown function, destructor, or
/// exit handler runs.
fn process_hard_exit(reactor: &Reactor, _call: &Call<'_>) -> NativeResult<PhpValue> {
    running::hard_exit(reactor)
}

/// `ripht_duplex_open(string $endpoint): array` → `{ok: true, handle: int}` or a
/// refusal VALUE (`unknown_endpoint`, or a socketpair reason).
///
/// Mints a socketpair, registers the PHP end as an opaque reactor handle, and hands the
/// other end to the NAMED endpoint's handler on a detached OS thread. The endpoint
/// registry is generic (name → handler carrying OPAQUE frame bytes); ripht never
/// interprets a frame's schema: the program that registers an endpoint defines it.
fn duplex_open(
    endpoints: &DuplexEndpoints,
    reactor: &Reactor,
    call: &Call<'_>,
) -> NativeResult<PhpValue> {
    let endpoint = call.arg_value(1)?.string()?;

    Ok(handle_value(endpoints.open(reactor, endpoint)))
}

/// `ripht_offload_call(string $job, string $input): array` → `{ok: true, handle: int}`
/// or a refusal VALUE (`unknown_job`, a socketpair reason, or `offload_queue: …`).
///
/// Queues the NAMED job with a copy of `$input` on the floor's thread pool and returns
/// the reactor handle PHP parks on and reads the one reply from
/// ([`OffloadPool::call`]). Both strings are borrowed only for this call; the job
/// never enters the engine.
fn offload_call(pool: &OffloadPool, reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    let job = call.arg_value(1)?.bytes()?;
    let input = call.arg_value(2)?.bytes()?;

    Ok(handle_value(pool.call(reactor, job, input)))
}

/// `ripht_process_kill(int $pid): array` → `{ok: true}` or a refusal.
///
/// Ends exactly `$pid` when it is a child `ripht_process_run` spawned and this
/// process has not reaped: `SIGKILL` on Unix, `TerminateProcess` through the
/// child's process handle on Windows (exit code 1). A pid reaped here is answered
/// `{ok: true}` without a signal, since the pid may now belong to another
/// process. Any other pid is refused `unknown_process`.
unsafe extern "C" fn zif_process_kill(execute_data: *mut c_void, return_value: *mut ReturnValue) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            protocol::refused_value("internal_error"),
            |call| {
                let pid = call.arg_value(1)?.int()?;

                Ok(match super::process_kill(pid) {
                    Ok(()) => protocol::ok_value([]),
                    Err(reason) => protocol::refused_value(&reason),
                })
            },
        )
    };
}

/// `ripht_process_reap(int $pid): array` → `{ok: true, exit: int}`,
/// `{ok: true, signal: int}`, `{ok: true, timed_out: true}`, `{ok: true}`, or a refusal.
///
/// Blocks until exactly `$pid`, a child `ripht_process_run` spawned, has ended,
/// then reaps it and reports its exit status or the signal that ended it; a
/// Windows child always reports an exit code, read after the wait, and its process
/// handle is closed. A child reaped before (here, or by a reaper outside the
/// floor) is `{ok: true}`. Any other pid is refused `unknown_process` without a
/// wait.
unsafe extern "C" fn zif_process_reap(execute_data: *mut c_void, return_value: *mut ReturnValue) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            protocol::refused_value("internal_error"),
            |call| {
                let pid = call.arg_value(1)?.int()?;

                Ok(match super::process_reap(pid) {
                    Ok(Exit::Exited(status)) => {
                        protocol::ok_value([("exit", PhpValue::from(i64::from(status)))])
                    }
                    Ok(Exit::Signaled(signal)) => {
                        protocol::ok_value([("signal", PhpValue::from(i64::from(signal)))])
                    }
                    Ok(Exit::Unobserved) => protocol::ok_value([]),
                    Ok(Exit::TimedOut) => protocol::ok_value([("timed_out", PhpValue::Bool(true))]),
                    Err(reason) => protocol::refused_value(&reason),
                })
            },
        )
    };
}

/// `ripht_fingerprint_mint(string $canonical_body): array` → `{ok: true, fp: string}`
/// or a refusal `{…reason: 'secret_unavailable'}` when no secret is installed
/// (FAIL-CLOSED). The MAC is HMAC-SHA256 over the exact bytes PHP hands us; Rust never
/// sees the wire's structure.
fn fingerprint_mint(state: &FingerprintState, call: &Call<'_>) -> NativeResult<PhpValue> {
    let body = call.arg_value(1)?.bytes()?;

    Ok(match state.mint(body) {
        Some(fp) => protocol::ok_value([("fp", PhpValue::from(fp.as_str()))]),
        None => protocol::refused_value("secret_unavailable"),
    })
}

/// `ripht_fingerprint_verify(string $canonical_body, string $fp): array` →
/// `{ok: true}` when a fresh MAC of the body matches `$fp` (CONSTANT-TIME compare), a
/// refusal `fingerprint_invalid` when it does not, or `secret_unavailable` when no
/// secret is installed. Never throws across the boundary.
fn fingerprint_verify(state: &FingerprintState, call: &Call<'_>) -> NativeResult<PhpValue> {
    let body = call.arg_value(1)?.bytes()?;
    let fp = call.arg_value(2)?.string()?;

    Ok(match state.verify(body, fp) {
        VerifyOutcome::Valid => protocol::ok_value([]),
        VerifyOutcome::Invalid => protocol::refused_value("fingerprint_invalid"),
        VerifyOutcome::SecretUnavailable => protocol::refused_value("secret_unavailable"),
    })
}

/// `ripht_process_memory(): array` → `{ok: true, rss: int, peak_rss: int}` in bytes,
/// or the refusal `rss_unavailable: <os error>`. The ok shape also carries
/// `rust_used`, `rust_allocations`, and `rust_allocated_total` when
/// [`crate::alloc::counters`] reads `Some`.
///
/// Reads the kernel's figures for the whole process ([`memory::read`]) and the Rust
/// heap counters; it takes no PHP value and holds nothing past the call.
unsafe extern "C" fn zif_process_memory(execute_data: *mut c_void, return_value: *mut ReturnValue) {
    // SAFETY: PHP supplies both pointers for this active native invocation.
    let _ = unsafe {
        native::invoke(
            execute_data,
            return_value,
            protocol::refused_value("internal_error"),
            |_call| Ok(memory::value(memory::read(), crate::alloc::counters())),
        )
    };
}

#[cfg(test)]
mod tests {
    use std::ffi::CStr;
    #[cfg(unix)]
    use std::io::{Read, Write};
    #[cfg(unix)]
    use std::thread;

    #[cfg(unix)]
    use ripht_host::process::capabilities::{CapabilityRuntime, CapabilityScope};
    #[cfg(unix)]
    use ripht_host::process::events::ProcessEventOptions;
    #[cfg(unix)]
    use ripht_php_sapi::native::{PhpValue, Registrations};
    #[cfg(unix)]
    use ripht_php_sapi::{CliRequest, Engine, SapiConfig};

    use super::FUNCTIONS;
    #[cfg(unix)]
    use super::{
        Duration, Instant, reactor_close, reactor_consume_work, reactor_notify, reactor_unwatch,
        reactor_wait, reactor_watch,
    };
    use crate::extension::ExtensionSet;
    #[cfg(unix)]
    use crate::extension::RegisteredExtensions;
    use crate::extension::floor::RuntimeFloorExtension;
    #[cfg(unix)]
    use crate::extension::floor::protocol;
    #[cfg(unix)]
    use crate::extension::floor::test_globals;

    /// Every refusal code the capability layer can answer a foreign token with.
    #[cfg(unix)]
    const REFUSALS: [&str; 7] = [
        "wrong_thread",
        "stale_handle",
        "invalid_handle",
        "wrong_kind",
        "wrong_process",
        "closed",
        "reentrant_call",
    ];

    /// Names the refusal `answer` carries, or `answered` when it is not a refusal.
    #[cfg(unix)]
    fn refusal_of(answer: &PhpValue) -> &'static str {
        REFUSALS
            .into_iter()
            .find(|reason| *answer == protocol::refused_value(reason))
            .unwrap_or("answered")
    }

    /// Every reactor native that takes a waiter (plus `notify`, handed the waiter in
    /// a sender's place), called on the current thread, as `name=refusal` lines.
    #[cfg(unix)]
    fn every_reactor_native(runtime: &CapabilityRuntime, waiter: &str) -> String {
        let clock = protocol::ProtocolClock::default();
        let pid = i64::from(std::process::id());
        let answers = [
            ("wait", reactor_wait(runtime, &clock, waiter, Some(0))),
            ("watch", reactor_watch(runtime, waiter, pid)),
            ("unwatch", reactor_unwatch(runtime, waiter, "token")),
            ("notify", reactor_notify(runtime, waiter)),
            (
                "consume_work",
                reactor_consume_work(runtime, waiter, "token"),
            ),
            ("close", reactor_close(runtime, waiter)),
        ];

        answers
            .iter()
            .map(|(name, answer)| format!("{name}={}\n", refusal_of(answer)))
            .collect()
    }

    /// The forked child's half: thread A (this thread, the copy the fork kept)
    /// claims the receiver into a waiter, proves the waiter live on A, then thread B
    /// names it with no scope, and — once A's scope is gone, since the layer allows
    /// one scope per process — under a scope of its own.
    #[cfg(unix)]
    fn off_thread_report(
        runtime: &CapabilityRuntime,
        scope: CapabilityScope,
        receiver: &str,
    ) -> String {
        let waiter = match runtime.after_fork(receiver, ProcessEventOptions::default()) {
            Ok(waiter) => waiter,
            Err(error) => return format!("after_fork={}\n", error.reason()),
        };
        let own = refusal_of(&reactor_wait(
            runtime,
            &protocol::ProtocolClock::default(),
            &waiter,
            Some(0),
        ));
        let mut report = format!("own_thread_wait={own}\n");

        let unscoped = waiter.clone();
        let unscoped_runtime = runtime.clone();
        report.push_str("[no_scope]\n");
        report.push_str(
            &thread::spawn(move || every_reactor_native(&unscoped_runtime, &unscoped))
                .join()
                .unwrap_or_else(|_| "panicked\n".to_string()),
        );

        drop(scope);
        let scoped_runtime = runtime.clone();
        report.push_str("[own_scope]\n");
        report.push_str(
            &thread::spawn(move || match scoped_runtime.enter() {
                Ok(_scope) => every_reactor_native(&scoped_runtime, &waiter),
                Err(error) => format!("scope={}\n", error.reason()),
            })
            .join()
            .unwrap_or_else(|_| "panicked\n".to_string()),
        );

        report
    }

    /// The capability layer binds a waiter to the thread that created it,
    /// so the floor needs no binding of its own. A real waiter is minted on thread A
    /// (after a fork, the only way the layer mints one), then named from thread B
    /// both without a capability scope and under B's own scope: every call is a
    /// refusal, never a success.
    #[cfg(unix)]
    #[test]
    fn a_waiter_used_off_its_creating_thread_refuses() {
        let _globals = test_globals();

        let report = thread::spawn(|| {
            let runtime = CapabilityRuntime::default();
            let scope = runtime.enter().expect("capability scope on thread A");
            let (sender, receiver) = runtime.create_channel().expect("wake channel");
            let (mut read_end, write_end) = std::io::pipe().expect("report pipe");

            // SAFETY: the child runs only this thread's code and leaves by `_exit`,
            // never unwinding into the harness or running the parent's destructors
            // on inherited state.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0, "fork failed");

            if pid == 0 {
                drop(read_end);
                let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    off_thread_report(&runtime, scope, &receiver)
                }))
                .unwrap_or_else(|_| "child panicked\n".to_string());
                let mut write_end = write_end;
                let written = write_end.write_all(report.as_bytes()).is_ok();
                drop(write_end);
                // SAFETY: `_exit` ends the child without running atexit handlers or
                // destructors that belong to the parent's process.
                unsafe { libc::_exit(if written { 0 } else { 1 }) };
            }

            drop(write_end);
            let mut report = String::new();
            read_end
                .read_to_string(&mut report)
                .expect("read the child's report");
            let mut status = 0;
            // SAFETY: `pid` is this thread's own direct child, reaped exactly once.
            let reaped = unsafe { libc::waitpid(pid, &raw mut status, 0) };
            assert_eq!(reaped, pid, "reap the child");
            assert!(
                libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0,
                "child status {status}: {report}"
            );

            let _ = runtime.close(&sender);
            let _ = runtime.close(&receiver);
            drop(scope);
            report
        })
        .join()
        .expect("thread A");

        let expected = [
            "own_thread_wait=answered",
            "[no_scope]",
            "wait=wrong_thread",
            "watch=wrong_thread",
            "unwatch=wrong_thread",
            "notify=wrong_kind",
            "consume_work=wrong_thread",
            "close=wrong_thread",
            "[own_scope]",
            "wait=wrong_thread",
            "watch=wrong_thread",
            "unwatch=wrong_thread",
            "notify=wrong_kind",
            "consume_work=wrong_thread",
            "close=wrong_thread",
        ];

        assert_eq!(report.lines().collect::<Vec<_>>(), expected, "{report}");
    }

    /// How long PHP with one second waits on the waiter it got from `receiver`, asking
    /// for no timeout.
    #[cfg(unix)]
    fn wait_with_one_second(
        registered: &RegisteredExtensions,
        runtime: &CapabilityRuntime,
        receiver: &str,
    ) -> Result<Duration, Box<dyn std::error::Error>> {
        let waiter = runtime
            .after_fork(receiver, ProcessEventOptions::default())
            .map_err(|error| error.reason())?;
        Registrations::new()
            .functions(registered.native_functions())
            .owned_functions(registered.owned_native_functions().to_vec())
            .configure(SapiConfig::new())?;
        Engine::start()?;
        let started = Instant::now();
        let _ = Engine::execute_cli(CliRequest::new().build_inline(format!(
            "set_time_limit(1); ripht_reactor_wait('{waiter}', null);"
        )))?;

        Ok(started.elapsed())
    }

    /// PHP runs in a forked process, the only one a waiter exists in.
    #[cfg(unix)]
    #[test]
    fn a_reactor_wait_ends_at_the_execution_time_limit() {
        let _globals = test_globals();
        let mut registered = ExtensionSet::new()
            .add(RuntimeFloorExtension)
            .build()
            .expect("the floor builds");
        let floor = registered.take_floor().expect("the floor");
        let runtime = floor.facts().capabilities.clone();
        let _scope = runtime.enter().expect("capability scope");
        let (_sender, receiver) = runtime.create_channel().expect("wake channel");

        // SAFETY: the child runs only this thread's code and leaves by `_exit`, never
        // unwinding into the harness or running the parent's destructors.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0, "fork failed");
        if pid == 0 {
            // SAFETY: `alarm` takes no pointer. It ends a child whose wait never does.
            unsafe { libc::alarm(10) };
            let waited = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                wait_with_one_second(&registered, &runtime, &receiver)
                    .map_err(|error| error.to_string())
            }));
            let ended = matches!(
                waited,
                Ok(Ok(waited)) if (Duration::from_secs(1)..Duration::from_secs(3)).contains(&waited)
            );
            if !ended {
                eprintln!("the wait: {waited:?}");
            }
            // SAFETY: `_exit` ends the child without running atexit handlers or
            // destructors that belong to the parent's process.
            unsafe { libc::_exit(i32::from(!ended)) };
        }

        let mut status = 0;
        // SAFETY: `pid` is this thread's own direct child, reaped exactly once.
        let reaped = unsafe { libc::waitpid(pid, &raw mut status, 0) };
        assert_eq!(reaped, pid, "reap the child");
        assert_eq!(status, 0, "the wait went past the limit");
    }

    /// Expected registration order for all 27 runtime-floor native functions.
    const CONTRACT_ORDER: [&str; 27] = [
        "ripht_fd_open",
        "ripht_fd_socketpair",
        "ripht_fd_arm",
        "ripht_fd_disarm",
        "ripht_fd_poll",
        "ripht_fd_read",
        "ripht_fd_write",
        "ripht_fd_close",
        "ripht_fd_shutdown_write",
        "ripht_std_stream",
        "ripht_reactor_wait",
        "ripht_reactor_watch",
        "ripht_reactor_unwatch",
        "ripht_reactor_notify",
        "ripht_reactor_consume_work",
        "ripht_reactor_close",
        "ripht_net_connect",
        "ripht_net_connect_result",
        "ripht_process_run",
        "ripht_process_kill",
        "ripht_process_reap",
        "ripht_process_hard_exit",
        "ripht_duplex_open",
        "ripht_fingerprint_mint",
        "ripht_fingerprint_verify",
        "ripht_process_memory",
        "ripht_offload_call",
    ];

    /// Verifies that both static and closure-backed natives register in the
    /// expected canonical order and cover all 27 runtime-floor functions.
    #[test]
    fn natives_register_in_contract_order() {
        let registered = ExtensionSet::new()
            .add(RuntimeFloorExtension)
            .build()
            .expect("the floor builds");
        let plain: Vec<&str> = FUNCTIONS
            .iter()
            .map(|function| {
                // SAFETY: every entry is built by `native()` from a `&'static CStr`,
                // so the pointer is a non-null, process-lifetime, nul-terminated name.
                let name = unsafe { CStr::from_ptr(function.registered_name()) };
                name.to_str().expect("native names are ASCII")
            })
            .collect();
        let owned: Vec<&str> = registered
            .owned_native_functions()
            .iter()
            .map(|function| function.name().to_str().expect("native names are ASCII"))
            .collect();
        let in_contract_order = |names: &[&str]| {
            CONTRACT_ORDER
                .iter()
                .filter(|name| names.contains(name))
                .copied()
                .collect::<Vec<_>>()
        };

        assert_eq!(plain.len(), 3);
        assert_eq!(owned.len(), 24);
        assert_eq!(plain, in_contract_order(&plain));
        assert_eq!(owned, in_contract_order(&owned));
        assert_eq!(registered.native_functions().len(), plain.len());
        assert!(
            CONTRACT_ORDER
                .iter()
                .all(|name| plain.contains(name) || owned.contains(name))
        );
    }
}
