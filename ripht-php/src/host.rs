//! The host seam: register the `ripht_*` native contract, bring up the embed
//! engine, and run a PHP entrypoint (in-process or in a forked child).

use std::os::fd::AsRawFd;
use std::path::PathBuf;

use nix::sys::wait::{WaitStatus, waitpid};
use nix::unistd::{ForkResult, fork, pipe};
use ripht::Engine;
use ripht::advanced::execution::SapiConfig;
use ripht::advanced::execution::native as sapi_native;
use ripht::execution::{ExecutionContext, ExecutionResult};

use crate::native;

/// Registers the `ripht_*` native contract and brings up the embed engine.
/// Process-global and idempotent; call once per process, on the carrier thread.
pub fn configure_and_start() {
    // `max_execution_time=0` matches the CLI default, but is set explicitly: the
    // reactor's `ripht_reactor_wait`/`ripht_fd_poll` may block indefinitely, and
    // protocol::clamp_timeout treats an unbounded budget as `None` (see its doc).
    let config = SapiConfig::new()
        .sapi_name("cli")
        .ini_entry("max_execution_time", "0");
    sapi_native::configure(config, &native::FUNCTIONS).expect("configure ripht_* native contract");
    Engine::start().expect("engine start");
}

/// Runs a PHP entrypoint with the given environment in this process.
pub fn run(script: PathBuf, envs: &[(&str, &str)]) -> ExecutionResult {
    let mut ctx = ExecutionContext::script(script);
    for (key, value) in envs {
        ctx = ctx.env(*key, *value);
    }
    Engine::execute(ctx).expect("execute php entrypoint")
}

/// Resolves a path under this package's `php/` directory.
pub fn php_path(relative: &str) -> PathBuf {
    let mut path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    path.push("php");
    path.push(relative);
    path
}

/// Runs a PHP entrypoint in a FORKED child (its own fresh engine), capturing its
/// stdout across a pipe and returning `(output, exit_code)` — how a Projectable
/// crosses a real process boundary. The caller must be single-threaded and must
/// NOT have started an engine (the parent only forks; the child starts).
pub fn run_child(script_rel: &str, envs: &[(&str, &str)]) -> (String, i32) {
    let (read_fd, write_fd) = pipe().expect("pipe");
    match unsafe { fork() }.expect("fork") {
        ForkResult::Child => {
            drop(read_fd);
            configure_and_start();
            let result = run(php_path(script_rel), envs);
            let body = result.body_string();
            let bytes = body.as_bytes();
            // SAFETY: write_fd is the inherited pipe write end, valid in this child.
            unsafe {
                libc::write(write_fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len());
                libc::_exit(result.exit_status());
            }
        }
        ForkResult::Parent { child } => {
            drop(write_fd);
            let read_raw = read_fd.as_raw_fd();
            let mut collected = Vec::new();
            let mut chunk = [0_u8; 8192];
            loop {
                // SAFETY: read_raw is the owned read end; chunk is a valid buffer.
                let read = unsafe { libc::read(read_raw, chunk.as_mut_ptr().cast(), chunk.len()) };
                if read < 0 {
                    // A signal- or would-block-interrupted read is retried; any
                    // other error ends collection rather than masquerading as EOF.
                    match std::io::Error::last_os_error().raw_os_error() {
                        Some(libc::EINTR | libc::EAGAIN) => continue,
                        _ => break,
                    }
                }
                if read == 0 {
                    break; // EOF: the child closed the write end.
                }
                collected.extend_from_slice(&chunk[..read as usize]);
            }
            let code = match waitpid(child, None) {
                Ok(WaitStatus::Exited(_, code)) => code,
                _ => 98,
            };
            // Returned verbatim — the child's stdout is not trimmed.
            (String::from_utf8_lossy(&collected).into_owned(), code)
        }
    }
}
