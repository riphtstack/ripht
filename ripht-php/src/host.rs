//! The host seam: register the `ripht_*` native contract, bring up the embed
//! engine, and run a PHP entrypoint (in-process, in a forked child, or in a fresh
//! re-exec'd sibling for Rust-owned forking).

use std::os::fd::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::process::Command;

use ripht::Engine;
use ripht::advanced::execution::SapiConfig;
use ripht::advanced::execution::native as sapi_native;
use ripht::execution::{ExecutionContext, ExecutionResult};

use crate::fingerprint;
use crate::native;
use crate::reactor;

/// Env marker set on a re-exec'd child so its `run_php` takes the child-boot path
/// instead of running a script argument. Only this marker and the fd number cross
/// as env — the payload (autoload path, comproot, config snapshot, the wires) all
/// travel over the socket as the parent's init frame (CONTRACT.md § Rust-owned
/// forking): a config snapshot can exceed `ARG_MAX` and argv payload leaks in `ps`.
pub const FORK_CHILD_MARKER: &str = "RIPHT_FORK_CHILD";

/// Env carrying the inherited socketpair-end fd NUMBER to the re-exec'd child.
pub const FORK_CHILD_FD: &str = "RIPHT_FORK_CHILD_FD";

/// Env carrying the child's opaque reactor HANDLE (the adopted fd) to the child-boot
/// PHP, which reads the init frame and writes its reply through it.
pub const FORK_CHILD_HANDLE: &str = "RIPHT_FORK_CHILD_HANDLE";

/// TEST-ONLY operation-fingerprint secret for the sandbox host.
///
/// It exists ONLY so normal sandbox runs — and the re-exec'd fork child, which
/// inherits process env across `spawn` — have a secret so the `fp` mint/verify path is
/// exercised end to end. It is **NOT a production default**: the real per-install 0600
/// key-file secret is loaded by `crates/ripht`, and the natives fail closed
/// (`secret_unavailable`) whenever [`fingerprint::SECRET_ENV`] is unset. This value
/// must NEVER ship or be treated as the real secret source.
const TEST_FINGERPRINT_SECRET: &str = "ripht-sandbox-test-fp-secret-not-for-production";

/// Registers the `ripht_*` native contract and brings up the embed engine.
/// Process-global and idempotent; call once per process, on the carrier thread.
pub fn configure_and_start() {
    install_test_fingerprint_secret();

    // `max_execution_time=0` matches the CLI default, but is set explicitly: the
    // reactor's `ripht_reactor_wait`/`ripht_fd_poll` may block indefinitely, and
    // protocol::clamp_timeout treats an unbounded budget as `None` (see its doc).
    let config = SapiConfig::new()
        .sapi_name("cli")
        .ini_entry("max_execution_time", "0");
    sapi_native::configure(config, &native::FUNCTIONS).expect("configure ripht_* native contract");
    Engine::start().expect("engine start");

    // A std-stream handle is a pipe/tty, so the reactor writes it with `write`, which
    // — unlike a socket `send` with `MSG_NOSIGNAL` / `SO_NOSIGPIPE` — cannot suppress
    // SIGPIPE; a consumer that closes the read end would otherwise kill the host.
    // Ignore it process-wide so a closed application-stdout consumer can never do that.
    // Socket handles keep their per-send/per-fd suppression regardless. Set after
    // `Engine::start` so it wins over any disposition the engine bring-up installed.
    // SAFETY: called once at process start on the carrier thread; `signal` only sets a
    // disposition and touches no memory.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
}

/// Sets the TEST-ONLY fingerprint secret when the environment does not already carry
/// one, so the sandbox `fp` path is exercised while an externally-provided secret is
/// still respected. A fork child inherits it across `spawn`, so this parent-set value
/// reaches the child without argv/env plumbing at the call site.
fn install_test_fingerprint_secret() {
    if std::env::var_os(fingerprint::SECRET_ENV).is_some() {
        return;
    }
    // SAFETY: called once at process start on the carrier thread, before the engine
    // starts and before any additional thread is spawned; `setenv` is only unsound
    // under concurrent access, which this ordering rules out.
    unsafe {
        std::env::set_var(fingerprint::SECRET_ENV, TEST_FINGERPRINT_SECRET);
    }
}

/// Runs a PHP entrypoint with the given environment in this process.
pub fn run(script: PathBuf, envs: &[(&str, &str)]) -> ExecutionResult {
    let mut ctx = ExecutionContext::script(script);
    for (key, value) in envs {
        ctx = ctx.env(*key, *value);
    }
    Engine::execute(ctx).expect("execute php entrypoint")
}

/// Whether this process was re-exec'd as a Rust-owned fork child.
pub fn is_fork_child() -> bool {
    std::env::var(FORK_CHILD_MARKER).as_deref() == Ok("1")
}

/// Spawns a fresh sibling process for `ripht_process_run`: mints the AF_UNIX
/// socketpair, re-execs THIS binary (`current_exe`, so the child has the identical
/// static prefix and loaded extensions) in child-boot mode with the child socket end
/// inherited, and registers the parent end as an opaque reactor handle. Returns
/// `(handle, pid)`: PHP writes the init frame over `handle`, parks on it for the
/// reply, and reaps `pid`. The payload never crosses here — Rust owns only spawn,
/// fd-inheritance, and the parent-end handle.
pub fn spawn_child() -> Result<(u64, i64), String> {
    reactor::open()?;
    let (parent_handle, child_end) = reactor::spawn_socketpair()?;

    let exe = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            let _ = reactor::close(parent_handle);
            return Err(format!("current_exe: {error}"));
        }
    };

    let child_fd = child_end.as_raw_fd();
    let mut command = Command::new(exe);
    command
        .env(FORK_CHILD_MARKER, "1")
        .env(FORK_CHILD_FD, child_fd.to_string());

    match command.spawn() {
        Ok(child) => {
            let pid = i64::from(child.id());
            // The parent's copy of the child end is closed here so the child is the
            // only holder — a child that dies before replying then reaches the
            // parent's read as EOF, never a hang. Dropping `child` does NOT wait or
            // kill (std contract); PHP reaps the pid with `pcntl_waitpid`.
            drop(child_end);
            drop(child);
            Ok((parent_handle, pid))
        }
        Err(error) => {
            let _ = reactor::close(parent_handle);
            drop(child_end);
            Err(format!("spawn: {error}"))
        }
    }
}

/// The child-boot entry: adopt the inherited socketpair end into a fresh reactor and
/// run the bundled `fork_child.php`, handing it the opaque handle. That PHP reads the
/// parent's init frame, rehydrates and runs the `Runnable`, writes its `Completion`
/// frame back, and hard-exits before PHP shutdown — so control never returns here on
/// the success path. Reaching the tail means the child-boot did not self-exit.
pub fn run_fork_child() -> ! {
    let raw_fd: RawFd = std::env::var(FORK_CHILD_FD)
        .expect("RIPHT_FORK_CHILD_FD set on a fork child")
        .parse()
        .expect("RIPHT_FORK_CHILD_FD is an fd number");

    configure_and_start();
    reactor::open().expect("open child reactor");
    let handle = reactor::adopt(raw_fd).expect("adopt inherited fork fd");

    let handle_env = handle.to_string();
    let _ = run(
        php_path("fork_child.php"),
        &[(FORK_CHILD_HANDLE, handle_env.as_str())],
    );

    // The child-boot PHP SIGKILLs itself after flushing its reply; arriving here
    // means it did not, so exit non-zero WITHOUT writing to stdout (the reply
    // channel is the socket, never stdout).
    std::process::exit(97);
}

/// Resolves a path under this package's `php/` directory.
pub fn php_path(relative: &str) -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("php");
    path.push(relative);
    path
}
