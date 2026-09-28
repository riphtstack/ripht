# The `ripht_*` native contract (the floor)

The stable native surface ripht-php's PHP adapters (`Ripht\Native\*`) call. **Consumers never call
these directly** — only ripht-php's adapters do (§12.1). Contract-first: the sandbox host
(`ripht-php-host`) registers this set today; the ripht session's P1 registers the same set inside
`ripht` later, and the host is swapped out with zero change to the PHP library.

Every function returns an associative value: a success shape (`{ok:true, …}`) or a refusal VALUE
(`{protocol, kind:'refused', reason}` — note: NO `ok` key), never a PHP exception across the boundary.
Refusal and event-batch values carry a `protocol` version field; success shapes are unversioned (the
`Ripht\Native\*` adapter branches on `($r['ok'] ?? false) === true`, then reads the success keys).

## fd-readiness reactor (opaque int handles — never a raw fd to PHP)

- `ripht_fd_open(): {ok}` — open the thread-local poller (idempotent).
- `ripht_fd_socketpair(): {ok, read, write}` — mint a socketpair; opaque int handles.
- `ripht_fd_arm(int handle, bool readable, bool writable): {ok}` — level-triggered interest.
- `ripht_fd_disarm(int handle): {ok}` — remove interest (keep the fd).
- `ripht_fd_poll(?int timeout_ns): {ok, events:[{handle,readable,writable}]}` — block (null = forever).
- `ripht_fd_read(int handle, int max): {ok, data}` · `ripht_fd_write(int handle, string data): {ok, written}`.
- `ripht_fd_close(int handle): {ok}`.

## CPU / blocking offload

- `ripht_offload_thread(int work_units): {ok, handle}` — run pure-Rust work on a detached OS thread;
  the returned handle becomes readable when done (park on it via the reactor). The non-ZTS escape hatch:
  CPU/blocking work runs OFF the carrier thread; the reactor stays live. (A sibling-PROCESS offload path
  is a reserved extension.)

## process-events wait (cancellation/lifecycle AS EVENTS — no poll)

Opaque string waiter/token handles; no fd/pid/pointer ever crosses.

- `ripht_reactor_wait(string waiter, ?int timeout_ns): EventBatch` — block until an event or the
  (clamped) deadline; returns a versioned batch of `{kind: work_ready|signal|process_exited|source_closed|deadline, …}`.
- `ripht_reactor_watch(string waiter, int pid): {ok, token}` · `ripht_reactor_unwatch(waiter, token)`.
- `ripht_reactor_notify(string sender): {ok, status}` — cross-fork wake (coalescing).
- `ripht_reactor_consume_work(waiter, token)` · `ripht_reactor_close(handle)`.

## outbound network (needed for C6 Transport / jev / HTTP — pinned now, host-implemented at C6)

Local `ripht_fd_socketpair` covers IPC, but an outbound remote call needs a connected socket ON the
reactor, and PHP never touches a raw fd — so the connect happens in Rust and returns an opaque reactor
handle that behaves exactly like a socketpair handle (`ripht_fd_arm/poll/read/write/close` all apply).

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

The sandbox host implements both as of the Fixed-Findings round (non-blocking connect + SO_ERROR result);
P1 provides the same in `ripht`. (A coarser one-shot `ripht_net_request` doing connect+send+recv in Rust —
mirroring `ripht_offload_thread` — remains an optional future convenience; the connect-handle pair above is
the general primitive that also serves streaming.)

## Rust-owned forking (`ripht_process_run`) — P3, IN REVIEW (design locked 2026-09-27)

Runs a `Runnable` in a REAL fresh sibling process. Unlike the retired `pcntl_fork` path (which
copy-on-write-forked the running PHP heap), the child is a **fresh spawn with no parent heap** — so
everything it needs is either RE-LOCATABLE (a named, autoloadable class-string) or crosses as
projected DATA. Cross-platform: no `fork`.

- `ripht_process_run(string autoload_path, string comproot_class, string runnable_wire, string crossed_wire, ?int deadline_ns): EventBatch`
  — RUST: re-exec `current_exe` in a child-mode (NOT `php <script>` — guarantees the identical static
  prefix + loaded extensions, incl. any `EngineExtension`), hand the child (over an inherited AF_UNIX
  socketpair, fd number via an env var — the protocol-v7 private-fd pattern) the four inputs, register
  the child with process-events and PARK the caller zero-poll; the child's final frame + exit arrive as
  an `EventBatch`. The Context deadline cancels an in-flight run (the parked caller releases, the child
  is killed + reaped). Rust owns spawn + transport + park; PHP owns locate + instantiate + rehydrate +
  invoke + project.

**Child-boot protocol (PHP, in child-mode — the library's bundled bootstrap):**
1. `require <autoload_path>` — the autoload path is a SPAWN INPUT (the child needs it before the
   comproot class can resolve), never a `HostFacts` field.
2. resolve `comproot_class` (a `Ripht\Contract\Comproot` class-string) via the autoloader → instantiate.
3. rehydrate `crossed_wire` → the NAMED crossed overrides, **allowlist-before-instantiate** (an unlisted
   or non-`Projectable` class never autoloads → refusal frame). `null`/empty → no overrides.
4. `$comproot($reproducingFacts, $crossed)` → the far `Env` (comproot sees ONLY the reproducing tier;
   the identity tier is held here, never passed in). The reproducing tier — env (fork-reserved vars
   stripped) AND the host-materialized `config` — is CAPTURED AT ROOT BOOT and reproduced in the child as
   DATA; the child must NOT re-read config from disk (a file that changed between root-boot and fork would
   make base `Env` diverge and break the deterministic re-run). `buildFingerprint` is the runtime/build
   identity (static prefix + extension set), distinct from the `#7` operation fingerprint.
5. rehydrate `runnable_wire` → the `Runnable`, same allowlist-before-instantiate gate (inline/anonymous
   or unlisted class → refusal frame — only a named, autoloadable, allowlisted class can cross).
6. run the `Runnable` under a scope carrying the far `Env`, project its `Completion` back over the
   socket as the reply frame, hard-exit before any PHP shutdown.

**Frame shapes** (versioned value protocol, refusal-as-value — same discipline as the rest of this
file): the reply is a `Completion` frame (`{ok:true, kind: completed|threw|cancelled|hostfault, …}`) or
a refusal VALUE (`{protocol, kind:'refused', class, reason}` — no `ok` key) when a class was unlisted /
non-projectable / not-runnable, or when a NAMED crossed override was not `Projectable`+allowlisted.

**Sandbox note:** `ripht-php-host` proves this by re-exec of `run_php` in a child-mode against the
identical socketpair frame contract; ripht/P1's `crates/ripht` re-exec impl (the roadmap item Process Events
surface) drops onto the same frames + child-boot steps. Field structure of `ReproducingFacts` /
`IdentityFacts` and the exact native arg encoding are under consumer + ripht/P1 review before the sandbox
build.

## Reserved (contract evolution — pin the shape, implement later)

- **Unified wait:** one native returning fd-readiness OR a process/lifecycle event, so a deadline or a
  signal wakes a parked fiber on a single kernel wait (today the two families above are separate;
  ripht-php's scheduler composes them — P1 may unify them behind one native). **First consumer:** the
  scheduler's timer-only wait branch (`Scheduler::waitForEvents`) currently uses a blind `usleep` bounded
  by the soonest timer/deadline — correct only because the loop does not yet consume the process-events
  family; when it does (Rust-owned forking / a bidirectional channel), that branch must convert to a
  bounded reactor wait so one kernel wait handles timeout OR a lifecycle event. **Stub lockstep:** the 6
  `ripht_reactor_*` process-events natives are Rust-registered (part of the frozen 17) but PHP-unconsumed
  today, so they are deliberately ABSENT from `php/stubs/ripht-natives.php` (PHPStan-max stays green because
  they are named only in a Scheduler comment, never called). They MUST be added to the stub in the SAME
  change that first calls one (the `usleep`→`ripht_reactor_wait` conversion), or PHPStan-max goes red on
  the first real call.
- **Monotonic clock native:** a ns clock for cross-process deadlines (today `hrtime(true)` suffices
  in-process; a shared cross-process epoch is a coordination add).

## Provenance for the tri-state

When a native operation fails in a way that is a HOST/infra fault (poller error, fd exhaustion, a wire
drop mid-projection), its refusal `reason` is marked so ripht-php surfaces a `HostFault` (routed to
supervision) distinctly from a unit-body throw.
