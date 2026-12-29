# How Ripht works

## PHP inside your executable

Ripht links PHP's embed SAPI, the interface PHP offers for running inside another program, statically into your binary. The PHP build comes from [static-php-cli](https://github.com/crazywhalecc/static-php-cli), so the executable carries PHP and its extensions and needs no PHP on the machine that runs it. `app.get(uri).send()` hands PHP a request directly: there's no socket and no FastCGI between your Rust and PHP.

## One request per process, by design

Ripht's PHP is built without thread safety (non-ZTS). That skips the per-thread lookups a thread-safe build pays on every global access, and it means one process runs one PHP request at a time. A second thread that calls in while PHP is busy gets `Error::ConcurrentEntry`. Requests in parallel come from processes: each server worker is its own process, the way PHP-FPM runs its pool.

## How the server starts its workers

There's one executable, and it plays two roles. `run()` on the app server binds the listener, then runs your executable again with a marker in its environment. There `run()` (or `dispatch_with` in a Tokio program) sees the marker, configures PHP with the app's Rust functions and Ripht extensions and starts it, and that process forks every worker the server asks for, the way PHP-FPM's master forks its children. The workers share the OPcache that process created, so a worker that replaces another starts with every script already compiled. Each worker serves requests from the server over two pipes. Code before `run()` therefore runs once more, in that process. At startup the server compares each worker's Rust functions and extensions with its own, and refuses a worker that differs.

With `.process_model(ProcessModel::Exec)`, each worker is a separate run of your executable that starts PHP itself and keeps an OPcache of its own. On Windows, each worker is also a separate process that starts PHP itself, and the workers of one server share one OPcache.

## What happens when something fails

- A segfault in PHP or a C extension ends the process it happens in: your program for an in-process `send()`, one worker when serving. The server replaces the worker and the others keep serving.
- A Rust panic never crosses into PHP. A panicking Rust function reaches PHP as a thrown `Error`, and a panic in one of Ripht's callbacks is caught and listed in `ExecutionResult::callback_panics()`.
- PHP values a Rust function borrows, like its `&str` arguments, live only for that call.
- A request that runs past its timeout is stopped and its worker replaced ([Serving](serving.md#what-each-setting-does) has what the client gets).

## The runtime floor

The runtime floor is Ripht's set of low-level `ripht_*` PHP functions, registered by `RuntimeFloorExtension`: non-blocking reads and writes on handles, a poller, offload jobs, duplex channels and memory counters. They answer with an array, and a refusal carries its `reason`; a wrong argument throws the same `TypeError` or `ArgumentCountError` as PHP's own functions. On an `App::serve` worker, named jobs and duplex channels work, and `ripht_process_run` starts PHP children once `App::children` configures them, or with `ripht run --child-entry`; without either it answers `child_boot_unavailable`. Delivering signals to PHP needs the lower-level `EngineProcess` setup that the `ripht` CLI uses. [Extending the server](extending.md) uses the floor directly.

## The crates

| Crate | Role |
|---|---|
| `ripht` | the facade: `App`, serving, Rust functions, tracing, extensions |
| `ripht-php-sapi` | the embedded engine: requests, responses, streaming, native functions, tracing |
| `ripht-host` | the HTTP host, the worker pool, static files, the event stream, process events |
| `ripht-php-worker` | the private bridge a worker uses to talk to the host |
| `ripht-php-protocol` | the wire format between the host and its workers |
| `ripht-app` | Composer discovery, `ripht.toml`, environment variables |
| `ripht-php-ast` | the source index |
| `ripht-composer` | the `composer.phar` that Ripht carries |
| `ripht-build` | PHP build recipes, the build store, static-php-cli |
| `ripht-runtime-manifest` | runtime identity and the static-link contract for PHP builds |
| `ripht-cli` | the `ripht` command |
| `ripht-console` | terminal rendering and prompts |
| `ripht-terminal` | raw terminal input and restoring the terminal |
