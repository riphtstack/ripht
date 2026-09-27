# The `ripht_*` native contract (the floor)

The stable native surface ripht-php's PHP adapters (`Ripht\Native\*`) call. **Consumers never call
these directly** — only ripht-php's adapters do (§12.1). Contract-first: the sandbox host
(`ripht-php-host`) registers this set today; the ripht session's P1 registers the same set inside
`ripht` later, and the host is swapped out with zero change to the PHP library.

All functions return a versioned associative value; a failure is a refusal VALUE (`{ok:false, reason}`),
never a PHP exception across the boundary.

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

- `ripht_net_connect(string host, int port, bool tls): {ok, handle}` — establish an outbound TCP(/TLS)
  connection in Rust, register it in the reactor, return an opaque handle. PHP then arms/reads/writes/
  polls it like any reactor handle; the Context deadline cancels an in-flight connect/read (client-abort).
  Keeps the "opaque handles, no raw fd to PHP" rule. (A coarser one-shot `ripht_net_request` that does
  connect+send+recv in Rust and returns a completion handle — mirroring `ripht_offload_thread` — is an
  optional convenience; the connect-handle above is the general primitive that also serves streaming.)

The sandbox host implements `ripht_net_connect` as of C6 (a blocking outbound TCP connect registered in
the reactor; TLS refused for now); P1 provides the same in `ripht`.

## Reserved (contract evolution — pin the shape, implement later)

- **Unified wait:** one native returning fd-readiness OR a process/lifecycle event, so a deadline or a
  signal wakes a parked fiber on a single kernel wait (today the two families above are separate;
  ripht-php's scheduler composes them — P1 may unify them behind one native).
- **Monotonic clock native:** a ns clock for cross-process deadlines (today `hrtime(true)` suffices
  in-process; a shared cross-process epoch is a coordination add).

## Provenance for the tri-state

When a native operation fails in a way that is a HOST/infra fault (poller error, fd exhaustion, a wire
drop mid-projection), its refusal `reason` is marked so ripht-php surfaces a `HostFault` (routed to
supervision) distinctly from a unit-body throw.
