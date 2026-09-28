# The `ripht_*` native contract (the floor)

The stable native surface ripht-php's PHP adapters (`Ripht\Native\*`) call. **Consumers never call
these directly** — only ripht-php's adapters do (`SURFACE.md` § Layering). Contract-first: the sandbox host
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
- `ripht_fd_poll(?int timeout_ns = null): {ok, events:[{handle,readable,writable}]}` — block (null = forever).
- `ripht_fd_read(int handle, int max): {ok, data}` · `ripht_fd_write(int handle, string data): {ok, written}`.
  `ripht_fd_read` returns AT MOST `READ_CAP` (1 MiB) bytes whatever `max` is — a short read, like `read(2)`;
  a caller that needs N bytes loops. `max` bounds the reply, never the allocation.
- `ripht_fd_close(int handle): {ok}`.

## CPU / blocking offload

- `ripht_offload_thread(int work_units): {ok, handle}` — run pure-Rust work on a detached OS thread;
  the returned handle becomes readable when done (park on it via the reactor). The non-ZTS escape hatch:
  CPU/blocking work runs OFF the carrier thread; the reactor stays live. (A sibling-PROCESS offload path
  is a reserved extension.)

## std streaming (`ripht_std_stream`) — #9, IMPLEMENTED in the sandbox

Standard input/output/error as opaque reactor handles, so `Io::read`/`Io::write`/`Io::writeAll`
work over stdin/stdout/stderr non-blocking and backpressured — the same treatment a socketpair or
`ripht_net_connect` handle gets, no new handle protocol.

- `ripht_std_stream(int which): {ok, handle}` — `which` is `0`=stdin, `1`=stdout, `2`=stderr; a bad
  `which` or a dup/fcntl failure is a refusal VALUE (`bad_which` / the syscall reason). RUST **DUPs**
  the std fd (`dup(which)` — it NEVER modifies fd 0/1/2 themselves; the originals stay usable for
  normal PHP output/echo), sets the DUP **non-blocking** (`O_NONBLOCK`) and `CLOEXEC` like every other
  handle, and registers it as an ordinary reactor handle. `ripht_fd_arm`/`poll`/`read`/`write`/`close`
  all apply to the returned handle exactly as to a socketpair end.
- **Two implementation facts a caller must know.** (1) The reactor writes a std handle with `write`,
  not `send`: a pipe/tty returns `ENOTSOCK` from `send`. SIGPIPE on that path is guarded by the host
  ignoring SIGPIPE process-wide (socket handles keep their per-send `MSG_NOSIGNAL` / `SO_NOSIGPIPE`).
  (2) A `dup` shares
  the open-file description, so the `O_NONBLOCK` set on the duplicate ALSO applies to the original
  0/1/2 — benign in the sandbox (PHP echo is SAPI-captured, never written to fd 1) and on the real host
  (the worker owns its private fd exclusively), but not a fd another consumer may still rely on blocking.
  (3) Adoption is IRREVERSIBLE: closing the duplicate leaves `O_NONBLOCK` on the shared open-file
  description as long as 0/1/2 reference it, so a std fd cannot be handed back blocking within the process
  lifetime — adopt a std stream once, for good.

**Binding note — application stdout ≠ transport stdout (the one place #9 can silently corrupt the
transport):** the SANDBOX (`ripht-php-host`) dups the PROCESS std fds, which proves the mechanism. But
on the REAL host, **#9's stdout MUST bind to the worker's PRIVATE application-stdout fd, NEVER the v7
framed-transport stdout** — the worker protocol puts framed RESPONSES on inherited stdout, so sharing
that fd for application stdout would interleave app bytes into response frames (protocol breakage). The
sandbox proves the mechanism; the real host (`crates/ripht`) does the private-fd binding. The PHP surface
({@see \Ripht\Std}) is identical across both — only what Rust hands `ripht_std_stream(1)` differs.
The SAME rule binds STDERR (`ripht_std_stream(2)`): on the real host it MUST bind to a PRIVATE
application-stderr fd, NEVER the inherited process stderr that Rust panics / `eprintln!` / libc diagnostics
write to — because adopting a fd makes its shared open-file description non-blocking (fact 2 above), and a
non-blocking diagnostic stderr can `EAGAIN`-DROP a panic message exactly under the buffer pressure when it
is needed most. Diagnostics never route through an adopted fd.

## process-events wait (cancellation/lifecycle AS EVENTS — no poll)

Opaque string waiter/token handles; no fd/pid/pointer ever crosses.

- `ripht_reactor_wait(string waiter, ?int timeout_ns = null): EventBatch` — block until an event or the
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

## Rust-owned forking (`ripht_process_run`) — P3, IMPLEMENTED in the sandbox (2026-09-27); crates/ripht binds to THIS

Runs a `Runnable` in a REAL fresh sibling process. Unlike the retired `pcntl_fork` path (which
copy-on-write-forked the running PHP heap), the child is a **fresh spawn with no parent heap** — so
everything it needs is either RE-LOCATABLE (a named, autoloadable class-string) or crosses as
projected DATA. Cross-platform: no `fork`.

- `ripht_process_run(): {ok:true, handle:int, pid:int}` — or a refusal VALUE
  (`{protocol, kind:'refused', reason}`) on a spawn / current-exe failure. **The native takes NO payload
  args and does NOT park.** RUST does exactly three things: mint an AF_UNIX socketpair, re-exec
  `current_exe` in a child-mode (NOT `php <script>` — guarantees the identical static prefix + loaded
  extensions, incl. any `EngineExtension`) with the child socket-end inherited (only the child-mode marker
  + the fd NUMBER cross as env), and register the parent socket-end as an opaque reactor `handle`,
  returning `{handle, pid}`.
- **PHP owns the protocol around that handle** (`Context::runProcess` via `Ripht\Native\Forking`): write
  the version-led init frame over `handle`, PARK the calling fiber on `handle` readable, read the reply
  frame, decode it to a `Completion`, and reap `pid`. The park reuses the fd-readiness reactor
  (`parkOnReadable`), so it yields to the scheduler and is deadline-cancel-aware (a deadline releases the
  park → PHP kills + reaps the child). **`autoload_path`, `comproot_class`, `config_snapshot`,
  `runnable_wire`, `crossed_wire` ALL travel in that init frame OVER THE SOCKET** — never argv/env
  (`config_snapshot` can exceed `ARG_MAX`; argv payload leaks in `ps`).
- **The `handle` is an ordinary reactor fd handle** — the SAME opaque handle a socketpair / `ripht_net_connect`
  returns, operated by the existing `ripht_fd_arm` / `ripht_fd_poll` / `ripht_fd_read` / `ripht_fd_write` /
  `ripht_fd_close` (no new handle-protocol natives; `ripht_process_run` is the only addition). **Its WAKE is
  fd-READINESS (the I/O poller), NOT Process-Events — on BOTH the sandbox and `crates/ripht`** (confirmed
  with ripht/P1). The child writes its reply → flushes → `_exit`, so the frame is READABLE on the parent
  end slightly BEFORE the child exits; `parkOnReadable` wakes on "frame arrived" (data) OR "child died"
  (EOF / read==0) in one primitive — covering the happy path AND crash-before-reply. An exit-wait
  (`ProcessEventWait`) would be strictly worse (later, and can't distinguish frame-ready from not-yet-exited),
  so it is NOT used to back the frame wake. Process-Events stays relevant only to a future ASYNC non-blocking
  reap; today reaping is PHP-side `pcntl_waitpid` (a child that writes a valid frame then hangs pre-`_exit`
  is a PHP-side `WNOHANG`-then-`SIGKILL` concern, not the native's). Rust owns spawn + fd-inheritance + the
  handle; PHP owns the frame protocol + park + reap + locate/instantiate/rehydrate/invoke.
- **Far-side allowlist source:** the child rebuilds its gating `Registry` by reading it off the comproot
  when the comproot also implements `Ripht\Contract\RegistryProvider::registry(): Registry` (a comproot
  without it → empty registry → every crossing `Refused`, a safe closed default). The parent's `Registry`
  is NOT inherited (no heap); it is REBUILT far-side, allowlist-before-instantiate.

  **Framing — REUSES the `ripht-php-worker` protocol v7 (byte-identical, zero new framing):**
  - **Envelope = `[u32 big-endian length][body]`** (v7's exact frame; `worker_response.rs` frames as
    `(body.len() as u32).to_be_bytes()`, the stream is length-prefixed). The `{ok,kind,…}` /
    `{protocol,kind:'refused',…}` shapes below are the BODY; the u32-BE length is the envelope.
  - **Version in BOTH directions + a lead handshake.** The parent's FIRST frame is version-led (like v7's
    `init`); a child on a mismatched `protocol` refuses fast before interpreting any wire. BOTH reply frame
    kinds carry `protocol` (a reader must not need to know ok-vs-refused to read the version).
  - **Flush-before-hard-exit (child-boot step 6):** write reply → FLUSH the socket → `_exit()`. A buffered
    reply dropped by `_exit()` would leave the parent parked to its deadline. The parent treats socket EOF
    without a complete frame as a `HostFault` (child died pre-reply), never a hang.
  - **PARK THE FIBER, never block the thread (mandatory):** PHP parks the calling fiber on `handle`
    readable (via `parkOnReadable`), so the scheduler runs other PHP on the same thread while the child
    runs, then resumes it when the reply frame arrives (c55 proves 5 ticker ticks complete during a far-side
    unit). A thread-blocking impl would deadlock the scheduler and violate the occupancy state machine (the
    park is what yields so no two PHP executions overlap on a thread). The Context DEADLINE cancels the park
    (deadline-aware like every `parkOnReadable`); on cancel PHP `posix_kill`s + `pcntl_waitpid`s + closes the
    handle (no zombie, no leaked fd). The native itself never parks — it returns `{handle, pid}` immediately.
  - **The reproducing tier is NOT passed whole — the child derives the identical-by-construction fields
    LOCALLY** (`buildFingerprint` from its own runtime, `cwd`/`os`/`arch` inherited, `env` minus the
    fork-reserved vars); passing them would invite a parent/child mismatch. **INVARIANT:** these are
    reproducing ONLY because they are immutable from root-boot onward (the `#8` seal) — an app that mutates
    them after boot (`putenv()`, `chdir()`) diverges the child's fork-time base from the parent's boot-time
    base and breaks determinism. The ONE exception is `config_snapshot`: host-materialized configuration
    passed as data, because it is disk-read and NOT covered by that immutability (the child must never
    re-read config from disk). It is **captured at the CALL SITE** (per-call, not once at process start — a
    hot-reloaded/long-lived parent hands each child the snapshot current at its spawn; the child is
    deterministic w.r.t. the snapshot it was handed), and must be a **serialized deterministic blob** (same
    discipline as the wires — no live config object, no lazy disk callbacks). The child assembles
    `ReproducingFacts` = locally-derived fields + the passed `config_snapshot`; it NEVER touches config on
    disk.
  - **Refusal placement splits by when it is knowable** (both surface as `Refused` from `runProcess`, never
    an exception over the socket, never silent base): `crossesFork()` false on a NAMED `$cross` value →
    PARENT-SIDE fast-refuse in `runProcess` BEFORE the native spawns (no wasted process); a non-autoloadable
    / unlisted `Runnable` (or crossed override) class → CHILD-SIDE refusal frame (the allowlist lives in the
    Registry the comproot rebuilds via `RegistryProvider`, known only after the child's comproot runs).

**Child-boot protocol (PHP, in child-mode — the library's bundled bootstrap):**
0. open the inherited fd (from the env var), READ the parent's version-led init frame off the socket, and
   verify `protocol` — a mismatch → refuse fast before interpreting any wire. The init frame carries
   `autoload_path`, `comproot_class`, `config_snapshot`, `runnable_wire`, `crossed_wire`.
1. `require <autoload_path>` — a SPAWN INPUT (the child needs it before the comproot class can resolve),
   never a `HostFacts` field.
2. resolve `comproot_class` (a `Ripht\Contract\Comproot` class-string) via the autoloader → instantiate.
3. rehydrate `crossed_wire` → the NAMED crossed overrides, **allowlist-before-instantiate** (an unlisted
   or non-`Projectable` class never autoloads → refusal frame). `null`/empty → no overrides.
4. `$comproot($reproducingFacts, $crossed)` → the far `Env`. **The comproot MUST be a PURE FUNCTION of
   `(ReproducingFacts, crossed)`** — no ambient reads (no I/O, globals, clock, random, or process
   identity); an ambient read is the `#8` violation. This is what makes two children given the same
   `(facts, crossed)` produce the same far `Env` — required for correctness, retries, and eventual remote
   spawn. The type gate keeps identity structurally out of `facts`; a separate static gate (consumer, `#8`)
   enforces the side-effect-free + deterministic part. `$crossed` is the parent-projected, wire-carried,
   rehydrated named override set — explicit data, no identity read, so it does not weaken the gate.
   `buildFingerprint` is the runtime/build identity (static prefix + extension set), distinct from the
   `#7` operation fingerprint.
5. rehydrate `runnable_wire` → the `Runnable`, same allowlist-before-instantiate gate (inline/anonymous
   or unlisted class → refusal frame — only a named, autoloadable, allowlisted class can cross).
6. run the `Runnable` under a scope carrying the far `Env`, project its `Completion` back over the
   socket as the reply frame, hard-exit before any PHP shutdown.

**Frame shapes** (versioned value protocol, refusal-as-value — same discipline as the rest of this
file): the reply is a `Completion` frame (`{protocol, ok:true, kind: completed|threw|cancelled|hostfault,
…}`) or a refusal VALUE (`{protocol, kind:'refused', class, reason}` — no `ok` key) when a class was
unlisted / non-projectable / not-runnable, or when a NAMED crossed override was not `Projectable`+
allowlisted. BOTH kinds carry `protocol` (version-readable without knowing ok-vs-refused).

**Sandbox note:** `ripht-php-host` proves this by re-exec of `run_php` in a child-mode against the
identical socketpair frame contract; ripht/P1's `crates/ripht` re-exec impl (the roadmap item Process Events
surface) drops onto the same frames + child-boot steps. Field structure of `ReproducingFacts` /
`IdentityFacts` and the exact native arg encoding are under consumer + ripht/P1 review before the sandbox
build.

## duplex (`ripht_duplex_open`) — #2, IMPLEMENTED in the sandbox

A PERSISTENT bidirectional PHP↔Rust channel over ONE reactor handle to a NAMED Rust endpoint. TWO
INDEPENDENT framed streams (outbound commands + inbound events) are multiplexed on that handle. It is
NOT request/reply — a command has no paired reply, and events arrive unsolicited. ~~Console's render
endpoint converges onto this as its transport later;~~ *(superseded 2026-09-28 — the core contract names no
consumer; see the endpoint-registry bullet below)* The sandbox proves the mechanism against a test endpoint.

- `ripht_duplex_open(string endpoint): {ok:true, handle:int}` — or a refusal VALUE
  (`unknown_endpoint` for an unregistered name or when no endpoint set is installed, a socketpair
  reason, or `duplex_spawn: …` when the handler thread cannot be created — the handle is closed first). RUST does exactly this: look
  the name up in the endpoint registry, mint an AF_UNIX socketpair, register the PHP end as an opaque
  reactor `handle` (returned), and hand the OTHER end to the named endpoint's handler on a detached OS
  thread. The handler runs OFF the carrier thread and never enters the PHP engine, so occupancy is
  untouched (exactly like `ripht_offload_thread`).
- **The `handle` is an ordinary reactor fd handle** — the SAME opaque handle a socketpair /
  `ripht_net_connect` / `ripht_process_run` returns, operated by the existing `ripht_fd_arm` /
  `ripht_fd_poll` / `ripht_fd_read` / `ripht_fd_write` / `ripht_fd_close` (no new handle-protocol
  natives; `ripht_duplex_open` is the only addition). Its WAKE is fd-READINESS (the I/O poller).
- **Endpoint registry = a GENERIC `name → handler` map carrying OPAQUE frame bytes.** ripht NEVER
  knows a frame's schema and NEVER names a specific real endpoint — the endpoint set and the frame
  wire are CONSUMER POLICY. ~~On the real host, console's render endpoint registers via the
  EngineExtension seam;~~ *(superseded 2026-09-28 by the boot-frozen registry below)* The sandbox
  registers only a `"echo"` TEST endpoint that the c18 stage drives (it acks each command, steadily emits
  events, can drain slowly, and touches a cleanup marker on EOF).
- **The registry is extension-shaped and BOOT-FROZEN** (`src/duplex.rs`; stage (2), 2026-09-28). A host
  names `Contributor`s on an `EndpointSet`; `build()` sorts them by name and calls each `register`, whose
  `endpoint(name, handler)` calls claim names; `install()` freezes the set into the process once.
  Collisions REFUSE as values, never last-wins: a repeated contributor name is `DuplicateContributor`, a
  repeated endpoint name is `Conflict { contributor, owner, key }` (identical whatever order contributors
  were added), and a second `install()` is `Frozen` (the first set stays). An endpoint name follows the
  `ripht` extension-name grammar: 1–64 bytes of `[a-z0-9_-]`, first a lowercase letter. **Open-to-any-unit:**
  any scope may open a registered endpoint, and a `ripht_process_run` fork child boots with the SAME set
  (the host installs before its fork-child branch — root ≡ fork). **Handler panics** are contained by
  `catch_unwind` at spawn — the handler's thread ends, its socket end drops, PHP reads EOF — under
  `panic = "unwind"` only; a host built with `panic = "abort"` loses that containment. At P1 each
  contributor becomes a `ripht` engine extension with the same `register` body behind one accessor:
  `registry.duplex()?.endpoint(name, handler)`, gated on a new `Capability::Duplex`.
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
  existing reactor — NO native or reactor change beyond `ripht_duplex_open`.
- **Asymmetric backpressure ({@see \Ripht\Duplex\Policy}).** OUTBOUND is COALESCE_LATEST (one pending
  slot, replaced on each emit — drop stale, non-blocking) OR LOSSLESS (a bounded FIFO; a full queue
  PARKS `emit`, backpressure). INBOUND is ALWAYS lossless-bounded — an event is never coalesced or
  dropped; the source is backpressured instead (the handler runs inline in the loop, so while it runs
  the loop is not reading and the socket buffer fills back to the endpoint).
- **MAC per-endpoint — OFF local, ON remote (forward hook, NOT built).** A local endpoint (writing the
  private fd already means you are inside the process) leaves MAC off, the same reasoning as the
  operation fingerprint below. A remote endpoint over untrusted transit would carry a `fp` on every
  framed body; that path is reserved, not implemented here. The sandbox `echo` endpoint is local.
- **Framing = the v7 `[u32-BE len][body]` codec** ({@see \Ripht\Runtime\Frame}), byte-identical to the
  worker/fork envelope. On a PERSISTENT stream `Frame::tryTake` pops one complete frame at a time,
  leaving a partial tail buffered; a length prefix past `Frame::MAX_BODY` (an absurd length / corrupt
  stream) throws and the loop CLOSES the channel — a length-delimited stream carries no sync marker, so
  a malformed frame cannot resync, only close.
- **Observable RAII close.** `Duplex::close()` stops the loop, closes the handle (the endpoint's
  handler sees EOF and runs its own cleanup), and fires the registered close hook ~~(console: leave raw /
  alt-screen). Close is the finally-restore trigger;~~ *(superseded 2026-09-28 — a consumer leak that
  contradicted the endpoint contract: far-side restore is the endpoint handler's own Drop guard on its own
  thread, never a PHP-side hook)* — the hook is consumer policy and ripht never interprets it; both streams
  stop.

## Operation fingerprint (`ripht_fingerprint_*`) — P4 #7, IMPLEMENTED in the sandbox (2026-09-27); proven by c13, exercised by the caps tokens (#6)

A per-message MAC on a projected wire — "OUR runtime minted this exact wire, unmodified." It is DISTINCT
from the Registry allowlist (which gates the op SHAPE, "class Foo may cross"): the MAC gives per-message
integrity, so a wire that was injected onto an untrusted medium, or a captured legit wire REPLAYED with
attacker-chosen args, is rejected. Load-bearing for UNTRUSTED TRANSIT (stored/queued jobs, remote spawn);
marginal for the local private-fd fork (writing that fd already means you're inside our process). Applied
UNIFORMLY — every projected wire carries `fp`.

- `ripht_fingerprint_mint(string canonical_body): {ok:true, fp:string}` — or a refusal
  (`{protocol, kind:'refused', reason:'secret_unavailable'}`) when no per-install secret is loaded
  (FAIL-CLOSED — see below). RUST computes a MAC over the given bytes with the per-install secret.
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

**Capabilities are typed enums on the API, opaque string tokens on the wire (#6) — and the far-side check
NEVER instantiates a Capability from a wire token.** `HasCapabilities::requiredCapabilities()` and
`Registry::declare` carry `list<Capability>` (a `Capability` is a CASE of an enum implementing
`Ripht\Contract\Capability`, which `extends \UnitEnum`), but `Wire::project` mints each to a
`FQCN::CaseName` token through the SINGLE shared `Wire::capabilityToken(Capability): string` (from
`->name` — a pure enum has no `->value`, and the FQCN prefix keeps two enums that both define a `Read`
collision-free), SORTS the token strings, and writes them as the wire's `list<string>` `caps`. **The MAC
body shape is therefore UNMOVED and the Rust native still authenticates a `list<string>` — the fingerprint
boundary does not move for this migration.** Mint and check MUST use that identical serialization or the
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

**Secret = per-INSTALL, FAIL-CLOSED (security-critical):** the real per-install secret SOURCES THROUGH the
config-secret handling this contract describes — it is a secret-tagged config value, NAMED in the
`secretKeys` manifest that C2 carries beside `config_snapshot` in the fork init frame, materialized by the
host and Rust-HELD via the 0600 key-file load in `crates/ripht` (never surfaced to PHP: `secretKeys` is
egress/redaction metadata, and the key bytes themselves stay in Rust). It is a generated secret persisted
OUTSIDE the binary, Rust-loaded at boot. NOT per-build (that ships the secret inside the distributed binary
→ forgeable by the untrusted parties it targets). **There is NO hardcoded/default-secret fallback anywhere
in the real path** — a missing secret makes mint/verify REFUSE all `fp`-required crossings (same
closed-default posture as an empty Registry → all-Refused). The SANDBOX (`ripht-php-host`) keeps its
env-var test secret UNCHANGED — a fixed `RIPHT_FP_SECRET` value that is test-only and MUST NEVER become a
shipping default (it only exercises the `fp` mechanism); the real 0600 key-file load lands in
`crates/ripht`.

**Reserved:** anti-replay. A per-message MAC stops forge + tamper but permits verbatim replay (resubmit an
unchanged captured wire). If stored-job double-execution matters, add a nonce / one-time-id INTO the MAC —
a separate anti-replay layer, not the fingerprint's core job.

## Reserved (contract evolution — pin the shape, implement later)

- **Unified wait:** one native returning fd-readiness OR a process/lifecycle event, so a deadline or a
  signal wakes a parked fiber on a single kernel wait (today the two families above are separate;
  ripht-php's scheduler composes them — P1 may unify them behind one native). **First consumer:** the
  scheduler's timer-only wait branch (`Scheduler::waitForEvents`) currently uses a blind `usleep` bounded
  by the soonest timer/deadline — correct only because the loop does not yet consume the process-events
  family. NOTE: P3 Rust-owned forking did NOT trigger this — the sandbox parks the caller on the
  fd-readiness reactor (`parkOnReadable` on the child socket-end handle) + `pcntl_waitpid`, so it consumes
  neither the `ripht_reactor_*` process-events natives nor requires the conversion. A future consumer that
  DOES park on process-events (e.g. `crates/ripht` backing the fork handle with `ProcessEventWait`, or a
  bidirectional channel) must convert that branch to a bounded reactor wait. **Stub lockstep:** the 6
  `ripht_reactor_*` process-events natives are Rust-registered (part of the frozen native set — ~~19 with
  `ripht_process_run` and `ripht_std_stream`~~ *(superseded 2026-09-28: the floor is 22 — see the native table)*) but PHP-unconsumed today, so they are deliberately ABSENT from
  `php/stubs/ripht-natives.php` (PHPStan-max stays green because they are named only in a Scheduler comment,
  never called). They MUST be added to the stub in the SAME change that first calls one, or PHPStan-max goes
  red on the first real call.
- **Monotonic clock native:** a ns clock for cross-process deadlines (today `hrtime(true)` suffices
  in-process; a shared cross-process epoch is a coordination add).

## Provenance for the tri-state

When a native operation fails in a way that is a HOST/infra fault (poller error, fd exhaustion, a wire
drop mid-projection), its refusal `reason` is marked so ripht-php surfaces a `HostFault` (routed to
supervision) distinctly from a unit-body throw.
