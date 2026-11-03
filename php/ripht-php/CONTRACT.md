# The `ripht_*` native contract (the floor)

The stable native surface ripht-php's PHP adapters (`Ripht\Native\*`) call. **Consumers never call
these directly** — only ripht-php's adapters do (`SURFACE.md` § Layering).

**Floor 1.1.0: 28 natives (25 → 28).** It adds `ripht_process_kill`, `ripht_process_reap`, and
`ripht_process_hard_exit` (§ Spawned children), so `runProcess` and `ForkChild` end and reap a child without
`posix_*` or `pcntl_*`.

**Where the floor lives.** The 28 natives register inside `ripht` through `RuntimeFloorExtension`
(extension `ripht-runtime-floor` 1.1.0, `Capability::PhpNative`; `crates/ripht/src/extension/floor/mod.rs:89-127`),
compiled with the `native-functions` feature on Linux, macOS, and Windows (MSVC) (`crates/ripht/src/extension/mod.rs:43-44`).
A binary opts in by adding it to its extension set and entering `EngineProcess::enter` first in `main`
(`floor/process.rs:61-79`). Two host shapes do:

- **`ripht run`** — the CLI (`crates/ripht-cli/src/main.rs:264-303`, set built in `engine.rs:13-18`):
  SAPI name `cli`, an ephemeral fingerprint secret, and the script's Composer autoload as fork boot
  (`run.rs:57`, `:79-84`). On Windows `ripht run` enters the same floor (`main.rs:312-330`) with an
  ephemeral secret and the same fork boot (`run.rs:63-66`, `:79-84`); it is the only `ripht` command there.
- **A serve worker built on `run_application_worker_in`** (`crates/ripht/src/serve.rs:256-301`): SAPI name
  `embed`, the floor reset after every request (§ fd-readiness reactor). The host sets the fork boot and
  secret on the `EngineProcess` before calling it (`serve.rs:246`). No shipped binary calls it yet; its
  proof is `crates/ripht/tests/engine_floor_serve.rs`.

**Windows.** All 28 natives register with the same arginfo. Signals do not exist there
(`floor/mod.rs:29-33`): the six `ripht_reactor_*` natives refuse `unsupported_platform`
(`floor/natives.rs:459-551`). Reactor handles, std streams, outbound TCP, CPU offload, offload jobs, duplex
endpoints, fingerprints, process memory, and Rust-owned forking work; the per-section **Windows** notes
below state where their behavior differs.

The stage suite also runs under `crates/ripht-php-test-host` (floor + a test-only `echo` endpoint and
test-only offload jobs; test policy, never shipped). `composer test` (`tests/run.php`) routes each stage to one of the two binaries.

Every function returns an associative value: a success shape (`{ok:true, …}`) or a refusal VALUE
(`{protocol, kind:'refused', reason}` — note: NO `ok` key), never a PHP exception across the boundary.
Refusal and event-batch values carry a `protocol` version field; success shapes are unversioned (the
`Ripht\Native\*` adapter branches on `($r['ok'] ?? false) === true`, then reads the success keys).

## fd-readiness reactor (opaque int handles — never a raw fd to PHP)

- `ripht_fd_open(): {ok}` — open the floor's poller (idempotent; one `Reactor` per engine
  process, owned by the runtime floor the entered set registered, `floor/reactor.rs`).
- `ripht_fd_socketpair(): {ok, read, write}` — mint a socketpair; opaque int handles.
- `ripht_fd_arm(int handle, bool readable, bool writable): {ok}` — level-triggered interest.
- `ripht_fd_disarm(int handle): {ok}` — remove interest (keep the fd).
- `ripht_fd_poll(?int timeout_ns = null): {ok, events:[{handle,readable,writable}]}` — block (null = forever).
- `ripht_fd_read(int handle, int max): {ok, data}` · `ripht_fd_write(int handle, string data): {ok, written}`.
  `ripht_fd_read` returns AT MOST `READ_CAP` (1 MiB) bytes whatever `max` is — a short read, like `read(2)`;
  a caller that needs N bytes loops. `max` bounds the reply, never the allocation.
- `ripht_fd_close(int handle): {ok}`.
- `ripht_fd_shutdown_write(int handle): {ok}` — half-close a socket handle's write side (`SHUT_WR`): the
  far side reads EOF, and this side keeps reading and stays armed. Refusals: `not_socket` for a std-stream
  handle, `unknown_handle`, `bad_handle` for a negative id, `shutdown: <os error>` from the call itself.
- **Handles are request-scoped.** The floor's reset (`floor/reactor.rs:119-138`) closes every handle and
  restores the std fds' original flags; the id counter survives it, so an id held before a reset answers
  `unknown_handle` afterwards and is never reused (`:24-29`). The reset runs at `EngineProcess` shutdown
  or drop (`floor/process.rs:147-152`), when a fork child's boot PHP returns (`floor/fork.rs:333`), and in a serve
  worker after EVERY request — fatal, timeout, and abort included — before the host hears the request is
  done (`crates/ripht-php-worker/src/worker.rs:367`, `:387`; hook set at `serve.rs:298`).
- **One reactor per process, any carrier thread.** PHP can run on several OS threads under the engine's
  occupancy rule (never two at once), so the reactor is process-global rather than thread-local: every
  carrier thread sees the same handles. Occupancy means natives never contend for its lock.
- **Windows: a socket pair is loopback TCP** (`floor/sys/windows.rs:42-92`). A listener on `127.0.0.1:0`
  accepts the connecting end only when the accepted peer address equals that end's local address; a
  connection from anywhere else is dropped and one more accept is tried, and a second stranger refuses
  `<label>: peer_mismatch`. Both ends are non-inheritable and set `TCP_NODELAY`. `ripht_fd_socketpair`,
  offload replies, and the std relays all use this pair.
- **Windows: closing with unread data resets the connection.** A handle closed while bytes it never read
  are still queued sends RST, not FIN, so the far side's next read fails with a connection reset
  (`WSAECONNRESET`, 10054) instead of reading EOF (measured). A close after draining sends FIN and the far
  side reads EOF, as on Unix.

## CPU / blocking offload

- `ripht_offload_thread(int work_units): {ok, handle}` — run pure-Rust work on a detached OS thread;
  the returned handle becomes readable when done (park on it via the reactor). The non-ZTS escape hatch:
  CPU/blocking work runs OFF the carrier thread; the reactor stays live. (A sibling-PROCESS offload path
  is a reserved extension.) Work a host names and registers runs through `ripht_offload_call`
  (§ offload jobs).

## std streaming (`ripht_std_stream`)

Standard input/output/error as opaque reactor handles, so `Io::read`/`Io::write`/`Io::writeAll`
work over stdin/stdout/stderr non-blocking and backpressured — the same treatment a socketpair or
`ripht_net_connect` handle gets, no new handle protocol.

- `ripht_std_stream(int which): {ok, handle}` — `which` is `0`=stdin, `1`=stdout, `2`=stderr; a bad
  `which` or a dup/fcntl failure is a refusal VALUE (`bad_which` / the syscall reason). It returns the
  request's handle for that stream: the first call **DUPs** the std fd (`dup(which)` — it NEVER modifies
  fd 0/1/2 themselves; the originals stay usable for normal PHP output/echo), sets the DUP
  **non-blocking** (`O_NONBLOCK`) and `CLOEXEC` like every other handle, registers it as an ordinary
  reactor handle, and records it per stream in the reactor. Repeated calls return the same handle until
  it is closed (`ripht_fd_close`) or the request ends (the floor's reset); the next call after either
  dups afresh, never naming the closed id (`floor/reactor.rs` `adopt_std`). `ripht_fd_arm`/`poll`/`read`/
  `write`/`close` all apply to the returned handle exactly as to a socketpair end.
- **Three implementation facts a caller must know.** (1) The reactor writes a std handle with `write`,
  not `send`: a pipe/tty returns `ENOTSOCK` from `send`. SIGPIPE on that path is guarded by the host
  ignoring SIGPIPE process-wide (socket handles keep their per-send `MSG_NOSIGNAL` / `SO_NOSIGPIPE`).
  (2) A `dup` shares the open-file description, so the `O_NONBLOCK` set on the duplicate ALSO applies to
  the original 0/1/2. Under `ripht run`, PHP's `echo` is written to fd 1 through Rust's stdout
  (`crates/ripht/src/command.rs:381`, `:398-399`), so once `Std::out()` is adopted an `echo` into a full
  pipe fails with `EAGAIN` and ends the run with an output error: a script that adopts stdout writes
  through the handle. (3) Adoption is undone by the floor's reset, not by closing the handle: the first
  adoption of each std fd records its original `F_GETFL` flags (`floor/reactor.rs:158-175`), and the reset
  puts them back (`:136`, `:142-153`) — at `EngineProcess` shutdown, when a fork child's boot PHP returns,
  and at every serve request end. Under `ripht run`, SIGINT and SIGTERM restore the flags on both exit
  paths (§ signals). **Limitation:** a process ended by any other signal skips the reset, so the shared
  description (a terminal, a parent's pipe) stays non-blocking. That includes a fork child's normal exit,
  a self-`SIGKILL` after the reply is flushed (`ripht_process_hard_exit`, the last call in `ForkChild::main`): a fork child that adopts
  its inherited stdout or stderr leaves that description, shared with its parent, non-blocking.

**Binding note — application stdout ≠ transport stdout (the one place std streaming can silently corrupt
the transport):** **`Std::out()` MUST bind to the worker's PRIVATE application-stdout fd, NEVER the v7
framed-transport stdout** — the worker protocol puts framed RESPONSES on inherited stdout, so sharing that
fd for application stdout would interleave app bytes into response frames (protocol breakage). The PHP
surface ({@see \Ripht\Std}) is identical on every host — only what the process has on fd 0/1/2 differs.
`ripht_std_stream` always hands back a duplicate of the process's own fd 0/1/2 (`floor/reactor.rs` `adopt_std`); each host
makes that the right descriptor:

| Host | fd 0 → `Std::in()` | fd 1 → `Std::out()` | fd 2 → `Std::err()` |
|---|---|---|---|
| `ripht run` | the process's stdin | the process's stdout (also PHP `echo`) | the process's stderr |
| serve worker (`run_application_worker_in`) | **`/dev/null`**: reads EOF at once | the host's private application-stdout fd | the worker's inherited stderr |
| fork child (`ripht_process_run`) | `/dev/null` | inherited from the parent | inherited from the parent |

- **Serve worker, stdin.** Request frames arrive on the inherited stdin, but the worker moves them to a
  `CLOEXEC` duplicate only its input thread reads, and fd 0 becomes `/dev/null` before PHP runs, as under
  PHP-FPM (`crates/ripht-php-worker/src/worker.rs:512-555`). PHP's `STDIN` and `Std::in()` in a request
  therefore see EOF, and a process a request spawns never inherits the request pipe.
- **Serve worker, stdout.** Response frames move to a `CLOEXEC` duplicate of the inherited stdout, and the
  host's private application-stdout descriptor is `dup2`'d onto fd 1 (`worker.rs:560-625`). `Std::out()`
  therefore binds application stdout and never the frame transport, by construction.
- **Fork child.** `stdin` is `/dev/null`; stdout and stderr are inherited (`floor/fork.rs:113-115`, `:136`).

**STDERR is shared with diagnostics on every host:** no host has a private application-stderr fd.
`ripht_std_stream(2)` duplicates the fd 2 that Rust panics, `eprintln!`, and libc write to, so while it is
adopted a diagnostic written under pipe pressure can fail with `EAGAIN` and be dropped, until the reset
restores the flags (`floor/reactor.rs:578-582`).

**Windows: std streams are relay threads** (`crates/ripht/src/extension/floor/sys/windows_std.rs`). A
console, pipe, or file handle cannot join the reactor's poller, so `ripht_std_stream` returns one end of a
loopback socket pair (§ fd-readiness reactor) and one relay thread per stream bridges the other end to
`GetStdHandle(which)`. The process's own standard handles are never duplicated or modified, so the `dup`
and `O_NONBLOCK` facts above do not apply: `echo` and diagnostics stay blocking, and there are no flags to
restore.

- **Output encoding.** On a console the relay writes with `WriteConsoleW`: UTF-8 converted to UTF-16, a
  sequence split across writes carried to the next chunk, invalid bytes as U+FFFD. The console output code
  page is never changed. To a pipe or a file the relay writes the raw bytes with `WriteFile`. Output order
  holds across re-adoptions of the same stream.
- **16 KiB per-call write cap.** One write on a std handle accepts at most 16 KiB, and the pair buffers
  are 16 KiB (`:57`, `:116-118`), so `ripht_fd_write` returns a short count and a large `Io::writeAll`
  parks until the relay drains, as a full pipe parks on Unix. Windows accepts a whole 256 KiB send into a
  16 KiB send buffer, so the cap is what bounds a write (measured).
- **`echo` after handle output.** Under `ripht run` each PHP `echo` first waits, up to 2 s, for the stdout
  relay to deliver every byte PHP's stdout handles accepted (`crates/ripht/src/command/stdout.rs:56-66`),
  so echoed output lands after them; when the reader of stdout stalls past the bound, the `echo` proceeds.
- **stdin.** One reader thread, started by the first adoption, reads with `ReadConsoleW` (UTF-16 converted
  to UTF-8) or `ReadFile`. EOF, or a console line that starts with Ctrl+Z, is latched: every later
  adoption of stdin reads EOF at once.
- **Reset.** The floor's reset closes every PHP end, then drains the stdout and stderr relays and waits
  up to 2 s for them to exit (`:95-104`); a relay still writing past the bound keeps running and the next
  reset waits on it. Bytes the stdin reader already relayed into a PHP end that PHP never read are dropped
  at reset.
- `ripht_fd_shutdown_write` on a std handle refuses `not_socket`, as on Unix.

## process-events wait (cancellation/lifecycle AS EVENTS — no poll)

Opaque string waiter/token handles; no fd/pid/pointer ever crosses.

- `ripht_reactor_wait(string waiter, ?int timeout_ns = null): EventBatch` — block until an event or the
  (clamped) deadline; returns a versioned batch of `{kind: work_ready|signal|process_exited|source_closed|deadline, …}`.
- `ripht_reactor_watch(string waiter, int pid): {ok, token}` · `ripht_reactor_unwatch(waiter, token)`.
- `ripht_reactor_notify(string sender): {ok, status}` — cross-fork wake (coalescing).
- `ripht_reactor_consume_work(waiter, token)` · `ripht_reactor_close(handle)`.
- **One owner per PHP execution.** On Unix the host opens
  `EngineProcess::capability_scope()` immediately before entering PHP and keeps the non-send scope
  through request shutdown. The scope issues and operates the opaque handles against the same
  `CapabilityRuntime` captured by the owned floor-native closures. `run_application_worker_in`
  opens one scope per request; a custom `PhpWorker` supplies the same lifetime through `request_scope`.
  A waiter and receiver stay on the scope's execution thread; cross-thread access refuses
  `wrong_thread`, callback re-entry refuses `reentrant_call`, and `notify` given a waiter token refuses
  `wrong_kind`. Senders use the synchronized execution store and may run on serialized carrier
  threads. Scope drop clears every endpoint, sender, waiter, watch, and work token before the next
  execution; a forked child drops inherited waiters on its first access. `ripht run`, the test host,
  and re-executed crossing children open the scope at their PHP entry point. Reusable application
  workers must open one per request.
- **Windows:** all six natives register and refuse `unsupported_platform` (`floor/natives.rs:459-551`).

## outbound network

Local `ripht_fd_socketpair` covers IPC, but an outbound remote call needs a connected socket ON the
reactor, and PHP never touches a raw fd — so the connect happens in Rust and returns an opaque reactor
handle that behaves exactly like a socketpair handle (`ripht_fd_arm/poll/read/write/close` all apply).
The `ripht` floor implements both natives (`floor/natives.rs:781`, `:815`).

- `ripht_net_connect(string host, int port, bool tls): {ok, handle}` — start an outbound TCP connection in
  Rust (**non-blocking**: the socket is created, set non-blocking, and `connect` initiated accepting
  `EINPROGRESS`), register it, and return an opaque handle IMMEDIATELY — before the connection completes.
  PHP then arms WRITABLE + parks, and on the writable event calls `ripht_net_connect_result` to confirm.
  Because the wait is a reactor park, the Context deadline cancels an in-flight CONNECT (a black-holed host
  releases as `Cancelled`, not a ~75s hang) and an in-flight read (client-abort). TLS is refused
  (`tls_unsupported`). Keeps the "opaque handles, no raw fd to PHP" rule.
- `ripht_net_connect_result(int handle): {ok:true} | refusal` — check `getsockopt(SO_ERROR)` after a
  writable event: `{ok:true}` once connected, or a refusal (`connect_failed: …`) on a failed connect. Call
  it AFTER the writable park, never before.
- **Windows** (`floor/sys/windows.rs:101-127`): the connect accepts `WSAEWOULDBLOCK` where Unix accepts
  `EINPROGRESS`, and the result is the socket's pending `SO_ERROR` (`take_error`) read on the writable
  wake. `peer_addr` is never consulted: it names the target while the connect is still pending. A
  refused loopback connect reports only after about 2 s, because Windows retries a refused SYN before it
  fails the connect (measured), so a deadline shorter than that cancels the connect as `Cancelled` before
  the `connect_failed` refusal can arrive. A black-holed target never becomes writable; the deadline
  releases it.

## Rust-owned forking (`ripht_process_run`)

Runs a `Runnable` in a REAL fresh sibling process. The child is a **fresh spawn with no parent heap**
(never a copy-on-write fork of the running PHP heap) — so everything it needs is either RE-LOCATABLE (a
named, autoloadable class-string) or crosses as projected DATA. It runs on Linux, macOS, and Windows. The
spawn is Rust-owned, in `ripht` (`floor/fork.rs`, with the platform halves in `floor/fork/unix.rs` and
`floor/fork/windows.rs`).

- `ripht_process_run(): {ok:true, handle:int, pid:int}` — or a refusal VALUE
  (`{protocol, kind:'refused', reason}`): `fork_entry_unwired` when the binary never ran
  `EngineProcess::enter`, `fork_boot_unavailable` when the host set no fork boot (`floor/fork.rs:134-142`),
  or a preamble / spawn / current-exe failure. **The native takes NO payload
  args and does NOT park.** RUST does exactly four things: mint a connected pair (an AF_UNIX socketpair
  on Unix, the verified loopback TCP pair on Windows; neither end inheritable), write the
  Rust preamble frame to the parent end (below), re-exec
  `current_exe` in a child-mode (NOT `php <script>` — guarantees the identical static prefix + loaded
  extensions, incl. any `EngineExtension`) with the child socket-end inherited and `stdin` = `/dev/null`
  (`NUL` on Windows) (only the child-mode marker `RIPHT_FORK_CHILD=1` + `RIPHT_FORK_CHILD_FD`, the fd
  NUMBER on Unix and the `SOCKET` value on Windows, cross as env,
  and the child strips both from its environment before anything else runs, `floor/fork.rs:329-353`), and
  register the parent socket-end as an opaque reactor `handle`, record the child in the children table
  (§ Spawned children), and return `{handle, pid}` (`floor/fork.rs:134-175`). The parent closes its copy
  of the child end right after the spawn, so the child is the only holder.
- **The child inherits its standard streams and its socket, nothing else** — no descriptor or handle
  another thread opened during the spawn reaches it. macOS: `posix_spawn` with
  `POSIX_SPAWN_CLOEXEC_DEFAULT`, stdin opened on `/dev/null`, stdout and stderr kept, and the socket
  `dup2`'d to fd 3 (`floor/fork/unix.rs:47-98`). Linux: fork/exec, the child marking every descriptor
  from 3 up `CLOEXEC` (`close_range`, or one `fcntl` per descriptor on a kernel older than 5.11) and
  clearing the flag on its socket alone (`floor/fork/unix.rs:306-394`). Windows: `CreateProcessW` with
  `bInheritHandles` and a `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` of exactly four handles — the socket, `NUL`,
  and duplicates of stdout and stderr; the four are inheritable only while `CreateProcessW` runs, under a
  lock that serializes this process's spawns (`floor/fork/windows.rs:57-160`). The child starts with an
  empty signal mask and `SIGPIPE` at its default action on Unix.
- **The Windows child checks its socket before reading.** `SO_TYPE` must be a stream and the peer a
  loopback address; the child then makes the socket non-inheritable and reads the preamble under a
  receive timeout bounded by the same 5 s (`floor/fork/windows.rs:412-534`). A check that fails ends the
  child with status 98, as a bad preamble does. On Unix the child `fstat`s the descriptor as a socket
  (`floor/fork/unix.rs:398-425`).
- **The Rust preamble precedes PHP's init frame on the socketpair.** One frame `[u32-BE body_len]` whose body
  is `b"RPF"`, version byte `2`, `[u32-BE len][autoload path]`, `[u32-BE len][secret]` (empty when no secret
  is installed), then the INI section: `[u8 flags]` (bit 0 `ignore_php_ini`, bit 1 `ignore_cwd_ini`),
  four `[u32-BE len][bytes]` strings (`ini_path`, `executable_location`, `pretty_name`, `server_software`),
  `[u32-BE count]` and `count` pairs of `[u32-BE len][key][u32-BE len][value]`, at most 2 KiB in all
  (`floor/fork.rs`, `InheritedIni`). The section is the host's `SapiConfig` INI entries, `php.ini` policy and
  identity strings, recorded by `EngineProcess::start`; the frame is written
  before the child exists, so its bound keeps it inside an 8 KiB socket buffer. The child's Rust reads exactly that frame within 5 s and
  not a byte more, so PHP's init frame that follows is left for PHP; a missing, truncated, over-long, or
  unknown preamble ends the child with status 98 before the engine starts. Neither field ever enters
  environ or argv.
- **The fork boot is host policy.** The autoload path in the preamble is the one the host set with
  `EngineProcess::fork_boot` (`floor/process.rs:85-115`); on Windows a verbatim `\\?\` path is set in its
  plain form, which PHP can open. The child requires it and calls
  `\Ripht\Runtime\ForkChild::main()` (`floor/fork.rs:391-431`). `ripht run` resolves it best-effort from
  the script: the nearest Composer manifest from the script's directory upward, then that project's
  `vendor/autoload.php` (`crates/ripht-cli/src/run.rs:127-147`). No manifest, an unreadable or unparseable
  one, a missing autoload file, or a non-script action (`-r`, stdin) means no boot — the run continues, and
  `ripht_process_run` refuses `fork_boot_unavailable`.
- **PHP owns the protocol around that handle** (`Context::runProcess` via `Ripht\Native\Forking`): write
  the version-led init frame over `handle`, PARK the calling fiber on `handle` readable, read the reply
  frame, decode it to a `Completion`, and reap `pid` with `ripht_process_reap`. The park reuses the fd-readiness reactor
  (`parkOnReadable`), so it yields to the scheduler and is deadline-cancel-aware (a deadline releases the
  park → PHP kills + reaps the child). ~~**`autoload_path`, `comproot_class`, `config_snapshot`,
  `runnable_wire`, `crossed_wire` ALL travel in that init frame OVER THE SOCKET**~~ — superseded 2026-09-29, see [§ Child boot by path](#child-boot-by-path) —
  **`protocol`, `app`, `boot_path`, `config_snapshot`, `secret_keys`, `runnable_wire`, `crossed_wire` ALL
  travel in that init frame OVER THE SOCKET** — never argv/env (`config_snapshot` can exceed `ARG_MAX`;
  argv payload leaks in `ps`).
- **The `handle` is an ordinary reactor fd handle** — the SAME opaque handle a socketpair / `ripht_net_connect`
  returns, operated by the existing `ripht_fd_arm` / `ripht_fd_poll` / `ripht_fd_read` / `ripht_fd_write` /
  `ripht_fd_close` (no new handle-protocol natives; `ripht_process_run` is the only addition). **Its WAKE is
  fd-READINESS (the I/O poller), NOT Process-Events.** The child writes its reply → flushes → `_exit`, so the
  frame is READABLE on the parent end slightly BEFORE the child exits; `parkOnReadable` wakes on "frame
  arrived" (data) OR "child died" (EOF / read==0) in one primitive — covering the happy path AND
  crash-before-reply. An exit-wait (`ProcessEventWait`) would be strictly worse (later, and can't
  distinguish frame-ready from not-yet-exited), so the frame wake never waits on it. PHP reaps through
  `ripht_process_reap`, a blocking wait on exactly that pid (a child that writes a valid frame then hangs
  before it exits blocks that reap; a bounded wait is not part of this contract); Process-Events matters
  only to an asynchronous reap.
  Rust owns spawn + fd-inheritance + the handle; PHP owns the frame protocol + park + reap +
  locate/instantiate/rehydrate/invoke.
- ~~**Far-side allowlist source:** the child rebuilds its gating `Registry` by reading it off the comproot
  when the comproot also implements `Ripht\Contract\RegistryProvider::registry(): Registry` (a comproot
  without it → empty registry → every crossing `Refused`, a safe closed default). The parent's `Registry`
  is NOT inherited (no heap); it is REBUILT far-side, allowlist-before-instantiate.~~ — superseded 2026-09-29, see [§ Child boot by path](#child-boot-by-path)
- **Far-side allowlist source:** `App::$registry`, from the boot file the init frame's `boot_path` names.
  The parent's `Registry` is NOT inherited (no heap); the child builds it by evaluating that boot file,
  before any wire rehydrates (allowlist-before-instantiate).

  **Framing — REUSES the `ripht-php-worker` protocol v7 envelope (byte-identical, zero new framing):**
  the body carries its own `protocol`, the fork body schema version (`ProcessCodec::PROTOCOL`, 8),
  independent of the worker's v7; a reader on another body version fails closed (child: refusal
  `init_protocol_mismatch`; parent: `HostFault('reply_protocol_mismatch')`).
  - **Envelope = `[u32 big-endian length][body]`** (v7's exact frame; `worker_response.rs` frames as
    `(body.len() as u32).to_be_bytes()`, the stream is length-prefixed). The `{ok,kind,…}` /
    `{protocol,kind:'refused',…}` shapes below are the BODY; the u32-BE length is the envelope.
  - **Version in BOTH directions + a lead handshake.** The parent's FIRST frame is version-led (like v7's
    `init`); a child on a mismatched `protocol` refuses fast before interpreting any wire. BOTH reply frame
    kinds carry `protocol` (a reader reads the version without first knowing ok vs refusal).
  - **Flush-before-hard-exit (child-boot step 6):** write reply → FLUSH the socket → `_exit()`. A buffered
    reply dropped by `_exit()` would leave the parent parked to its deadline. The parent treats socket EOF
    without a complete frame as a `HostFault` (child died pre-reply), never a hang.
  - **PARK THE FIBER, never block the thread (mandatory):** PHP parks the calling fiber on `handle`
    readable (via `parkOnReadable`), so the scheduler runs other PHP on the same thread while the child
    runs, then resumes it when the reply frame arrives (the `runprocess` stage proves 5 ticker ticks
    complete during a far-side unit). A thread-blocking impl would deadlock the scheduler and violate the
    occupancy state machine (the park is what yields so no two PHP executions overlap on a thread). The
    Context DEADLINE cancels the park (deadline-aware like every `parkOnReadable`); on cancel PHP
    calls `ripht_process_kill` + `ripht_process_reap` + closes the handle (no zombie, no leaked fd). The native itself never
    parks — it returns `{handle, pid}` immediately.
  - **The reproducing tier is NOT passed whole — the child derives the identical-by-construction fields
    LOCALLY** (`buildFingerprint` from its own runtime, `cwd`/`os`/`arch` inherited, `env` minus the
    fork-reserved vars); passing them would invite a parent/child mismatch. **INVARIANT:** these are
    reproducing ONLY because they are immutable from root-boot onward (the seal-after-boot rule) — an app
    that mutates them after boot (`putenv()`, `chdir()`) diverges the child's fork-time base from the
    parent's boot-time base and breaks determinism. The ONE exception is `config_snapshot`:
    host-materialized configuration passed as data, because it is disk-read and NOT covered by that
    immutability (the child must never re-read config from disk). It is **captured at the CALL SITE**
    (per-call, not once at process start — a hot-reloaded/long-lived parent hands each child the snapshot
    current at its spawn; the child is deterministic w.r.t. the snapshot it was handed), and must be a
    **serialized deterministic blob** (same discipline as the wires — no live config object, no lazy disk
    callbacks). ~~The child assembles `ReproducingFacts` = locally-derived fields + the passed
    `config_snapshot`; it NEVER touches config on disk.~~ — superseded 2026-09-29, see [§ Child boot by path](#child-boot-by-path) The child assembles the `Boot` =
    locally-derived fields + the passed `config_snapshot` (the crossed app's slice only); it NEVER
    touches config on disk.
  - **Refusal placement splits by when it is knowable** (both surface as `Refused` from `runProcess`, never
    an exception over the socket, never silent base): `crossesFork()` false on a NAMED `$cross` value →
    PARENT-SIDE fast-refuse in `runProcess` BEFORE the native spawns (no wasted process); a non-autoloadable
    / unlisted `Runnable` (or crossed override) class → CHILD-SIDE refusal frame (~~the allowlist lives in the
    Registry the comproot rebuilds via `RegistryProvider`, known only after the child's comproot runs~~
    — superseded 2026-09-29, see [§ Child boot by path](#child-boot-by-path) — the allowlist is the registry the app's boot file builds, known only after the child
    evaluates it). An `app` the Runtime did not declare is refused PARENT-SIDE (`unknown_app`) before any
    other check or spawn.

**Child-boot protocol, Rust part (`floor/fork.rs:312-368`):** strip the two env markers → read the preamble
→ install the parent's endpoint table and the preamble's secret → start the engine (SAPI `cli`, the
preamble's INI entries, `php.ini` policy and identity strings, startup `max_execution_time=0` unless the host set it) and ignore
`SIGPIPE` → adopt the inherited socket as a reactor handle, passed to PHP
as the request variable `RIPHT_FORK_CHILD_HANDLE` → `require ini_get('auto_prepend_file');` when non-empty →
`require_once <preamble autoload>;
exit(\Ripht\Runtime\ForkChild::main());` → the floor reset, then exit with PHP's status. The last step runs
only when `ForkChild::main()` returns without replying; after a reply it hard-exits through
`ripht_process_hard_exit`, the last call in `ForkChild::main`.

**Child-boot protocol (PHP, in child-mode — the library's bundled bootstrap):** ~~(steps 0–6 below)~~ — superseded 2026-09-29, see [§ Child boot by path](#child-boot-by-path)
0. ~~read the handle Rust adopted from `RIPHT_FORK_CHILD_HANDLE`, READ the parent's version-led init frame
   off the socket, and verify `protocol` — a mismatch → refuse fast before interpreting any wire. The init
   frame carries `autoload_path`, `comproot_class`, `config_snapshot`, `runnable_wire`, `crossed_wire`.~~
1. ~~`require <autoload_path>` — a SPAWN INPUT (the child needs it before the comproot class can resolve),
   never a `HostFacts` field.~~
2. ~~resolve `comproot_class` (a `Ripht\Contract\Comproot` class-string) via the autoloader → instantiate.~~
3. ~~rehydrate `crossed_wire` → the NAMED crossed overrides, **allowlist-before-instantiate** (an unlisted
   or non-`Projectable` class never autoloads → refusal frame). `null`/empty → no overrides.~~
4. ~~`$comproot($reproducingFacts, $crossed)` → the far `Env`. **The comproot MUST be a PURE FUNCTION of
   `(ReproducingFacts, crossed)`** — no ambient reads (no I/O, globals, clock, random, or process
   identity); an ambient read breaks the seal-after-boot rule. This is what makes two children given the
   same `(facts, crossed)` produce the same far `Env` — required for correctness, retries, and remote
   spawn. The type gate keeps identity structurally out of `facts`; a separate consumer-side static gate
   enforces the side-effect-free + deterministic part. `$crossed` is the parent-projected, wire-carried,
   rehydrated named override set — explicit data, no identity read, so it does not weaken the gate.
   `buildFingerprint` is the runtime/build identity (static prefix + extension set), distinct from the
   operation fingerprint.~~
5. ~~rehydrate `runnable_wire` → the `Runnable`, same allowlist-before-instantiate gate (inline/anonymous
   or unlisted class → refusal frame — only a named, autoloadable, allowlisted class can cross).~~
6. ~~run the `Runnable` under a scope carrying the far `Env`, project its `Completion` back over the
   socket as the reply frame, hard-exit before any PHP shutdown.~~

### Child boot by path

**Child-boot protocol (PHP, in child-mode — the library's bundled bootstrap):**
0. read the handle Rust adopted from `RIPHT_FORK_CHILD_HANDLE`, READ the parent's version-led init frame
   off the socket, and verify `protocol` (the fork body schema, 8) — a mismatch → refusal
   `init_protocol_mismatch` before interpreting any wire. The init frame carries exactly `protocol`,
   `app` (the name, for diagnostics), `boot_path` (the real path the root resolved for that app),
   `config_snapshot` (that app's config slice), `secret_keys` (that app's redaction manifest),
   `runnable_wire`, `crossed_wire`. No class name crosses outside the wires.
1. build the `Boot` through `Runtime\FactsBuilder::build($config_snapshot)` — locally-derived fields plus
   the passed slice; never read from disk.
2. load `boot_path` through `Runtime\BootFile` — evaluated at most once per process (real-path keyed),
   with `$boot` in scope; the file returns a `Ripht\App`. Failures are refusal frames with class `''`:
   `boot_missing`, `boot_invalid` (no `App` returned), `boot_failed` (threw; never evaluated again),
   `boot_reentered` (loaded itself). The app's autoloader is already loaded by the Rust preamble step.
3. rehydrate `crossed_wire` through `App::$registry` → the NAMED crossed overrides,
   **allowlist-before-instantiate** (an unlisted or non-`Projectable` class never autoloads → refusal
   frame). Empty → `null`.
4. `($app->env)($boot, $crossed)` → the far env. **The env closure MUST be a PURE FUNCTION of
   `(Boot, crossed)`** — no ambient reads (no I/O, globals, clock, random, or process identity), and no
   static or global state that grows per call. `Ripht\Testing\Apps::assertReproducible` checks both in
   fresh processes; a consumer-side static-analysis rule is the recommended complement.
5. rehydrate `runnable_wire` through `App::$registry` → the `Runnable`, same gate (inline/anonymous or
   unlisted class → refusal frame).
6. run the `Runnable` under a scope carrying the far env, project its `Completion` back over the socket
   as the reply frame, hard-exit before any PHP shutdown.

Steps 0–6 run in `ForkChild::main` under two short runtimes: a bare one reads and decodes the init,
and a second one hands it to `ForkCore::produce` (the protocol check, then steps 1–6). When the init's
`app` is a string that follows the app-name grammar (`Apps::isName`), `boot_path` a non-empty string
with no NUL byte, `config_snapshot` an array and `secret_keys` a list of strings, and they build a valid
`AppEntry`, the second runtime declares that one app through `Apps::bootedAs`, under the name the
crossing used and as `main`, without booting it (`Runtime::runDeclaring`), so a unit there can cross
again and reaches no other app. Otherwise it runs bare. Either way every init frame gets a typed reply,
except when the booted app itself exits the process: a boot file that calls `exit()` ends the child with
its own status, and the parent sees `HostFault("child_no_reply")`. The typed replies: a frame cut short
is `HostFault("init_frame_eof")`, one over `Frame::MAX_BODY` `HostFault("child_boot_failed:
frame_too_large: <n>")`, one that holds no JSON object `init_frame_corrupt`, a skewed `protocol`
`init_protocol_mismatch`, a `boot_path` that is no loadable boot file `boot_missing`, `boot_invalid` or
`boot_failed`, and a field of the wrong type `HostFault("child_boot_failed: <message>")`. The app boots
only in step 2, inside the child's reply handling: a boot failure is its refusal, an env that throws is
`HostFault("child_boot_failed: <message>")`, and the env runs once per crossing.

One process boots one app: each crossing is its own spawn and names exactly one `boot_path`. The
deterministic in-process path runs steps 1–6 in the parent (through the same `ForkCore` and the same
per-process `BootFile` cache), so it proves the wiring, not isolation.

**Frame shapes** (versioned value protocol, refusal-as-value — same discipline as the rest of this
file): the reply is a `Completion` frame (`{protocol, ok:true, kind: completed|threw|cancelled|hostfault,
…}`) or a refusal VALUE (`{protocol, kind:'refused', class, reason}` — no `ok` key) when a class was
unlisted / non-projectable / not-runnable, or when a NAMED crossed override was not `Projectable`+
allowlisted. BOTH kinds carry `protocol` (version-readable without knowing ok-vs-refused).

## Spawned children (`ripht_process_kill`, `ripht_process_reap`, `ripht_process_hard_exit`)

`ripht_process_run` records each child's pid in a process-lifetime table behind a mutex
(`floor/children.rs`, recorded at `floor/fork.rs:159`, `:165`); on Windows the record also holds the
child's process handle. Kill and reap act on exactly a pid that table holds, so a child another part of
the host spawned is never signaled or reaped. `Ripht\Native\Forking` is
the only caller (`kill`, `reap`, `hardExit`); a refusal raises `ReactorFault`.

- `ripht_process_kill(int pid): {ok:true}` — or a refusal VALUE. Sends `SIGKILL` to exactly `pid`, never
  a process group and never `SIGTERM` first, while the pid is live in the table (`floor/children.rs:146-169`).
  A pid this process already reaped answers `{ok:true}` and is NOT signaled, because the pid may now belong
  to another process. Any other pid, including `0` and negatives, is refused `unknown_process`.
- `ripht_process_reap(int pid): {ok:true, exit:int} | {ok:true, signal:int} | {ok:true}` — or a refusal
  VALUE. Blocks until exactly `pid` ends (`waitid(P_PID, pid, WEXITED|WNOWAIT)`, without the table lock, so
  a kill from another thread ends the wait), then reaps it with `waitpid(pid, WNOHANG)` and marks it reaped
  under the lock, so no kill can slip between the reap and the mark (`floor/children.rs:178-236`). Never
  `waitpid(-1)`. `EINTR` is retried. `exit` is the child's exit status, `signal` the signal that ended it;
  neither appears when the child was reaped before (a second reap, or a reaper outside the table, `ECHILD`).
  A pid the table does not hold is refused `unknown_process` without any wait.
- `ripht_process_hard_exit(): never` — ends the calling process at once, with no PHP shutdown function,
  destructor, engine teardown, or exit handler: `SIGKILL` to itself on Unix, `TerminateProcess` on itself
  with status 137 on Windows (`floor/children.rs:401-443`). On Windows the floor's handles are closed and
  its std-stream relays drained first: a terminated Windows process resets every socket it still holds,
  and the peer loses whatever it had not read, so a reply closed beforehand reaches it with a FIN, as a
  Unix socket does under `SIGKILL`. `ForkChild::main()` calls it after the reply is flushed.
- The table remembers the last 1024 reaped pids; a kill or reap naming an older one is refused
  `unknown_process`, and is equally not signaled.
- **Windows: kill and reap go by the process handle, never by the pid** (`floor/children.rs:289-401`).
  The kill is `TerminateProcess(handle, 1)`; a child already exiting refuses it with `ERROR_ACCESS_DENIED`,
  and the kill then waits up to 5 s for it to end and answers `{ok:true}`. The reap waits on the handle
  (`WaitForSingleObject`, without the table lock), reads `GetExitCodeProcess` only after the wait (before
  it, 259 is `STILL_ACTIVE`), marks the pid reaped, and closes the handle: `{ok:true, exit:int}`, never
  `signal`; a killed child reports `exit` 1. The open handle keeps Windows from reusing the pid until that
  reap, so a kill can never reach another process. The same rules hold: unknown pids are refused, and a
  kill after the reap sends nothing.

## duplex (`ripht_duplex_open`)

A PERSISTENT bidirectional PHP↔Rust channel over ONE reactor handle to a NAMED Rust endpoint. TWO
INDEPENDENT framed streams (outbound commands + inbound events) are multiplexed on that handle. It is
NOT request/reply — a command has no paired reply, and events arrive unsolicited. The stage suite proves
the mechanism against the test host's `echo` endpoint.

- `ripht_duplex_open(string endpoint): {ok:true, handle:int}` — or a refusal VALUE
  (`unknown_endpoint` for an unregistered name or when no endpoint set is installed, a socketpair
  reason, or `duplex_spawn: …` when the handler thread cannot be created — the handle is closed first). RUST does exactly this: look
  the name up in the endpoint registry, mint a connected pair (an AF_UNIX socketpair on Unix, the
  loopback TCP pair on Windows; `floor/reactor.rs:434-454`), register the PHP end as an opaque
  reactor `handle` (returned), and hand the OTHER end to the named endpoint's handler on a detached OS
  thread. The handler runs OFF the carrier thread and never enters the PHP engine, so occupancy is
  untouched (exactly like `ripht_offload_thread`).
- **The `handle` is an ordinary reactor fd handle** — the SAME opaque handle a socketpair /
  `ripht_net_connect` / `ripht_process_run` returns, operated by the existing `ripht_fd_arm` /
  `ripht_fd_poll` / `ripht_fd_read` / `ripht_fd_write` / `ripht_fd_shutdown_write` / `ripht_fd_close`
  (`ripht_duplex_open` is the only duplex-specific native). Its WAKE is fd-READINESS (the I/O poller).
- **PHP side:** `Native\Duplex` is the only caller of `ripht_duplex_open`. `open()` raises a refusal as
  `ReactorFault`; `tryOpen()` maps `unknown_endpoint` (and a missing native) to `null` for an optional
  endpoint, which is how `Runtime::run` subscribes to `signals` (frames
  `{"kind":"signal","signal":"interrupt"|"terminate"}`; end of stream ends the watch). Every
  subscription opens with one `{"kind":"subscribed"}` frame, written once the host registered the
  subscriber and never preceded by a signal frame; `run()` waits up to 250 ms for it before `$main`
  starts, and only when `tryOpen` returned a handle.
- **Endpoint registry = a GENERIC `name → handler` map carrying OPAQUE frame bytes.** ripht NEVER
  knows a frame's schema and NEVER names a specific real endpoint — the endpoint set and the frame
  wire are CONSUMER POLICY. The test host (`crates/ripht-php-test-host`) registers a `"echo"` TEST endpoint
  that the `duplex`, `duplex_finish`, and `endpoint_registry` stages drive (it acks each command, steadily
  emits events, can drain slowly, touches a cleanup marker on EOF, and with `hold_on_eof=1` keeps its end
  open after reading EOF). `echo` is test policy: the shipped `ripht` refuses it
  `unknown_endpoint`; the `ripht` binary's own endpoint set is its policy (`crates/ripht-cli/src/engine.rs:13-18`).
- **The registry is extension-shaped and BOOT-FROZEN.** An engine extension that declares
  `Capability::Duplex` registers endpoints with `registry.duplex()?.endpoint(name, handler)`
  (`crates/ripht/src/extension/duplex.rs:56-107`, `:124-145`); `duplex()` without the declaration is
  `UndeclaredCapability`, and the capability is `CapabilityNotCompiled` without `native-functions`
  (`extension/set.rs:320`). ~~A handler is a `fn(DuplexSocket)` that owns its socket end and never enters PHP
  (`duplex.rs:34-43`); § The handler's socket.~~ — superseded 2026-10-05 by the next sentence. A handler is
  any `Fn(DuplexSocket) + Send + Sync + 'static`, stored as `Arc<dyn Fn(DuplexSocket) + Send + Sync + 'static>`;
  it owns its socket end and never enters PHP (`duplex.rs:57-77`); § The handler's socket. A host hands a
  handler what it needs by value: a closure that captures it. Every endpoint opened with that handler calls
  the same closure on its own thread, and the thread lets go of the handler when the call returns (tests
  `a_captured_value_reaches_each_endpoint_and_lives_with_its_registration`,
  `endpoints_with_different_captured_values_each_see_their_own`). The registry keeps the handler, and what
  it captured, for as long as the extension set is installed: the life of the process, because the PHP
  engine the endpoints serve is process-wide. A panic in the handler ends its endpoint's thread and leaves the
  handler registered (`floor/duplex.rs:107-115`). An endpoint name follows the extension-name grammar: 1–64 bytes of
  `[a-z0-9_-]`, first a lowercase letter; a bad name is `InvalidRegistration`. A name already registered,
  by any extension including the same one, is `RegistrationConflict` when the set builds — never
  last-wins, and the reported owner does not depend on the order extensions were added (`duplex.rs:11-18`).
  A `Duplex` extension enters the worker fingerprint beside `PhpNative` ones
  (`extension/fingerprint.rs:34-36`), so a serve host and its worker must link the same endpoint set.
  **Installation:** `EngineProcess::enter` installs the built set once, before any PHP runs — one install
  that serves both the duplex endpoints and the offload jobs (§ offload jobs); until then every open is
  `unknown_endpoint` (`floor/mod.rs:64-87`, `floor/process.rs:82`, `floor/duplex.rs:14-17`, `:59-67`).
  **Open-to-any-unit:** any scope may open a registered endpoint, and a `ripht_process_run` fork child boots
  with the SAME set (`floor/fork.rs:346`) — root ≡ fork. **Handler panics** are contained by `catch_unwind`
  inside the handler's thread — the thread ends, its socket end drops, PHP reads EOF — under
  `panic = "unwind"` only; a binary built with `panic = "abort"` loses that containment
  (`floor/duplex.rs:19-21`, `:101-111`). At `EngineProcess` shutdown the handler threads get a bounded join
  (`floor/process.rs:186-191`; 1 s on drop).
- **The handler's socket** (`crates/ripht/src/extension/floor/endpoint.rs`; exported from
  `ripht::advanced::extension`). `DuplexSocket` is the endpoint's end, one type on every platform, so a
  handler compiles unchanged on Unix and Windows. A handler adapts the socket inline, and may carry the host's
  values with it: `move |socket: DuplexSocket| serve(socket.into_std()…, &renderer)`.

  | Call | Result |
  |---|---|
  | `into_std()` (`:96-102`) | `DuplexStdStream` in **blocking** mode, whatever mode the socket had: `UnixStream` on Unix, `TcpStream` on Windows |
  | `into_tokio()` (`:116-122`) | `DuplexStream`, set non-blocking and registered with the current tokio runtime's I/O driver; **panics outside a tokio runtime context** |
  | `DuplexStream::into_split()` (`:136-138`) | `DuplexReadHalf` + `DuplexWriteHalf` (tokio's owned unix/tcp halves), both `Send + 'static` (asserted at compile time, `:57-66`) |
  | `poll_shutdown` (stream `:176-178`, write half) | half-close: PHP's end reads EOF, and the read half keeps receiving what PHP writes afterwards |
  | `DuplexSocket::pair()` (`:83-87`) | a connected pair, both blocking, from the floor's own backend, for tests |

  Errors from `into_std`/`into_tokio` are the OS error; the socket is closed then, so PHP reads EOF (or a
  reset on Windows, below). `DuplexStream`, `DuplexStdStream`, and the halves are platform aliases or
  newtypes, never an enum or a boxed trait object.
- **Windows: endpoints ride the loopback TCP pair** (§ fd-readiness reactor). An endpoint that drops its
  end with unread data resets the connection: PHP's next read fails with a reset instead of reading EOF.
  An endpoint that reads until PHP's half-close before it drops closes cleanly. The same holds in the
  other direction for a PHP close with bytes the endpoint never read.
- **Windows: a handler ticks in `WSAPoll`, never on a socket timeout.** A Windows endpoint never sets
  `SO_RCVTIMEO` or `SO_SNDTIMEO` (`set_read_timeout`, `set_write_timeout`): a send the timeout interrupts
  reports `WSAETIMEDOUT` after its whole buffer has reached the peer, so a writer that resumes from its own
  offset sends those bytes twice (measured: +262,144 B in 9 of 9 runs). A handler that needs a tick makes
  its socket non-blocking and waits one tick in `WSAPoll` (`POLLRDNORM|POLLRDBAND` before a read,
  `POLLWRNORM` before a write), or uses `into_tokio`. Any nonzero `revents`, `POLLHUP` or `POLLERR` alone
  included, means the next read returns data, `Ok(0)`, or the reset (10054). A blocked read sees PHP's
  half-close or close as `Ok(0)` (0 misses in 1,920 measured), so the macOS rule under **Endpoint handlers
  bound their reads** does not apply: on Windows a tick serves cancellation, not EOF. The system timer
  rounds a tick up, so a 10, 50 or 100 ms wait lasts about 16, 63 or 111 ms. The `console` endpoint
  ~~The `console` endpoint follows this ticking rule.~~ — superseded 2026-10-07: the console endpoint
  uses nonblocking readiness plus an explicit teardown wake on every platform, with no periodic socket
  tick. It remains registered on Linux, macOS and Windows.
- **The single-owner loop (PHP, {@see \Ripht\Duplex}).** Exactly ONE spawned fiber owns the handle;
  two fibers cannot share it because the reactor's `arm` is last-arm-wins (non-additive) and a park is
  one waiter per handle. The loop parks ONCE per turn on a COMBINED interest
  ({@see \Ripht\Runtime\Scheduler::parkDuplex}: arm readable always, writable only when there is
  pending) and services whichever side readied — readable → read + deliver an inbound event; writable →
  one non-blocking outbound drain step. **NO HEAD-OF-LINE BLOCKING:** the readable branch runs
  independently of the writable branch within a wake, and the writable branch NEVER loops to completion
  (a partial write leaves the remainder for the next writable wake), so a full outbound never delays
  inbound delivery. **DYNAMIC WRITABLE ARMING:** writable is armed only when there is pending, so a
  perpetually-writable idle socket does not busy-wake under level-triggering; `emit` nudges a parked
  idle loop to re-arm writable (`Scheduler::armDuplexWritable`). This is a Scheduler method over the
  existing reactor; the only natives the loop calls are the fd-reactor ones above.
- **Asymmetric backpressure ({@see \Ripht\Duplex\Policy}).** OUTBOUND is COALESCE_LATEST (one pending
  slot, replaced on each emit — drop stale, non-blocking) OR LOSSLESS (a bounded FIFO; a full queue
  PARKS `emit`, backpressure). INBOUND is ALWAYS lossless-bounded — an event is never coalesced or
  dropped; the source is backpressured instead (the handler runs inline in the loop, so while it runs
  the loop is not reading and the socket buffer fills back to the endpoint).
- **MAC per-endpoint — OFF local, ON remote (forward hook, NOT built).** A local endpoint (writing the
  private fd already means you are inside the process) leaves MAC off, the same reasoning as the
  operation fingerprint below. A remote endpoint over untrusted transit would carry a `fp` on every
  framed body; that path is reserved, not implemented here. Every endpoint is local (an in-process
  handler thread).
- **Framing = the v7 `[u32-BE len][body]` codec** ({@see \Ripht\Runtime\Frame}), byte-identical to the
  worker/fork envelope. On a PERSISTENT stream `Frame::tryTake` pops one complete frame at a time,
  leaving a partial tail buffered; a length prefix past `Frame::MAX_BODY` (an absurd length / corrupt
  stream) throws and the loop CLOSES the channel — a length-delimited stream carries no sync marker, so
  a malformed frame cannot resync, only close.
- **Observable RAII close.** `Duplex::close()` stops the loop, closes the handle (the endpoint's
  handler sees EOF and runs its own cleanup), and fires the registered close hook — consumer policy ripht
  never interprets. Far-side restore is the endpoint handler's own Drop guard on its own thread, never a
  PHP-side hook. Both streams stop.
- **Graceful half-close.** `Duplex::finish(float $timeoutSeconds = 2.0)` refuses later emits
  (`LogicException`; a lossless emitter parked on a full FIFO wakes and refuses the same way), nudges the
  loop with one writable wake, and the loop — once every accepted outbound frame is written — calls
  `ripht_fd_shutdown_write` exactly once. The endpoint reads EOF; the loop keeps delivering inbound
  until the endpoint closes its end, and that EOF tears the channel down (the close hook fires once).
  The caller PARKS until the teardown (`Scheduler::parkBlocked`, resumed by teardown), never polling.
  **Bound:** a timer fiber on the owning scope closes the channel at `$timeoutSeconds`, and `finish`
  throws `ReactorFault('duplex_finish_timeout')`; teardown cancels that timer. **Cancellation closes
  gracefully:** a cancel or deadline that reaches the `finish` caller's scope or the scope that owns the
  channel drops pending outbound (a partly written frame included; parked emitters refuse as on a closed
  channel), half-closes once, and keeps delivering inbound until the endpoint's EOF, for at most 1.5 s,
  under a detached scope the cancellation cannot reach. Then the channel tears down (the close hook fires
  once) and the original cancellation propagates: the loop's frame settles `Cancelled` with it, and a
  `finish` caller rethrows it after the teardown. The drain runs inside the loop's own frame, so a join,
  a reap, or `Runtime::run` returning waits for it; a refused half-close or an explicit `close()` ends it
  early. `close()` itself is immediate: it never waits on the endpoint, during a drain or not.
  **Idempotent:** on a closed, closing, or torn-down channel `finish` returns immediately; during a
  drain it waits for the teardown and returns. The close hook fires exactly once on every path — EOF,
  bound expiry, cancellation, and a refused emit. A second `finish` while one is waiting throws
  `LogicException`. Timeout validation precedes these state checks: an invalid or overflowing bound
  throws `ClockRefused` even when the channel would otherwise return immediately. A refused half-close
  (`fd_shutdown_write: …`) closes the channel and `finish` rethrows it.
- **Endpoint handlers do not block in `recv`.** On macOS a thread blocked in `recv` on an AF_UNIX stream
  socket can miss the wakeup for a half-close that lands just after the peer's last bytes: the end of
  stream is already readable (`recv(MSG_PEEK|MSG_DONTWAIT)` returns 0) but the sleeping thread is never
  woken, and a second `shutdown` wakes nothing. Measured with a standalone C socketpair repro (write a
  frame, then `shutdown(SHUT_WR)`, against a blocking reader thread): 8 lost wakeups in 60,000 runs on
  macOS 26.5.1 (2–7 in 40,000–60,000 earlier); none in 400,000 with `poll(2)` and no timeout followed by a
  `MSG_DONTWAIT` `recv`, and none with a 50 ms receive timeout and a retry. A handler waiting for the PHP
  side to finish waits in `poll` and reads without blocking, keeping a partly read frame; the floor's
  `signals` subscriber does (`floor/signals.rs`, `read_until_end`). A receive timeout also works but wakes
  the thread on every interval for as long as the endpoint lives, so it is not used for an endpoint that
  idles. A `finish` against a handler that blocks in `recv` can time out with `duplex_finish_timeout`
  although PHP half-closed on time.
- **Flush.** `Duplex::flush(float $timeoutSeconds = 2.0)` parks the caller until every outbound byte
  accepted so far is on the socket, then returns with the channel open. With nothing pending (empty
  slot/FIFO, no partly written frame) and no accepted output discarded it returns at once on any
  channel, closed or not. Otherwise the
  caller parks (`Scheduler::parkBlocked`) as a flush waiter and the loop resumes every waiter on the
  turn its last pending byte is written; under coalesce-latest a later emit replaces the slot and the
  wait covers the replacement. **Bound:** a timer fiber per flush on the owning scope resumes that
  waiter with `ReactorFault('duplex_flush_timeout')`; the channel stays open and its output stays queued.
  With output unwritten on a closed channel, or when the channel tears down (close, the endpoint's EOF,
  or a cancellation's drain) before it is written, `flush` throws `ReactorFault('duplex_closed')`. A
  cancellation's drain discards pending output; once a drain has discarded any, every later `flush`
  on that channel throws `ReactorFault('duplex_closed')` although nothing is pending. `close()` discards nothing — unwritten output stays pending, so the
  first rule already makes a later `flush` throw. A cancel on the caller's scope propagates as its `CancelSignal`. A
  flush from the channel's own inbound handler throws `LogicException`: that handler runs on the only
  fiber that writes. Timeout validation precedes the empty/closed checks, so an invalid or overflowing
  bound throws `ClockRefused` even when no output is pending. No new native.
- **Virtual clock.** Under `Runtime::deterministic()` a duplex loop parked on its handle holds the
  virtual clock unless `Duplex::holdTime(false)` released it. With no fiber ready and a handle parked,
  `Scheduler::waitForEvents` (1) polls with a zero timeout and serves whatever is ready, so ready input
  and the fibers it wakes always run before the clock moves; (2) if nothing was ready, every parked
  handle is released, and a timer, deadline, or idle point is ahead, sets virtual time to it and fires
  what is due; (3) otherwise polls in real time, as when no handle is released. **Held-clock limit:**
  while a handle that called `holdTime(true)` is parked and no I/O has been served for
  `Runtime(heldClockLimit: …)` real seconds (default 10, measured on the monotonic clock, not the
  virtual one), every fiber parked on such a handle resumes with
  `ReactorFault('duplex held the virtual clock for N s without input')`; the loop's frame settles
  `HostFault` and the channel tears down, and the caller reads the reason with `closedBy()`, set before
  the close hook fires. A handle that never called `holdTime` holds the clock as
  before and never reaches the limit. On a released channel `Duplex::finish` and `Duplex::flush` hold
  the clock for as long as they wait on the endpoint, a reply being owed, and release it again when
  they return. `Scheduler::closeHandle` drops a handle's clock state, so close,
  finish, cancellation, and a fault leave none behind. The real clock ignores all of it. No new native.

## signals (`ripht run`)

- **Observation.** `ripht run` calls `EngineProcess::observe_signals()` after the engine starts
  (`crates/ripht-cli/src/run.rs`); nothing else does, so `ripht serve` and its workers keep the default
  dispositions. **The stop bound is the host's:** `observe_signals()` bounds the process to 2 s
  (`EngineProcess::DEFAULT_STOP_BOUND`) to end its run after the first signal, and a host that embeds
  the floor sets its own with `EngineProcess::observe_signals_within(bound)`, refused with
  `EngineProcessError::StopBound` when the bound is zero or over one hour
  (`crates/ripht/src/extension/floor/process.rs`). `ripht run` keeps 2 s. Windows observes no signals,
  so it has no stop bound. One `sigaction` handler covers SIGINT and SIGTERM
  (`crates/ripht/src/extension/floor/signals.rs`). It records the first signal and writes one byte per
  delivery to a close-on-exec self-pipe; a watcher thread does the rest. No signal mask changes and no
  signal is ignored, so a process the script starts with `exec`/`proc_open` gets the default actions; a
  `pcntl_fork` child that shares the handler takes the default action itself.
- **Separate host cleanup.** `EngineProcess::observe_signals_for_shutdown()` uses the default
  2 s stop and 1 s cleanup budgets; `EngineProcess::observe_signals_with_cleanup(stop, cleanup)`
  sets both. Either fixes
  `D = t0 + stop` when the first signal is framed. The watcher releases floor work at `D` when the
  run has not ended. `SignalShutdownWatch::observed_stop()` returns the first framed signal and that
  exact `D` without consuming the watch, changing either deadline, or starting cleanup; before a framed
  stop it returns `None`, and repeated reads are stable. `SignalShutdownWatch::settle()` fixes
  `E = min(settled_at, D) + cleanup`, returns both deadlines in `SignalShutdown`, and shortens the
  watcher to `E`; unused stop time is never added to cleanup, and late settlement never restarts
  either budget. Both finite, positive budgets are capped at one hour. A second signal forces the
  exit during either phase. The one-budget observation methods and `ripht run` remain unchanged.
- **The `signals` endpoint.** The `ripht` binary registers it (`crates/ripht-cli/src/engine.rs`); only
  `ripht run` observes signals. A subscriber first receives `{"kind":"subscribed"}`, then
  `{"kind":"signal","signal":"interrupt"|"terminate"}` for the first signal. Where no watcher runs (a
  serve worker, a fork child, a process spawned by `ripht_process_run`), and when the script owns both
  signals, the endpoint ends the stream at once and PHP runs without signals.
- **A script's own handler wins.** `pcntl_signal` installs the last handler for its signal and Ripht no
  longer observes that signal. The endpoint reads both dispositions when PHP subscribes: when the script
  already owns both it ends the subscription; when it owns one, only the other is ever framed. A
  `pcntl_signal` installed later replaces Ripht's handler from then on.
- **Cooperative exit.** The first signal with a subscriber is framed to PHP, which cancels the root
  (`CancelCause::Interrupt|Terminate`; SURFACE § `Runtime::run`); open duplexes drain for at most 1.5 s
  (§ duplex) inside that. The watcher publishes the absolute stop deadline before it makes the signal
  visible; `SignalWatch::settle()` returns that same deadline in `SignalStop`, and the host calls
  `EngineProcess::shutdown_by(stop.deadline)`. Teardown never starts a second grace period. The handler
  is then reset to the default action and the signal re-raised, so a shell sees 130 or 143 whatever PHP
  returned. The run ends quietly: an uncaught root interrupt exits 130, a terminate 143, after teardown,
  with no fatal error or trace (SURFACE § `Runtime::run`, v1.24). The same holds for a root cancelled by
  `Context::interrupt()` with no signal, under any host. `SignalStop` and `ObservedSignal` are public on
  every platform; Windows has no observer until the separately versioned console-control implementation.
- **The daemon hold.** `Context::awaitCancel()` (SURFACE v1.29) is the one wait that ends only on a cancel
  or a signal frame. With the watch live it parks the loop in `ripht_fd_poll(null)`, which blocks until
  the reactor reports an event (`kqueue` or `epoll` through the `polling` crate, no timeout), so the signals
  endpoint's `subscribed` and `signal` frames are its wake. It adds no native and no timer.
  **Time limit.** `ripht_fd_poll` is not clamped to `max_execution_time`: only `ripht_reactor_wait`
  clamps its timeout to the remaining budget (`zif_reactor_wait` calls `protocol::clamp_timeout`,
  `zif_fd_poll` passes the timeout straight to the poller; `floor/natives.rs`). PHP's own timer keeps
  counting while the loop is blocked, so a non-zero limit (for example `set_time_limit(2)`) ends a hold
  whatever the host. Which fatal error ends it is a property of the loop's wait, not of the host. A loop
  whose only wait is the hold blocks in an unbounded `ripht_fd_poll`, which the timer's signal does not
  interrupt (the `polling` crate retries an interrupted `kevent` or `epoll_wait` with the same deadline),
  so PHP never regains control at the limit and its hard stage ends the process `hard_timeout` (2 s)
  later: `Maximum execution time of N+2 seconds exceeded (terminated)`, exit status 124, no stop hooks
  run (pinned by `a_time_limit_ends_a_hold_by_exit_124` in `crates/ripht-cli/tests/run_signals.rs`;
  measured under `ripht run` with `set_time_limit(2)`: `2+2 seconds exceeded (terminated)`, exit 124
  at 4.1 s). A loop with any bounded wait (a timer, a deadline, an idle point) returns to PHP at that
  wait's bound and gets the soft fatal error at the limit itself: `Maximum execution time of N seconds
  exceeded`, exit status 255 (measured under the same binary: the same hold beside a sibling fiber
  looping `Time::sleep(0.5)` ends at 2.0 s with `2 seconds exceeded`, exit 255). Under a supervising
  host that runs N workers, the parent restarts the worker either way, after its 100/200/400 ms backoff, and the
  restarted worker runs its ready entries again: a worker that "stays alive" after a `set_time_limit`
  is the role being restarted, not one process surviving. The timer is armed against wall-clock time on
  this platform (Apple Silicon; `Call::execution_time_remaining` in `ripht-php-sapi`).
  **Where a hold's 0 comes from.** A bare `SapiConfig` sets no `max_execution_time`, so PHP's built-in
  default of 30 s applies, armed at request start: a host whose config sets no entry and whose request
  carries no override gets the soft fatal error at 30 s, exit 255. A hold runs with 0 by one of three
  mechanisms. A `CliRequest` carries `max_execution_time=0` among its default INI overrides
  (`ripht-php-sapi/src/adapters/cli.rs`), and that is what `ripht run` and a consumer's script runner
  execute (measured: `ini_get('max_execution_time') === '0'` under both). A re-executed fork child starts with
  `max_execution_time=0` added by `InheritedIni::child_config` when the host set none
  (`floor/fork.rs`), and its boot PHP runs as a `CliRequest` as well; that is how a supervised worker
  boots. The test host sets the entry explicitly at start (`ripht-php-test-host/src/host.rs`). A host
  that runs a daemon hold through a request of its own sets `max_execution_time=0` explicitly, as the
  test host does, and no code in the process calls `set_time_limit`.
- **Forced exit.** A second SIGTERM or SIGINT (at once, whatever the stop bound), the one-budget stop bound passing
  without the run ending (2 s under `ripht run`), or a first signal with no subscriber (a script that
  never enters `Runtime::run`) ends the process from the watcher thread. One-budget observation uses
  the last 600 ms of that same absolute bound to release floor handles and let endpoint handlers restore
  process resources; it adds no later grace. At the deadline the watcher makes one non-blocking release
  attempt, restores standard-descriptor flags, writes one line to stderr, and re-raises the signal. PHP
  shutdown functions, destructors, and output buffers do not run on this path, and fork children are not killed.

## Operation fingerprint (`ripht_fingerprint_*`)

Proven by the `fingerprint`, `fingerprint_fail_closed`, and `secret_out_of_band` stages; exercised by the
capability tokens.

A per-message MAC on a projected wire — "OUR runtime minted this exact wire, unmodified." It is DISTINCT
from the Registry allowlist (which gates the op SHAPE, "class Foo may cross"): the MAC gives per-message
integrity, so a wire that was injected onto an untrusted medium, or a captured legit wire REPLAYED with
attacker-chosen args, is rejected. Load-bearing for UNTRUSTED TRANSIT (stored/queued jobs, remote spawn);
marginal for the local private-fd fork (writing that fd already means you're inside our process). Applied
UNIFORMLY — every projected wire carries `fp`.

- `ripht_fingerprint_mint(string canonical_body): {ok:true, fp:string}` — or a refusal
  (`{protocol, kind:'refused', reason:'secret_unavailable'}`) when no secret is installed
  (FAIL-CLOSED — see below). RUST computes a MAC over the given bytes with the installed secret.
- `ripht_fingerprint_verify(string canonical_body, string fp): {ok:true} | {…kind:'refused', reason}` —
  RUST recomputes the MAC over `canonical_body` and CONSTANT-TIME compares to `fp`: `{ok:true}` when it
  matches, a refusal (`fingerprint_invalid`) when it does not, or `secret_unavailable` when no secret is
  loaded. Never throws across the boundary.

**What is MAC'd + canonicalization (PHP-side) — the canon MUST be INJECTIVE, not merely deterministic:**
PHP owns wire-shaping, so PHP canonicalizes the FULL wire body EXCLUDING `fp` — `{v, class, args, id,
caps}` — and passes those bytes to the native. **Injectivity is a security requirement, not a nicety:** if
two DISTINCT bodies can canonicalize to the SAME bytes, a collision forges a wire without the secret. So
the canon is a SINGLE `json_encode` of the recursively key-sorted typed structure (`ksort` at every array
level, `JSON_THROW_ON_ERROR`) — NOT a delimiter concat (`class . '|' . …` blurs field boundaries:
`class="Fo",args="oBar"` must never equal `class="Foo",args="Bar"`). JSON is self-delimiting (quotes on
strings, brackets on arrays) and type-distinguishing (string `"1"` encodes as `"1"`, int `1` as `1`), so a
single typed JSON document over the sorted structure is injective.

**`json_encode` failure MUST refuse, never yield a silent empty canon:** `json_encode` returns `false` on
NaN/Inf floats (which pass `is_scalar`/`assertWireSafe`), malformed UTF-8, an unencodable value, or depth
overflow — and a silent empty/`false` canon would collide EVERY unencodable body to one MAC (forgeable). So
the canon uses `JSON_THROW_ON_ERROR` (never `JSON_PARTIAL_OUTPUT_ON_ERROR`), fixed flags at both ends; a
canon failure at VERIFY → `Refused('fingerprint_uncanonicalizable')` (never a passing empty-canon MAC), and
at MINT → throws loud (project-time, like `assertWireSafe`). The canon is computed as array→JSON over the
in-memory (decoded, key-sorted) PROJECTED args at BOTH ends — NEVER raw wire bytes at verify — so PHP's
`"1"`→`1` array-key normalization applies identically at mint and verify (transparent to the MAC), and no
live object ever reaches the canon input. (`Wire::derivedIdentity`'s
`class . '|' . json_encode(args)` concat is NOT the form to reuse here — it is a concat and only
identity-grade, not MAC-grade.) `id` is included: set once at project/mint, carried unchanged (never
recomputed at verify), so immutable-on-the-wire. `v` is inside the body, so a wire always verifies under
its own version. Rust holds ONLY the secret + the MAC primitive; it never sees the wire's structure.

**MAC primitive — a KEYED MAC, never a naive hash:** the construction MUST be HMAC (recommend
**HMAC-SHA256**) or an equivalent keyed MAC that is NOT vulnerable to length extension, with a
CONSTANT-TIME verify comparison. A bare `hash(secret . body)` is FORBIDDEN — it is length-extension-attackable
(an attacker appends bytes and extends the digest without the secret); HMAC's nested construction is immune.
Exact primitive is impl's choice WITHIN that constraint.

**Same-parsed-body invariant (no TOCTOU):** `Registry::rehydrate` verifies and constructs from the SAME
already-parsed received wire structure — it MUST NOT re-parse or re-derive the body between verify and
construct (else an attacker crafts input where the canon-for-verify differs from the structure-used-to-
construct: verify passes on form A, construct runs form B). One received wire array, canonicalized once
for verify, its `class`/`args` used directly for construct.

**Wire + Registry integration (PHP):** `Wire::project` adds `fp` = `ripht_fingerprint_mint(canonical
body)` to the produced wire. `Registry::rehydrate` FIRST recomputes the canonical body from the received
wire (minus `fp`) and calls `ripht_fingerprint_verify` → `Refused('fingerprint_invalid')` /
`Refused('fingerprint_unavailable')` BEFORE any allowlist/construct gate. MAC'ing `caps` too closes
cap-escalation on a captured wire (an attacker can't add caps), on top of the far Registry re-check.

**Capabilities are typed enums on the API, opaque string tokens on the wire — and the far-side check
NEVER instantiates a Capability from a wire token.** `HasCapabilities::requiredCapabilities()` and
`Registry::declare` carry `list<Capability>` (a `Capability` is a CASE of an enum implementing
`Ripht\Contract\Capability`, which `extends \UnitEnum`), but `Wire::project` mints each to a
`FQCN::CaseName` token through the SINGLE shared `Wire::capabilityToken(Capability): string` (from
`->name` — a pure enum has no `->value`, and the FQCN prefix keeps two enums that both define a `Read`
collision-free), SORTS the token strings, and writes them as the wire's `list<string>` `caps`. **The Rust
native authenticates that `list<string>`.** Mint and check MUST use that identical serialization or the
gate silently mis-matches. **The far-side cap check stays STRING-LEVEL:** `Registry::rehydrate` serializes
each GRANTED enum to its token with the same `Wire::capabilityToken` and compares each wire token as an
OPAQUE STRING (`in_array($wireToken, $grantedTokens, true)`). It NEVER materializes a `Capability` from a
wire token — no `constant()`, no `ReflectionEnum`, no `Enum::from()`/`::tryFrom()`/`::cases()` driven by
the untrusted wire string, anywhere in the decode path — and caps are NEVER stored on the rebuilt object
(nothing downstream to populate). This is allowlist-before-instantiate applied to caps: instantiating an
enum the wire names would reopen the class-from-untrusted-input vector the allowlist exists to close, so an
unknown, forged, or renamed token simply misses `in_array` → `Refused('ungranted')` (FAIL-CLOSED), even
under a VALID MAC. If a real `list<Capability>` is ever needed far-side, rebuild it from the GRANTED
(trusted, in-process) enums, never from the wire.

**Secret = EPHEMERAL per root process, Rust-held, FAIL-CLOSED (security-critical).**
- **Minted per root process.** `FingerprintSecret::ephemeral()` fills 32 bytes from the OS random source
  (`floor/mac.rs:73-83`); the host installs it once with `EngineProcess::fingerprint_secret`
  (`floor/process.rs:107-116`; a second install is refused). `ripht run` and the test host install one at
  start (`crates/ripht-cli/src/run.rs:57`); a wire minted by one root process verifies only inside that
  process tree, never across runs.
- **Held in Rust only.** The bytes live in process memory (`floor/mac.rs:52`), never in `environ`, argv, or
  PHP; `getenv('RIPHT_FP_SECRET')` is `false` in root and fork alike (the `fingerprint` and
  `secret_out_of_band` stages).
- **Crosses to a fork child in the preamble only** (`floor/fork.rs:130`, installed child-side at `:351-353`).
  A key longer than 64 bytes crosses as its SHA-256 digest, which HMAC-SHA256 treats as the same key
  (`floor/mac.rs:137-143`).
- **Pluggable key file.** `FingerprintSecret::from_key_file(path)` loads a persisted key for a host that
  wants one: a regular file of 16–1024 bytes with no group or other permission bits (0600 or stricter;
  anything looser is refused `Permissive`), and a missing file is `Ok(None)` (`floor/mac.rs:85-127`). No
  shipped host reads a key file. The key file is Unix-only (`floor/mac.rs:108-110`); a Windows host uses
  the ephemeral secret.
- **Fail-closed.** With no secret installed, mint and verify refuse `secret_unavailable` — there is NO
  hardcoded or default secret anywhere (`floor/mac.rs:13-17`). The test host's `--no-fp-secret` exists to
  prove exactly that (the `fingerprint_fail_closed` stage). NOT per-build: a secret inside the distributed
  binary is forgeable by the untrusted parties the MAC targets.

**Reserved:** anti-replay. A per-message MAC stops forge + tamper but permits verbatim replay (resubmit an
unchanged captured wire). If stored-job double-execution matters, add a nonce / one-time-id INTO the MAC —
a separate anti-replay layer, not the fingerprint's core job.

## process memory (`ripht_process_memory`)

Proven by the `memory` stage, the `floor/memory.rs` and `crates/ripht/src/alloc.rs` unit tests, and
`crates/ripht/tests/alloc_counters_installed.rs`.

- `ripht_process_memory(): {ok:true, rss:int, peak_rss:int, rust_used?:int, rust_allocations?:int,
  rust_allocated_total?:int}` — the resident set size of the whole
  process and its peak, in bytes, or the refusal `rss_unavailable: <os error>` when the kernel read fails.
  It reads libc on Unix and `K32GetProcessMemoryInfo` on Windows (`crates/ripht/src/extension/floor/memory.rs`):

  | OS | `rss` | `peak_rss` |
  |---|---|---|
  | Linux | `/proc/self/statm` field 2 × `sysconf(_SC_PAGESIZE)` | `getrusage(RUSAGE_SELF).ru_maxrss` × 1024 |
  | macOS | `proc_pidinfo(PROC_PIDTASKINFO)` → `pti_resident_size` | `getrusage(RUSAGE_SELF).ru_maxrss` (bytes) |
  | Windows | `K32GetProcessMemoryInfo(GetCurrentProcess())` → `WorkingSetSize` | the same call's `PeakWorkingSetSize` |

  The two figures are sampled separately, so `peak_rss` is reported as at least `rss`.
- **Rust heap counters, present only when the host binary installs `CountingAllocator`.** Only a binary
  names its `#[global_allocator]`, so the floor cannot count Rust allocations itself. A host binary that
  installs `ripht::alloc::CountingAllocator<A>` gets three more ok keys, read from
  `ripht::alloc::counters()` (`crates/ripht/src/alloc.rs`); without the wrapper the keys are absent, never
  zero, so the shape is a strict superset. The shipped `ripht` installs it over `System`
  (`crates/ripht-cli/src/main.rs`).

  | key | meaning |
  |---|---|
  | `rust_used` | bytes in Rust allocations not yet freed, at their requested sizes (a resize moves it by the size difference) |
  | `rust_allocations` | Rust allocations not yet freed (a resize keeps the count) |
  | `rust_allocated_total` | bytes handed out since process start, never decreasing: each allocation adds its size, each resize its new size |

  The wrapper updates the counters with relaxed atomics after the inner allocator succeeds, in one of 16
  shards on separate 128-byte lines, chosen per thread, so concurrent threads rarely share a cache line.
  A read sums the shards without a lock. The loads are separate, so a reading taken while other threads
  allocate may pair one update with the state before another; the sums are clamped so the live figures are
  never below zero and `rust_allocated_total` is never below `rust_used`. The counters become readable
  at the wrapper's first allocation, which the Rust runtime makes before `main` on Linux and macOS and
  the host makes before the engine starts on Windows, so a host that installs the wrapper never answers
  without them. PHP's Zend heap and C libraries' direct `malloc` calls stay
  outside the counters; `rss` covers them.
- The resident size covers the Zend heap, the Rust host, loaded libraries, and thread stacks. The heap
  alone is PHP's own `memory_get_usage()` family, which `Ripht\Memory::snapshot()` reads beside this
  native (SURFACE.md § Memory).
- **Not exposed: chunk counts.** php-src exports `zend_memory_usage`, `zend_memory_peak_usage`,
  `zend_memory_reset_peak_usage`, `zend_mm_gc`, `zend_mm_get_heap`, `zend_mm_get_storage`, and the
  custom-handler hooks. The live and cached chunk counts are private fields of `struct _zend_mm_heap`
  whose offsets depend on compile flags, so the floor does not read them; exposing them would need an
  allocator Ripht owns.
- `Ripht\Native\Memory::tryRead()` is the only caller. It returns null without the native or on
  `rss_unavailable`, and raises `ReactorFault` on any other refusal. It maps the three Rust keys to
  `rustUsed`, `rustAllocations`, and `rustAllocatedTotal`, each null when its key is absent.

## offload jobs (`ripht_offload_call`)

Proven by the `offload` stage on the test host, `crates/ripht/tests/engine_extension_offload.rs`, and the
`floor/offload.rs` unit tests.

- `ripht_offload_call(string job, string input): {ok:true, handle:int}` — or a refusal VALUE:
  `unknown_job` (an unregistered name, or no set installed yet), a socketpair reason, or
  `offload_queue: <reason>` when the pool cannot start (the handle is closed first). RUST does exactly
  this (`crates/ripht/src/extension/floor/offload.rs:82-107`): look the name up in the installed set, open
  the reactor, mint an offload socketpair, register its read end as the returned `handle`, copy `input`
  (no PHP string outlives the call), and queue the task.
- **The reply.** A pool thread runs `catch_unwind(|| job(&input))`, writes ONE reply, and drops its end, so
  PHP reads the reply and then EOF (`:170-188`):

  | Bytes | Meaning | PHP outcome |
  |---|---|---|
  | `[0x00][reply]` | the job returned `Ok(reply)` | the reply string |
  | `[0x01][utf-8 message]` | the job returned `Err(message)` | `Ripht\Offload\JobFailed` (`Threw`), its message naming the job |
  | `[0x02]` | the job panicked | `ReactorFault('offload: job_panicked')` (`HostFault`) |
  | nothing | no reply was written | `ReactorFault('offload: no_reply')` (`HostFault`) |

- **The pool.** A fixed pool of `available_parallelism()` threads, started by the first call, fed by one
  FIFO `mpsc` queue whose receiver sits in a static `Mutex` (`:109-167`). Pool threads never enter the PHP
  engine, so occupancy is untouched. A job panic is contained on its pool thread, which keeps serving, under
  `panic = "unwind"` only; the process panic hook still reports it on stderr.
- **Cancellation discards the result.** A cancelled or deadlined caller's park throws and its handle closes
  (`Ripht\Offload::call`'s `finally`); a serve worker's per-request reset closes it too. A job already
  running runs to its end and its reply write fails with `EPIPE`, which is ignored — `SO_NOSIGPIPE` on
  macOS (`floor/reactor.rs`, `offload_pair`) and `MSG_NOSIGNAL` on Linux keep that write from raising
  `SIGPIPE` (`floor/offload.rs:205-236`). A queued task whose caller already closed is skipped before it
  runs; that skip is an optimization, the `EPIPE` discard is the guarantee. The skip polls the reply end for
  `POLLIN` and reads `POLLHUP` (`:190-203`): on macOS an AF_UNIX stream socket whose peer closed reports
  `POLLHUP` only when an event is requested — `poll` with `events = 0` reports nothing (measured). No
  cancellation reaches the job itself.
- **Windows.** The offload pair is a loopback TCP pair (§ fd-readiness reactor). A reply written to a
  closed caller fails with a reset and is ignored the same way; Windows has no `SIGPIPE`. The skip asks
  `WSAPoll` for a hang-up or an error, and treats readable plus a one-byte peek that reads EOF or a reset
  as a closed caller (`floor/sys/windows.rs:166-197`).
- **The registry is extension-shaped and BOOT-FROZEN**, exactly like duplex endpoints. An engine extension
  that declares `Capability::Offload` registers jobs with `registry.offload()?.job(name, job)`
  (`crates/ripht/src/extension/offload.rs:59-91`, `:106-127`), a job being
  `fn(&[u8]) -> Result<Vec<u8>, String>` (`:31-38`). Same name grammar, `InvalidRegistration` for a bad
  name, boot-fatal `RegistrationConflict { capability: Offload }` for a repeated one, `UndeclaredCapability`
  without the declaration, `CapabilityNotCompiled` without `native-functions`
  (`extension/set.rs:321`). Job names and duplex endpoint names are separate namespaces. An `Offload`
  extension enters the worker fingerprint (`extension/fingerprint.rs:34-36`). The set is installed once
  with the duplex endpoints (`floor/mod.rs:61-85`); a fork child boots with the same jobs.
- **No limits in this version:** no input or reply size cap (the input is copied once) and no pool-size
  setting.
- `Ripht\Native\Offload::call()` is the only caller; a refusal raises `ReactorFault`. The test host
  registers `reverse`, `fail`, `panic`, `sleep <ms>`, and `size <n>` (`crates/ripht-php-test-host/src/offload.rs`);
  the shipped `ripht` registers none, so every call there is `unknown_job`.

## Reserved (contract evolution — pin the shape, implement later)

- **Unified wait:** one native returning fd-readiness OR a process/lifecycle event, so a deadline or a
  signal wakes a parked fiber on a single kernel wait (the two families above are separate; ripht-php's
  scheduler composes them). The scheduler's timer-only wait branch (`Scheduler::waitForEvents`) uses a
  blind `usleep` bounded by the soonest timer/deadline when no signal watch is live; with one live it
  polls the fd-readiness reactor bounded the same way, so a `signals` duplex frame ends the wait. An installed idle
  hook (`Runtime(idle: …)`, SURFACE.md § Execution) bounds every one of these waits by its due point too,
  so the idle callback runs on time on the same kernel wait. `runProcess` parks the caller on the fd-readiness reactor (`parkOnReadable` on the child
  socket-end handle) + `ripht_process_reap`, so it consumes neither the `ripht_reactor_*` process-events natives
  nor requires the conversion. A consumer that DOES park on process-events (e.g. backing the fork handle
  with `ProcessEventWait`, or a bidirectional channel) must convert that branch to a bounded reactor wait.
  **Stub lockstep:** the 6 `ripht_reactor_*` process-events natives are Rust-registered (part of the
  28-native floor) but PHP-unconsumed, so they are deliberately ABSENT from `stubs/ripht-natives.php`
  (PHPStan-max stays green because they are named only in a Scheduler comment, never called). They MUST be
  added to the stub in the SAME change that first calls one, or PHPStan-max goes red on the first real call.
- **Monotonic clock native:** a ns clock for cross-process deadlines (`hrtime(true)` suffices in-process;
  a shared cross-process epoch is a coordination add).

## Provenance for the tri-state

When a native operation fails in a way that is a HOST/infra fault (poller error, fd exhaustion, a wire
drop mid-projection), its refusal `reason` is marked so ripht-php surfaces a `HostFault` (routed to
supervision) distinctly from a unit-body throw.
