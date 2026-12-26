# Ripht

[![CI](https://github.com/riphtstack/ripht/actions/workflows/ci.yml/badge.svg)](https://github.com/riphtstack/ripht/actions/workflows/ci.yml)

**Ripht runs PHP inside your Rust binary.** Your PHP app keeps its Composer layout and its `public/index.php`. Around it you write ordinary Rust: tests that call it like a function, a server that runs it on a pool of PHP workers, functions PHP can call back into, and one executable that carries PHP to production.

Not writing Rust yet? The `ripht` command serves a Composer app on the same worker pool with no Rust at all: `ripht serve hello` ([Get started](#get-started)).

[Get started](#get-started) · [Guides](https://github.com/riphtstack/ripht/blob/main/docs/README.md) · [Tutorial](https://github.com/riphtstack/ripht/blob/main/docs/tutorial.md) · [API source](https://github.com/riphtstack/ripht/blob/main/crates/ripht/src/lib.rs)

Ripht grew out of [`ripht-php-sapi`](https://crates.io/crates/ripht-php-sapi). That crate continues here as Ripht's embedding layer, and its original repository will be archived.

Every example on this page runs against one small Composer app named `hello`:

<details>
<summary>The hello app (four files)</summary>

`hello/composer.json`:

```json
{
    "name": "acme/hello"
}
```

`hello/public/index.php`:

```php
<?php

declare(strict_types=1);

header('Content-Type: application/json');

$environment = getenv('APP_ENV');
if ($environment !== false) {
    header("X-App-Env: {$environment}");
}

function greet(string $name): string
{
    return json_encode(['hello' => $name], flags: JSON_THROW_ON_ERROR);
}

$name = $_GET['name'] ?? 'world';
if (isset($_GET['title']) && function_exists('slugify')) {
    $name = slugify($_GET['title']);
}

echo greet($name), "\n";
```

`hello/public/clock.php`:

```php
<?php

declare(strict_types=1);

header('Content-Type: text/event-stream');

for ($tick = 1; $tick <= 3; $tick++) {
    echo 'data: ', date('H:i:s'), "\n\n";
    flush();
    sleep(1);
}
```

`hello/bin/console`:

```php
<?php

declare(strict_types=1);

$input = file_get_contents('php://input');
if ($input === '') {
    $input = stream_get_contents(STDIN);
}
if ($input === false) {
    exit(1);
}

$greeting = 'Hello, ' . trim($input);
echo in_array('--loud', $argv, strict: true) ? strtoupper($greeting) : $greeting, "\n";
```

`slugify()` is the one function the PHP never defines; [step 2](#hand-it-a-rust-function) hands it over from Rust.

</details>

Run each Rust block below as its own program, with `cargo run`; they all use the same `hello` app.

## Call it from Rust

A request to your PHP app can be a function call. Build it, send it, and read what PHP answered:

```rust,no_run
fn main() -> ripht::Result<()> {
    let app = ripht::App::discover("hello")?;
    let response = app.get("/hello?name=Rust").send()?;
    print!("{} {}", response.status(), response.text());
    Ok(())
}
```

```text
200 {"hello":"Rust"}
```

`send()` ran `hello/public/index.php` inside this process, with PHP linked into the binary. The same three lines in a `cargo test` let you assert on your PHP app's responses with nothing else running. More in [Calling PHP from Rust](https://github.com/riphtstack/ripht/blob/main/docs/calling-php.md).

## Hand it a Rust function

Ever wanted to call a Rust function from PHP? With the `native-functions` feature, register a closure and PHP gets a function with its signature:

```rust,no_run
use ripht::{App, PhpFunction};

fn main() -> ripht::Result<()> {
    let slugify = PhpFunction::new("slugify", ["text"], |text: &str| {
        text.split_whitespace().collect::<Vec<_>>().join("-").to_lowercase()
    })?;
    let app = App::discover("hello")?.function(slugify)?;
    let response = app.get("/hello?title=Hello+Rust").send()?;
    print!("{} {}", response.status(), response.text());
    Ok(())
}
```

```text
200 {"hello":"hello-rust"}
```

The request carries a `title`, so `index.php` called `slugify()`. PHP sees `slugify(string $text): string` and checks its argument like any typed function. More in [Rust functions in PHP](https://github.com/riphtstack/ripht/blob/main/docs/rust-functions.md).

## See what PHP did

Give the same app trace patterns and the response carries the selected calls, with their timings:

```rust,no_run
use ripht::execution::TracePatterns;
use ripht::{App, PhpFunction};

fn main() -> ripht::Result<()> {
    let slugify = PhpFunction::new("slugify", ["text"], |text: &str| {
        text.split_whitespace().collect::<Vec<_>>().join("-").to_lowercase()
    })?;
    let app = App::discover("hello")?
        .function(slugify)?
        .trace(TracePatterns::new().include("slugify").include("greet").include("json_*"));
    let response = app.get("/hello?title=Hello+Rust").send()?;
    for call in response.trace().into_iter().flat_map(|trace| trace.nodes()) {
        println!("{}{} {} µs", "  ".repeat(call.depth as usize), call.name, call.elapsed_ns / 1_000);
    }
    Ok(())
}
```

Sample output:

```text
slugify 7 µs
greet 3 µs
  json_encode 2 µs
```

`slugify` ran in Rust, and it sits in PHP's call tree beside `greet`, with `json_encode` under the function that called it. Patterns select PHP's built-in functions too, so `PDO::*`, `PDOStatement::*` or `curl_*` show your app's database and HTTP calls the same way. More in [Seeing what PHP did](https://github.com/riphtstack/ripht/blob/main/docs/observing.md).

## Put it online

With the `serve` feature, the same app serves HTTP. This is step 2's app, with its request replaced by `serve`:

```rust,no_run
use ripht::{App, PhpFunction};

fn main() -> ripht::Result<()> {
    let slugify = PhpFunction::new("slugify", ["text"], |text: &str| {
        text.split_whitespace().collect::<Vec<_>>().join("-").to_lowercase()
    })?;
    let app = App::discover("hello")?.function(slugify)?;
    app.serve("127.0.0.1:8747").workers(4).run()
}
```

Run it with `cargo run`, then from a second terminal:

```sh
curl 'http://127.0.0.1:8747/hello?title=Hello+Rust'
curl -N http://127.0.0.1:8747/clock.php
```

```text
{"hello":"hello-rust"}
data: 13:10:48
data: 13:10:49
data: 13:10:50
```

The clock's lines arrive one second apart, as PHP flushes them. This binary serves the app by itself: it listens on port 8747, runs one copy of itself that starts PHP and forks four workers from it, and replaces a worker that crashes. Ctrl-C starts a graceful drain: requests in flight get five seconds to finish before the server stops. In production a TLS proxy goes in front. If you run nginx and PHP-FPM today, [Migrating from nginx and PHP-FPM](https://github.com/riphtstack/ripht/blob/main/docs/migrating-from-nginx-fpm.md) maps each piece to what replaces it, and [Serving](https://github.com/riphtstack/ripht/blob/main/docs/serving.md) covers the worker settings.

## Ship PHP with your server

A release build links the PHP you select into the server executable. `ripht use 8.4` switches the project from 8.5 to PHP 8.4 (skip it to ship 8.5); then build the server from the previous step and stage it next to the app:

```sh
ripht use 8.4
cargo build --release
mkdir deploy && cp target/release/hello-host deploy/ && cp -R hello deploy/
cd deploy && ./hello-host
```

`curl 'http://127.0.0.1:8747/hello?name=Rust'` answers `{"hello":"Rust"}` again. That executable is linked only against system libraries ([its size](https://github.com/riphtstack/ripht/blob/main/docs/shipping.md)), and `deploy/` is everything the server needs; an app with Composer packages carries its `vendor/` inside `hello/`. What could you take out of your server setup? More in [Shipping](https://github.com/riphtstack/ripht/blob/main/docs/shipping.md).

## Make it your php

The installer from [Get started](#get-started) also linked `php` to Ripht, in `~/.ripht/bin`, which its `export` line puts first on your `PATH`. Back in the project directory:

```sh
echo Rust | php hello/bin/console --loud
```

```text
HELLO, RUST
```

On macOS and Linux, inside the project, `php` follows the PHP version `ripht use` selected, so `php -r`, `php -S` and your scripts run on the same branch as the binary you build. [Ripht as your php](https://github.com/riphtstack/ripht/blob/main/docs/php-command.md) covers the development server and tracing a script.

## What else you can build

**Rust routes beside PHP.** An extension mounts Rust handlers on the same listener as your PHP app. With one that mounts `/healthz`, Rust answers there and PHP answers everything else:

```text
$ curl http://127.0.0.1:8747/healthz
ok
$ curl 'http://127.0.0.1:8747/hello?name=Rust'
{"hello":"Rust"}
```

**Rust jobs PHP can call.** An offload job is a Rust function your PHP calls by name; it runs on a thread pool beside the worker, and PHP reads the reply when it's ready. **Byte channels between PHP and Rust** go through duplex sockets. The `/healthz` server is in [Rust routes beside PHP](https://github.com/riphtstack/ripht/blob/main/docs/extending.md#rust-routes-beside-php), and jobs and channels follow it in [Extending the server](https://github.com/riphtstack/ripht/blob/main/docs/extending.md).

**PHP inside your Rust server.** `App::pool()` starts the workers without a listener and hands your axum router a Tower service: Rust answers the routes it has, and PHP answers the rest, including a method a Rust path doesn't take. With [`AppServer::router`](https://github.com/riphtstack/ripht/blob/main/docs/extending.md#rust-in-front-of-php), Ripht keeps the listener and you add routes and layers in front of PHP. The pool is in [PHP inside another server](https://github.com/riphtstack/ripht/blob/main/docs/extending.md#php-inside-another-server).

**State every worker shares.** A host call runs a Rust handler once, in the server process, for PHP in any worker: a connection pool, a cache, or a key PHP never sees. PHP gets the bytes back or an exception naming why not ([Host calls](https://github.com/riphtstack/ripht/blob/main/docs/extending.md#host-calls)).

**Live updates without a worker per client.** PHP checks who may listen, names a channel and ends; the server holds the event stream open and writes what PHP or Rust publishes to it ([Held streams](https://github.com/riphtstack/ripht/blob/main/docs/serving.md#held-streams)).

**Deploys without a restart.** `kill -HUP` replaces the workers one at a time with fresh PHP while every request still gets an answer ([Reloading workers](https://github.com/riphtstack/ripht/blob/main/docs/serving.md#reloading-workers)). HTTPS and HTTP/2 run without a proxy when you give the server a TLS acceptor ([Your own listener](https://github.com/riphtstack/ripht/blob/main/docs/serving.md#your-own-listener)).

**Traces from production traffic.** One traced worker among untraced ones records a sample of requests, with each call's start time and the kinds of value it took and returned; the untraced workers pay nothing for it ([Trace part of the pool](https://github.com/riphtstack/ripht/blob/main/docs/observing.md#trace-part-of-the-pool)).

**Read a PHP project without running it.** The source index parses your app's PHP with no PHP build at all, and reports what it declares and where names are used:

```text
greet() declared on line 12 of public/index.php
greet call on line 22 of public/index.php
```

The program is in [Reading PHP source](https://github.com/riphtstack/ripht/blob/main/docs/reading-source.md). The [guides](https://github.com/riphtstack/ripht/blob/main/docs/README.md) also cover configuration and the server's event stream.

## Get started

Ripht's release builds run on macOS and on Linux with glibc, on arm64 and x86_64, and on Windows x86_64 ([its installer](#platform-limits-and-status)). Building with Ripht needs Rust 1.96 or later.

1. Install the `ripht` CLI. Set `tag` to the newest tag on the [releases page](https://github.com/riphtstack/ripht/releases), `v` included, and keep this shell open for step 4. The script downloads PHP 8.5, checks it against `SHA256SUMS`, installs `ripht` and a `php` link in `~/.ripht/bin`, and prints `export PATH=~/.ripht/bin:$PATH`; run that line, and add it to your shell profile to keep it.

   ```sh
   tag='<latest>'
   curl -fsSL "https://github.com/riphtstack/ripht/releases/download/$tag/install.sh" | sh
   ```

2. Make a directory for the app, save the four files of the `hello` app from the top of this page under `hello-host/hello/`, and pick PHP 8.5. Outside a Ripht, Composer or Cargo project, `ripht use` sets your default PHP build.

   ```sh
   mkdir hello-host && cd hello-host
   ripht use 8.5
   ```

3. Serve it, no Rust needed. Composer writes the lock file Ripht checks, and `ripht serve` listens on port 8747:

   ```sh
   composer --working-dir=hello update
   ripht serve hello
   ```

   From a second terminal, `curl 'http://127.0.0.1:8747/hello?name=Rust'` answers `{"hello":"Rust"}`. Stop the server with Ctrl-C.

4. Now from Rust. Make the same directory a Cargo project, add Ripht with the features the examples use, and select PHP 8.5 for it:

   ```sh
   cargo init --name hello-host
   cargo add "ripht@${tag#v}" --features serve,native-functions
   ripht use 8.5
   ```

   Put the program from [Call it from Rust](#call-it-from-rust) in `src/main.rs` and run `cargo run`. It prints `200 {"hello":"Rust"}`.

The [tutorial](https://github.com/riphtstack/ripht/blob/main/docs/tutorial.md) continues from there with a `cargo test`, the console script, the Rust server and a deploy, each with the output to expect.

## The crates

Depend on `ripht`; it re-exports what an app needs. The other crates are its parts, and each works on its own:

| Crate | Use it for |
|---|---|
| [`ripht`](https://github.com/riphtstack/ripht/tree/main/crates/ripht) | The `App` facade: calling, serving, Rust functions, tracing, extensions |
| [`ripht-php-sapi`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-sapi) | Embedding PHP directly: requests, streaming responses, native functions |
| [`ripht-host`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-host) | The HTTP host, the worker pool and process events |
| [`ripht-app`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-app) | Composer discovery, `ripht.toml` and layered environment variables |
| [`ripht-php-ast`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-ast) | Reading PHP source: declarations and references |
| [`ripht-cli`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-cli) | The `ripht` command |
| [`ripht-console`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-console) and [`ripht-terminal`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-terminal) | Terminal rendering, prompts and raw input, used by the `ripht` CLI and open to PHP through it |

The rest, the worker bridge and the build tooling, are in [How Ripht works](https://github.com/riphtstack/ripht/blob/main/docs/how-it-works.md).

| `ripht` feature | Enables |
|---|---|
| `app`, `ast`, `env`, `run`, `runtime` (default) | Discovery, the source index, environment variables, running PHP |
| `serve` | HTTP serving with a pool of PHP workers, and Rust routes beside PHP |
| `native-functions` | Rust functions PHP can call, offload jobs and duplex sockets |
| `full` | Everything public, on macOS and Linux |

## Platform, limits and status

- Release builds: macOS and Linux with glibc, each on arm64 and x86_64, and Windows x86_64, where `ripht app`, `build`, `builds`, `add`, `remove`, `clean` and `spc` aren't available. On Windows, `irm https://github.com/riphtstack/ripht/releases/download/<tag>/install.ps1 | iex` installs `ripht.exe`, `php.exe` and the PHP build `ripht serve` runs, and `ripht use <version>` in a Rust project downloads that version's PHP build and sets up Cargo to link it.
- PHP: non-thread-safe builds at or above 8.4.29, 8.5.14 or 8.6.1 on their branch.
- Not yet: WebSockets, certificate management, and reloading Rust code without a restart. [Limits](https://github.com/riphtstack/ripht/blob/main/docs/limits.md) lists each with what to use instead.

Ripht is new and in beta, and pre-1.0 releases can change the public API. The [releases page](https://github.com/riphtstack/ripht/releases) carries the CLI and the PHP builds for each release.

`ripht` and `ripht-host` are `MIT AND PHP-3.01`. `ripht-php-sapi` is `MIT AND PostgreSQL AND PHP-3.01`; the PostgreSQL terms are in its vendored [`ps_title.c`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c). See [LICENSE](https://github.com/riphtstack/ripht/blob/main/LICENSE), [LICENSE-PHP](https://github.com/riphtstack/ripht/blob/main/LICENSE-PHP) and the crate manifests.
