# Extending the server

Your server is a Rust program, so it can do things a PHP server can't: handle some routes in Rust on the same listener, run Rust jobs that PHP hands work to, and open byte channels between PHP and Rust code. These come as extensions, registered on the `App` with `App::extensions`. Routes need the `serve` feature; jobs and channels also need `native`.

## Rust routes beside PHP

An extension that declares `Capability::Host` mounts an axum `Router` under a path prefix. Requests under the prefix go to Rust; everything else still goes to PHP. This server handles `/healthz` in Rust:

```rust,no_run
use ripht::App;
use ripht::advanced::extension::{Router, routing};
use ripht::advanced::serve::MountPrefix;
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion,
};

struct Health;

impl Extension for Health {
    fn descriptor(&self) -> ExtensionDescriptor {
        let name = ExtensionName::new("health").expect("a valid name");
        ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0)).declares(Capability::Host)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        let health = Router::new().route("/", routing::get(|| async { "ok" }));
        registry.host()?.mount(MountPrefix::new("/healthz")?, health)
    }
}

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?.extensions(|| ExtensionSet::new().add(Health).build());
    app.serve("127.0.0.1:8747").workers(4).run()
}
```

With it running:

```sh
curl http://127.0.0.1:8747/healthz
curl 'http://127.0.0.1:8747/hello?name=Rust'
```

```text
ok
{"hello":"Rust"}
```

Prefixes can't overlap each other, and the server checks them before it binds; an overlap fails with `ServeErrorKind::Extensions`.

## Rust in front of PHP

An extension suits routes you package and reuse. For your own app, `router_transform` on the server hands you the router Ripht built, with PHP as its fallback and any extension routes already mounted, before it binds or starts PHP. Add routes or layers and give it back:

```rust,no_run
use ripht::App;
use ripht::advanced::extension::routing;

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?;
    app.serve("127.0.0.1:8747")
        .workers(4)
        .router_transform(|php| php.route("/healthz", routing::get(|| async { "ok" })))
        .run()
}
```

A layer added here wraps PHP's responses too. If the function panics, `run()` returns the panic's message as an error before anything binds or starts, unless the build sets `panic = "abort"`.

A Rust route decides itself how long it waits for a request body; put a limit around reading it, such as `tokio::time::timeout`, where a slow client must not hold it. `request_body_limit` does not cover Rust routes. `CONNECT` to PHP or a file returns `405`; only a Rust route can accept it, such as a WebSocket over HTTP/2.

## PHP inside another server

When another Rust server already owns the listener, `App::pool()` starts the PHP workers without one, and `service()` is a Tower service that runs PHP for each request. This program serves `/api/health` from axum and everything else from the `hello` app. It needs axum and Tokio:

```sh
cargo add axum
cargo add tokio --features rt-multi-thread,signal,net
```

```rust,no_run
use std::error::Error;

use ripht::advanced::extension::{Router, routing};
use ripht::tower::Connection;
use ripht::{App, ShutdownRequest};

fn main() -> Result<(), Box<dyn Error>> {
    let app = App::discover("hello")?;
    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }
    tokio::runtime::Runtime::new()?.block_on(async {
        let pool = app.pool().workers(2).start().await?;
        let control = pool.control();
        let rust = Router::new().route("/api/health", routing::get(|| async { "ok" }));
        let routes = pool.service().fallback_for(rust);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:8747").await?;
        axum::serve(listener, routes.into_make_service_with_connect_info::<Connection>())
            .with_graceful_shutdown(async move {
                let _ = tokio::signal::ctrl_c().await;
                if let Ok(graceful) = ShutdownRequest::graceful().build() {
                    let _ = control.request_shutdown(graceful).await;
                }
            })
            .await?;
        pool.wait().await?;
        Ok(())
    })
}
```

With it running:

```sh
curl http://127.0.0.1:8747/api/health
curl 'http://127.0.0.1:8747/hello?name=Rust'
```

```text
ok
{"hello":"Rust"}
```

- `fallback_for` sends PHP every request the Rust routes don't take, including a method a Rust path doesn't take: a `POST /api/health` reaches PHP rather than a 405. It only knows the routes added before it, so call it after the last `.route`.
- `into_make_service_with_connect_info::<Connection>()` gives PHP the client's `REMOTE_ADDR` and the `SERVER_PORT`; without it, every PHP request fails with a server error.
- Shutdown happens in two steps. Ask the pool to drain inside axum's shutdown future, so requests in flight finish while axum stops accepting; then `wait()` returns once every worker has exited. Dropping the pool instead stops its workers at once, and the service returns 503 from then on.

## Rust jobs and byte channels for PHP

One extension can register both an offload job, a Rust function PHP calls by name, and a duplex endpoint, a socket PHP opens by name whose other end a Rust handler owns. Both run beside the worker's PHP, so they need the runtime floor, `RuntimeFloorExtension`, in the same set:

```rust,no_run
use ripht::App;
use ripht::advanced::extension::{DuplexSocket, RuntimeFloorExtension};
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion,
};

fn shout(input: &[u8]) -> Result<Vec<u8>, String> {
    Ok(input.to_ascii_uppercase())
}

fn echo(socket: DuplexSocket) {
    use std::io::{Read, Write};
    let Ok(mut stream) = socket.into_std() else { return };
    let mut received = Vec::new();
    if stream.read_to_end(&mut received).is_ok() {
        let _ = stream.write_all(&[b"echo: ".as_slice(), &received].concat());
    }
}

struct Tools;

impl Extension for Tools {
    fn descriptor(&self) -> ExtensionDescriptor {
        let name = ExtensionName::new("tools").expect("a valid name");
        ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0))
            .declares(Capability::Offload)
            .declares(Capability::Duplex)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.offload()?.register("shout", shout)?;
        registry.duplex()?.register("echo", echo)
    }
}

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?.extensions(|| {
        ExtensionSet::new().add(RuntimeFloorExtension).add(Tools).build()
    });
    app.serve("127.0.0.1:8747").workers(4).run()
}
```

To try both, add `hello/public/tools.php`:

```php
<?php

declare(strict_types=1);

function readAll(int $handle): string
{
    $data = '';
    ripht_fd_arm($handle, true, false);
    while (true) {
        if (ripht_fd_poll(null)['events'] === []) {
            continue;
        }
        $read = ripht_fd_read($handle, 65536);
        if (($read['ok'] ?? false) !== true) {
            throw new RuntimeException("read refused: {$read['reason']}");
        }
        if ($read['data'] === '') {
            return $data;
        }
        $data .= $read['data'];
    }
}

ripht_fd_open();

$job = ripht_offload_call('shout', 'hello from php');
echo 'job: ', substr(readAll($job['handle']), 1), "\n";
ripht_fd_close($job['handle']);

$channel = ripht_duplex_open('echo');
ripht_fd_write($channel['handle'], 'ping');
ripht_fd_shutdown_write($channel['handle']);
echo 'duplex: ', readAll($channel['handle']), "\n";
ripht_fd_close($channel['handle']);
```

```sh
curl http://127.0.0.1:8747/tools.php
```

```text
job: HELLO FROM PHP
duplex: echo: ping
```

These are the runtime floor's own functions, the layer a PHP library builds friendlier calls on. The I/O calls above return an array: `['ok' => true, …]`, or `['kind' => 'refused', 'reason' => …]` when they can't do what you asked. A wrong argument throws a `TypeError` or `ArgumentCountError`, as PHP's own functions do. `ripht_offload_call` queues the job on a thread pool and hands back a handle PHP reads the reply from; the reply starts with one status byte, `0` when the job returned `Ok`, `1` with a message when it returned `Err`, and `2` when it panicked. A handle PHP leaves open is closed at the end of its request.

On Linux and macOS, jobs and duplex handlers run on threads that block every signal except the synchronous faults. A process one of them starts with `std::process::Command` inherits that, so `SIGTERM` and Ctrl-C don't end it and a shell's `wait` can hang. Clear the mask before starting it (`cargo add libc`, and import `std::os::unix::process::CommandExt`):

```rust
# #[cfg(unix)]
# fn main() -> std::io::Result<()> {
# use std::os::unix::process::CommandExt;
# let mut command = std::process::Command::new("true");
// SAFETY: both calls are async-signal-safe.
unsafe {
    command.pre_exec(|| {
        let mut none: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&raw mut none);
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const none, std::ptr::null_mut());
        Ok(())
    });
}
# assert!(command.status()?.success());
# Ok(())
# }
# #[cfg(not(unix))]
# fn main() {}
```

## Host calls

A job or a channel runs inside each worker. A host call runs once, in the server process, where state every worker shares can live: a connection pool, a cache, a counter, a credential PHP should never read. PHP names the call and sends bytes, the handler's future runs on the server's Tokio runtime, and PHP gets the bytes it returns. This server counts visits across all four workers:

```rust,no_run
use std::sync::atomic::{AtomicU64, Ordering};

use ripht::App;
use ripht::advanced::extension::{Bytes, HostCall};
use ripht::extension::{
    Capability, Extension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion,
};

static VISITS: AtomicU64 = AtomicU64::new(0);

struct Visits;

impl Extension for Visits {
    fn descriptor(&self) -> ExtensionDescriptor {
        let name = ExtensionName::new("visits").expect("a valid name");
        ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0)).declares(Capability::HostCall)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.host_calls()?.register("visits", |_call: HostCall| async {
            let count = VISITS.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(Bytes::from(count.to_string()))
        })
    }
}

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?.extensions(|| ExtensionSet::new().add(Visits).build());
    app.serve("127.0.0.1:8747").workers(4).run()
}
```

Save this as `hello/public/visits.php`:

```php
<?php

use function Ripht\Host\Native\call;

try {
    echo 'visit ', call('visits'), "\n";
} catch (\RuntimeException $failure) {
    echo 'no count: ', $failure->getMessage(), "\n";
}
```

```sh
curl http://127.0.0.1:8747/visits.php
curl http://127.0.0.1:8747/visits.php
```

```text
visit 1
visit 2
```

`Ripht\Host\Native\call(string $name, string $payload = '', ?float $timeout = null): string` is the low-level function; a PHP library wraps it in a class, and application code calls that. `HostCall::payload()` holds the bytes PHP sent, up to 1 MiB each way, and `request_id()` names the request.

PHP waits the shortest of `$timeout` (5 seconds when `null`), what's left of `max_execution_time` less 50 ms, and 60 seconds. A negative, NaN or infinite timeout throws `ValueError`. When PHP stops waiting, the host drops the handler's future at its next `.await`. Blocking work belongs in `spawn_blocking`, which keeps it off the server's runtime threads; that work still runs to its end after PHP stops waiting.

A call that fails throws `\RuntimeException`. Its message starts with the reason, and `getCode()` is the reason's number, which doesn't change between releases:

| Code | Reason | When |
|---|---|---|
| 1 | `unknown_call` | no handler has the name |
| 2 | `handler_failed` | the handler returned `Err`; its text follows, cut to 1 KiB |
| 3 | `handler_panicked` | the handler panicked; the worker keeps serving |
| 4 | `payload_too_large` | the payload is over 1 MiB |
| 5 | `invalid_name` | the name breaks the extension-name rule: 1 to 64 lowercase ASCII letters, digits, `-` or `_`, starting with a letter |
| 6 | `execution_time` | 50 ms or less of `max_execution_time` was left, so nothing was sent |
| 7 | `timeout` | the call's own wait ran out |
| 8 | `deadline_exceeded` | the request's deadline passed |
| 9 | `client_closed` | the client disconnected |
| 10 | `host_abort` | the server stopped the request |
| 11 | `shutting_down` | the server is stopping |
| 12 | `busy` | this request already has a call waiting |
| 13 | `no_port` | this PHP runs outside a served worker, so there is no server to call |

A worker built without the extension is refused at startup, the way any [extension mismatch](#every-worker-builds-the-same-set) is. `send()` and `output()` refuse an app with extensions (`RequestError::ExtensionsNeedServe`), so host calls only run in a served app.

## Change PHP files as they compile

With the `transform` feature, `App::transform` runs a Rust `Transform` on each PHP file before PHP compiles it, files under `vendor/` included. Return edits to change the file, or a `Rejection` to stop it. This server refuses files that call `eval()`:

```rust,no_run
use ripht::{App, Edit, Rejection, SourceFile, Transform};

struct NoEval;

impl Transform for NoEval {
    fn name(&self) -> &str {
        "no-eval"
    }

    fn cache_key(&self) -> String {
        "1".into()
    }

    fn transform(&self, file: &SourceFile<'_>) -> Result<Vec<Edit>, Rejection> {
        let found = file.source().windows(5).position(|bytes| bytes == b"eval(");

        match found {
            Some(offset) => Err(Rejection::at(file.line_of(offset), "eval() is not allowed")),
            None => Ok(Vec::new()),
        }
    }
}

fn main() -> ripht::Result<()> {
    App::discover("hello")?.transform(NoEval).serve("127.0.0.1:8747").run()
}
```

The byte search also finds `eval(` in comments; use a PHP parser when that matters. PHP throws a rejection as a `CompileError` with the file and line. The [`compile_transform` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/compile_transform.rs) also turns on strict types in the app's own files.

OPcache keeps the edited file, so a transform costs nothing once a file is cached. Change `cache_key` whenever the same file would come out differently, or PHP keeps running the old output.

## Every worker builds the same set

Each worker needs the same extensions the server mounted. `App::extensions` takes a function, not a finished set. The server calls it once for itself, and the process the workers fork from calls it once more, because that process runs your `main` again. Under `ProcessModel::Exec`, each worker calls it once. At startup the server compares the names and versions of the extensions each worker runs with its own, and refuses a worker whose set differs:

```text
PHP host runtime failed: worker extension mismatch: expected "ripht-runtime-floor@1.1.0;tools@1.0.0", reported "ripht-runtime-floor@1.1.0". Register the same App::function, App::class, App::extensions and App::children, and the same App::transform calls in the same order, in every process before run() or dispatch_with(&app).
```

Outside the server, the function runs before Tokio, before the app's `env_vars` apply and before PHP starts, so it must start no threads, write nothing to stdout, and not depend on the app's environment variables.

Extensions and PHP children run only in served workers: `send()` and `output()` on an app with either return `RequestError::ExtensionsNeedServe`.

## Your own worker binary

Some hosts ship PHP separately from the server. `ripht::advanced::serve::PhpBuildServer` serves a PHP build whose worker is a separate executable, with its own extension set. `ripht::serve(plan, build)` creates one; it follows `[php.ini]` and `[serve]` of the plan's `ripht.toml`, all but the address, and its own methods win. Most apps want `App::serve`. `HostControlExtension`, which lets PHP read the server's status, drain it or recycle its worker, is tested on this path; register it only where you trust all the PHP the server runs. The [`serve_application` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/serve_application.rs) shows the standalone PHP build path, and the [`engine_host_control` test](https://github.com/riphtstack/ripht/blob/main/crates/ripht/tests/engine_host_control.rs) registers `HostControlExtension`.
