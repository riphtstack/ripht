# Ripht

Ripht gives a Rust application one front door into embedded PHP, immutable
runtime metadata, HTTP serving, worker pools, and exact process ownership.
Start with the stable application modules, move into `ripht::advanced` when a
host or provider tool needs lower-level control, or depend on a leaf crate for
a custom adapter.

```text
your Rust application
├─ ripht facade
│  ├─ Engine (transitional)
│  ├─ stable: execution · runtime · process
│  └─ advanced
│     ├─ execution · runtime · build · process
│     └─ serve
│        └─ worker
└─ specialist leaf crate
   └─ custom adapters and lower-level contracts
```

The cohesive workspace is pre-release and is not published on crates.io yet.
Use the workspace checkout or a local path dependency. Package publication and
the final runtime notice bundle remain separate release gates.

## See the facade work without PHP

The runtime metadata layer has no native PHP dependency. Run its example first:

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

## Execute PHP inside Rust

Execution requires a compatible static PHP prefix. Ripht looks at
`RIPHT_PHP_SAPI_PREFIX`, then `$HOME/.ripht/php`, `$HOME/.local/php`, and
`/usr/local`.

```bash
export RIPHT_PHP_SAPI_PREFIX="$HOME/.ripht/php"
```

```bash
cargo run -p ripht --example execute_php --locked --offline
```

The Rust side stays small:

```rust
use ripht::{Engine, execution::WebRequest};

let engine = Engine::try_instance()?;
let script = "public/index.php";
let request = WebRequest::get()
    .with_uri("/hello?name=Rust")
    .build(script)?;
let response = engine.execute(request)?;
```

That call returns a typed `ExecutionResult` with the response status, headers,
body, PHP exit status, and diagnostics.

## Pick the capability surface

| Feature | What enters through `ripht` | Static PHP needed to build |
|---|---|---:|
| default | `run` + `runtime` | Yes |
| `run` | Embedded PHP execution | Yes |
| `runtime` | Provider-neutral runtime metadata | No |
| `runtime-bundle` | Runtime metadata, bundle loading, and link-plan validation | No |
| `serve` | Execution, runtime metadata, host, pool, and worker APIs | Yes |
| `full` | Every current facade capability | Yes |

`serve` and `runtime-bundle` are separate on purpose. A tool can inspect a
runtime bundle without linking the embedded engine, while an application host
can opt into execution and serving together.

## Run the examples

All public examples live under `crates/ripht/examples` and import only the
`ripht` facade.

| Example | What it demonstrates | Command |
|---|---|---|
| [`runtime_profile`](crates/ripht/examples/runtime_profile.rs) | Canonical extension resolution without PHP | `cargo run -p ripht --example runtime_profile --no-default-features --features runtime --locked --offline` |
| [`execute_php`](crates/ripht/examples/execute_php.rs) | Web request projection and buffered response | `cargo run -p ripht --example execute_php --locked --offline` |
| [`cli_request`](crates/ripht/examples/cli_request.rs) | `$argv`, environment, request input, and PHP exit status | `cargo run -p ripht --example cli_request --locked --offline` |
| [`response_sink`](crates/ripht/examples/response_sink.rs) | Headers, chunks, flushes, finish, deadline, and report | `cargo run -p ripht --example response_sink --locked --offline` |
| [`pool_policy`](crates/ripht/examples/pool_policy.rs) | Validated worker count, queue, restart, recycling, timeout, and RSS policy | `cargo run -p ripht --example pool_policy --no-default-features --features serve --locked --offline` |

Set `RIPHT_PHP_SAPI_PREFIX` before running every example except
`runtime_profile`. Each command starts its own process. Within one process, do
not overlap PHP requests.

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
| `ripht::Engine` | Transitional, fallible access to the process-wide embedded PHP engine |
| `ripht::execution` | Web and CLI requests, results, headers, reports, and trace facts |
| `ripht::runtime` | Runtime identity, extensions, target, artifacts, provenance, and validation |
| `ripht::process` | Exact identity, process observation, sampling, topology, and signaling |
| `ripht::advanced::execution` | Response sinks, cancellation, deadlines, hooks, executors, and SAPI configuration |
| `ripht::advanced::runtime` | Validated runtime bundles and worker launch values |
| `ripht::advanced::build` | Static PHP prefix and link-plan validation |
| `ripht::advanced::process` | Process registries, launch, output, waits, and authenticated Unix failure transport |
| `ripht::advanced::serve` | Request resolution, static responses, worker pools, host lifecycle, managed services, and service endpoints |
| `ripht::advanced::serve::worker` | Ordinary PHP worker bootstrap |

Use a leaf crate when the facade deliberately stops above the layer you need:

| Leaf crate | Use it directly for |
|---|---|
| `ripht-php-sapi` | Custom adapters, the native PHP function registry, or the Zend boundary |
| `ripht-host` | Custom hosts using routing, pools, managed-service lifecycle, or exact-process operations |
| `ripht-php-worker` | A custom worker executable using Ripht's framed request and response bridge |
| `ripht-php-protocol` | Transport code that needs protocol values without the host or PHP engine |
| `ripht-runtime-manifest` | Provider tooling that needs runtime metadata without the facade |

### Register native PHP functions

The raw native boundary stays in `ripht-php-sapi`; the facade does not
re-export Zend access. `Function` and `ArgInfo` declare process-lifetime
registration metadata. `native::invoke` contains handler and return-write
panics, gives the callback a scoped `Call<'_>`, and writes an owned `PhpValue`.
Handler errors and primary return-write failures use the declared fallback; a
fallback that cannot be written becomes PHP `null`.

```text
PHP call ─▶ Function + ArgInfo ─▶ native::invoke
                                  ├─ Call<'_> reads callback arguments
                                  ├─ success writes an owned PhpValue
                                  └─ handler/write failure tries the fallback
```

Run both leaf-level examples from the workspace root after selecting a static
PHP prefix:

| Example | What it demonstrates | Command |
|---|---|---|
| [`native_function`](crates/ripht-php-sapi/examples/native_function.rs) | Static registration and a Rust callback called from PHP | `cargo run -p ripht-php-sapi --example native_function --locked --offline` |
| [`native_bridge`](crates/ripht-php-sapi/examples/native_bridge.rs) | Typed scalars, byte strings, lists, maps, fallbacks, and panic containment | `cargo run -p ripht-php-sapi --example native_bridge --locked --offline` |

Process Events remain a checkpoint-private Consumer capability. Exact process
identity is supported through the facade today. Low-level Process Events items
are publicly reachable inside `ripht-host` for Consumer's current integration, but
`ripht` does not re-export them and the leaf crate does not promise them as a
stable consumer contract. Wake channels and the native PHP bridge remain
outside the supported consumer API.

## Respect the embedded engine

The embedded build is non-ZTS. PHP request state is process-global.

| Contract | Practical effect |
|---|---|
| Configure before the first engine handle | Call `Engine::configure` during single-threaded startup |
| One PHP execution at a time | Engine calls cannot overlap in one process |
| Handles are `!Send` | Keep each handle on the thread that owns it |
| PHP failures are response facts | Inspect `exit_status` and diagnostics after a successful Rust call |
| Buffered bodies have no size limit | Use streaming or a sink for large responses |
| Streaming returns no buffered body | The callback or sink owns delivered bytes |
| Shutdown is permanent | A process cannot restart PHP after `Engine::shutdown` |

Run PHP-sensitive tests serially:

```bash
cargo test -p ripht --all-features --locked --offline -- --test-threads=1
```

## Provide static PHP

The execution and serving features currently support macOS and Linux.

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
headers, archive digests, target identity, compiled JIT support, and the Swoole
static extension.

Ripht does not currently build or download PHP. A runtime provider supplies the
prefix or immutable runtime bundle.

## Inspect and serve a runtime bundle

Install the local CLI package; the installed binary is named `ripht`:

```bash
RIPHT_PHP_SAPI_PREFIX="$HOME/.ripht/php" cargo install --path crates/ripht-cli --locked
```

The CLI consumes a provider-built runtime store. Commands use
`.ripht/runtime/default` unless `--runtime-store` selects another store:

```text
<store>/
├── current ──▶ generations/<name>
└── generations/
    └── <name>/
        ├── ripht-runtime.json
        └── artifacts named by the metadata
```

`current` must be a relative link to one generation inside the store. Ripht
validates the OS, architecture, embed SAPI, NTS thread model, artifact digests,
executables, and static prefix before use.

```bash
ripht runtime
```

```bash
ripht ext list
```

```bash
ripht ext check --app .
```

```bash
ripht doctor .
```

```bash
ripht serve --addr 127.0.0.1:8080 --workers 4 .
```

`doctor` validates the runtime, checks the application's Composer platform
requirements, starts one bounded probe worker, requests the configured path,
and reports cleanup. `serve` uses a fixed worker pool and the same validated
request resolver.

There is no runtime build, download, install, or update command yet.

## Workspace map

```text
crates/
├── ripht/                    public Rust facade and examples
├── ripht-cli/                installed `ripht` command
├── ripht-runtime-manifest/   runtime identity and static-link contract
├── ripht-php-protocol/       dependency-light worker protocol
├── ripht-php-sapi/           PHP embed boundary
├── ripht-php-worker/         worker bootstrap
└── ripht-host/               serving, pools, processes, and lifecycle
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
cargo run -p xtask --locked --offline -- check-workspace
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

The workspace is in active migration. The facade, CLI, runtime metadata,
execution, serving, and worker surfaces described here exist in the current
source; application planning, runtime construction/installation, AST
intelligence, stable Process Events, and the final package surface remain
roadmap work.

Ripht's Rust crates declare the MIT license. This repository does not currently
distribute a PHP runtime. PHP and extension artifacts supplied by a runtime
provider retain their own licenses and notices; preserve those notices when
distributing a runtime or application bundle.
