# Ripht

Ripht gives a Rust application one front door into embedded PHP, immutable
runtime metadata, HTTP serving, worker pools, and exact process ownership.
Start with the stable application modules, move into `ripht::advanced` when a
host or provider tool needs lower-level control, opt into `ripht::internals`
for native integration, or depend on a leaf crate to build a custom adapter.

```text
your Rust application
├─ ripht facade
│  ├─ Engine (transitional)
│  ├─ stable: app · config · ast · environment · execution · command · alloc
│  │          runtime · build · process · terminal · host · extension
│  ├─ advanced: app · ast · environment · execution · extension · runtime
│  │            build · process · watch · serve
│  └─ internals: native PHP · private Process Events
└─ specialist leaf crate
   └─ custom adapters and lower-level contracts
```

Ripht `0.3.0-beta.1` is a beta on crates.io: every crate carries that version
and pins the others exactly, so depend on it with `=0.3.0-beta.1`, as
[Inspect and serve a runtime bundle](#inspect-and-serve-a-runtime-bundle) shows.

## See the facade work without PHP

Application discovery and runtime metadata have no native PHP dependency. Run
project discovery against the included Composer fixture:

```bash
cargo run -p ripht --example discover_app --no-default-features --features app --locked --offline
```

Expected output:

```text
package=ripht/discovery-example
console=bin/console
public=public
```

The high-level API searches the selected directory and its ancestors:

```rust
use ripht::App;

let app = App::discover(".")?;
let project = app.descriptor();
```

The runtime metadata example is also independent of PHP:

```bash
cargo run -p ripht --example runtime_profile --no-default-features --features runtime --locked --offline
```

Expected output:

```text
curl (baseline, explicit)
mbstring (composer)
pdo_mysql (baseline, composer)
redis (explicit)
```

The example merges provider defaults, Composer requirements, and explicit
project choices into one sorted, validated extension profile.

PHP source intelligence also runs without a PHP runtime. The stable facade
returns typed declarations and immutable project indexes; the advanced facade
accepts caller-owned traversal and structural-fact policy:

```bash
cargo run -p ripht --example inspect_source --no-default-features --features app,ast --locked --offline
```

Expected output:

```text
generation=1
classes=1
source_facts=1
```

Pass the current `ProjectDescriptor::fingerprint()` to every project index or
query. A long-lived engine then invalidates its cached index when Composer or
discovered entrypoint content changes. Construct a new `SourceIntelligence`
after `fork`; an inherited engine refuses project indexing before it accesses
the inherited worker pool or cache.

Environment resolution is immutable and keeps each value as an `OsString`.
Later caller-ordered layers win, while every assignment remains available with
its source and line provenance:

```bash
cargo run -p ripht --example resolve_environment --no-default-features --features env --locked --offline
```

Expected output:

```text
mode=production
source=deployment
history=2
```

The advanced environment module adds byte-preserving dotenv inputs, exact and
prefix projections, generic secret redaction, and explicit replacement or
overlay operations for child commands. None of these operations changes the
parent process environment.

## Execute PHP inside Rust

Execution requires a compatible static PHP prefix. Ripht looks at
`RIPHT_PHP_SAPI_PREFIX`, then `$HOME/.ripht/php`, `$HOME/.local/php`, and
`/usr/local`.
With `RIPHT_PHP_SAPI_PREFIX` unset, `RIPHT_PHP_VERSION=8.4` links
`$HOME/.ripht/php84` alone, `8.6` links `$HOME/.ripht/php86` alone, and `8.5`
keeps the fallback order.

The prefix must hold a non-thread-safe PHP 8.4, 8.5 or 8.6 at or above its
branch's security floor (`PHP_SECURITY_FLOOR` in `ripht-runtime-manifest`):
8.4.27, 8.5.12 and 8.6.0RC6 today. The build refuses anything older with
`RIPHT_PHP_SECURITY_FLOOR`.

```bash
export RIPHT_PHP_SAPI_PREFIX="$HOME/.ripht/php"
```

```bash
cargo run -p ripht --example execute_php --locked --offline
```

The Rust side stays small:

```rust
use ripht::{execution::WebRequest, run};

let script = "public/index.php";
let request = WebRequest::get()
    .with_uri("/hello?name=Rust")
    .build(script)?;
let response = run(request)?;
```

That call starts PHP on demand and returns a typed `ExecutionResult` with the
response status, headers, body, PHP exit status, and diagnostics. `run` reports
overlapping execution as `ExecutionError::ConcurrentEntry` and startup failure
as `ExecutionError::Initialization` with the original `SapiError`.

## Pick the capability surface

| Feature | What enters through `ripht` | Static PHP needed to build |
|---|---|---:|
| default | `app` + `ast` + `env` + `run` + `runtime` | Yes |
| `app` | Composer project discovery, immutable application plans, and environment resolution | No |
| `ast` | Typed PHP parsing, immutable project indexes, and source queries | No |
| `env` | Immutable OS-native environment resolution, provenance, selection, and redaction | No |
| `run` | Embedded PHP execution | Yes |
| `runtime` | Provider-neutral runtime metadata | No |
| `build` | Runtime recipes and resolved build locks; application bundles; advanced provider execution, atomic publication, and bundle extraction | No |
| `extension` | Statically linked Rust `EngineExtension` registry; `serve` adds host routes and `native-functions` adds PHP native functions | No |
| `process` | Exact process identity, launch, observation, output, and signaling | No |
| `terminal` | Per-stream terminal facts, normalized input events, bounded delivery, and exact restoration | No |
| `watch` | Filesystem observation, path batching, debounce, and content fingerprints | No |
| `runtime-bundle` | Runtime metadata, bundle loading, and link-plan validation | No |
| `build-contract` | Dependency-light static PHP build and link-plan contracts | No |
| `serve` | Execution, runtime metadata, host, pool, and worker APIs | Yes |
| `native-functions` | Native PHP registration and owned PHP values under `ripht::advanced::execution::native` | Yes |
| `private-process-events` | Low-level Process Events capability + event modules under `ripht::internals` (advanced) | No |
| `full` | Stable and advanced capabilities plus native function authoring | Yes |

`full` deliberately excludes `private-process-events`. A tool can select
`process`, `watch`, or `build-contract` without pulling in the embedded engine.

Ordinary applications leave `RIPHT_PHP_SAPI_LINK_OWNER` unset. A binary built
with `RIPHT_PHP_SAPI_LINK_OWNER=consumer` must emit the complete validated link
plan from its build script through `ripht::advanced::build::cargo_plan`.

A binary that loads shared extensions through `dl()` or `zend_extension`
exports the engine's symbols to them: its build script emits
`cargo:rustc-link-arg-bins=-Wl,-export_dynamic` on macOS or
`cargo:rustc-link-arg-bins=-Wl,--export-dynamic` on Linux, as `ripht-cli`'s
does.

## Run the examples

All public examples live under `crates/ripht/examples` and import only the
`ripht` facade.

| Example | What it demonstrates | Command |
|---|---|---|
| [`discover_app`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/discover_app.rs) | Composer metadata and structural entrypoint discovery without PHP | `cargo run -p ripht --example discover_app --no-default-features --features app --locked --offline` |
| [`application_plan`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/application_plan.rs) | Immutable project, environment, and runtime identity without PHP | `cargo run -p ripht --example application_plan --no-default-features --features app --locked --offline` |
| [`inspect_source`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/inspect_source.rs) | Typed source indexing and advanced caller-owned analysis policy without PHP | `cargo run -p ripht --example inspect_source --no-default-features --features app,ast --locked --offline` |
| [`resolve_environment`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/resolve_environment.rs) | Immutable environment layering and provenance without PHP | `cargo run -p ripht --example resolve_environment --no-default-features --features env --locked --offline` |
| [`runtime_profile`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/runtime_profile.rs) | Canonical extension resolution without PHP | `cargo run -p ripht --example runtime_profile --no-default-features --features runtime --locked --offline` |
| [`runtime_recipe`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/runtime_recipe.rs) | Provider-neutral runtime recipe and immutable build lock without PHP | `cargo run -p ripht --example runtime_recipe --no-default-features --features build --locked --offline` |
| [`alloc_overhead`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/alloc_overhead.rs) | Per-allocation cost of `ripht::alloc::CountingAllocator` against `System`, on one thread and four | `cargo run -p ripht --example alloc_overhead --no-default-features --release --locked --offline` |
| [`engine_extension`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/engine_extension.rs) | Extension registration order and one refused graph without PHP | `cargo run -p ripht --example engine_extension --no-default-features --features extension --locked --offline` |
| [`execute_php`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/execute_php.rs) | Web request projection and buffered response | `cargo run -p ripht --example execute_php --locked --offline` |
| [`cli_request`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/cli_request.rs) | `$argv`, environment, request input, and PHP exit status | `cargo run -p ripht --example cli_request --locked --offline` |
| [`response_sink`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/response_sink.rs) | Headers, chunks, flushes, finish, deadline, and report | `cargo run -p ripht --example response_sink --locked --offline` |
| [`pool_policy`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/pool_policy.rs) | Validated worker count, queue, restart, recycling, timeout, and RSS policy | `cargo run -p ripht --example pool_policy --no-default-features --features serve --locked --offline` |
| [`serve_application`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/serve_application.rs) | Stable application serving, the standard worker entry point, status/control handles, and exact shutdown | `cargo check -p ripht --example serve_application --features serve --locked --offline` |
| [`native_php_function`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/native_php_function.rs) | Static registration and a Rust callback called from PHP through `ripht::advanced::execution::native` | `cargo run -p ripht --example native_php_function --no-default-features --features native-functions --locked --offline` |

`application_plan` uses an empty-byte fixture digest. Production callers must
derive the runtime fingerprint from their selected runtime artifacts.

`serve_application` is a runtime worker entry point, not a generic launcher.
Package that exact executable as the selected runtime generation's worker
artifact, then invoke the packaged executable with `<app> <runtime-generation>`.
The worker subprocess re-executes the same artifact through
`run_application_worker()`.

Set `RIPHT_PHP_SAPI_PREFIX` before running every example except `discover_app`,
`application_plan`, `inspect_source`, `resolve_environment`, `engine_extension`,
`runtime_profile`, `runtime_recipe`, and `alloc_overhead`. Each command starts its own process.
Within one process, do not overlap PHP requests.

## Move a response into your transport

Buffered execution is the shortest path. Hosts that own an HTTP connection can
send output directly to a `ResponseSink` instead:

```text
PHP
 │
 ├─ status + headers ─▶ ResponseSink::send_headers
 ├─ body bytes       ─▶ ResponseSink::write
 ├─ flush            ─▶ ResponseSink::flush
 └─ done             ─▶ finish or abort
                              │
                              ▼
                       ExecutionReport
```

The stable `ripht::execution` module supplies request, response, header, and
report values. The sink, its options, and delivery outcomes live in
`ripht::advanced::execution` because a transport host controls their lifecycle.

`ExecutionOptions` adds a shared cancellation control or a deadline. Deadlines
are cooperative: they stop delivery at an output edge. They do not preempt a
PHP script stuck in a silent CPU loop; a process host supplies the hard timeout.

## Choose how deep to go

The facade separates values an application passes every day from the controls
needed to build a PHP host. Both layers preserve the typed errors from their
owning crates.

| Path | Current responsibility |
|---|---|
| `ripht::App` | Composer application discovery without starting PHP |
| `ripht::ApplicationPlan` | Immutable project, environment, and runtime identity before PHP starts |
| `ripht::app` | Project descriptors, entrypoints, runtime and source identities, typed plan errors, and Composer discovery facts |
| `ripht::SourceIntelligence` | PHP parsing and immutable project indexing without starting PHP |
| `ripht::ast` | Typed source records, queries, index snapshots, and errors |
| `ripht::Environment` | Immutable effective environment values with assignment history and provenance |
| `ripht::environment` | Stable OS-native environment entries, sources, diagnostics, and errors |
| `ripht::Engine` | Transitional, fallible access to the process-wide embedded PHP engine |
| `ripht::run` and `ripht::ExecutionError` | Buffered PHP execution with a typed concurrent-entry failure |
| `ripht::Command` and `ripht::command` | Parse PHP CLI arguments, prepare a typed command, and execute it through a configured engine |
| `ripht::execution` | Web and CLI requests, results, headers, reports, and trace facts |
| `ripht::serve` and `ripht::ServeBuilder` | Start a validated application and runtime bundle through the standard PHP worker contract; `ServeBuilder::extensions` mounts registered extension routes |
| `ripht::RunningServer` and `ripht::ServerControl` | Listener address, facts, coherent status, trace selection, graceful drain, forced shutdown, and exact cleanup |
| `ripht::is_worker_process`, `ripht::run_application_worker`, and `ripht::run_application_worker_with` | Complete the worker half of the stable serving contract before argument parsing; the `_with` form also registers extension native functions |
| `ripht::extension` | Statically linked Rust extensions: `ExtensionSet`, `EngineExtension`, descriptors, and errors |
| `ripht::runtime` | Runtime identity, extensions, target, artifacts, provenance, and validation |
| `ripht::process` | Exact identity, process observation, sampling, topology, and signaling |
| `ripht::terminal` | Per-stream facts, terminal input ownership, normalized events, bounded delivery, and restoration |
| `ripht::advanced::execution` | Response sinks, cancellation, deadlines, hooks, executors, SAPI configuration, and native registration |
| `ripht::advanced::app` | Caller-defined Composer lookup and structural entrypoint rules |
| `ripht::advanced::ast` | Caller-defined traversal and structural-fact policy plus the JSON compatibility adapter |
| `ripht::advanced::environment` | Caller-ordered layers, dotenv inputs, selection, child-command projection, and redaction |
| `ripht::advanced::extension` | `HostRegistry`, `PhpRegistry`, `MountPrefix`, `RouteMount`, `Router`, `routing`, the opt-in `HostControlExtension`, and the `native_functions`, `route_mounts`, and `worker_fingerprint` seams for a consumer that owns its worker or `ServerBuilder` |
| `ripht::advanced::runtime` | Validated runtime bundles and worker launch values |
| `ripht::build` | Provider-neutral recipes, resolved build locks, generation identities, runtime store result values (`RuntimeGenerationSelector`, `RuntimeGenerationEntry`, `RuntimeGenerationState`, `RuntimeStoreListing`, `RuntimeSelectOutcome`, `RuntimeGcReport`), and application bundle values (`ApplicationBundle`, `ApplicationBundleBuilder`, `ApplicationBundleId`, `ApplicationManifest`, `ApplicationBundleLimits`) |
| `ripht::advanced::build` | Pinned provider execution, output ingestion, license export, static PHP prefix materialization, atomic generation publication, the content-addressed `RuntimeStore` with `GenerationLease` and garbage collection (`RuntimeGcOptions`), and content-addressed application bundle extraction (`ApplicationCache`) |
| `ripht::advanced::process` | Process registries, launch, output, waits, and authenticated Unix failure transport |
| `ripht::advanced::watch` | Filesystem watchers, event batches, relative paths, and content fingerprints |
| `ripht::advanced::serve` | Custom init payloads, adapters, request resolution, routers, worker pools, host lifecycle, managed services, and service endpoints |
| `ripht::advanced::serve::worker` | Product-specific PHP worker bootstrap |
| `ripht::internals::php::native` | Compatibility path to native registration internals; ordinary native hosts use `ripht::advanced::execution::native` |
| `ripht::internals::process_events` | Low-level capability + event modules; the stable Process Events surface is `ripht::process` |

Use a leaf crate when you need to assemble or replace the facade itself:

| Leaf crate | Use it directly for |
|---|---|
| `ripht-app` | Application tooling that needs Composer discovery or immutable environment resolution without the facade or PHP engine |
| `ripht-build` | Custom provider tooling that needs recipes, locks, provider execution, license ingestion, prefix materialization, generation publication, or application bundles without the facade |
| `ripht-php-ast` | PHP tooling that needs byte-safe Mago projections, immutable indexes, or custom source-policy adapters without the facade |
| `ripht-php-sapi` | A replacement facade or adapter coupled to the complete SAPI namespace and release cycle |
| `ripht-host` | Custom hosts using routing, pools, managed-service lifecycle, or exact-process operations |
| `ripht-terminal` | Terminal-aware tools that need normalized facts, events, input modes, and restoration without PHP or the facade |
| `ripht-console` | Terminal tools that render one value as styled text, plain text, or versioned JSON, and run themed prompts, without PHP or the facade |
| `ripht-php-worker` | A custom worker executable using Ripht's framed request and response bridge |
| `ripht-php-protocol` | Transport code that needs protocol values without the host or PHP engine; worker protocol v8 (`PROTOCOL_VERSION` 8, `WORKER_TOKEN` `worker-v8`) |
| `ripht-runtime-manifest` | Provider tooling that needs runtime metadata without the facade |

### Register native PHP functions

Enable `native-functions` and import `ripht::advanced::execution::native`. `Function`
and `ArgInfo` declare process-lifetime registration metadata.
`native::invoke` contains handler and return-write panics, gives the callback a
scoped `Call<'_>`, and writes an owned `PhpValue`. Handler errors and primary
return-write failures use the declared fallback; a fallback that cannot be
written becomes PHP `null`.

Registering functions from a statically linked Rust extension instead? See
[Register Rust extensions](#register-rust-extensions).

```text
PHP call ─▶ Function + ArgInfo ─▶ native::invoke
                                  ├─ Call<'_> reads callback arguments
                                  ├─ success writes an owned PhpValue
                                  └─ handler/write failure tries the fallback
```

Run the facade example first. The leaf examples then expose the same owner for
developers building a replacement facade or adapter:

| Example | What it demonstrates | Command |
|---|---|---|
| [`ripht/native_php_function`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/native_php_function.rs) | Native registration through the facade's advanced execution tier | `cargo run -p ripht --example native_php_function --no-default-features --features native-functions --locked --offline` |
| [`native_function`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/native_function.rs) | Static registration and a Rust callback called from PHP | `cargo run -p ripht-php-sapi --example native_function --locked --offline` |
| [`native_bridge`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/native_bridge.rs) | Typed scalars, byte strings, lists, maps, fallbacks, and panic containment | `cargo run -p ripht-php-sapi --example native_bridge --locked --offline` |

Process Events — kernel-backed waiting on process exits, work notifications,
signals, and deadlines — is published on the stable facade as `ripht::process`
(`ProcessEventWait`, `WakeSender`, `EventBatch`, `wake_channel`, and the event
and token types); it carries opaque tokens only, no raw descriptor, pid, or
pointer. The low-level capability and event modules remain available under
`ripht::internals::process_events` behind `private-process-events` for advanced
hosts. The typed PHP `Ripht\ProcessEvents` companion is forthcoming.

On Unix, a host that exposes the `ripht_reactor_*` natives opens
`EngineProcess::capability_scope()` immediately before each PHP execution and
keeps the returned `CapabilityScope` through request shutdown. `ripht run`, the
test host, and a re-executed crossing child do this at their execution entry
points. `run_application_worker_in` opens one per request; a custom `PhpWorker`
uses `request_scope`. The returned scope issues channels and operates their
sender, receiver, waiter, watch, and work-token handles against the same runtime
the floor natives captured. Sender callbacks may use cloned senders from
serialized carrier threads; receiver and waiter operations remain on the
execution thread. Nested scopes, wrong-process use, wrong-thread use, callback
re-entry, unavailable process identity, and exhausted identities return a typed
`CapabilityError`.

## Register Rust extensions

These are Rust extensions linked into your binary, not PHP extensions (`ripht ext`
and `ripht::runtime::ExtensionInputs` are different). They register once, before
the engine or listener starts, and run in-process with that process's privileges.

```rust
use ripht::extension::{
    EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName, ExtensionRegistry,
    ExtensionSet, ExtensionVersion, RegisteredExtensions,
};

struct Metrics;

impl EngineExtension for Metrics {
    fn descriptor(&self) -> ExtensionDescriptor {
        ExtensionDescriptor::new(
            ExtensionName::new("metrics").expect("the extension name is valid"),
            ExtensionVersion::new(1, 0, 0),
        )
    }

    fn register(&self, _registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        Ok(())
    }
}

fn registered() -> RegisteredExtensions {
    ExtensionSet::default()
        .extension(Metrics)
        .build()
        .expect("the extension graph is valid")
}
```

Both the host and the worker binary call that function:

| Consumer | Call | Effect |
|---|---|---|
| Host | `ripht::serve(..).extensions(&registered())` | Mounts host routes |
| Worker | `ripht::run_application_worker_with(&registered())` | Registers native PHP functions |
| Own worker or `ServerBuilder` | `ripht::advanced::extension::{native_functions, route_mounts, worker_fingerprint}` | Pass functions to `native::configure`, mounts to `ServerBuilder::mount`, and the fingerprint to `PhpWorker::extension_fingerprint` and `WorkerCommand::extension_fingerprint` |

Each extension declares every capability it uses: `Host` (needs `serve`), and
`PhpNative`, `Duplex`, and `Offload` (each needs `native-functions`). `Commands`
and `Build` are reserved and refused. Invalid graphs, duplicate names, undeclared capabilities, and
capabilities that are not compiled in fail before startup with a stable
`ExtensionError::code()`.

The host also checks that its worker links the native code it expects. Each
side renders the extensions that declare `PhpNative`, `Duplex`, or `Offload` as
`name@major.minor.patch`, sorted by name and joined with `;`. The worker announces its string in the
handshake, and the host compares the two byte for byte when it spawns a worker.
A worker with an extension missing, added, or at another version is stopped and
reaped, and the spawn fails with `RuntimeError::ExtensionMismatch { expected,
actual }`; `start` reports it as `ServeErrorKind::Host`. `ServeBuilder::extensions`
and `run_application_worker_with` do this for the standard host and worker. A
consumer that owns its worker or host builds the string with
`ripht::advanced::extension::worker_fingerprint(&registered)` and passes it to
`ripht::advanced::runtime::WorkerCommand::extension_fingerprint` on the host and
`ripht::advanced::serve::worker::PhpWorker::extension_fingerprint` on the worker.
An extension that declares only `Host` is not compared, because a worker does not
run it.

Route prefixes are `MountPrefix` values. A prefix starts with `/`, has at least
one segment, no empty segment, no `.` or `..` segment, and no trailing `/`;
every other byte is `A-Z`, `a-z`, `0-9`, `-`, `.`, `_`, or `~`. `{`, `}`, `*`,
`:`, `?`, `#`, `%`, whitespace, and non-ASCII characters are refused. Two
prefixes overlap when they are equal or one contains the other as whole leading
segments (`/api` overlaps `/api/v1` but not `/api-v2`).

`start` returns `ServeErrorKind::Extensions` before it binds or spawns a worker
when mounts overlap each other or the host status path. The status route is off
unless enabled through `ripht::advanced::serve::with_router` and
`HostRouterConfig::with_status_path`. Under `panic = "abort"`, an axum nesting
panic aborts the process instead of returning a typed error.

A native function whose name is already a PHP function (built-in or extension)
fails engine startup with `SapiError::NativeFunctionCollision`. An explicit
`Engine::start()` returns it directly; lazy execution retains it inside
`ExecutionError::Initialization`; and, in a worker,
`run_application_worker_with` returns as a worker startup error. Swoole function
names collide the same way by source reading, not measured. A consumer needs no
direct `axum` dependency: use
`ripht::advanced::extension::{Router, routing}`. Run the pure example:

```bash
cargo run -p ripht --example engine_extension --no-default-features --features extension --locked --offline
```

### Ask the host from PHP

`HostControlExtension` gives PHP three functions that talk to the host serving
it. It is opt-in and needs `serve` and `native-functions`. Add it to the
`ExtensionSet` in **both** the host binary and the worker binary: it declares
`PhpNative`, so its fingerprint (`ripht-host-control@1.0.0`) takes part in the
agreement check above, and a side without it is refused at worker spawn.

```rust
use ripht::advanced::extension::HostControlExtension;

fn registered() -> RegisteredExtensions {
    ExtensionSet::default()
        .extension(Metrics)
        .extension(HostControlExtension)
        .build()
        .expect("the extension graph is valid")
}
```

| Function | Asks the host to | Answer when it works |
|---|---|---|
| `ripht_host_status()` | report itself | `status` |
| `ripht_host_drain()` | start a graceful, terminal shutdown | `accepted` |
| `ripht_host_recycle_worker()` | replace the worker running this request | `accepted` |

Each takes no arguments and returns an array with an `outcome` key. Every integer
is a count that fits in 32 bits; no process id, generation, slot, or cursor
reaches PHP. A call that passes an argument sends nothing and throws nothing: it
returns `['outcome' => 'unavailable', 'reason' => 'internal_error']`.

Nothing authorizes a call. Once `HostControlExtension` is registered, any PHP
request in that worker can drain the host, so register it only where all PHP code
is trusted.

```php
['outcome' => 'status', 'phase' => 'running', 'admits_work' => true, 'queued' => 0,
 'workers' => ['starting' => 0, 'idle' => 1, 'leased' => 1, 'draining' => 0,
               'stopping' => 0, 'unavailable' => 0, 'dead' => 0],
 'background_failures' => 0]
['outcome' => 'accepted']
['outcome' => 'deferred', 'reason' => 'busy']
['outcome' => 'refused', 'reason' => 'shutting_down']
['outcome' => 'unavailable', 'reason' => 'no_port']
```

| Field | Values |
|---|---|
| `phase` | `running`, `draining`, `cancelling`, `forced`, `stopped` |
| `deferred` reason | `busy`, `timed_out` |
| `refused` reason | `stale_identity`, `shutting_down`, `not_supported`, `rejected` |
| `unavailable` reason | `no_port`, `execution_time`, `unexpected_reply`, `internal_error`, or how a call ended without a reply: `timeout`, `host_abort`, `client_closed`, `deadline_exceeded`, `shutdown`, `write_failed`, `busy`, `unavailable` |

- `ripht_host_drain()` stops the listener, lets admitted requests (the asking one
  too) finish, and stops the host. The soft deadline is the pool's
  `shutdown_grace` and the hard deadline is twice it; a zero grace cancels at once,
  the asking request included. A repeat returns the first outcome.
- `ripht_host_recycle_worker()` targets only the worker running the calling
  request. The request finishes on it and the pool replaces it afterward, even under
  `RestartPolicy::Never`.
- A call blocks the worker for at most 5 seconds and never past the request's
  `max_execution_time` minus 50 ms. With 50 ms or less left it returns
  `unavailable` with `execution_time` and sends nothing.
- The request and its answer are worker protocol v8 `HostRequest` and `HostReply`
  frames. Worker spawn is Unix-only, so this is Unix-only.

Run the real-PHP scenarios (they need the static PHP prefix from
[Provide static PHP](#provide-static-php)):

```bash
cargo test -p ripht --features serve,native-functions --test engine_host_control --locked --offline
```

## Respect the embedded engine

The embedded build is non-ZTS. PHP request state is process-global.

| Contract | Practical effect |
|---|---|
| Configure before engine initialization | Call `Engine::configure` before `start()`, `executor()`, or execution |
| One PHP execution at a time | Engine calls cannot overlap in one process |
| Reusable executors are `!Send` | Keep each `Executor` on its creating thread; namespace calls may move between threads while the engine is idle |
| PHP failures are response facts | Inspect `exit_status` and diagnostics after a successful Rust call |
| Buffered bodies have no size limit | Use streaming or a sink for large responses |
| Streaming returns no buffered body | The callback or sink owns delivered bytes |
| Shutdown is permanent | A process cannot restart PHP after `Engine::shutdown` |

Run PHP-sensitive tests serially:

```bash
cargo test -p ripht --no-default-features --features full,private-process-events --locked --offline -- --test-threads=1
```

## Provide static PHP

Each platform and PHP branch is listed with what proves it:

| Platform | PHP 8.4 | PHP 8.5 | PHP 8.6 |
| --- | --- | --- | --- |
| macOS arm64 | proven | proven, with Swoole | proven on the newest RC; prebuilt from 8.6.0 |
| Linux glibc x86_64 | proven | proven, with Swoole | proven on the newest RC; prebuilt from 8.6.0 |
| Windows x86_64 (MSVC) | — | library only, proof pending | — |
| Linux musl, macOS x86_64 | unproven | unproven | unproven |

"Proven" means the test suites pass and a binary outside the workspace links
the prefix (on Linux with both GNU ld and lld).

Every prefix holds a PHP at or above its branch's security floor, the newest
patch release of that branch (`PHP_SECURITY_FLOOR` in `ripht-runtime-manifest`).
The build refuses an older PHP, and a daily check fails as soon as PHP ships a
newer patch than the floor. Until PHP fixes CVE-2026-115560 the engine forces
`session.upload_progress.enabled` off above php.ini;
`SapiConfig::allow_session_upload_progress()` leaves it to php.ini.

The terminal feature has native macOS and Linux proof. Its Windows
implementation is gated by the manual Windows Server 2022 workflow, covering
the Windows console and ConPTY rather than the Windows Terminal application.

Every selected prefix needs the PHP headers and static archive. It also needs a
platform link-plan source:

```text
<prefix>/
├── include/php/...
├── lib/libphp.a
├── bin/php-config             macOS plan derivation
└── lib/ripht-link-plan.json   required on Linux; accepted on macOS
```

macOS can derive the schema-5 link plan from `bin/php-config`. Linux requires
the staged `lib/ripht-link-plan.json`. The contract also checks the required
headers, archive digests, target identity, compiled JIT support, and, for a
Swoole build, the Swoole static extension.

The `build` feature defines provider-neutral recipes and immutable build locks.
`ripht::advanced::build` runs the reviewed Static PHP CLI provider, validates its
resolved inputs and PHP contract, exports the complete license bundle,
materializes the static prefix, and atomically publishes a generation. Provider
downloads remain explicit, digest-pinned build inputs.

An `ApplicationBundle` packs an application's file tree into one deterministic,
uncompressed tar archive whose first member is a canonical JSON manifest (tree
digest, file count, entrypoint, required PHP extensions). The bundle identity is
the SHA-256 of the archive bytes. It is unrelated to `ripht::RuntimeBundle`,
which is a validated PHP runtime generation. `ApplicationCache` extracts a bundle
into `<cache root>/<identity>` under a private stage and a no-replace rename, so
concurrent and killed extractors never publish a partial tree. The cache root is
private to one user: it is created with mode `0700`, refused when another user
owns it or group or others can write to it, and a cache hit is refused unless the
entry is a directory that user owns and others cannot write, because a hit is
served by name. Only regular files
and directories with ASCII names are bundled, and a path over 100 bytes needs a `/`
that leaves a prefix of at most 155 bytes and a remainder of at most 100 bytes (the
ustar name and prefix fields), otherwise it is refused; the
extracted directory is writable, so application state belongs elsewhere. Bundles
are Unix only.

`RuntimeStore` manages the generations of one store root. It computes each
generation's id as the canonical tree digest itself and takes only a structural
validator, `Fn(&Path) -> Result<(), E>`. `list` and `show` read without taking the
publisher lock, recovering, or deleting anything; a selector is a content id or a
unique prefix of at least 12 lowercase hex characters. `install` publishes an
already-built directory, with or without activating it, and holds the publisher
lock only for the copy and the publication. `build` takes a
`RuntimeGenerationBuild` (a recipe, the directory a finished provider run wrote,
its license export, a pinned provider, its platform inputs, an explicit worker
executable, and a scratch directory), assembles the generation tree in that
scratch directory, and then calls `install`, so it holds no lock while it
validates the provider output and probes the prefix. It runs no provider and
produces no worker. `select` moves `current` to an existing
generation, and replaces a corrupt `current`. `acquire_lease` takes a shared `flock`
on the current generation's directory. `gc` retires every generation that is neither
current nor leased by renaming it to `generations/.retired-<id>-<n>`, then thaws and
deletes it; `RuntimeGcOptions { dry_run: true }` changes nothing. Leases and `gc` are
refused on network filesystems. A worker that outlives its leasing host holds no
lease, because `flock` descriptors are close-on-exec. Generations published through
`RuntimeGenerationPublisher` with an identity-returning validator can carry a
different id; `RuntimeVerification::Full` reports the mismatch. Unix only.

A build lock and a runtime profile record the extension closure the provider
compiled as typed entries: the canonical name (`PhpExtensionName`), why it is
present (`baseline`, `composer`, `explicit`, or `dependency` for an extension
only another one needs), whether it is `builtin` (compiled from the PHP source
tree) or `third_party` (compiled from its own digest-pinned artifact), and a
version. A `builtin` extension is one the provider output gives no artifact, and
it is assigned the PHP version; that inference is unconfirmed for `swoole` and
other PECL packages. A `third_party` extension takes the version the provider's
download cache recorded for its artifact, when it recorded one. After materializing a
prefix, the provider probe requires the runtime's loaded extensions to equal
that closure plus the core extensions PHP registers itself.

## Inspect and serve a runtime bundle

Depend on the published crates with an exact requirement:

```toml
[dependencies]
ripht = "=0.3.0-beta.1"
ripht-console = "=0.3.0-beta.1"
```

A commit that is not released yet is a Git dependency on its full 40-character revision:

```toml
[dependencies]
ripht = { git = "https://github.com/riphtstack/ripht", rev = "<40-character revision>" }
```

Release preparation builds the two PHP archives, their checksums, and a `manifest.json` that
records the Rust revision (`rust_git_revision`) from a clean tree. Two new or empty output directories against the same revision must be byte-identical:

```bash
cargo xtask package-beta --version 0.3.0-beta.1 --output target/ripht-beta-a
cargo xtask package-beta --version 0.3.0-beta.1 --output target/ripht-beta-b
cmp target/ripht-beta-a/ripht-php-0.3.0-beta.1.zip target/ripht-beta-b/ripht-php-0.3.0-beta.1.zip
cmp target/ripht-beta-a/ripht-php-console-0.3.0-beta.1.zip target/ripht-beta-b/ripht-php-console-0.3.0-beta.1.zip
```

Install the CLI; the installed binary is named `ripht`:

```bash
RIPHT_PHP_SAPI_PREFIX="$HOME/.ripht/php" cargo install ripht-cli --version =0.3.0-beta.1 --locked
```

From a checkout, `cargo install --path crates/ripht-cli --locked` installs the same binary.

A release tarball's `bin/ripht` runs on Linux with glibc 2.35 or newer and on
macOS 12.0 or newer.

The CLI consumes a provider-built runtime store. Commands use
`.ripht/runtime/default` unless `--runtime-store` selects another store:

```text
<store>/
├── current ──▶ generations/<64-hex>
├── generations/
│   ├── <64-hex>/               frozen, read-only, named by its content digest
│   │   ├── ripht-recipe.json
│   │   ├── ripht-build-lock.json
│   │   ├── ripht-runtime.json
│   │   ├── ripht-licenses.json
│   │   ├── notices/...
│   │   └── artifacts named by the metadata
│   └── .retired-<64-hex>-<n>/  generation `gc` is deleting; `list` and `show` hide it
├── staging/                    trees being copied in before publication
├── transactions/               install and use records, finished after a crash
└── .publication.lock           held by `install`, `use`, and `gc` while they write
```

`current` must be a relative link to `generations/<64 lowercase hex characters>`,
and that directory must be a frozen, read-only tree; `serve`, `doctor`, `ext`,
and `runtime` with no subcommand refuse anything else. Ripht validates the
recipe, resolved build lock, provider identity, license notices, OS,
architecture, embed SAPI, NTS thread model, artifact digests, executables, and
static prefix before use.

`ripht runtime` manages the generations in one store:

```bash
ripht runtime list
```

```bash
ripht runtime install ./built-runtime
```

```bash
ripht runtime build --recipe recipe.json --worker ./worker --provider ./spc --provider-output ./spc-output --license-export ./spc-licenses --compiler /usr/bin/cc
```

```bash
ripht runtime use 3f9ac01d7e42
```

```bash
ripht runtime show
```

```bash
ripht runtime gc --dry-run
```

```bash
ripht runtime link-php ~/.local/bin
```

- `list` prints `current` and every generation with its state: `ready`,
  `publishing` (not frozen: a publication in progress, or a generation someone
  made writable), or `damaged`. It reads without taking the lock, so it works
  while another command is writing.
- `install PATH` copies a directory holding a complete runtime generation into
  the store and names it by the SHA-256 of its tree. It does not select it;
  installing content that is already present reuses the generation.
- `build` turns a recipe and a finished provider run into a generation and
  publishes it without selecting it; run `ripht runtime use` to select it.
  Building the same inputs again reuses the generation. See below.
- `use SELECTOR` moves `current` to a ready generation with one atomic rename,
  and replaces a `current` that is damaged.
- `show [SELECTOR]` prints one generation and its runtime profile; with no
  selector it shows the generation `current` names. A bare `ripht runtime` is
  `ripht runtime show`.
- `gc [--dry-run]` deletes every generation that is neither `current` nor in
  use; `--dry-run` reports what it would delete and changes nothing. A dry run
  takes no publisher lock, so it leaves out a generation that is not yet frozen,
  which a publisher may be finishing.
- `link-php DIR` makes `DIR/php` a symlink to this `ripht`. Run under the name
  `php`, `ripht` takes php-cli's arguments directly, so `php -v` and
  `php script.php` behave as php-cli does. A link that already runs this binary
  is kept and a dangling link is replaced; any other file at `DIR/php` is refused
  with `link_exists` and left alone. It opens no runtime store.

A selector is a generation id or a unique prefix of at least 12 lowercase hex
characters. `list --verify` and `show --verify` also run the structural check
and re-hash each ready generation, and exit 1 when one fails either check.
`--runtime-store` and `--json` are valid before or after the subcommand. `--json`
prints the `ripht.cli` envelope with the command names `runtime`,
`runtime.list`, `runtime.install`, `runtime.build`, `runtime.use`,
`runtime.show`, `runtime.gc`, and `runtime.link_php`.

A generation is in use while a process holds a lease on it. `serve`, `doctor`,
and `ext` take a shared `flock` on the current generation's directory for as
long as they keep its bundle, and `gc` skips a leased generation. The lock is
close-on-exec, so a worker never inherits it: a worker that outlives the process
that started it, for example after `SIGKILL` of that process, holds no lease.
Leases and `gc` are refused on network filesystems. Only macOS and Linux are
supported.

```bash
ripht ext list
```

`ripht ext list` prints one line per closure entry, for example
`swoole (explicit) third_party 6.0.2`; `--json` prints the same records.

```bash
ripht ext check --app .
```

```bash
ripht doctor .
```

```bash
ripht run -r 'echo PHP_VERSION, "\n";'
```

`ripht run` also accepts a script path with arguments, piped PHP source, `-l`
for native PHP lint, `-i` for text phpinfo, `-m` for loaded modules, and PHP's
`-n`, `-c`, and `-d` startup options. `ripht::Command::parse` retains program
argument bytes. A host can configure `ripht::Engine`, then call
`CommandAction::prepare` and `PreparedCommand::execute_to_writer` to use the
same command execution with its own output writer. Reflection and extension
inspection flags (`--rf`, `--rc`, `--re`, `--rz`, and `--ri`) execute through
Ripht; `--ini`, help, and version still need host-specific output policy.

`ripht run` gives a signal-cancelled PHP run one absolute two-second stop
window. An embedding host can instead call
`EngineProcess::observe_signals_for_shutdown()` for the default two-second drain
and one-second cleanup, or set both with
`EngineProcess::observe_signals_with_cleanup(drain, cleanup)`, then settle the
returned `SignalShutdownWatch`; its `SignalShutdown` carries the independently
bounded drain and cleanup deadlines for `EngineProcess::shutdown_by`. While
admitted work is still draining, `SignalShutdownWatch::observed_stop()` reads
the first signal and its already-fixed drain deadline without consuming the
watch or starting cleanup.

```bash
ripht serve --addr 127.0.0.1:8080 --workers 4 .
```

`doctor` validates the runtime, checks the application's Composer platform
requirements, starts one bounded probe worker, requests the configured path,
and reports cleanup. `serve` uses a fixed worker pool and the same validated
request resolver.

Both start the generation's worker with the standard application worker
handshake and require it to link exactly the extensions `ripht` itself registers,
the PHP-runtime floor among them. A `ripht` binary built against the generation's
prefix is that worker; ship it with `--worker`:

```bash
ripht runtime build --recipe recipe.json --worker "$(command -v ripht)" --provider ./spc --provider-output ./spc-output --license-export ./spc-licenses --compiler /usr/bin/cc
```

A `ripht` worker runs in the application root, and a request's
`ripht_process_run` boots its child from that application's Composer
`vendor/autoload.php`.

`serve`, `doctor`, and `ext check` read an optional `ripht.toml` from the
application root. `runtime` and `ext list` read it from the current directory.
Use `--config PATH` to select a required file explicitly:

```toml
[app]
public = "public"
front_controller = "public/index.php"

[runtime]
store = ".ripht/runtime/default"

[serve]
address = "127.0.0.1:8080"
workers = 1
```

File paths for `public` and `front_controller` are relative to the application
root; `store` is relative to the configuration file. `RIPHT_APP_PUBLIC`,
`RIPHT_APP_FRONT_CONTROLLER`, `RIPHT_RUNTIME_STORE`, `RIPHT_SERVE_ADDRESS`,
and `RIPHT_SERVE_WORKERS` override the file.
Explicit command flags override those values for one invocation. Rust callers
can use `ripht::config::ConfigBuilder` and inspect each value's source:

```bash
cargo run -p ripht --example configuration --no-default-features --features app -- .
```

There is no runtime download command yet.

### Build a runtime generation

`ripht runtime build` runs no provider: it consumes the output of a Static PHP CLI
run that already finished (`craft`, then `dump-license`). It takes:

| Flag | Names |
|---|---|
| `--recipe FILE` | The canonical runtime recipe JSON that `RuntimeRecipe::to_json` writes; every generation holds one as `ripht-recipe.json` |
| `--worker PATH` | The worker executable the generation ships |
| `--provider-output DIR` | The directory the run wrote: `buildroot/`, `downloads/`, `source/php-src/` |
| `--license-export DIR` | The directory `dump-license` wrote |
| `--provider PATH` | The Static PHP CLI executable that ran; its SHA-256 must equal the reviewed pin for this host |
| `--compiler PATH` | The C compiler the run used; on macOS its toolchain's `lib/clang/` sits beside its `bin/` |
| `--sdk DIR` | The macOS SDK the run used; required for macOS runtimes and refused for Linux |

`build` never executes `--provider`. It hashes the file and requires the digest to
equal the reviewed pin for this host, which shows that the operator holds the
reviewed executable and nothing about what the provider run did; the provider
output is validated on its own. The pin cannot be replaced: the `--provider-pin`
flag exists only in builds of `ripht-cli` with the `test-support` feature.

The reviewed executable currently runs on PHP 8.4.11, below the security floor,
so `ripht runtime build` refuses with `provider_invalid` until a reviewed
executable on a patched PHP ships. A static prefix builds without it through
`ripht-prefix`.

### Build a static PHP prefix

`ripht-prefix` (`cargo install --locked ripht-build --version =0.3.0-beta.1 --features cli --bin ripht-prefix`)
builds the prefix `ripht-php-sapi` links, and links no PHP itself. Static PHP CLI
runs from its source tree on a patched PHP, between two `ripht-prefix` steps:

```bash
ripht-prefix craft --recipe recipe.json --staging ./sources > ./spc/craft.yml
```

```bash
cd spc && php bin/spc craft craft.yml --no-interaction
```

```bash
ripht-prefix stage --recipe recipe.json --workspace ./spc --provider-version "$(jq -r '."spc-version"' spc/buildroot/build-manifest.json)" --provider-source-commit "$(git -C spc rev-parse HEAD)" --provider-source-sha256 "$(git -C spc archive --format=tar HEAD | shasum -a 256 | cut -d' ' -f1)" --compiler "$(xcrun -f clang)" --sdk "$(xcrun --show-sdk-path)" --out ./php
```

`craft` refuses a recipe below the security floor and copies each digest-pinned
source override, passed as `--source NAME=PATH`, into `--staging`. `stage`
validates the run's output against the recipe, including the C library a Linux
run linked, and writes the prefix with its schema-5 link plan. On Linux, pass
`--compiler "$(readlink -f "$(command -v gcc)")"` (the resolved compiler, not a symlink) and no `--sdk`. The tracked recipes in
`.github/php-prefix/` and the `PHP prefix` workflow build the published prefixes
this way.

`.github/scripts/build-php-prefix.sh` runs that whole sequence for one tracked
recipe. It needs `jq`, Composer, and a PHP at or above its branch's security
floor to run Static PHP CLI, and a Static PHP CLI checkout at the commit
`.github/php-prefix/spc-sha` pins:

```bash
git clone https://github.com/crazywhalecc/static-php-cli spc && git -C spc checkout "$(cat .github/php-prefix/spc-sha)"
```

```bash
.github/scripts/build-php-prefix.sh --recipe .github/php-prefix/recipe.<platform>-<branch>.json --spc spc --work work --out out
```

It links PHP against the system iconv through the overlay in
`.github/php-prefix/spc-overlay`, runs `cargo xtask check-prefix` on the result,
and prints `BUILD-OK <out>`; the prefix is `out/php`.

Ripht does not produce a worker. A worker links the same `libphp.a` as the
generation it ships in, and nothing in this workspace links a worker against a
generation's own prefix, so `--worker` takes any executable file that you built
that way. The build checks that the file is a non-empty, executable, regular file
and records its SHA-256 in the runtime profile. It does not check what the worker
links or that it starts; `RuntimeBundle::load` checks the assembled tree when the
store publishes it. The profile's runtime fingerprint is `sha256:` followed by the
build-lock digest; the standard worker entry point in the `ripht` facade takes its
runtime identity from the profile, and a custom worker must report the same
fingerprint.

The build validates the provider output against the recipe, resolves the build
lock, materializes the static prefix, probes the staged `bin/php` (its loaded
extensions must equal the lock's closure plus the core set), ingests the licenses,
and writes the four `ripht-*.json` files and `notices/`. It assembles that tree
under the system temporary directory (`TMPDIR`), outside the store, and takes the
publisher lock only while it copies the finished tree into the store, so `use`,
`gc`, and `list` are not held up. A build that fails before that copy publishes
nothing and does not create the store; a killed build leaves a `.ripht-build-*`
directory in the temporary directory and nothing in the store. `RuntimeStore::build` in `ripht-build` is the
same operation for a Rust caller.

Reported failures carry these `--json` error codes: `recipe_invalid`,
`provider_invalid`, `platform_invalid`, `worker_invalid`,
`provider_output_invalid`, `prefix_invalid`, `license_invalid`,
`runtime_build_failed`, and the store codes `store_failed`, `store_busy` (another
publisher holds the store's publication lock), `runtime_invalid`, and
`runtime_tree_invalid`.

## Workspace map

```text
crates/
├── ripht/                    public Rust facade and examples
├── ripht-cli/                installed `ripht` command
├── ripht-app/                application plans and typed configuration
├── ripht-build/              reproducible runtime construction and publication
├── ripht-runtime-manifest/   runtime identity and static-link contract
├── ripht-php-protocol/       dependency-light worker protocol
├── ripht-php-ast/            PHP parsing and immutable source indexes
├── ripht-php-sapi/           PHP embed boundary
├── ripht-php-worker/         worker bootstrap
├── ripht-host/               serving, pools, processes, and lifecycle
├── ripht-terminal/           terminal facts, events, input modes, and restoration
└── ripht-console/            themed rendering, content model, and prompts
xtask/                        workspace verification
tests/minimal-consumer/       independent external facade feature matrix
```

The dependency direction points inward from the facade. Applications can stay
on `ripht`; specialist hosts can choose the smallest leaf crate that exposes
the lower-level contract they need.

## Verify a checkout

Check the facade and all examples:

```bash
cargo check -p ripht --all-targets --all-features --locked --offline
```

Run the workspace architecture gate:

```bash
cargo xtask check-workspace
```

Run strict lint:

```bash
cargo clippy -p ripht --all-targets --all-features --locked --offline -- -D warnings
```

Build public documentation:

```bash
cargo doc -p ripht --all-features --locked --offline --no-deps
```

## Status and licensing

Ripht `0.3.0-beta.1` is a beta. The facade, CLI, runtime construction, runtime
metadata, source intelligence, application planning, execution, serving,
worker, and source-pinned PHP package surfaces described here are its API.

Each crate's license is the `license` field of its `Cargo.toml`, and each
package ships the texts that field names:

| Crate | `license` | Texts |
| --- | --- | --- |
| `ripht`, `ripht-host` | `MIT AND PHP-3.01` | `LICENSE`, `LICENSE-PHP` |
| `ripht-php-sapi` | `MIT AND PostgreSQL AND PHP-3.01` | `LICENSE`, `LICENSE-PHP`, the header of `csrc/vendor/php-*/ps_title.c` |
| Every other crate | `MIT` | `LICENSE` |

MIT covers Ripht's own code, the PHP License 3.01 the code derived from
php-src, and the PostgreSQL License the `ps_title.c` that php-src adopted from
PostgreSQL.

The repository root carries the same `LICENSE` and `LICENSE-PHP` texts.

A release tarball statically links PHP and its libraries and ships their
notices: `NOTICE` names every acknowledgment those licenses ask for and every
LGPL part with its exact source, `THIRD-PARTY/php` holds the PHP side's
licenses, and `THIRD-PARTY/rust.txt` the Rust side's. Preserve those notices
when distributing a runtime or application bundle.
