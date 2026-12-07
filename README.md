# Ripht

[![CI](https://github.com/riphtstack/ripht/actions/workflows/ci.yml/badge.svg)](https://github.com/riphtstack/ripht/actions/workflows/ci.yml)
[![License: MIT AND PHP-3.01](https://img.shields.io/badge/license-MIT%20AND%20PHP--3.01-blue.svg)](#status-and-license)

**Ripht runs PHP inside your Rust binary.** The program below finds your Composer app, calls its PHP entry point, and reads the response in Rust.

```rust no_run
use ripht::App;
use ripht::execution::WebRequest;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::discover("greeter")?;
    let web = app.descriptor().entrypoints().web().ok_or("greeter has no public/index.php")?;

    let request = WebRequest::get()
        .with_uri("/hello?name=Rust")
        .build(web.front_controller_path())?;
    let response = ripht::run(request)?;

    println!("{} {}", response.status_code(), response.header_val("Content-Type").unwrap_or("-"));
    print!("{}", response.body_string());
    Ok(())
}
```

```text
200 application/json
{"hello":"Rust","engine":"ripht"}
```

The sections below keep building on this one app:

- [Run PHP in your Rust project](#run-php-in-your-rust-project)
- [One descriptor for the app](#one-descriptor-for-the-app)
- [Configuration and environment that reach PHP](#configuration-and-environment-that-reach-php)
- [The same app from the command line](#the-same-app-from-the-command-line)
- [Own the response](#own-the-response)
- [Serve the app](#serve-the-app)
- [PHP functions written in Rust](#php-functions-written-in-rust)
- [PHP tools from Rust](#php-tools-from-rust)
- [Your PHP, compiled into your binary](#your-php-compiled-into-your-binary)
- [The `ripht` CLI](#the-ripht-cli)
- [Crates and features](#crates-and-features)

## Run PHP in your Rust project

The app is two files. `greeter/composer.json`:

```json
{
    "name": "acme/greeter",
    "autoload": { "psr-4": { "Greeter\\": "src/" } }
}
```

`greeter/public/index.php`:

```php
<?php

declare(strict_types=1);

header('Content-Type: application/json');

echo json_encode(
    ['hello' => $_GET['name'] ?? 'world', 'engine' => 'ripht'],
    JSON_THROW_ON_ERROR,
), "\n";
```

Create a Cargo binary project under your home directory, put `greeter/` in it next to `Cargo.toml`, and paste the first program into `src/main.rs`. [Install the `ripht` CLI](#the-ripht-cli) (one command), then run these from the directory with `Cargo.toml`:

```sh
cargo add ripht@0.3.0-beta.1
ripht use 8.5
cargo run
```

`ripht use 8.5` gives Cargo a checksum-verified PHP 8.5 build, and `cargo build` links it into your binary.

<details>
<summary>Working from a checkout instead</summary>

Pin the Git dependency and point the build at a compatible PHP prefix:

```toml
[dependencies]
ripht = { git = "https://github.com/riphtstack/ripht", rev = "<commit>" }
```

```sh
RIPHT_PHP_SAPI_PREFIX=/path/to/php-prefix cargo run
```

On Linux and Windows the prefix also carries its staged link plan, `lib/ripht-link-plan.json`. [Static PHP builds](#your-php-compiled-into-your-binary) explains where prefixes come from.

</details>

## One descriptor for the app

`ripht` is a facade: it re-exports the workspace crates behind Cargo features, and `ripht::App` is the front door. The first program read only the front controller from `App`. The same descriptor also gives you the Composer package and its PSR-4 roots:

```rust no_run
use ripht::App;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::discover("greeter")?;
    let descriptor = app.descriptor();

    println!("package  {}", descriptor.composer().package().unwrap_or("<unnamed>"));
    for root in descriptor.composer().autoload().psr4() {
        println!("psr-4    {} -> {}", root.namespace(), root.path().declared().display());
    }
    if let Some(web) = descriptor.entrypoints().web() {
        println!("web      {}", web.front_controller().display());
    }
    if let Some(console) = descriptor.entrypoints().console() {
        println!("console  {}", console.relative_path().display());
    }
    Ok(())
}
```

```text
package  acme/greeter
psr-4    Greeter\ -> src/
web      public/index.php
```

Discovery is plain file reading. With `default-features = false, features = ["app"]` you can inspect a project on a machine with no PHP build at all.

When you are ready to serve, `App::into_plan` turns the descriptor into an `ApplicationPlan`: the discovered app plus its environment and the identity of the PHP build that will run it. [Serve the app](#serve-the-app) hands that plan to `ripht::serve`.

## Configuration and environment that reach PHP

Configuration values and environment values both record where they came from. This program prints the source of the public directory, then sets `APP_MODE` twice and passes the winning value to PHP:

```rust no_run
use std::ffi::OsStr;

use ripht::App;
use ripht::advanced::environment::EnvironmentBuilder;
use ripht::config::{ConfigBuilder, ConfigKey};
use ripht::environment::EnvironmentSource;
use ripht::execution::WebRequest;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = ConfigBuilder::new("greeter", std::env::current_dir()?)
        .environment(std::env::vars_os())
        .build()?;
    println!("public dir {} from {:?}", config.public().display(), config.origin(ConfigKey::Public).winner.source);

    let mut environment = EnvironmentBuilder::new();
    environment.add_values(EnvironmentSource::named("defaults"), [("APP_MODE", "development")])?;
    environment.add_values(EnvironmentSource::named("deploy"), [("APP_MODE", "production")])?;
    let environment = environment.build();

    let mode = environment.get(OsStr::new("APP_MODE")).ok_or("APP_MODE is unset")?;
    let mode_value = mode.value().as_os_str().to_string_lossy().into_owned();
    println!("APP_MODE={mode_value} from {}", mode.source().name());

    let app = App::discover("greeter")?;
    let web = app.descriptor().entrypoints().web().ok_or("greeter has no public/index.php")?;
    let response = ripht::run(
        WebRequest::get()
            .with_uri("/hello?name=Rust")
            .with_env("APP_MODE", mode_value)
            .build(web.front_controller_path())?,
    )?;
    print!("{}", response.body_string());
    Ok(())
}
```

Add `'mode' => getenv('APP_MODE')` to the array in `greeter/public/index.php` first. Then the program prints:

```text
public dir public from Default
APP_MODE=production from deploy
{"hello":"Rust","engine":"ripht","mode":"production"}
```

Pass the resolved `Environment` to `App::into_plan` and serving workers get the same value; the serving example below does.

`App::discover` is structural: it never applies configuration by itself. For a server, attach the `RiphtConfig` with `ApplicationPlan::with_config` to use its public directory and front controller.

## The same app from the command line

Most PHP apps have a console side. Give the greeter one, `greeter/bin/console`:

```php
<?php

declare(strict_types=1);

[, $command, $flag] = $argv + [null, null, null];
$name = trim((string) (file_get_contents('php://input') ?: stream_get_contents(STDIN)));
if ($command !== 'greet' || $name === '') {
    fwrite(STDERR, "usage: console greet [--loud] < name\n");
    exit(3);
}
$line = sprintf('Hello, %s (%s)', $name, getenv('APP_MODE') ?: 'unset');
echo ($flag === '--loud' ? strtoupper($line) : $line), "\n";
```

Run it as an embedded CLI request with arguments and environment, and read its exit status. `CliRequest::with_stdin` supplies `php://input`; PHP's `STDIN` and `php://stdin` read the host process's own stdin. The script reads whichever has input, so `echo Rust | ripht run greeter/bin/console greet` works too.

```rust no_run
use ripht::{App, Engine};
use ripht::execution::CliRequest;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::discover("greeter")?;
    let console = app.descriptor().entrypoints().console().ok_or("greeter has no bin/console")?;

    let request = CliRequest::new()
        .with_arg("greet")
        .with_arg("--loud")
        .with_env("APP_MODE", "production")
        .with_stdin("Rust\n")
        .build(console.path())?;
    let result = Engine::execute(request)?;

    print!("{}", result.body_string());
    println!("exit status {}", result.exit_status());
    Ok(())
}
```

```text
HELLO, RUST (PRODUCTION)
exit status 0
```

Call it without `greet` and `exit(3)` comes back as `exit status 3`. For parsing real `php` command lines, [`ripht::Command::parse`](crates/ripht/src/command.rs) takes `&[OsString]` and keeps operands and program arguments as OS strings.

## Own the response

`ripht::run` buffers. When the response should stream into your own transport, hand Ripht a `ResponseSink`: headers arrive before any body bytes, then writes, flushes, and a finish or an abort.

```rust no_run
use std::time::{Duration, Instant};

use ripht::{App, Engine};
use ripht::advanced::execution::{ExecutionOptions, ResponseSink, SinkResult};
use ripht::execution::{AbortReason, ResponseHeader, WebRequest};

#[derive(Default)]
struct Stdout {
    finished: bool,
}

impl ResponseSink for Stdout {
    fn send_headers(&mut self, status: u16, headers: &[ResponseHeader]) -> SinkResult {
        println!("status {status}");
        for header in headers {
            println!("{}: {}", header.name(), header.value());
        }
        SinkResult::Continue
    }

    fn write(&mut self, bytes: &[u8]) -> SinkResult {
        print!("{}", String::from_utf8_lossy(bytes));
        SinkResult::Continue
    }

    fn flush(&mut self) -> SinkResult {
        SinkResult::Continue
    }

    fn finish(&mut self) -> SinkResult {
        self.finished = true;
        SinkResult::Continue
    }

    fn abort(&mut self, reason: AbortReason) {
        eprintln!("aborted: {reason:?}");
    }

    fn is_finished(&self) -> bool {
        self.finished
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::discover("greeter")?;
    let web = app.descriptor().entrypoints().web().ok_or("greeter has no public/index.php")?;
    let request = WebRequest::get().with_uri("/hello?name=Rust").build(web.front_controller_path())?;

    let options = ExecutionOptions::with_deadline(Instant::now() + Duration::from_secs(2));
    let report = Engine::execute_with_sink_and_options(request, Stdout::default(), options)?;

    println!("timed out: {}, abort reason: {:?}", report.timed_out, report.abort_reason);
    Ok(())
}
```

```text
status 200
Content-Type: application/json
{"hello":"Rust","engine":"ripht"}
timed out: false, abort reason: None
```

The `ExecutionReport` says how the request ended: exit status, whether PHP finished early with `fastcgi_finish_request()`, whether the client left, and whether the deadline passed. The deadline is checked at output edges and can end delivery while PHP finishes the script. For served apps, the pool's end-to-end `request_timeout` in the next section is the hard limit.

Ripht links non-ZTS PHP, so Zend's executor globals are process-wide. If a second thread calls into the engine while PHP runs, that call returns an error. Your request and response code stays in safe Rust, but a crash in PHP or a C extension can still take down the process.

## Serve the app

This is a Rust host and worker in one program. It needs `ripht`'s `serve` feature (macOS or Linux) and `tokio` with `rt-multi-thread` and `signal`. The plan comes from the same `App`, the same two `APP_MODE` sources, and the identity of the PHP build that will run it:

```rust no_run
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::time::Duration;

use ripht::advanced::environment::EnvironmentBuilder;
use ripht::app::RuntimeIdentity;
use ripht::environment::EnvironmentSource;
use ripht::{App, PoolConfig, RuntimeBundle, ShutdownRequest, WorkerCount};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if ripht::is_worker_process() {
        ripht::run_application_worker()?;
        return Ok(());
    }
    tokio::runtime::Runtime::new()?.block_on(serve())
}

async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    let bundle = RuntimeBundle::load(std::env::args_os().nth(1).ok_or("pass a PHP build directory")?)?;
    let runtime = RuntimeIdentity::new(
        bundle.metadata().php_version(),
        bundle.metadata().runtime_fingerprint(),
    )?;
    let mut environment = EnvironmentBuilder::new();
    environment.add_values(EnvironmentSource::named("defaults"), [("APP_MODE", "development")])?;
    environment.add_values(EnvironmentSource::named("deploy"), [("APP_MODE", "production")])?;
    let plan = App::discover("greeter")?.into_plan(environment.build(), runtime);

    let pool = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::new(4).ok_or("zero workers")?))
        .request_timeout(Duration::from_secs(5))
        .max_requests(NonZeroU32::new(500).ok_or("zero requests")?)
        .build()?;

    let server = ripht::serve(plan, bundle)
        .bind(SocketAddr::from(([127, 0, 0, 1], 8080)))
        .pool(pool)
        .start()
        .await?;
    println!("listening on http://{} with {} workers", server.local_address(), server.control().snapshot()?.workers().len());

    tokio::signal::ctrl_c().await?;
    let shutdown = ShutdownRequest::graceful(Some("ctrl-c".into()), Some(Duration::from_secs(5)), Some(Duration::from_secs(10)))?;
    server.shutdown(shutdown).await?;
    Ok(())
}
```

I use one process per worker so a PHP crash leaves the other workers running. The pool replaces the crashed process by default (`RestartPolicy::OnCrash`). The request that worker was serving can fail, and workers still share the same files, caches and database. Parallel requests cost PHP startup and memory per worker, the same trade [RoadRunner](https://roadrunner.dev) makes with its separate PHP workers.

The pool builder can also bound the queue (`queue`) and sample each worker's resident memory (`worker_memory`). A busy worker over its threshold is recycled after its current request finishes.

The host starts the executable named in the PHP build's `artifacts.worker`, and the worker checks its own canonical path against it at startup. Both sides check the linked PHP version. This program needs a verified PHP build whose worker is this program; the prebuilt Ripht worker registers its own extensions, so the host refuses it. This release has no command that makes such a build for your own program. [`stable_serve.rs`](crates/ripht/tests/stable_serve.rs) assembles a test one and sends an HTTP request (`cargo test -p ripht --features serve --test stable_serve --locked`, from a checkout with a PHP prefix). [`serve_application.rs`](crates/ripht/examples/serve_application.rs) takes the app path as an argument, and [`pool_policy.rs`](crates/ripht/examples/pool_policy.rs) shows the remaining pool options.

To serve the greeter with the packaged build instead, lock its Composer dependencies and start `ripht serve`:

```sh
composer --working-dir=greeter update --no-interaction
ripht serve greeter
```

## PHP functions written in Rust

A Rust closure becomes a PHP function. Enable the `native-functions` feature and register the closure before PHP starts; it stays registered for the life of the process. Its errors become PHP exceptions, and a panic inside it becomes a PHP `Error` without unregistering it.

```rust no_run
use ripht::App;
use ripht::advanced::execution::SapiConfig;
use ripht::advanced::execution::native::{self, ArgInfo, NativeType, OwnedFunction, PhpException, PhpValue, ZvalRef};
use ripht::execution::WebRequest;

static SLUG_ARGS: [ArgInfo; 2] = [
    ArgInfo::return_type(NativeType::String, 1),
    ArgInfo::required(c"title".as_ptr(), NativeType::String),
];

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: SLUG_ARGS is a static whose row 0 comes from `ArgInfo::return_type`
    // and whose parameter row comes from `ArgInfo::required` with a static C-string name.
    let slug = unsafe {
        OwnedFunction::throwing(c"greeter_slug", &SLUG_ARGS, 1, |call| {
            let title = call.typed_arg(1, ZvalRef::string)?;
            if title.trim().is_empty() {
                return Err(PhpException::argument_value(1, "must not be empty"));
            }
            let slug = title
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|word| !word.is_empty())
                .map(str::to_ascii_lowercase)
                .collect::<Vec<_>>()
                .join("-");
            Ok(PhpValue::from(slug))
        })?
    };
    native::configure_owned(SapiConfig::new(), &[], vec![slug])?;

    let app = App::discover("greeter")?;
    let web = app.descriptor().entrypoints().web().ok_or("greeter has no public/index.php")?;
    let response = ripht::run(WebRequest::get().with_uri("/?title=Hello,+Rust!").build(web.front_controller_path())?)?;
    print!("{}", response.body_string());
    Ok(())
}
```

To try it, temporarily replace the body of `greeter/public/index.php` with `echo greeter_slug($_GET['title']), "\n";`. The program prints `hello-rust`, and `greeter_slug('')` throws a `ValueError` you can catch in PHP. The raw `extern "C"` form is there when you need it ([`native_php_function.rs`](crates/ripht/examples/native_php_function.rs)).

A closure registered in one process is not inherited by the worker processes of a served app. For that, package the registration as an `EngineExtension`. `ExtensionSet` validates dependencies before anything registers. Give the host its set with `ServeBuilder::extensions` and register the worker's with `run_application_worker_with`. At handshake the host and worker compare the names and versions of their PHP, offload and duplex extensions, and a mismatch refuses the worker.

| Registry | What it registers | Feature |
|---|---|---|
| `php()` | Native functions callable from PHP | `native-functions` |
| `offload()` | Named jobs that take bytes and return one reply, on the worker's Rust thread pool | `native-functions` |
| `duplex()` | Named sockets with PHP on one end and a Rust handler on a dedicated thread in the worker | `native-functions` |
| `host()` | An axum `Router` mounted on the HTTP host beside PHP | `serve` |

[`engine_extension.rs`](crates/ripht/examples/engine_extension.rs) shows dependency order, and [`extension/mod.rs`](crates/ripht/src/extension/mod.rs) documents each registry.

Offload and duplex calls from PHP go through [`RuntimeFloorExtension`](crates/ripht/src/extension/floor/mod.rs), which you add to the `ExtensionSet` of the process running PHP. Its 28 `ripht_*` functions cover descriptor and process-event waits (`ripht_reactor_watch`, `ripht_reactor_wait`), sockets, memory readings, offload and duplex. Host status, drain and recycling are a separate [`HostControlExtension`](crates/ripht/src/extension/host_control.rs), with `serve` and `native-functions`.

## PHP tools from Rust

Give the greeter a class, `greeter/src/Greeting.php`:

```php
<?php

declare(strict_types=1);

namespace Greeter;

final class Greeting
{
    public function __construct(private string $name)
    {
    }

    public function line(): string
    {
        return "Hello, {$this->name}";
    }
}
```

Then index the app and query its declarations:

```rust no_run
use std::num::NonZeroUsize;

use ripht::{App, SourceIntelligence};
use ripht::advanced::ast::{ProjectSourcePolicy, SourceFactPolicy};
use ripht::ast::DeclarationQuery;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::discover("greeter")?;
    let descriptor = app.descriptor();
    let source = SourceIntelligence::builder()
        .worker_count(NonZeroUsize::MIN)
        .project_policy(ProjectSourcePolicy::common())
        .fact_policy(SourceFactPolicy::default())
        .build()?;
    let index = source.index(descriptor.root().path(), false, Some(descriptor.fingerprint().as_str()))?;

    let classes = index.query_declarations(&DeclarationQuery {
        kind: Some("class".to_string()),
        ..DeclarationQuery::default()
    });
    println!("{} classes", classes.declarations.len());
    Ok(())
}
```

```text
1 classes
```

For the process, filesystem and terminal APIs, start here:

| Need | Where |
|---|---|
| Wait on child exits, signals, work notifications and deadlines from one owner | `ripht::process::ProcessEventWait` (macOS, Linux) |
| Watch files and batch the changes | `ripht::advanced::watch::FilesystemWatcher` |
| Raw terminal input that restores the terminal on exit | `ripht::terminal::{RawMode, TerminalInput}` (Unix and Windows) |
| Index a PHP project | `ripht::SourceIntelligence` (macOS, Linux) |

## Your PHP, compiled into your binary

The PHP inside your binary is a static build: PHP and the extensions you choose, compiled once and linked into the Rust executable. It runs without a separate PHP installation. The binary still uses platform libraries, such as libSystem and the system libiconv on macOS.

Ripht's build system drives [static-php-cli](https://github.com/crazywhalecc/static-php-cli), which does the compiling, and turns its output into a build Cargo can link and Ripht can verify. Check out the [pinned StaticPHP commit](crates/ripht-build/src/spc-sha), run `composer install --no-dev` inside that checkout, then:

```sh
ripht build craft.yml --spc /path/to/static-php-cli --use
```

`craft.yml` is static-php-cli's own build file; Ripht adds the `embed` and `cli` SAPIs it needs and refuses keys it does not support, by name. `--use` selects the new build for this project, and the next `cargo build` links it. The command downloads the Rust source archive from the published release that matches your `ripht` executable, to link the build's worker.

Version switching works the same way. `ripht::execution::PHP_VERSION` is the version linked into your binary:

```rust no_run
fn main() {
    println!("{}", ripht::execution::PHP_VERSION);
}
```

In the same Cargo project, select PHP 8.4 and build again:

```sh
ripht use 8.4
cargo run
```

```text
8.4.28
```

Run `ripht use 8.5` and the next build links 8.5.13 again. With a project pin, the CLI and Cargo read the same PHP selection; an explicit `RIPHT_PHP_SAPI_PREFIX` overrides Cargo's choice. `ripht doctor` reports what each tool selected.

From Rust, `ripht::runtime::ExtensionInputs` resolves the extension set (baseline, Composer `ext-*` requirements, explicit additions) and `ripht::build::RuntimeRecipe::builder` constructs a build recipe from it:

```rust
use ripht::build::{BuildSapi, RuntimeRecipe};
use ripht::runtime::{ExtensionInputs, RuntimeTargetTriple};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let extensions = ExtensionInputs {
        baseline: vec!["curl".into(), "mbstring".into()],
        composer_required: vec!["ext-pdo_mysql".into()],
        explicit_additions: vec!["redis".into()],
    }
    .resolve()?;
    let recipe = RuntimeRecipe::builder("8.5.13", RuntimeTargetTriple::new("aarch64-apple-darwin")?, extensions)
        .sapi(BuildSapi::Cli)
        .sapi(BuildSapi::Embed)
        .build()?;
    println!("PHP {} for {} with {} extensions", recipe.php_version(), recipe.target().triple(), recipe.extensions().len());
    Ok(())
}
```

```text
PHP 8.5.13 for aarch64-apple-darwin with 4 extensions
```

## The `ripht` CLI

The `ripht` command is itself a Rust binary with PHP inside, built from this workspace. Install it with one command:

```sh
curl -fsSL https://github.com/riphtstack/ripht/releases/download/v0.3.0-beta.1/install.sh | sh
```

The installer verifies the download against the release's `SHA256SUMS`, sets up PHP 8.5, and prints an `export` command. Run it in your current shell, then:

```sh
ripht run -v
```

If the installer added the `php` link, `php -v` uses Ripht too.

| Task | Command |
|---|---|
| Run a PHP script, inline code or the built-in server | `ripht run script.php`, `ripht run -r 'echo PHP_VERSION;'`, `ripht run -S localhost:8000` |
| Serve an app with a worker pool (after `composer update`) | `ripht serve greeter` |
| Pick PHP for this project, or the default for unpinned projects | `ripht use 8.4`, `ripht use 8.5 --global` |
| See installed builds | `ripht builds` |
| Check that run, serve and Cargo agree, and the app's Composer requirements | `ripht doctor greeter` |
| List PHP extensions, or check them against the app's lock file | `ripht ext list`, `ripht ext check --app greeter` |
| Build a custom PHP | `ripht build craft.yml --spc <checkout> --use` |
| Run static-php-cli itself | `ripht spc <args>` |
| Package an app for deployment | `ripht app pack greeter --output greeter.tar` |
| Link the running Ripht executable as `php` | `ripht setup` |
| Install from a verified, unpacked release | `ripht setup --from <dir>` |

`ripht <command> --help` has the details for each one.

## Crates and features

| Crate | What it does |
|---|---|
| [`ripht`](#ripht) | The facade: one dependency, features select the rest |
| [`ripht-php-sapi`](crates/ripht-php-sapi/README.md) | The embed SAPI: requests, responses, sinks, hooks, native functions |
| [`ripht-app`](crates/ripht-app/README.md) | `App`, Composer discovery, configuration and environment with provenance |
| [`ripht-host`](crates/ripht-host/README.md) | HTTP serving, worker pools, admission, shutdown, process events, file watching |
| [`ripht-php-worker`](crates/ripht-php-worker/README.md) | The private bridge between the host and its PHP workers |
| [`ripht-php-protocol`](crates/ripht-php-protocol/README.md) | The versioned wire contract between hosts and PHP workers |
| [`ripht-php-ast`](crates/ripht-php-ast/README.md) | PHP source indexing and queries |
| [`ripht-build`](crates/ripht-build/README.md) | Build recipes, locks, the PHP build store, static-php-cli integration |
| [`ripht-runtime-manifest`](crates/ripht-runtime-manifest/README.md) | Runtime profiles, extension records, the static-link contract |
| [`ripht-terminal`](crates/ripht-terminal/README.md) | Terminal facts, raw input, restoration |
| [`ripht-console`](crates/ripht-console/README.md) | Themed terminal rendering, content model and prompts for tools |
| [`ripht-cli`](crates/ripht-cli/README.md) | The `ripht` command |

Features of `ripht`:

| Feature | Unlocks |
|---|---|
| `app`, `ast`, `env`, `run`, `runtime` | Default. Discovery, source indexing, environment, in-process execution, runtime records |
| `serve` | HTTP serving with a worker pool (macOS, Linux) |
| `native-functions` | Native function registration and the optional `RuntimeFloorExtension`; links PHP |
| `extension` | `EngineExtension` and `ExtensionSet` |
| `build` | Build recipes and the PHP build store, without `run` (macOS, Linux) |
| `runtime-bundle` | Loading verified PHP builds (macOS, Linux) |
| `build-contract` | The static-link contract checks |
| `process`, `terminal`, `watch` | Process events, terminal control, file watching |
| `full` | All of the above, on macOS and Linux |

`private-process-events` stays opt-in: it exposes the lower-level Process Events surface for hosts that compose it directly.

Anything that links PHP (`run`, and so the defaults, `serve` and `native-functions`) needs a static PHP build at compile time; `ripht use` provides one. `build` alone does not link PHP.

## Platform

- Rust 1.96 or newer.
- Release builds for macOS arm64 and Linux x86_64 (glibc). `serve`, `build`, `runtime-bundle` and so `full` require macOS or Linux.
- Windows awaits native release proof; building there needs MSVC with `+crt-static` and a staged link plan.
- PHP 8.4, 8.5 and 8.6. The minimum versions in this release are 8.4.28, 8.5.13 and 8.6.0. The stock PHP 8.5 builds include Swoole.
- Ripht requires non-ZTS PHP. [Own the response](#own-the-response) covers the in-process engine and [Serve the app](#serve-the-app) the worker processes.

## Status and license

Ripht is in beta (0.3.0-beta.1). Its embed SAPI started life as [ripht-php-sapi](https://github.com/jhavenz/ripht-php-sapi), which this workspace replaces.

`ripht` and `ripht-host` are `MIT AND PHP-3.01`; `ripht-php-sapi` is `MIT AND PostgreSQL AND PHP-3.01` (the PostgreSQL text is in its vendored [`ps_title.c`](crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c)). See [LICENSE](LICENSE), [LICENSE-PHP](LICENSE-PHP) and each crate's manifest.
