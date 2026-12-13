# Ripht

[![CI](https://github.com/riphtstack/ripht/actions/workflows/ci.yml/badge.svg)](https://github.com/riphtstack/ripht/actions/workflows/ci.yml)

**Ripht runs PHP inside your Rust binary.** You write the tooling around a PHP app in Rust (its tests, its HTTP server, its release build), and PHP runs inside that tooling, calling back into Rust where you let it.

Ripht grew out of [`ripht-php-sapi`](https://crates.io/crates/ripht-php-sapi). That crate continues here as Ripht's embedding layer, and its original repository will be archived.

The examples use the same three files, a small Composer app named `hello`:

<details>
<summary>The hello app (three files)</summary>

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

`hello/bin/console`:

```php
<?php

declare(strict_types=1);

$input = file_get_contents('php://input');
if ($input === false) {
    exit(1);
}

$greeting = 'Hello, ' . trim($input);
echo in_array('--loud', $argv, strict: true) ? strtoupper($greeting) : $greeting, "\n";
```

`slugify()` is the one function the PHP doesn't define: [Hand PHP a Rust function](#hand-php-a-rust-function) supplies it from Rust.

</details>

[Get started](#get-started) · [Examples](https://github.com/riphtstack/ripht/tree/main/crates/ripht/examples) · [API source](https://github.com/riphtstack/ripht/blob/main/crates/ripht/src/lib.rs) · [The `ripht` CLI](#the-ripht-cli)

## Call PHP like a function

Send one request to the app from plain Rust and read its status and body:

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

`App::discover` finds `hello/composer.json`, and `send()` runs `hello/public/index.php`. That request ran inside this process, with PHP linked into the executable. Drop it into a `cargo test` and assert on the response, with no server to start first.

## Serve the same app

The same `App` can listen for HTTP and run a pool of PHP workers. This takes the `serve` feature:

```rust,no_run
fn main() -> ripht::Result<()> {
    ripht::App::discover("hello")?.serve("127.0.0.1:8080").workers(4).run()
}
```

Run it with `cargo run`, then send a request from a second terminal:

```sh
http --body 'http://127.0.0.1:8080/hello?name=Rust'
```

```json
{"hello":"Rust"}
```

`run()` starts four PHP worker processes by re-executing this binary. The pool replaces crashed workers while serving, and Ctrl-C drains in-flight requests before the program exits.

## Hand PHP a Rust function

Ever wanted to call a Rust function from PHP? With the `native-functions` feature, a closure becomes one:

```rust,no_run
use ripht::{App, NativeFunction};

fn main() -> ripht::Result<()> {
    let slugify = NativeFunction::new("slugify", ["text"], |text: &str| {
        text.split_whitespace().collect::<Vec<_>>().join("-").to_lowercase()
    })?;
    let app = App::discover("hello")?.function(slugify)?;
    print!("{}", app.get("/hello?title=Hello+Rust").send()?.text());
    Ok(())
}
```

When `slugify()` is registered and the request has a `title`, `index.php` calls it, so this prints:

```json
{"hello":"hello-rust"}
```

PHP sees `slugify(string $text): string` and checks the argument like any typed function. With `run()`'s default linked workers, register the function before calling `serve`, and each worker registers it too.

## Ship PHP inside the binary

The release build links the PHP you select into the server executable. Put the program from [Serve the same app](#serve-the-same-app) in `src/main.rs`, then build it with PHP 8.4:

```sh
ripht use 8.4
cargo build --release
```

`target/release/hello-host` (the package [Get started](#get-started) creates) carries PHP 8.4 and serves as its own worker: 83 MB on Apple Silicon, linked only against macOS system libraries. To deploy, copy that executable and `hello/`, including any Composer `vendor/` directory, and run it from the directory that holds `hello/`. What could you take out of your server setup?

Ripht builds PHP with [static-php-cli](https://github.com/crazywhalecc/static-php-cli), and [Build PHP with your extensions](#build-php-with-your-extensions) swaps in your own extension list.

## Watch PHP run

To see which of a request's functions ran and how long each took, pick them with patterns and turn on Ripht's built-in function tracer:

```rust,no_run
use ripht::advanced::execution::{SapiConfig, TracePatterns};
use ripht::{App, Engine};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    Engine::configure(SapiConfig::new().function_tracing(true))?;
    Engine::start()?;
    Engine::set_trace_patterns(&TracePatterns::new().include("greet").include("json_*"))?;

    let response = App::discover("hello")?.get("/hello?name=Rust").send()?;
    for call in response.trace().into_iter().flat_map(|trace| trace.nodes()) {
        println!("{}{} {} ns", "  ".repeat(call.depth as usize), call.name, call.elapsed_ns);
    }
    Ok(())
}
```

Sample output:

```text
greet 5500 ns
  json_encode 2667 ns
```

Patterns select PHP's internal functions as well as yours: add `PDO::query` or `curl_exec` to see those calls with their timings. A served app reads the same patterns from its `ripht.toml` through `load_config()`, and `set_trace_selection` changes them while it runs ([Serving in production](#serving-in-production)).

## Get started

Ripht's release builds target Apple Silicon macOS and x86_64 Linux with glibc, and Ripht needs Rust 1.96 or later.

1. Install the CLI. Set `tag` to the newest tag on the [releases page](https://github.com/riphtstack/ripht/releases), `v` included. The script downloads PHP 8.5, checks it against `SHA256SUMS`, and prints an `export` line for your shell; run that line.

   ```sh
   tag='<latest>'
   curl -fsSL "https://github.com/riphtstack/ripht/releases/download/$tag/install.sh" | sh
   ```

2. Create the project, add Ripht with the features the programs above use, and select PHP 8.5:

   ```sh
   cargo new hello-host
   cd hello-host
   cargo add ripht --git https://github.com/riphtstack/ripht --tag "$tag" --features serve,native-functions
   ripht use 8.5
   ```

3. Save the three files of the `hello` app, from the top of this page, under `hello-host/hello/`.

4. Put the first program in `src/main.rs` and run `cargo run`. It prints `200 {"hello":"Rust"}`. To try another program on this page, replace `src/main.rs` with it.

`ripht use` writes `ripht.toml` and `.cargo/config.toml`, which point Cargo at the selected PHP build. To link a PHP build of your own, set `RIPHT_PHP_SAPI_PREFIX` to its prefix; it takes precedence over `ripht use`. From a checkout, `cargo add ripht --path /path/to/ripht/crates/ripht --features serve,native-functions` works the same way.

## Going further

### Requests and responses

`app.get(uri)`, `app.post(uri)` and `app.request(method, uri)` build a request, and `.header()`, `.cookie()`, `.body()`, `.content_type()`, `.env()` and `.ini()` refine it. `send()` buffers the response. Read it with `headers()`, `header(name)` and `into_body()`, or turn it into an `http::Response<Vec<u8>>` with `into_http_response()`.

PHP errors come back as values. The request below sends `name` as an array: the status stays at 200, and `errors()` holds the uncaught `TypeError`:

```rust,no_run
fn main() -> ripht::Result<()> {
    let response = ripht::App::discover("hello")?.get("/hello?name[]=Rust").send()?;
    println!("status {}, errors {}", response.status(), response.has_errors());
    for error in response.errors() {
        println!("{}", error.message.lines().next().unwrap_or_default());
    }
    Ok(())
}
```

```text
status 200, errors true
PHP Fatal error:  Uncaught TypeError: greet(): Argument #1 ($name) must be of type string, array given, called in …
```

In a test, `response.has_errors()` catches errors, and `response.messages().any(|m| m.is_warning_or_worse())` catches warnings as well.

### Console scripts

`App::discover` also records the app's console script: `artisan`, `bin/console`, `console` or `bin/app`, the first one found. A Rust program can run it like a command, feeding it input and reading what it prints. `hello/bin/console` greets whatever arrives on `php://input`:

```rust,no_run
use ripht::App;

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?;
    let output = app.command(["--loud"]).input("Rust\n").output()?;

    print!("{}", output.text());
    println!("exit status {}", output.exit_status());
    Ok(())
}
```

```text
HELLO, RUST
exit status 0
```

`input` fills `php://input`; it doesn't feed the script's `STDIN`. Check `exit_status()` when the script reports failure with `exit(n)`.

### Configuration and environment variables

One app can run as local, production or a preview without editing its files. The program below reads the app's settings and where each came from, then decides which environment variables PHP sees; the app reports `APP_ENV` in an `X-App-Env` header:

```rust,no_run
use ripht::config::ConfigKey;
use ripht::{App, EnvVars};

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?.load_config()?;
    let config = app.config().unwrap();
    let origin = config.origin(ConfigKey::PublicRoot).winner();
    println!("public dir {} from {origin}", config.public_root().display());

    let env_vars = EnvVars::builder()
        .values("defaults", [("APP_ENV", "local")])
        .values("deploy", [("APP_ENV", "production")])
        .build()?;
    println!("APP_ENV from {}", env_vars.get("APP_ENV").unwrap().source().name());

    let app = app.env_vars(env_vars);
    let deployed = app.get("/hello").send()?;
    let preview = app.get("/hello").env("APP_ENV", "preview").send()?;
    println!("X-App-Env: {}", deployed.header("X-App-Env").unwrap_or("none"));
    println!("X-App-Env: {}", preview.header("X-App-Env").unwrap_or("none"));
    Ok(())
}
```

```text
public dir public from default
APP_ENV from deploy
X-App-Env: production
X-App-Env: preview
```

`load_config` reads the app's `ripht.toml` and `RIPHT_*` settings, and `origin` names the layer that set each value. `EnvVars` layers named sources, later layers win, and every value keeps its source. `.env()` overrides a variable for one request. Pass the app to `serve()` with its environment variables attached and every worker starts with them.

### Serving in production

`AppServer` takes `.workers(n)`, `.queue(n)`, `.max_requests(n)` to recycle a worker after n requests, and `.request_timeout(duration)`. Ripht serves static assets under `public/` directly for GET and HEAD, using a `.br`, `.gz` or `.zst` sibling when the client accepts it. Paths with a hidden component are refused, and so are symlinks that point outside the public directory. Ctrl-C or SIGTERM starts a 5-second drain with a 10-second deadline, and a second signal forces shutdown.

Each worker re-executes your binary, so code before `run()` runs in every worker. Send startup logs to stderr; stdout carries the worker protocol.

I use separate OS processes so a PHP crash takes down one worker and leaves the others serving. Each process costs memory and a PHP startup, and workers still share whatever they write to the same files, cache or database.

A Tokio program can watch the server it runs. `start()` returns the running server, and `subscribe_facts()` subscribes to new request completions, worker changes and shutdown phases. The stream is bounded: a subscriber that falls behind gets `Lagged` with the number of facts it missed. This program logs the request completions it receives:

```rust,no_run
use std::error::Error;

use ripht::host::{FactReceiveError, HostFact};
use ripht::{App, ShutdownRequest};

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::worker::dispatch()? {
        return Ok(());
    }

    let app = App::discover("hello")?;
    tokio::runtime::Runtime::new()?.block_on(async {
        let server = app.serve("127.0.0.1:8080").workers(2).start().await?;
        let mut facts = server.control().subscribe_facts();
        tokio::spawn(async move {
            loop {
                match facts.receive().await {
                    Ok(HostFact::RequestCompleted(request)) => {
                        let micros = request.duration_ns / 1_000;
                        println!("{} {} {} {micros} µs", request.method, request.path, request.status_code);
                    }
                    Ok(_) => {}
                    Err(FactReceiveError::Lagged { dropped }) => eprintln!("missed {dropped} facts"),
                    Err(_) => break,
                }
            }
        });

        tokio::signal::ctrl_c().await?;
        server.shutdown(ShutdownRequest::graceful().build()?).await?;
        Ok(())
    })
}
```

Sample output:

```text
GET /hello 200 4615 µs
```

It needs Tokio: `cargo add tokio --features rt-multi-thread,signal`. `ripht::worker::dispatch()` comes first, before Tokio starts: in a worker process it serves requests and returns `true`. With native functions, use `ripht::worker::dispatch_with(&app)`. `start()` has none of `run()`'s signal handling, so the program shuts the server down itself.

To trace a served app, put patterns in the app's `ripht.toml` and call `App::load_config()` before `serve()`:

```toml
[serve.trace]
include = ["greet", "json_*"]
```

The workers boot with tracing on. When a PHP request produces a trace, `HostFact::RequestTrace` carries its call tree, and `ServerControl::set_trace_selection` changes the patterns on those workers without a restart. Run in-process tracing and `App::function` as separate programs: after the `Engine::configure` call in [Watch PHP run](#watch-php-run), `send()` on an app with registered native functions returns an error.

### Native functions in depth

| Rust parameter | PHP parameter |
|---|---|
| `bool`, `i64`, `f64` | `bool`, `int`, `float` |
| `&str`, `String` | `string`, borrowed or copied as UTF-8 |
| `Option<T>` | nullable `T` |
| `PhpValue` | `mixed` |

A closure returns `bool`, `i64`, `f64`, `String`, `PhpValue` or `()`, or a `Result` of one of them with a `PhpException`. Return `Err(PhpException::argument_value(1, "must not be empty"))` to throw a PHP `ValueError` for the first argument; `type_error`, `value_error`, `error` and `of_class` build the others. `PhpValue::assoc` builds an associative array, and `PhpValue::List` builds a list. PHP applies the calling file's `strict_types` setting to scalar arguments. Register functions before PHP starts in the process.

### Index PHP source

`App::index()` lists what an app declares by parsing its PHP, without running any of it:

```rust,no_run
use ripht::App;
use ripht::ast::DeclarationKind;

fn main() -> ripht::Result<()> {
    let index = App::discover("hello")?.index()?;
    for function in index.declarations(DeclarationKind::Function) {
        println!("{}", function.name);
    }
    Ok(())
}
```

```text
greet
```

It indexes the app's PHP source and skips `vendor/`, so it runs before any Composer install. On macOS and Linux, `app` and `ast` are enough with default features off, so a tool that only reads source needs no PHP build.

### Build PHP with your extensions

Ripht drives [static-php-cli](https://github.com/crazywhalecc/static-php-cli) to compile PHP and the extensions you pick.

1. Check out the static-php-cli commit pinned for your release, in `https://github.com/riphtstack/ripht/blob/<latest>/crates/ripht-build/src/spc-sha` with the same tag as [Get started](#get-started), and run `composer install --no-dev` in it. A CLI built from `main` uses [main's pin](https://github.com/riphtstack/ripht/blob/main/crates/ripht-build/src/spc-sha).
2. In your Cargo project, build from static-php-cli's `craft.yml` and select the result:

   ```sh
   ripht build craft.yml --spc /path/to/static-php-cli --use
   cargo build --release
   ```

Ripht adds the `cli` and `embed` SAPIs, downloads its own source from the matching release, and builds the CLI's worker against the new PHP. `RIPHT_PHP_SAPI_PREFIX` still takes precedence over the selection. A prefix holds `lib/libphp.a` (`lib/php8embed.lib` on Windows) and the headers under `include/php/`; Linux and Windows prefixes also need a staged `lib/ripht-link-plan.json`.

### Lower-level building blocks

- [`Engine` and `ResponseSink`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/response_sink.rs): stream headers and body into your own transport, with a deadline.
- [Extensions](https://github.com/riphtstack/ripht/blob/main/crates/ripht/src/extension/mod.rs): mount an axum `Router` beside the PHP app, register offload jobs PHP calls on a Rust thread pool, or open duplex sockets between PHP and Rust.
- [`PoolConfig`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/pool_policy.rs): worker memory ceilings and restart policy, set on `ripht::advanced::serve::ServeBuilder`; `App::serve` keeps the default policy.
- [`ripht::process`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-host/src/process/events.rs): wait on process exits, signals, work notifications and deadlines from one owner.
- `ripht::terminal` and `ripht::advanced::watch`: raw terminal input with restoration, and batched file watching.

## The `ripht` CLI

The CLI is a Ripht binary with PHP linked in. [Get started](#get-started) installs it.

| To | Run |
|---|---|
| Run a PHP script | `ripht run hello/public/index.php` |
| Trace a script's calls | `ripht run --trace=greet --trace='json_*' hello/public/index.php` |
| Start PHP's development server | `ripht run -S 127.0.0.1:8080 -t hello/public` |
| Serve a Composer app | `ripht serve hello`, after `composer --working-dir=hello update` writes its lock file |
| Choose PHP for this project | `ripht use 8.5` |
| List, add or remove PHP builds | `ripht builds` · `ripht add PATH` · `ripht remove NAME` · `ripht clean` |
| Build PHP with your extensions | `ripht build craft.yml --spc DIR --use` |
| Run an installed static-php-cli 3.x | `ripht spc --help` |
| Add a `php` launcher | `ripht setup`, which leaves an existing `php` in place |
| Check the app against the PHP build | `ripht doctor hello` · `ripht ext check --app hello`, after the same lock file exists |
| Pack or unpack an app bundle | `ripht app pack --output FILE APP` · `ripht app unpack --cache DIR FILE` |

`ripht run` takes php's own options, so `ripht run -r 'echo PHP_VERSION;'` works as it does with php.

## How Ripht runs PHP

Ripht links PHP's embed SAPI statically into your executable. The engine is non-ZTS, so it runs one request per process at a time and skips the thread-local lookups of a ZTS build. If a second thread calls in while PHP is busy, its call returns `ripht::Error::ConcurrentEntry`. For parallel requests, serve the app: each worker is its own process. A segfault in PHP or one of its C extensions ends the process running PHP: your program inside `send()`, or one worker under `serve()`.

The request and response APIs are safe Rust. A panic in a native function's closure reaches PHP as a thrown `Error` (`native function panicked`), and the next request runs normally. A panic in one of Ripht's SAPI callbacks is caught there and listed in `ExecutionResult::callback_panics`. A native function's borrowed PHP arguments live only for the call.

## Crates and features

`ripht` is the facade; enable the features you need. Each workspace crate can also be added on its own.

| Crate | Use it for |
|---|---|
| [`ripht-php-sapi`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-sapi) | Embedding PHP, streaming responses, and lower-level native callbacks |
| [`ripht-app`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-app) | Composer discovery, configuration, and environment variables |
| [`ripht-host`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-host) | HTTP routing, worker supervision, and process events |
| [`ripht-php-worker`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-worker) and [`ripht-php-protocol`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-protocol) | The private worker bridge and its wire format |
| [`ripht-php-ast`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-php-ast) | PHP declaration indexing and queries |
| [`ripht-build`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-build) and [`ripht-runtime-manifest`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-runtime-manifest) | Build recipes, the PHP build store, and static-link validation |
| [`ripht-terminal`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-terminal) and [`ripht-console`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-console) | Terminal input, restoration, rendering, and prompts |
| [`ripht-cli`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-cli) | The `ripht` executable |

| Feature | Enables |
|---|---|
| `app`, `ast`, `env`, `run`, `runtime` | Defaults: discovery, source indexing, environment variables, execution, and runtime records |
| `serve` | HTTP serving with a PHP worker pool |
| `native-functions` | Rust functions callable from PHP; keep `app` enabled for `App::function` |
| `extension` | `EngineExtension` and `ExtensionSet` |
| `build`, `build-contract`, `runtime-bundle` | Build recipes and store, the prefix contract, and loading verified PHP builds |
| `process`, `terminal`, `watch` | Process events, raw terminal input, and file watching |
| `full` | The public feature set on macOS and Linux |

`run` links PHP, and the defaults, `serve` and `native-functions` enable it.

## Platform

- Rust 1.96 or later.
- Release binaries target macOS arm64 and Linux x86_64 with glibc. `serve`, `build` and `runtime-bundle` require macOS or Linux.
- Windows awaits native release proof. Building on Windows requires MSVC with `+crt-static` and a staged link plan.
- Ripht requires non-ZTS PHP at or above 8.4.28, 8.5.13 or 8.6.0 on its branch.

## Status and license

Ripht is new and in beta, and pre-1.0 releases can change the public API. The [releases page](https://github.com/riphtstack/ripht/releases) carries the CLI and the PHP builds for each release.

`ripht` and `ripht-host` are `MIT AND PHP-3.01`. `ripht-php-sapi` is `MIT AND PostgreSQL AND PHP-3.01`; the PostgreSQL terms are in its vendored [`ps_title.c`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c). See [LICENSE](https://github.com/riphtstack/ripht/blob/main/LICENSE), [LICENSE-PHP](https://github.com/riphtstack/ripht/blob/main/LICENSE-PHP), and the crate manifests.
