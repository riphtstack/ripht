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
| `.queue(n)` | 64 | Requests wait here when every worker is busy. When the queue is full, the next one gets `503` |
| `.max_requests(n)` | 500 | A worker that has served `n` requests is replaced with a fresh one |
| `.request_timeout(d)` | 30 s | A request that takes longer than `d`, including time waiting for a worker, is stopped and its worker replaced. The client gets `504` if PHP has not sent a response yet, and Ripht cuts a [stream](#server-sent-events) that's already open |
| `.process_model(m)` | `Fork`; `Exec` on Windows | `Fork`: workers fork from one process that started PHP once and share its OPcache; not available on Windows. `Exec`: each worker starts PHP itself ([How it works](how-it-works.md#how-the-server-starts-its-workers)) |
| `.traced_workers(n)` | every worker, when the app traces | Only `n` workers start with the tracer ([Trace part of the pool](observing.md#trace-part-of-the-pool)) |
| `.trace_sample(s)` | every request | Which requests traced workers record (same section) |
| `.connection_idle_timeout(d)` | 75 s | A client connection without an open request closes after `d`. An event stream counts as an open request |
| `.write_timeout(d)` | 60 s | A client that reads no response bytes for `d` is disconnected. Every write that completes starts the time over, and a request that waits for PHP, such as a quiet event stream, is never closed |
| `.max_connections(n)` | 1,024, plus one for each held stream the server allows | At most `n` client connections are open at once, held streams included. When they are all taken, the one idle longest closes to make room; if none is idle, new ones wait in the system's queue |
| `.request_body_limit(n)` | 128 MiB, which is the maximum | A request body over `n` bytes gets `413` |
| `.request_body_budget(n)` | 4× the limit | The bytes all request bodies share while arriving. One that needs more gets `503`. A budget below the limit counts as the limit |
| `.request_body_timeout(d)` | 60 s | A request body that sends nothing for `d` gets `408` |
| `.response_buffer_limit(n)` | 128 MiB, which is the maximum | PHP's response over `n` bytes is replaced with `502`. [Streams](#server-sent-events) are not buffered |
| `.response_buffer_budget(n)` | 4× the limit | The bytes all buffered responses share. One that needs more is replaced with `503`. A budget below the limit counts as the limit |
| `.trusted_proxies(p)` | none | PHP sees the client that these reverse proxies name, in `REMOTE_ADDR`, `HTTPS`, `HTTP_HOST` and `SERVER_PORT` ([On a public server](migrating-from-nginx-fpm.md#on-a-public-server)) |

`.workers()`, `.request_timeout()` and the settings from `.connection_idle_timeout()` down are also keys under `[serve]` in [`ripht.toml`](configuration.md#riphttoml), which a program reads with `App::load_config()`, and flags of `ripht serve`. A method wins over `ripht.toml`.

`ripht serve` has the same limits for the queue and requests per worker. It gives a worker 30 seconds to start, and `App::serve` gives it 10.

A worker that crashes, from a segfault in PHP or a C extension, is replaced while the others keep serving. If a worker can't start, or exits before it takes a request, Ripht tries again at once, then after 100 ms, doubling the pause up to 10 seconds until a worker takes a request. Meanwhile a request that no worker can take gets a `503`. The log line of each stopped worker gives the reason.

Ctrl-C or `SIGTERM` starts a graceful drain: the server takes no new connections and finishes the requests that began, uploads included. PHP gets 5 seconds; a script still running then is stopped and its client gets `503`. Downloads get 10 seconds in all. An event stream that ends within a second is sent whole. WebSockets and the other event streams are closed within that second, or with the last response under way on the same HTTP/2 connection, and their clients reconnect. A PHP script whose event stream is closed learns of it as if its client had left. In a terminal, Ctrl-C also reaches programs that a page started with `exec()` or `proc_open()`; `kill -INT` or `SIGTERM` to the server does not. An HTTP/2 client that leaves its connection open after its last response can make the stop take 5 seconds longer, or more while it keeps sending, but never past those 10 seconds.

On macOS and Linux, closing the server's terminal drains it the same way, and closing it during a drain changes nothing. Start the server with `nohup` or from a service manager to keep it running. On Windows, Ctrl-C and Ctrl-Break drain, and closing the console window gives requests 3 seconds, since Windows ends the process after 5. A second Ctrl-C, Ctrl-Break or `SIGTERM` stops the server at once, and so does the first while its workers are still starting.

A served response is buffered and sent when PHP finishes, except for the streams below. `fastcgi_finish_request()` sends it early while PHP keeps running in that worker, as under FPM.

A request takes a worker only after its body has arrived. PHP's own `post_max_size` and `upload_max_filesize` apply to it too; raise them for large uploads. An upload that keeps sending may take any time while the shared budget has room. When the budget is used up, the next upload gets `503` with `Retry-After: 5`, and uploads that haven't received another hundredth of the limit (about 1.3 MB by default) within five times the body timeout (5 minutes by default) end with `408` to make room.

## Each request starts clean

Within one worker, every request starts with fresh PHP state, as under PHP-FPM: statics, globals and `define()`d constants from the last request are gone. With the release PHP builds, OPcache is on, so a script's compiled code stays cached between requests, in one cache every worker shares (one per worker under `ProcessModel::Exec` on macOS and Linux). (A script edited less than `opcache.file_update_protection` seconds before a request, 2 by default, isn't cached yet.) Session cookies and multipart file uploads work through PHP's own handling; session upload progress is off by default.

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

`display_errors` decides whether errors reach the response, and `log_errors` with `error_log` decides where they're written. An uncaught fatal changes an unsent `200` response to `500`. PHP itself makes that change only with `display_errors` off. Ripht makes it with either setting. Once PHP has sent headers, or the script has selected another status, that status stays. With this file the message goes to the log. `memory_limit`, `upload_max_filesize` and other directives come from the same file. To pin a few directives with the app instead of a file on the server, put them under `[php.ini]` in `ripht.toml` or set them with `App::php_ini`; those win over the `php.ini` file ([Configuration](configuration.md)).

When `log_errors` is on and `error_log` names no file, `ripht serve` logs each PHP error and `error_log()` line with its request ([Access logs](observing.md#access-logs)). A program of your own gets them as `tracing` events on `ripht::php` and needs a subscriber to show them, as in the [`tally` example](https://github.com/riphtstack/ripht/tree/main/crates/ripht/examples/tally). Without one, a page that fails with `display_errors = Off` leaves no reason anywhere.

Workers inherit the server's environment, `PHPRC` included, also those of a separate PHP build. An app that passes its own `EnvVars` replaces that inherited environment, so add `PHPRC` to its set.

## Static files

Ripht sends files under `public/` without starting PHP, for `GET` and `HEAD`. When the client accepts it, a precompressed sibling (`app.css.br`, `.gz` or `.zst`) is sent instead. Byte ranges and conditional requests work. Paths with a hidden part, like `/.env`, are refused, and so is a symlink that points outside `public/`. Files under `public/.well-known/` are served; hidden names inside it remain refused. Any `.php` file under `public/`, in any letter case, runs as PHP, the way `clock.php` does, so keep uploaded files outside `public/`. A symlink is treated as the file it leads to: one to a PHP file runs, and one to a hidden file returns `403`.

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

An open stream holds one worker for as long as it's open, and the request timeout still applies to it: with the default 30 seconds, the stream is cut at 30 seconds and its worker replaced, and browsers' `EventSource` reconnects on its own. A `HEAD` request on a stream gets its response as soon as PHP sends the headers, and the script stops as if its client had left. For many long-lived streams, hold them in the server instead.

## Held streams

A held stream frees the worker as soon as PHP has decided who may listen. PHP checks the client, names a channel and ends; the server keeps the connection open and writes every message published on that channel, from PHP in any later request or from Rust. Holds are off until you turn them on:

```rust,no_run
use ripht::{App, HeldStreams};

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?;
    app.serve("127.0.0.1:8747").workers(2).held_streams(HeldStreams::default()).run()
}
```

Save these two scripts under `hello/public/`. `updates.php` grants the stream with a `Ripht-Stream` header; anything it echoes first is sent first:

```php
<?php

header('Content-Type: text/event-stream');
header('Ripht-Stream: updates');
echo "retry: 3000\n\n";
```

`post.php` publishes to it:

```php
<?php

use function Ripht\Stream\Native\publish;

$receivers = publish('updates', $_GET['text'] ?? 'hello', event: 'note');
echo "sent to {$receivers}\n";
```

In one terminal, `curl -N http://127.0.0.1:8747/updates.php` stays open; in another, `curl 'http://127.0.0.1:8747/post.php?text=paid'` prints `sent to 1`, and the first terminal shows:

```text
retry: 3000

event: note
data: paid
```

`Ripht\Stream\Native\publish(string $channel, string $data, ?string $event = null, ?string $id = null): int` returns how many streams received the message; a PHP library wraps it, and errors throw as [host calls](extending.md#host-calls) do. From Rust, `server.streams()` on a running server, or `pool.streams()` on an `App::pool`, publishes and closes channels:

```rust,no_run
use ripht::{RunningServer, StreamError, StreamMessage};

fn paid(server: &RunningServer) -> Result<usize, StreamError> {
    server.streams().publish("updates", StreamMessage::new("paid").event("note"))
}
```

What holds and what doesn't:

- The grant counts only on a `200` response with `Content-Type: text/event-stream` and no compression. The server always removes the `Ripht-Stream` header, so the client never sees it.
- A channel name is 1 to 164 bytes of letters, digits and `_ - = @ , . ;`. A grant naming any other channel, or a response with two `Ripht-Stream` headers, holds nothing, and the server logs a warning; the client gets an ordinary stream. A `HEAD` request holds nothing either. Publishing to an invalid name throws `handler_failed`.
- Without `held_streams(..)` on the server, the header is removed and nothing is held: the client gets an ordinary stream that ends with the script, PHP has no `publish` function, and a publish from Rust reaches nobody and returns `0`.
- The server keeps no history. A message published while nobody holds the channel is gone, and a client that reconnects with `Last-Event-ID` gets no replay.
- A message published while PHP is still writing its grant waits until PHP's body is sent, as long as the server had already seen the response's headers. With output buffered in PHP, the headers reach the server only when PHP flushes or ends.
- A message's data may span lines; CRLF, CR and LF each start a new `data:` line.
- A client too slow to keep up, more than the queue behind, loses its stream and reconnects, and the messages in between are lost.
- A client that stops reading keeps its `max_streams` slot until `.write_timeout(d)` closes its connection, 60 seconds by default. Writes only get stuck once the client's and the kernel's buffers are full, which can take long on a quiet channel. They complete in bursts as that space frees, so a client that reads less than about one socket buffer per `d` is closed too. Behind an `Acceptor`, a write counts as done when the TLS stream takes the bytes, and a TLS flush still sending after `d` counts as stuck. An HTTP/2 connection closes with all its streams once every open one waits for the client; a client that reads one stream keeps the others.
- When the server starts draining, it ends every held stream.
- If the app sends a request before it serves, call `ripht::worker::dispatch_with(&app)` before that first `send()`. Workers run the same `main`, and PHP takes no more functions, `publish` among them, once it has started, so the server refuses to start otherwise.
- Workers built from a PHP build hold streams too, but only Rust can publish to them.

| `HeldStreams` limit | Default | Past it |
|---|---|---|
| `max_streams` | 10,000 | The client gets `503` with `Retry-After: 5` instead of PHP's response, and the snapshot's `held_stream_refusals` counts it |
| `queue` | 64 messages per stream, rounded up to a power of two, at most 65,536. Each held channel reserves its whole queue up front, outside `max_buffered_bytes`, so keep it small | That stream ends |
| `max_message_bytes` | 64 KiB of a message's data, not counting its event or id | The publish is refused (`StreamError::InvalidMessage`) |
| `max_buffered_bytes` | 256 MiB of queued message bytes for the whole server | The publish is refused (`StreamError::Full`) and delivers nothing |

Every 15 seconds the server writes an SSE comment on each held stream, so proxies don't close an idle connection. The snapshot's `held_streams` counts the open ones.

## Code before `run()` runs again

Workers start from another run of your `main`: once, in the process they fork from, or once per worker under `ProcessModel::Exec`. Anything before `run()` runs there too and builds the same `App`, with its Rust functions and extensions. Three things follow:

- Write logs to stderr. A worker's stdout carries its messages to the server.
- Keep startup work before `run()` cheap. To run something in the server process only, use the Tokio form below and put it after `dispatch_with`.
- A `send()` before `run()` runs in every worker too and starts its PHP, with the settings the worker serves with. A `PHPRC` set through `App::env_vars` comes too late for that PHP. Call `dispatch_with(&app)` before the first `send()` to keep the request out of the workers.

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

`dispatch_with(&app)` returns `true` in a worker, after it has served its requests. It needs the same `App`, with the same Rust functions and extensions, that the server uses. [Seeing what PHP did](observing.md) adds a subscriber for the server's events to this program. Ripht logs with `tracing` from the thread that manages the workers, so a `tracing` subscriber you install must not block. When your own axum server should own the listener instead, see [PHP inside another server](extending.md#php-inside-another-server).

## Your own listener

`serve` also takes a TCP listener you bound yourself: one on port 0 for tests, or a socket a supervisor such as systemd hands your process. Workers start by running `main` again, so bind it after `dispatch_with`:

```rust,no_run
use std::error::Error;

use ripht::App;

fn main() -> Result<(), Box<dyn Error>> {
    let app = App::discover("hello")?;
    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    println!("listening on {}", listener.local_addr()?);
    app.serve(listener).workers(2).run()?;
    Ok(())
}
```

Ripht keeps the socket out of the PHP processes it starts. On any listener, a client that opens with HTTP/2, as a load balancer can toward its backends, gets HTTP/2; every other client gets HTTP/1.1.

For HTTPS without a proxy, give the server an `Acceptor`. It receives each accepted TCP connection and returns the stream HTTP runs on, so a TLS library does the handshake and Ripht never holds a certificate. With [tokio-rustls](https://docs.rs/tokio-rustls):

```sh
cargo add tokio-rustls
```

```rust,no_run
use std::io;
use std::sync::Arc;

use ripht::{Acceptor, App};
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::server::TlsStream;

struct Tls(TlsAcceptor);

impl Acceptor for Tls {
    type Io = TlsStream<TcpStream>;

    async fn accept(&self, stream: TcpStream) -> io::Result<Self::Io> {
        self.0.accept(stream).await
    }

    fn terminates_tls(&self) -> bool {
        true
    }
}

fn serve_https(config: Arc<ServerConfig>) -> ripht::Result<()> {
    let app = App::discover("hello")?;
    app.serve("0.0.0.0:8443").acceptor(Tls(TlsAcceptor::from(config))).run()
}
```

Put `h2` and `http/1.1` in the `ServerConfig`'s ALPN protocols to offer HTTP/2 over TLS. Because `terminates_tls` returns `true`, PHP sees `HTTPS` set to `on`. A connection counts toward the limit from its handshake on, and a handshake that hasn't finished after 10 seconds closes its connection without holding up the others.

## Reloading workers

A roll replaces every worker with a fresh one, without dropping a connection or stopping the listener. Send the server `SIGHUP`, from a deploy script or `kill -HUP`, and it rolls one worker at a time: a replacement is ready before the next old worker stops, and the roll never takes the last serving worker out of service. A crash or a recycle during the roll still takes its worker out, as at any other time. A single-worker server has none while its replacement starts; requests wait in the queue, and get `503` when it is full. `SIGINT` or `SIGTERM` during a roll still drains as usual. `ripht serve` rolls on `SIGHUP` too. A closing terminal also sends `SIGHUP`, and then the server drains and stops; under `nohup` or a service manager, `SIGHUP` always rolls. Windows has no `SIGHUP`: there, roll with `roll_workers` in your program, and restart `ripht serve`.

A roll picks up what PHP reads when it starts:

| Picked up | Not picked up; restart the server |
|---|---|
| `php.ini` found through `PHPRC` and the scan directory | `App::php_ini` and the `[php.ini]` table in `ripht.toml` |
| a fresh OPcache, preloading included | Rust code: the server keeps running the executable it started with |
| the realpath cache | `ripht.toml`, `.env` and `composer.json` |
| the release that a link in the app's path names. Give the server the link's path (`ripht serve /srv/app/current`): started from inside the directory with `.`, it can't see the link | |

On macOS and Windows, restart an `App::serve` program after you replace its executable. Until then, on macOS a roll fails and PHP children are refused, and on Windows every new worker runs the new file.

With PHP's default `opcache.validate_timestamps=1`, an edited `.php` file shows up within about 2 seconds without a roll; set it to `0` in production and roll on deploy. Under `ProcessModel::Fork`, the roll first starts a new process to fork from and waits until it's ready; if that fails, no worker stops and the roll returns the error. A roll also ends with an error when a new worker exits before its first request. After a failed roll the server keeps serving the current release until the next one, unless a new worker was already ready. A roll also starts missing workers without waiting for the next try.

In a Tokio program, `roll_workers` on the server's control rolls and returns what happened:

```rust,no_run
use std::num::NonZeroU32;

use ripht::{RollError, RollRequest, RunningServer};

async fn deploy(server: &RunningServer) -> Result<(), RollError> {
    let two = NonZeroU32::new(2).expect("two is not zero");
    let outcome = server.control().roll_workers(RollRequest::default().max_unavailable(two)).await?;
    println!("{} workers replaced in {:?}", outcome.replaced(), outcome.elapsed());
    Ok(())
}
```

`max_unavailable` lets more workers be replaced at once; the default is one. `App::pool` rolls the same way through `pool.control()`.

During development, `reload_on_change` rolls whenever something under the paths you name changes. Paths are relative to the app root, and it needs the `watch` feature:

```rust,no_run
use ripht::App;

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?;
    app.serve("127.0.0.1:8747").workers(2).reload_on_change(["public"]).run()
}
```

It waits for 150 ms without a further change, or at most a second, and then replaces every worker at once, keeping one old worker serving until a replacement is ready. Any change counts, a metadata change such as `touch` included; reading a file doesn't.

Name source directories only. A file PHP writes there at each start, such as a cache, causes two more reloads; after that the server logs a warning that names the file and leaves it out. A file that gets a new name at each start causes a reload every time, so keep such files out of the watched directories.

## Worker memory

A PHP worker that leaks memory is replaced after `max_requests`. `App::serve` sets no memory ceiling. A ceiling that replaces a worker whose resident memory grows past a limit is on `ripht::advanced::serve::PhpBuildServer` through `PoolConfig`; the [`pool_policy` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/pool_policy.rs) shows it. A worker over the ceiling finishes its request and is replaced, however often that happens.

## Related

- [Migrating from nginx and PHP-FPM](migrating-from-nginx-fpm.md) maps FPM's settings to these.
- [Configuration](configuration.md) for the public directory and front controller.
- [Limits](limits.md) for WebSockets, TLS and HTTP/2.
