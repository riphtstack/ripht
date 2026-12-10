# Ripht

**Ripht runs PHP inside your Rust binary.** This serves a Composer app with four PHP workers.

```rust,no_run
fn main() -> ripht::Result<()> {
    ripht::App::discover("greeter")?.serve("127.0.0.1:8080").workers(4).run()
}
```

With the [greeter files](#run-the-server) in place, run `cargo run`. In another terminal:

```sh
http --ignore-stdin --check-status --body 'http://127.0.0.1:8080/hello?name=Rust'
```

```json
{"hello":"Rust","engine":"ripht"}
```

[Server](#run-the-server) · [One request](#send-one-request) · [Console](#run-the-console-script) · [App](#what-app-discovers) · [Configuration](#configure-the-app) · [Native functions](#call-rust-from-php) · [Source index](#index-php-source) · [CLI and PHP builds](#the-ripht-cli) · [Crates and features](#crates-and-features) · [Platform](#platform) · [Status and license](#status-and-license)

## Run the server

Create a Cargo binary project with `cargo new greeter-host` and put the Rust program in `src/main.rs`. Next to `Cargo.toml`, create `greeter/composer.json`:

```json
{
    "name": "acme/greeter",
    "autoload": { "psr-4": { "Greeter\\": "src/" } }
}
```

Give it a front controller at `greeter/public/index.php`:

```php
<?php

declare(strict_types=1);

header('Content-Type: application/json');

$greeting = ['hello' => $_GET['name'] ?? 'world', 'engine' => 'ripht'];
$environment = getenv('APP_ENV');
if (isset($_GET['show_env']) && $environment !== false) {
    $greeting['mode'] = $environment;
}

echo json_encode($greeting, JSON_THROW_ON_ERROR), "\n";
```

On Apple Silicon macOS or x86_64 Linux with glibc, [install the CLI](#the-ripht-cli), then run these from `greeter-host`:

```sh
cargo add ripht@0.4.0-beta.1 --features serve
ripht use 8.5
cargo run
```

`ripht use 8.5` selects the PHP build Cargo links. To build from a Ripht checkout and an existing [PHP prefix](#build-php-with-your-extensions), run these in a fresh `greeter-host` Cargo project:

```sh
cargo add ripht --path /path/to/ripht/crates/ripht --features serve
RIPHT_PHP_SAPI_PREFIX=/path/to/php-prefix cargo run
```

Cargo statically links PHP's embed SAPI into the executable. `App::serve` starts workers by re-executing that binary, so you don't need to package a worker or install PHP on the server. Code before `run()` also runs in each worker. Send startup logs to stderr because stdout carries the worker protocol. During bootstrap, each worker changes to the app root and loads the app's environment if you attached one.

I use separate OS processes so PHP can crash in one worker and leave the others serving. The pool replaces crashed workers by default. Each process costs memory and a PHP startup, and your workers still share anything they write to the same files, cache, or database.

Use `run()` from a synchronous `main`. Ctrl-C or SIGTERM starts a 5-second drain with a 10-second shutdown deadline. A second signal forces shutdown. To limit an individual PHP request, set `request_timeout` on the server before `run()`.

## Send one request

Stop the server and replace `src/main.rs` with this. `send()` invokes the greeter's front controller in the current process, so this version can run with port 8080 occupied.

```rust,no_run
use ripht::App;

fn main() -> ripht::Result<()> {
    let app = App::discover("greeter")?;
    let response = app.get("/hello?name=Rust").send()?;

    println!("{}", response.status());
    print!("{}", response.text());
    Ok(())
}
```

```text
200
{"hello":"Rust","engine":"ripht"}
```

`send()` buffers the response. Read the headers with `response.headers()`, or take the bytes with `response.into_body()`. For a POST, use `app.post(uri).content_type("application/json").body(bytes).send()`.

Ripht uses non-ZTS PHP. The embed engine runs one request per process at a time, so Ripht can use Zend's process-wide globals without the thread-local lookups of a ZTS build. If a second thread enters while PHP is busy, the second call returns `ripht::Error::ConcurrentEntry`. The request and response APIs use safe Rust. Inside `send()`, a segfault in PHP or one of its C extensions takes down the calling process. Use the server's worker pool when you need parallel requests in separate processes.

## Run the console script

The greeter can also take a name from `php://input`. Put this in `greeter/bin/console`:

```php
<?php

declare(strict_types=1);

$input = file_get_contents('php://input');
if ($input === false) {
    exit(1);
}

$greeting = 'Hello, ' . trim($input);
echo in_array('--loud', $argv, true) ? strtoupper($greeting) : $greeting, "\n";
```

```rust,no_run
use ripht::App;

fn main() -> ripht::Result<()> {
    let app = App::discover("greeter")?;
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

`AppCommand::input` fills `php://input`. It doesn't feed the host process's `STDIN` or `php://stdin`. Check `exit_status()` when your script uses `exit(n)` to tell its caller that a command failed.

## What App discovers

`App::discover("greeter")` looks for `composer.json` at or above the supplied path. The descriptor records `public/index.php` for `get()` and `bin/console` for `command()`, along with the package name and its PSR-4 roots.

```rust,no_run
use ripht::App;

fn main() -> ripht::Result<()> {
    let app = App::discover("greeter")?;
    println!("package {}", app.composer().package().unwrap_or("<unnamed>"));
    for root in app.composer().autoload().psr4() {
        println!("{} -> {}", root.namespace(), root.path().declared().display());
    }
    if let Some(web) = app.web() {
        println!("web {}", web.front_controller().declared().display());
    }
    if let Some(console) = app.console() {
        println!("console {}", console.script().declared().display());
    }
    Ok(())
}
```

```text
package acme/greeter
Greeter\ -> src/
web public/index.php
console bin/console
```

For a tool that only reads Composer metadata, use `ripht` with `default-features = false` and `features = ["app"]`. Cargo won't need a PHP prefix.

## Configure the app

`RiphtConfig::load` reads the app's configuration. Attach it with `App::config` to use its public directory and front controller in `send()` and `serve()`. I keep `source_of` handy when a deploy sets something I also set locally. Here the front controller uses the default public directory, and the `deploy` layer sets `APP_ENV`.

```rust,no_run
use ripht::config::ConfigKey;
use ripht::{App, Environment, RiphtConfig};

fn main() -> ripht::Result<()> {
    let config = RiphtConfig::load("greeter")?;
    println!(
        "public dir {} from {}",
        config.public_root().display(),
        config.source_of(ConfigKey::PublicRoot),
    );

    let environment = Environment::builder()
        .values("defaults", [("APP_ENV", "local")])
        .values("deploy", [("APP_ENV", "production")])
        .build()?;
    println!("APP_ENV from {}", environment.source_of("APP_ENV").unwrap());

    let app = App::discover("greeter")?.config(config)?.environment(environment);
    let uri = "/hello?name=Rust&show_env=1";
    print!("{}", app.get(uri).send()?.text());
    let preview = app.get(uri).env("APP_ENV", "preview").send()?;
    print!("{}", preview.text());
    Ok(())
}
```

```text
public dir public from default
APP_ENV from deploy
{"hello":"Rust","engine":"ripht","mode":"production"}
{"hello":"Rust","engine":"ripht","mode":"preview"}
```

Set `APP_ENV` on the request when you want to try a different value for one call. If you pass the app to `serve()` with the attached environment, its linked workers start with `APP_ENV=production`.

## Call Rust from PHP

Enable `native-functions` with `cargo add ripht@0.4.0-beta.1 --features native-functions`. Give `NativeFunction::new` the PHP function name, the parameter names, and a Rust closure. The closure's signature supplies the PHP types.

```rust,no_run
use ripht::{App, NativeFunction, PhpException};

fn main() -> ripht::Result<()> {
    let slug = NativeFunction::new("greeter_slug", ["title"], |title: &str| {
        if title.trim().is_empty() {
            return Err(PhpException::argument_value(1, "must not be empty"));
        }

        let words: Vec<_> = title.split_ascii_whitespace().collect();
        Ok(words.join("-").to_ascii_lowercase())
    })?;

    let app = App::discover("greeter")?.function(slug)?;
    let response = app.get("/hello?name=Rust&title=Hello+Rust").send()?;
    print!("{}", response.text());
    Ok(())
}
```

In `greeter/public/index.php`, give the greeting a slug when the query has a title:

```diff
+if (isset($_GET['title'])) {
+    $greeting['slug'] = greeter_slug($_GET['title']);
+}
+
 echo json_encode($greeting, JSON_THROW_ON_ERROR), "\n";
```

```json
{"hello":"Rust","engine":"ripht","slug":"hello-rust"}
```

Register the functions before PHP starts in the process. `App::function` also supplies the registration to the linked workers when you use that app with `serve()`. The Rust call site is safe, and PHP applies the calling file's `strict_types` setting to scalar arguments. Ripht borrows a UTF-8 string for the duration of the callback. The closure returns an owned `String` for PHP.

## Index PHP source

Put a class in `greeter/src/Greeting.php`:

```php
<?php

declare(strict_types=1);

namespace Greeter;

final class Greeting
{
    public function line(string $name): string
    {
        return "Hello, {$name}";
    }
}
```

`App::index()` reads the PHP files from the app root. The greeter doesn't need a Composer install for this query.

```rust,no_run
use ripht::App;
use ripht::ast::DeclarationKind;

fn main() -> ripht::Result<()> {
    let index = App::discover("greeter")?.index()?;
    for class in index.declarations(DeclarationKind::Class) {
        println!("{}", class.name);
    }
    Ok(())
}
```

```text
Greeting
```

On macOS and Linux, `app` and `ast` are enough to index a project with default features disabled. `app.index_with(ripht::app::IndexRefresh::Rebuild)` forces a fresh snapshot when you need one.

## The `ripht` CLI

The CLI is a Ripht binary with PHP linked in. Install it on Apple Silicon macOS or x86_64 Linux with glibc:

```sh
curl -fsSL https://github.com/riphtstack/ripht/releases/download/v0.4.0-beta.1/install.sh | sh
```

The installer verifies the release archive against `SHA256SUMS` and prints an `export` command for your shell. Run the export, then use `ripht run -v` from a directory without a project PHP selection to see the build the installer provided.

| To | Run |
|---|---|
| Run a PHP script | `ripht run script.php` |
| Serve a Composer app with the CLI's worker | `ripht serve greeter` after `composer --working-dir=greeter update --no-interaction` |
| Choose PHP for this project | `ripht use 8.5` |
| List installed PHP builds | `ripht builds` |
| Check the app and the PHP Cargo will link | `ripht doctor greeter` |

Use the CLI's server with the greeter's first `public/index.php` or omit the `title` query. The `greeter_slug` function belongs to the Rust program that registers it.

### Build PHP with your extensions

Ripht drives [static-php-cli](https://github.com/crazywhalecc/static-php-cli) to compile PHP and the extensions you pick. Check out the [pinned static-php-cli commit](crates/ripht-build/src/spc-sha) and run `composer install --no-dev` there. In your Cargo project, pass static-php-cli's `craft.yml` to Ripht:

```sh
ripht build craft.yml --spc /path/to/static-php-cli --use
```

Ripht adds the `cli` and `embed` SAPIs and uses the matching release source archive to link the CLI worker. `--use` selects the build for the project so the next `cargo build` links it. An explicit `RIPHT_PHP_SAPI_PREFIX` takes precedence. A prefix includes `lib/libphp.a` and the headers under `include/php/`. Linux and Windows also require a staged `lib/ripht-link-plan.json`. The executable still uses system libraries.

## Crates and features

Start with the [`ripht` facade](https://docs.rs/ripht) and enable the features you need. The workspace crates are also available individually.

| Crate | Use it for |
|---|---|
| [`ripht-php-sapi`](crates/ripht-php-sapi/README.md) | Embedding PHP, streaming responses, or registering lower-level native callbacks |
| [`ripht-app`](crates/ripht-app/README.md) | Composer discovery, configuration, and environment |
| [`ripht-host`](crates/ripht-host/README.md) | HTTP routing, worker supervision, and process events |
| [`ripht-php-worker`](crates/ripht-php-worker/README.md) and [`ripht-php-protocol`](crates/ripht-php-protocol/README.md) | The private worker bridge and its wire format |
| [`ripht-php-ast`](crates/ripht-php-ast/README.md) | PHP declaration indexing and queries |
| [`ripht-build`](crates/ripht-build/README.md) and [`ripht-runtime-manifest`](crates/ripht-runtime-manifest/README.md) | Build recipes, the PHP build store, and static-link validation |
| [`ripht-terminal`](crates/ripht-terminal/README.md) and [`ripht-console`](crates/ripht-console/README.md) | Terminal input, restoration, rendering, and prompts |
| [`ripht-cli`](crates/ripht-cli/README.md) | The `ripht` executable |

| Feature | Enables |
|---|---|
| `app`, `ast`, `env`, `run`, `runtime` | Defaults for discovery, source indexing, environment, execution, and runtime records |
| `serve` | HTTP serving with a PHP worker pool |
| `native-functions` | Registering Rust functions callable from PHP. Keep `app` enabled for `App::function`. |
| `extension` | `EngineExtension` and `ExtensionSet` |
| `build`, `build-contract`, `runtime-bundle` | Build recipes and store, prefix contract, and loading verified PHP builds |
| `process`, `terminal`, `watch` | Process events, raw terminal input, and file watching |
| `full` | The public feature set on macOS and Linux |

`run` links PHP. The defaults, `serve`, and `native-functions` enable it. For more programs to run from a checkout, see [`crates/ripht/examples`](crates/ripht/examples).

## Platform

- Rust 1.96 or later.
- Release binaries target macOS arm64 and Linux x86_64 with glibc. `serve`, `build`, and `runtime-bundle` require macOS or Linux.
- Windows awaits native release proof. Building on Windows requires MSVC with `+crt-static` and a staged link plan.
- Ripht requires non-ZTS PHP. The PHP floors are 8.4.28, 8.5.13, and 8.6.0 for their respective branches.

## Status and license

Ripht 0.4.0-beta.1 is a beta. Pre-1.0 releases can change the public API.

`ripht` and `ripht-host` are `MIT AND PHP-3.01`. `ripht-php-sapi` is `MIT AND PostgreSQL AND PHP-3.01` (the PostgreSQL terms are in its vendored [`ps_title.c`](crates/ripht-php-sapi/csrc/vendor/php-8.5/ps_title.c)). See [LICENSE](LICENSE), [LICENSE-PHP](LICENSE-PHP), and the crate manifests.
