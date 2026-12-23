//! The `ripht_*` native functions the runtime floor registers — 28 in all, across
//! eleven families:
//!
//! - **fd reactor** (`ripht_fd_*`): the floor's readiness reactor over opaque
//!   integer handles ([`super::reactor`]).
//! - **std streaming** (`ripht_std_stream`): the request's DUP of a process standard
//!   descriptor (stdin/stdout/stderr) as one of those opaque reactor handles, made on
//!   the first ask and returned again until it is closed or the request ends, so
//!   `Io` reads/writes stdin/stdout/stderr non-blocking and backpressured.
//! - **offload** (`ripht_offload_thread`): hands CPU work to a Rust thread that
//!   signals completion through a reactor-polled socketpair.
//! - **net** (`ripht_net_connect`, `ripht_net_connect_result`): non-blocking
//!   outbound connect, resolved through the reactor as an opaque handle.
//! - **reactor capability** (`ripht_reactor_*`): version-stamped wrappers over the
//!   process-events capability layer (opaque `String` handles), which already
//!   refuses to hand PHP an fd/pid/pointer. A waiter is bound to the OS thread
//!   that created it by construction, so the floor keeps no thread binding of its
//!   own: every owned native captures the floor's capability runtime, whose
//!   execution scope records its calling thread and keeps the waiter table behind
//!   that check. Named from any other thread it is refused `wrong_thread`; sender
//!   operations alone use the runtime's synchronized sender store. Nothing can
//!   adopt a waiter onto another thread.
//! - **Rust-owned forking** (`ripht_process_run`): re-execs `current_exe` as a fresh
//!   sibling over an inherited socket, returning `{ok, handle, pid}` — PHP writes
//!   the init frame over `handle`, parks on it, reads the reply, and reaps `pid`.
//!   Until the engine entry wires the fork it refuses `fork_entry_unwired`.
//! - **spawned children** (`ripht_process_kill`, `ripht_process_reap`,
//!   `ripht_process_hard_exit`): a kill of and a reap of exactly one child
//!   `ripht_process_run` spawned (by pid on Unix, by process handle on Windows),
//!   refusing `unknown_process` for any other pid, and a self-kill that ends the
//!   process without engine teardown ([`super::children`]).
//! - **duplex** (`ripht_duplex_open`): opens a persistent bidirectional channel to a
//!   NAMED Rust endpoint over one reactor handle, minting a socketpair and handing one
//!   end to the endpoint's handler thread ([`super::duplex`]). The endpoint registry is
//!   generic (name → handler, OPAQUE frame bytes); ripht never interprets a frame.
//! - **operation fingerprint** (`ripht_fingerprint_*`): a per-message HMAC-SHA256 MAC
//!   over a PHP-canonicalized wire body — mint returns `{ok, fp}` or refuses
//!   `secret_unavailable`; verify constant-time compares and returns `{ok}`,
//!   `fingerprint_invalid`, or `secret_unavailable` ([`super::mac`]).
//! - **process memory** (`ripht_process_memory`): the process resident set size and
//!   its peak in bytes, `{ok, rss, peak_rss}`, plus `rust_used`, `rust_allocations`,
//!   and `rust_allocated_total` when the host binary installs
//!   [`CountingAllocator`](crate::alloc::CountingAllocator), or the refusal
//!   `rss_unavailable: <os error>` ([`super::memory`]).
//! - **offload jobs** (`ripht_offload_call`): runs a NAMED Rust job on the floor's
//!   thread pool with a copy of PHP's input and answers with a reactor handle the
//!   one reply is read from ([`super::offload`]). The job registry is generic
//!   (name → function, OPAQUE bytes in and out).
//!
//! Every handler shares one shape: the body runs inside [`native::invoke`] (or the
//! owned-native form of it), which contains any panic and writes a fallback value on
//! failure. A failure is returned as a *refusal value*, not an error — the boundary
//! never throws. All registration data ([`FUNCTIONS`] and every arginfo table) is
//! `'static`, because PHP retains the name and arginfo pointers for the life of the
//! process.
//!
//! The 25 natives that reach a floor part or process fact are owned natives
//! ([`register`]): each closure captures the exact owner it uses. The other 3 stay
//! plain `zif_` handlers in [`FUNCTIONS`].

use std::ffi::{CStr, c_void};
use std::hint::black_box;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

#[cfg(unix)]
use ripht_host::process::ProcessIdentity;
#[cfg(unix)]
use ripht_host::process::capabilities::CapabilityRuntime;
#[cfg(unix)]
use ripht_host::process::events::WakeStatus;
use ripht_php_sapi::native::{
    self, ArgInfo, Call, Function, Handler, NativeResult, NativeType, PhpValue, ReturnValue,
};

use super::children::{self, Exit};
use super::duplex::DuplexEndpoints;
use super::fork;
use super::mac::{FingerprintState, VerifyOutcome};
use super::memory;
use super::offload::OffloadPool;
use super::protocol;
use super::reactor::Reactor;
use super::sys::{self, Owned};
use super::{Floor, ProcessFacts};
use crate::extension::error::ExtensionError;
use crate::extension::php::PhpRegistry;

/// The floor's plain natives, in CONTRACT.md order: the ones that reach no floor
/// part. All data is `'static`, as PHP retains the name and arginfo pointers for
/// the life of the process.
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
const fn native(name: &'static CStr, handler: Handler, arginfo: &'static [ArgInfo]) -> Function {
    assert!(!arginfo.is_empty(), "arginfo needs its return-type row");

    // SAFETY: `name` and `arginfo` are `'static`, so PHP may keep both pointers
    // for the life of the process. `ArgInfo` is `#[repr(C)]` Zend arginfo, and the
    // assert above guarantees the return-type row PHP reads first. `handler` has
    // the `Handler` type, which is PHP's `zif_handler` signature. `num_args` is
    // the parameter-row count of that same table. The required count in row 0 is
    // the caller's to keep at or below that parameter-row count — `ArgInfo` exposes
    // no fields to check it here; the ripht-php native-registration test reflects
    // every native and proves it.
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
    ArgInfo::nullable(c"timeout_ns".as_ptr(), NativeType::Int, true),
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

// --- offload arginfo ---
static OFFLOAD_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 1),
    ArgInfo::required(c"work_units".as_ptr(), NativeType::Int),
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

// --- Rust-owned forking arginfo (no args: PHP builds the init frame and writes
//     it over the returned handle) ---
static PROCESS_RUN_ARGINFO: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::Array, 0),
    ArgInfo::required(c"options".as_ptr(), NativeType::Array),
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
    ArgInfo::nullable(c"timeout_ns".as_ptr(), NativeType::Int, true),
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

fn capability_wait(facts: &ProcessFacts, call: &Call<'_>) -> NativeResult<PhpValue> {
    let waiter = call.arg_value(1)?.string()?;
    let requested = optional_int(call, 2)?;
    let timeout = protocol::clamp_timeout(requested, call.execution_time_remaining());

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
    php.functions(&FUNCTIONS)?;

    let reactor = floor.reactor();
    let facts = floor.facts();

    // --- fd-readiness reactor (ripht_fd_*): int handles, distinct from the
    //     capability ripht_reactor_* family ---
    // SAFETY: `FD_NOARG` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe { owned(php, c"ripht_fd_open", &FD_NOARG, with(&reactor, fd_open)) }?;
    // SAFETY: `FD_NOARG` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_fd_socketpair",
            &FD_NOARG,
            with(&reactor, fd_socketpair),
        )
    }?;
    // SAFETY: `FD_ARM_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_fd_arm",
            &FD_ARM_ARGINFO,
            with(&reactor, fd_arm),
        )
    }?;
    // SAFETY: `FD_ONE_INT_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_fd_disarm",
            &FD_ONE_INT_ARGINFO,
            with(&reactor, fd_disarm),
        )
    }?;
    // SAFETY: `FD_POLL_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_fd_poll",
            &FD_POLL_ARGINFO,
            with(&reactor, fd_poll),
        )
    }?;
    // SAFETY: `FD_READ_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_fd_read",
            &FD_READ_ARGINFO,
            with(&reactor, fd_read),
        )
    }?;
    // SAFETY: `FD_WRITE_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_fd_write",
            &FD_WRITE_ARGINFO,
            with(&reactor, fd_write),
        )
    }?;
    // SAFETY: `FD_ONE_INT_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_fd_close",
            &FD_ONE_INT_ARGINFO,
            with(&reactor, fd_close),
        )
    }?;
    // SAFETY: `FD_ONE_INT_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_fd_shutdown_write",
            &FD_ONE_INT_ARGINFO,
            with(&reactor, fd_shutdown_write),
        )
    }?;
    // --- offload: CPU work on a Rust thread, signaled back through an offload
    //     socketpair the reactor already knows how to poll ---
    // SAFETY: `OFFLOAD_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_offload_thread",
            &OFFLOAD_ARGINFO,
            with(&reactor, offload_thread),
        )
    }?;
    // --- std-streaming: a DUP of a process std fd (0/1/2) as a reactor handle ---
    // SAFETY: `STD_STREAM_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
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
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_net_connect",
            &NET_CONNECT_ARGINFO,
            with(&reactor, net_connect),
        )
    }?;
    // SAFETY: `NET_CONNECT_RESULT_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    unsafe {
        owned(
            php,
            c"ripht_net_connect_result",
            &NET_CONNECT_RESULT_ARGINFO,
            with(&reactor, net_connect_result),
        )
    }?;
    // --- Rust-owned forking, and the self-kill that closes the reactor first on
    //     Windows ---
    // SAFETY: `PROCESS_RUN_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
    let process_facts = Arc::clone(&facts);
    let process_reactor = Arc::clone(&reactor);
    unsafe {
        owned(
            php,
            c"ripht_process_run",
            &PROCESS_RUN_ARGINFO,
            move |call: &Call<'_>| process_run(&process_facts, &process_reactor, call),
        )
    }?;
    // SAFETY: `PROCESS_HARD_EXIT_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type`, `ArgInfo::required` and `ArgInfo::nullable` rows.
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
    // `ArgInfo::return_type` and `ArgInfo::required` rows.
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
    // `ArgInfo::return_type` and `ArgInfo::required` rows.
    unsafe {
        owned(
            php,
            c"ripht_fingerprint_mint",
            &FP_MINT_ARGINFO,
            move |call: &Call<'_>| fingerprint_mint(&mint_state.fingerprints, call),
        )
    }?;
    // SAFETY: `FP_VERIFY_ARGINFO` is a static of this module built only from
    // `ArgInfo::return_type` and `ArgInfo::required` rows.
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
    // `ArgInfo::return_type` and `ArgInfo::required` rows.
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
/// `arginfo` must meet [`PhpRegistry::function`]'s arginfo contract: row 0 built by
/// [`ArgInfo::return_type`] or [`ArgInfo::return_type_nullable`], every later row by
/// [`ArgInfo::required`] or [`ArgInfo::nullable`] with a process-lifetime name.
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
        php.function(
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

/// `ripht_fd_poll(?int $timeout_ns): array` → `{ok, events:[{handle,readable,writable}]}`
fn fd_poll(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    let requested = optional_int(call, 1)?;
    let timeout = requested.map(|ns| Duration::from_nanos(ns.max(0) as u64));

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

    Ok(match reactor.read(id, max) {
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
/// `2`=stderr — so `Io` reads and writes it non-blocking and backpressured like any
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

/// `ripht_offload_thread(int $work_units): array` → `{ok, handle}` or a refusal
/// (a socketpair reason, or `offload_thread: …` when the thread cannot start).
///
/// Spawns a detached OS thread that runs `work_units` iterations of a pure-Rust
/// busy loop and then writes one byte to an offload socketpair. The read handle
/// is returned for PHP to arm with `onReadable`; the fiber suspends and the
/// reactor keeps serving other timers/fibers while the CPU work runs OFF the
/// PHP thread. The thread never enters the PHP engine, so the occupancy
/// model is untouched — this is the non-ZTS escape hatch for CPU-bound work.
fn offload_thread(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    let units = call.arg_value(1)?.int()?.max(0) as u64;

    Ok(offload_on(reactor, units, spawn_offload))
}

/// The read handle of an offload pair whose write end `spawn` hands to a thread
/// running `units` of work.
fn offload_on(
    reactor: &Reactor,
    units: u64,
    spawn: impl FnOnce(u64, Owned) -> std::io::Result<()>,
) -> PhpValue {
    let (read_id, write_fd) = match reactor.offload_pair() {
        Ok(pair) => pair,
        Err(reason) => return protocol::refused_value(&reason),
    };

    if let Err(error) = spawn(units, write_fd) {
        // Without its thread the handle never completes.
        let _ = reactor.close(read_id);

        return protocol::refused_value(&format!("offload_thread: {error}"));
    }

    handle_value(Ok(read_id))
}

/// `ripht_net_connect(string $host, int $port, bool $tls): array` → `{ok, handle}`
///
/// Connects outbound in Rust, registers the socket in the reactor, and returns an
/// opaque handle (no raw fd to PHP) that behaves like a socketpair handle. TLS is
/// refused for now (`tls_unsupported`); a bad port is refused (`bad_port`).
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

/// `ripht_net_connect_result(int $handle): array` → `{ok: true}` once the connect
/// initiated by `ripht_net_connect` has completed, or a refusal on failure.
///
/// The PHP side calls this after parking the handle on WRITABLE: `ripht_net_connect`
/// → arm/park writable → `ripht_net_connect_result`. A bad handle is refused
/// (`bad_handle`).
fn net_connect_result(reactor: &Reactor, call: &Call<'_>) -> NativeResult<PhpValue> {
    Ok(match handle_arg(call, 1)? {
        Ok(id) => answered(reactor.connect_result(id)),
        Err(refused) => refused,
    })
}

/// `ripht_process_run(array $options = []): array` → `{ok: true, handle: int, pid: int}` or a refusal.
///
/// Leases a booted child or starts one on demand. PHP exchanges one task and
/// reply over the handle and calls `ripht_process_reap` with the pid. A supplied
/// `timeout_ms` (1 through 3,600,000) counts from this call. When the deadline
/// kills the child, reaping it returns `timed_out: true`.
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
                    Some(
                        std::time::Instant::now()
                            + std::time::Duration::from_millis(ms.unsigned_abs()),
                    )
                }
                _ => return Ok(protocol::refused_value("invalid_options")),
            },
            _ => return Ok(protocol::refused_value("invalid_options")),
        },
        _ => return Ok(protocol::refused_value("invalid_options")),
    };
    let control = call
        .request_state::<std::sync::Weak<ripht_php_sapi::ExecutionControl>>()
        .cloned();
    Ok(
        match fork::spawn_child(&facts.fork, &facts.fingerprints, reactor, deadline, control) {
            Ok((handle, pid)) => protocol::ok_value([
                ("handle", PhpValue::from(handle as i64)),
                ("pid", PhpValue::from(pid)),
            ]),
            Err(reason) => protocol::refused_value(&reason),
        },
    )
}

/// `ripht_process_hard_exit(): never` ends this process at once: `SIGKILL` to
/// itself on Unix, `TerminateProcess` on itself on Windows, which closes the
/// reactor's handles first. No engine teardown, shutdown function, destructor, or
/// exit handler runs.
fn process_hard_exit(reactor: &Reactor, _call: &Call<'_>) -> NativeResult<PhpValue> {
    children::hard_exit(reactor)
}

/// `ripht_duplex_open(string $endpoint): array` → `{ok: true, handle: int}` or a
/// refusal VALUE (`unknown_endpoint`, or a socketpair reason).
///
/// Mints a socketpair, registers the PHP end as an opaque reactor handle, and hands the
/// other end to the NAMED endpoint's handler on a detached OS thread. The endpoint
/// registry is generic (name → handler carrying OPAQUE frame bytes); ripht never
/// interprets a frame's schema — the endpoint set and wire shape are consumer policy.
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

/// Spawns the detached offload worker: it runs `units` iterations of a pure-Rust
/// busy loop OFF the PHP thread, then signals completion with one byte on
/// `write_fd`. Kept a free function — not a closure nested in the handler's
/// `unsafe { native::invoke(..) }` — so the thread body stays outside that
/// `unsafe` scope. The worker never enters the PHP engine, so occupancy is
/// untouched.
fn spawn_offload(units: u64, write_fd: Owned) -> std::io::Result<()> {
    let spawned = sys::spawn_masked(
        thread::Builder::new().name("ripht-offload-thread".to_string()),
        move || {
            // `black_box(i)` keeps the loop a loop: without it LLVM replaces the sum
            // with its closed form on x86-64, and the burn returns at once.
            let mut acc = 0_u64;
            for i in 0..units {
                acc = acc.wrapping_add(black_box(i).wrapping_mul(2_654_435_761));
            }
            black_box(acc);

            // Signal completion with one byte, as a socket send, so SIGPIPE stays
            // suppressed if PHP already closed the read side (see `sys::send`).
            let sent = sys::send(&write_fd, &[1_u8], false);
            // An error is a closed peer (EPIPE) — harmless: dropping `write_fd`
            // below still delivers EOF/readable to the reactor.
            let _ = sent;
        },
    );

    spawned.map(drop)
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
    use std::fs::File;
    #[cfg(unix)]
    use std::io::{Read, Write};
    #[cfg(unix)]
    use std::thread;

    #[cfg(unix)]
    use ripht_host::process::capabilities::{CapabilityRuntime, CapabilityScope};
    #[cfg(unix)]
    use ripht_host::process::events::ProcessEventOptions;
    #[cfg(unix)]
    use ripht_php_sapi::native::PhpValue;

    use super::FUNCTIONS;
    #[cfg(unix)]
    use super::{
        reactor_close, reactor_consume_work, reactor_notify, reactor_unwatch, reactor_wait,
        reactor_watch,
    };
    use crate::extension::ExtensionSet;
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

    /// CONTRACT.md's native set, transcribed in the order it lists them.
    const CONTRACT_ORDER: [&str; 28] = [
        "ripht_fd_open",
        "ripht_fd_socketpair",
        "ripht_fd_arm",
        "ripht_fd_disarm",
        "ripht_fd_poll",
        "ripht_fd_read",
        "ripht_fd_write",
        "ripht_fd_close",
        "ripht_fd_shutdown_write",
        "ripht_offload_thread",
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

    /// The plain natives and the owned natives each register in CONTRACT.md order,
    /// and together they are the whole contract.
    #[test]
    fn natives_register_in_contract_order() {
        let registered = ExtensionSet::default()
            .extension(RuntimeFloorExtension)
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
        assert_eq!(owned.len(), 25);
        assert_eq!(plain, in_contract_order(&plain));
        assert_eq!(owned, in_contract_order(&owned));
        assert_eq!(registered.native_functions().len(), plain.len());
        assert!(
            CONTRACT_ORDER
                .iter()
                .all(|name| plain.contains(name) || owned.contains(name))
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_offload_thread_that_cannot_start_is_refused_and_its_handle_closed() {
        let reactor = super::Reactor::new();
        reactor.open().expect("open reactor");
        let mut write_end = None;

        let refused = super::offload_on(&reactor, 1, |_, write_fd| {
            write_end = Some(write_fd);
            Err(std::io::Error::other("no thread"))
        });

        assert_eq!(
            refused,
            super::protocol::refused_value("offload_thread: no thread")
        );
        let write_end = write_end.expect("the write end reached the spawn");
        assert!(
            super::sys::send(&write_end, &[1_u8], false).is_err(),
            "the read end is still open"
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_offload_thread_writes_one_byte_then_closes() {
        let (read, write) = super::sys::pair("offload_socketpair", false).expect("socketpair");
        super::spawn_offload(3, write).expect("the offload thread starts");
        let mut received = Vec::new();

        File::from(read)
            .read_to_end(&mut received)
            .expect("read the completion");

        assert_eq!(received, [1]);
    }
}
