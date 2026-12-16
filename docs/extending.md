# Extending the server

Your server is a Rust program, so it can do things a PHP server can't: answer some routes in Rust on the same listener, run Rust jobs that PHP hands work to, and open byte channels between PHP and Rust code. These come as extensions, registered on the `App` with `App::extensions`. Routes need the `serve` feature; jobs and channels also need `native-functions`.

## Rust routes beside PHP

An extension that declares `Capability::Host` mounts an axum `Router` under a path prefix. Requests under the prefix go to Rust; everything else still goes to PHP. This server answers `/healthz` in Rust:

```rust,no_run
use ripht::App;
use ripht::advanced::extension::{MountPrefix, Router, routing};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
    ExtensionRegistry, ExtensionSet, ExtensionVersion,
};

struct Health;

impl EngineExtension for Health {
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
    let app = App::discover("hello")?.extensions(|| ExtensionSet::default().extension(Health).build());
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

## Rust jobs and byte channels for PHP

One extension can register both an offload job, a Rust function PHP calls by name, and a duplex endpoint, a socket PHP opens by name whose other end a Rust handler owns. Both run beside the worker's PHP, so they need the runtime floor, `RuntimeFloorExtension`, in the same set:

```rust,no_run
use ripht::App;
use ripht::advanced::extension::{DuplexSocket, RuntimeFloorExtension};
use ripht::extension::{
    Capability, EngineExtension, ExtensionDescriptor, ExtensionError, ExtensionName,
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

impl EngineExtension for Tools {
    fn descriptor(&self) -> ExtensionDescriptor {
        let name = ExtensionName::new("tools").expect("a valid name");
        ExtensionDescriptor::new(name, ExtensionVersion::new(1, 0, 0))
            .declares(Capability::Offload)
            .declares(Capability::Duplex)
    }

    fn register(&self, registry: &mut ExtensionRegistry<'_>) -> Result<(), ExtensionError> {
        registry.offload()?.job("shout", shout)?;
        registry.duplex()?.endpoint("echo", echo)
    }
}

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?.extensions(|| {
        ExtensionSet::default().extension(RuntimeFloorExtension).extension(Tools).build()
    });
    app.serve("127.0.0.1:8747").workers(4).run()
}
```

To try both, add `hello/public/tools.php`:

```php
<?php

declare(strict_types=1);

function read_all(int $handle): string
{
    $data = '';
    ripht_fd_arm($handle, true, false);
    while (true) {
        ripht_fd_poll(null);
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
echo 'job: ', substr(read_all($job['handle']), 1), "\n";
ripht_fd_close($job['handle']);

$channel = ripht_duplex_open('echo');
ripht_fd_write($channel['handle'], 'ping');
ripht_fd_shutdown_write($channel['handle']);
echo 'duplex: ', read_all($channel['handle']), "\n";
ripht_fd_close($channel['handle']);
```

```sh
curl http://127.0.0.1:8747/tools.php
```

```text
job: HELLO FROM PHP
duplex: echo: ping
```

These are the runtime floor's own functions, the layer a PHP library builds friendlier calls on. The I/O calls above return an array: `['ok' => true, …]`, or `['kind' => 'refused', 'reason' => …]` when they can't do what you asked. `ripht_offload_call` queues the job on a thread pool and hands back a handle PHP reads the reply from; the reply starts with one status byte, `0` when the job returned `Ok`, `1` with a message when it returned `Err`, and `2` when it panicked. A handle PHP leaves open is closed at the end of its request.

## Every worker builds the same set

Each worker needs the same extensions the server mounted. `App::extensions` takes a function, not a finished set. The server calls it once for itself, and the process the workers fork from calls it once more, because that process runs your `main` again. Under `ProcessModel::Exec`, each worker calls it once. At startup the server compares the names and versions of the extensions each worker runs with its own, and refuses a worker whose set differs:

```text
PHP host runtime failed: worker extension mismatch: expected "ripht-runtime-floor@1.1.0;tools@1.0.0", reported "ripht-runtime-floor@1.1.0". Register the same App::function, App::class and App::extensions in every process before run() or dispatch_with(&app).
```

Outside the server, the function runs before Tokio, before the app's `env_vars` apply and before PHP starts, so it must start no threads, write nothing to stdout, and not depend on the app's environment variables.

Extensions apply to the served app: `send()` and `output()` on an app with extensions return `AppRequestError::ExtensionsNeedServe`.

## Your own worker binary

Some hosts ship PHP separately from the server. `ripht::advanced::serve::ServeBuilder` serves a PHP build bundle whose worker is a separate executable, with its own extension set. It's the path for hosts that ship PHP separately from the server; most apps want `App::serve`. `HostControlExtension`, which lets PHP read the server's status, drain it or recycle its worker, is tested on this path; register it only where you trust all the PHP the server runs. The [`serve_application` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/serve_application.rs) shows the bundle path, and the [`engine_host_control` test](https://github.com/riphtstack/ripht/blob/main/crates/ripht/tests/engine_host_control.rs) registers `HostControlExtension`.
