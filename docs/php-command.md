# Ripht as your `php`

The `ripht` CLI carries PHP, so it can be your `php` command too: scripts, `php -r`, the development server and your app's console. It carries [Composer](#run-composer) as well. On macOS and Linux, inside a project, it runs the PHP build `ripht use` selected for it; on Windows, `php` and `ripht run` run the PHP built into `ripht.exe` ([Limits](limits.md)).

## Put it on your PATH

On macOS and Linux, the installer already ran `ripht setup`, which links `php` to `ripht` in `~/.ripht/bin` (or `$RIPHT_HOME/bin`) and leaves a `php` that's already there alone. Its `export` line puts that directory first on your `PATH`. On Windows, `install.ps1` puts `php.exe` beside `ripht.exe` in `%USERPROFILE%\.ripht\bin` (or `%RIPHT_HOME%\bin`). Check which `php` your shell finds:

```sh
command -v php
php -r 'echo PHP_SAPI, " ", PHP_VERSION, "\n";'
```

```text
/Users/you/.ripht/bin/php
cli 8.5.14
```

## Use it like `php`

Scripts, one-liners and the development server take the arguments you already know:

```sh
echo Rust | php hello/bin/console --loud
php -S 127.0.0.1:8000 -t hello/public
```

```text
HELLO, RUST
[Sun Dec 13 04:27:34 2026] PHP 8.5.14 Development Server (http://127.0.0.1:8000) started
```

`php -S` resolves files and runs a router script the way PHP's built-in server does, and logs each request in the same format, without `php`'s `Accepted`, `Closing` and reason text; on macOS and Linux, Ripht's tests compare it against stock PHP. For a script in a linked directory, `SCRIPT_FILENAME` is the resolved path, where `php` gives the link's path. A raw `<` in a URL is refused. Unlike PHP's server, it doesn't start with a `-d` value PHP can't read. `PHP_SAPI` reports `cli` under it, not `cli-server`. It prints no PHP messages of a page whose client has left. Closing its terminal stops it, as it stops `php`; under `nohup` it keeps running.

`ripht run` takes the same arguments as `php`, so `ripht run -r …` works when `php` isn't linked. On macOS and Linux, `php` and `ripht run` pick their PHP build from `RIPHT_PHP_BUILD`, then the project's `ripht use` selection, then your global default; a server executable you built keeps the PHP it was built with. In a Composer script, `php` stays on the PHP that runs Composer.

`-d` takes names made of ASCII letters, digits, `_`, `.` and `-`: `-d ' foo=1'`, `-d 'memory_limit = 32M'`, `-d 'foo[]=1'` and `-d ''` end with status 1. `PHP_BINARY` is the `php` beside `ripht`, or `ripht` itself when there is none.

## Run Composer

Ripht carries [Composer](https://getcomposer.org), so there is nothing else to install. `ripht composer` hands its arguments to Composer and ends with Composer's exit code:

```sh
ripht composer --working-dir=hello install
```

On macOS and Linux, Composer runs on the PHP build that `ripht run` uses in the directory you are in, whatever `--working-dir` says. To name another `ripht.toml`, put `--config` before `composer`: `ripht --config hello/ripht.toml composer install`. On Windows, Composer runs on the PHP inside `ripht.exe`. The project's scripts and the commands in `vendor/bin` stay on the PHP that runs Composer, and so do the `php` and `composer` they call.

Composer uses its own settings, cache and `auth.json`, so what you set up for another Composer applies here too. It needs `HOME` (`APPDATA` on Windows) or `COMPOSER_HOME`.

`ripht composer self-update` ends with an error, because a newer Composer comes with a newer Ripht.

On macOS and Linux, Composer runs `sudo -K` when it starts, which ends a cached `sudo` login. `COMPOSER_ALLOW_SUPERUSER=1` avoids it, and for root it also lets a project's plugins run.

## How Ripht checks an app

`ripht serve`, `ripht doctor` and `ripht ext check` compare the PHP version and the extensions that the app's `composer.lock` requires with the selected PHP build. Composer does the comparing, and Ripht takes the first of these:

1. the Composer that `--composer PATH` names
2. `composer.phar` in the app's directory
3. the Composer that Ripht carries

A `composer` on your `PATH` is not used.

The check trusts two of the app's files: `composer.phar`, which runs when the app has one, and `ripht.toml`, which can name a directory of PHP builds with `[build] store`. Read both before you check an app you don't trust. Nothing else of the app runs during the check, neither Composer plugins nor scripts. `ripht doctor` then sends the app a test request, and `ripht serve` serves it.

## Trace a script

Trace options go before the script. Traces print to **stderr** (up to 200 displayed calls), leaving script **stdout** and exit status unchanged:

```sh
ripht run --trace=greet --trace='json_*' hello/public/index.php
```

```text
{"hello":"world"}

--- Function trace (2 selected calls) ---
#0 [fiber 1, root] greet (26958 ns)
  #1 [fiber 1, parent #0] json_encode (17542 ns)
```

Pattern matching is case-sensitive prefix matching ending in `*`: `PDO*` captures both `PDO` and `PDOStatement`, and `--trace-exclude` removes matching functions (excludes win over includes). See [Seeing what PHP did](observing.md) for the full pattern table, a multi-fiber nested example, and runnable Rust examples.

## Run PHP child processes

`ripht_process_run` starts a PHP child process only when `--child-entry <CLASS::METHOD>` is passed to `ripht run`, `ripht serve`, or `ripht doctor`. Without the flag, `ripht_process_run` returns `child_boot_unavailable`. Put `--child-entry` before the script; after it, the option belongs to the script.

Define a static entry method reachable through the project's `vendor/autoload.php`:

```php
<?php

declare(strict_types=1);

namespace App;

final class ChildTask
{
    public static function run(): void
    {
        $handle = (int) getenv('RIPHT_CHILD_HANDLE');
        $task = ripht_fd_read($handle, 65536)['data'];
        ripht_fd_write($handle, strtoupper($task));
    }
}
```

Run the parent script with the entry class and method:

```sh
ripht run --child-entry 'App\ChildTask::run' parent.php
```

Inside the child, `RIPHT_CHILD_HANDLE` holds the handle for talking back to the parent. In the parent, `ripht_process_run` returns the `handle` to write the task to and read the child's result from, and the `pid` that `ripht_process_reap` waits for.

PHP children start in the app's root; under `ripht run`, in the directory you ran the command from. `ripht run` sets no limit on PHP children. `ripht serve` and `ripht run -S` allow 8 per worker, and past that `ripht_process_run` returns `child_capacity`. On Windows, a PHP child ends when the process that started it ends. Programs the child started keep running under `ripht run` and end with the worker under `ripht serve`.

A child that a served request starts leaves `SIGINT` and `SIGTERM` to the server, so `posix_kill($pid, SIGTERM)` does not end it; use `ripht_process_kill($pid)`. Such a signal still cuts a wait in the child short: `usleep()` returns early and `stream_select()` returns `false`.

## Parse `php`'s command line from Rust

A Rust tool can accept `php`'s arguments and act on them. `ripht::command::Command::parse` reads arguments the way `php`'s CLI does, for the modes Ripht's tests cover: `-r`, `-d`, `-n`, `-c`, `-S`, `-B`/`-R`/`-F`/`-E` and the reflection flags. To run a script or `-r` code from your own Rust tool, parse, then `prepare()` the command and execute it. `-S` parses but doesn't prepare; the development server is `ripht::advanced::serve::DevelopmentServer`.

## Composer in your own program

With the `composer` feature, your program runs Composer on the PHP it carries. The machine needs neither PHP nor Composer:

```sh
cargo add ripht --features composer
```

```rust,no_run
use std::io;
use std::process::ExitCode;

use ripht::command::run_if_named_php;
use ripht::composer::Composer;

fn main() -> io::Result<ExitCode> {
    if let Some(code) = run_if_named_php() {
        return Ok(code);
    }

    let composer = Composer::in_dir("/var/lib/hello/composer")?;
    let status = composer
        .command()
        .args(["install", "--no-dev"])
        .current_dir("hello")
        .status()?;
    println!("Composer ended with {status}");
    Ok(ExitCode::SUCCESS)
}
```

- **Call `run_if_named_php` first in `main`.** Composer and a project's scripts start PHP again, and the `php` they find is your program under that name. Without the call, `in_dir` returns an error there. Scripts run on plain PHP, without the Rust functions and classes your program registers.
- **Name a directory that only its owner can write.** `in_dir` puts `composer.phar` (4 MB) and a `php` that starts your program there, and anyone who can change them changes what your program starts. It can be read-only after the first `in_dir` of each version of your program. On Windows, each new version leaves the one before it there as `php.exe`; delete the directory when nothing runs from it.
- **Add to the command that `command()` returns, and take nothing away.** It is a `std::process::Command`, so you can set its directory, its output and more variables. If its own arguments, `arg0` or environment are missing, your program can start itself instead of PHP, again and again. `composer.php()` returns such a command for a PHP script of yours.
- **Set `COMPOSER_HOME` on the command in a system service**, which often has no `HOME`.
- **In a program that also serves, run Composer after `dispatch_with`.** The code before it [runs again](serving.md#code-before-run-runs-again) in the workers' process.
- **Keep your program out of the project's Composer scripts.** If a script starts your program and your program runs Composer again, `in_dir` returns an error once ten runs are open inside each other.
- **In a test, start your program as a process.** An ordinary `#[test]` runs in a test program, which has no `php` to give Composer.
- **Ship [`LICENSES.txt`](https://github.com/riphtstack/ripht/blob/main/crates/ripht-composer/LICENSES.txt)** of `ripht-composer` with your program. It has the licenses of everything in `composer.phar`.

The [`composer_program` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/composer_program.rs) is a program that hands its arguments to Composer.

## Common commands

| To | Run |
|---|---|
| Run a PHP script | `ripht run hello/public/index.php` |
| Install an app's packages | `ripht composer install` |
| Serve a Composer app | `ripht serve hello`, after `ripht composer --working-dir=hello update` writes its lock file |
| Choose PHP for this project | `ripht use 8.5` |
| List, add or remove PHP builds | `ripht builds` · `ripht add PATH` · `ripht remove NAME` · `ripht clean` |
| Build PHP with your extensions | `ripht build craft.yml --spc DIR --use` |
| Add a `php` command (macOS and Linux) | `ripht setup` |
| Check the app against the PHP build | `ripht doctor hello` · `ripht ext check hello`, after the same lock file exists |
| Pack or unpack an app bundle | `ripht app pack --output FILE APP` · `ripht app unpack --cache DIR FILE` |
| List the PHP extensions in the selected build | `ripht ext list` |
| Run an installed static-php-cli 3.x | `ripht spc …` |

In a project, `ripht use 8.5 --build-store DIR` pins the version and leaves DIR out of `ripht.toml`. Repeat `--build-store DIR` in later commands, or set `RIPHT_BUILD_STORE`, which `ripht run` needs. `ripht clean` also deletes damaged builds that were replaced and the downloads of other Ripht versions.

Every command takes `--help`, and most take `--json` for scripts. Set `RIPHT_DEBUG=1` to see the technical cause of an error. On Windows, `ripht app`, `build`, `builds`, `add`, `remove`, `clean` and `spc` aren't available ([Limits](limits.md)).
