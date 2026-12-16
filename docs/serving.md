# Serving

Your binary can be the PHP server itself, with no nginx or PHP-FPM beside it. `App::serve` turns it into one: it listens for HTTP and hands requests to a pool of PHP worker processes, each one a copy of your executable started by the first. It needs the `serve` feature.

```rust,no_run
use std::time::Duration;

fn main() -> ripht::Result<()> {
    ripht::App::discover("hello")?
        .serve("127.0.0.1:8747")
        .workers(4)
        .queue(64)
        .max_requests(500)
        .request_timeout(Duration::from_secs(30))
        .run()
}
```

## What each setting does

| Setting | Default | What happens |
|---|---|---|
| `.workers(n)` | 1 | `n` PHP worker processes, fixed for the server's life. Each runs one request at a time |
| `.queue(n)` | 64 | Requests wait here when every worker is busy. A full queue answers `503` |
| `.max_requests(n)` | 500 | A worker that has served `n` requests is replaced with a fresh one |
| `.request_timeout(d)` | 30 s | A request still running after `d` is stopped and its worker replaced. Ripht answers `504` if it hasn't sent a response yet, and cuts a [stream](#server-sent-events) that's already open |
| `.process_model(m)` | `Fork` on macOS and Linux, `Exec` on Windows | `Fork`: workers fork from one process that started PHP once and share its OPcache. `Exec`: each worker starts PHP itself ([How it works](how-it-works.md#how-the-server-starts-its-workers)) |

A worker that crashes, from a segfault in PHP or a C extension, is replaced while the others keep serving. Ctrl-C or `SIGTERM` starts a graceful drain: the server stops taking requests, gives the ones in flight 5 seconds to finish, then stops the workers still busy, and exits within 10 seconds. A second signal stops at once.

A served response is buffered and sent when PHP finishes, except for the streams below. `fastcgi_finish_request()` sends it early while PHP keeps running in that worker, as under FPM.

## Each request starts clean

Within one worker, every request starts with fresh PHP state, as under PHP-FPM: statics, globals and `define()`d constants from the last request are gone. With the release PHP builds, OPcache is on, so a script's compiled code stays cached between requests, in one cache every worker shares (one per worker under `ProcessModel::Exec`). (A script edited less than `opcache.file_update_protection` seconds before a request, 2 by default, isn't cached yet.) Session cookies and multipart file uploads work through PHP's own handling; session upload progress is off by default.

## Your php.ini

Without a `php.ini`, Ripht turns `display_errors` and `log_errors` on, so a fatal error's message shows in the response. For production, start the server with `PHPRC` naming a `php.ini`:

```ini
display_errors = Off
log_errors = On
error_log = /var/log/hello/php.log
```

```sh
PHPRC=/srv/hello/php.ini ./hello-host
```

`display_errors` decides whether errors reach the response, and `log_errors` with `error_log` decides where they're written. With this file, a fatal error answers `500` if PHP hasn't sent headers and the status is still `200`, as under PHP-FPM; once PHP has sent headers, or the script set another status, that status stays. Either way the message goes to the log, not the response. `memory_limit`, `upload_max_filesize` and other directives come from the same file. To pin a few directives with the app instead of a file on the server, put them under `[php.ini]` in `ripht.toml` or set them with `App::php_ini`; those win over the `php.ini` file ([Configuration](configuration.md)).

Workers inherit the server's environment, `PHPRC` included. An app that passes its own `EnvVars` replaces that inherited environment, so add `PHPRC` to its set.

## Static files

Requests for files under `public/` are answered by Ripht without starting PHP, for `GET` and `HEAD`. When the client accepts it, a precompressed sibling (`app.css.br`, `.gz` or `.zst`) is sent instead. Byte ranges and conditional requests work. Paths with a hidden part, like `/.env`, are refused, and so is a symlink that points outside `public/`. Any `.php` file under `public/` runs as PHP, the way `clock.php` does, so keep uploaded files outside `public/`.

## Server-sent events

A PHP response with `Content-Type: text/event-stream` streams: each `flush()` sends what PHP has written so far. If your code wraps output in `ob_start()`, call `ob_flush()` before `flush()`.

```sh
curl -N http://127.0.0.1:8747/clock.php
```

```text
data: 13:10:48
data: 13:10:49
data: 13:10:50
```

An open stream holds one worker for as long as it's open, and the request timeout still applies to it: with the default 30 seconds, the stream is cut at 30 seconds, and browsers' `EventSource` reconnects on its own. For longer streams, raise `request_timeout` and add workers to cover the open connections.

## Code before `run()` runs again

Workers start from another run of your `main`: once, in the process they fork from, or once per worker under `ProcessModel::Exec`. Anything before `run()` runs there too and builds the same `App`, with its Rust functions and extensions. Two things follow:

- Write logs to stderr. A worker's stdout carries its messages to the server.
- Keep startup work before `run()` cheap. To run something in the server process only, use the Tokio form below and put it after `dispatch_with`.

## Inside a Tokio program

If your server already runs Tokio, start Ripht inside it. `run()` wants a synchronous `main`. Inside Tokio, `start()` returns the running server, and your program decides when to stop it. Add Tokio to the project first:

```sh
cargo add tokio --features rt-multi-thread,signal
```

Workers still start by running `main`, so its first lines hand them off before Tokio starts:

```rust,no_run
use std::error::Error;

use ripht::{App, ShutdownRequest};

fn main() -> Result<(), Box<dyn Error>> {
    let app = App::discover("hello")?;
    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }
    tokio::runtime::Runtime::new()?.block_on(async {
        let server = app.serve("127.0.0.1:8747").workers(2).start().await?;
        tokio::signal::ctrl_c().await?;
        server.shutdown(ShutdownRequest::graceful().build()?).await?;
        Ok(())
    })
}
```

`dispatch_with(&app)` returns `true` in a worker, after it has served its requests. It needs the same `App`, with the same Rust functions and extensions, that the server uses. [Seeing what PHP did](observing.md) adds a subscriber for the server's events to this program.

## Worker memory

A PHP worker that leaks memory is replaced after `max_requests`. `App::serve` keeps the default restart policy and sets no memory ceiling. A ceiling that replaces a worker whose resident memory grows past a limit, and restart policies, are on `ripht::advanced::serve::ServeBuilder` through `PoolConfig`; the [`pool_policy` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/pool_policy.rs) shows them.

## Related

- [Migrating from nginx and PHP-FPM](migrating-from-nginx-fpm.md) maps FPM's settings to these.
- [Configuration](configuration.md) for the public directory and front controller.
- [Limits](limits.md) for WebSockets, TLS and HTTP/2.
