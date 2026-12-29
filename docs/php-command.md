# Ripht as your `php`

The `ripht` CLI carries PHP, so it can be your `php` command too: scripts, `php -r`, the development server and your app's console. On macOS and Linux, inside a project, it runs the PHP build `ripht use` selected for it; on Windows, `php` and `ripht run` run the PHP built into `ripht.exe` ([Limits](limits.md)).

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

`ripht run` takes the same arguments as `php`, so `ripht run -r …` works when `php` isn't linked. On macOS and Linux, `php` and `ripht run` pick their PHP build from `RIPHT_PHP_BUILD`, then the project's `ripht use` selection, then your global default; a server executable you built keeps the PHP it was built with.

`-d` takes names made of ASCII letters, digits, `_`, `.` and `-`: `-d ' foo=1'`, `-d 'memory_limit = 32M'`, `-d 'foo[]=1'` and `-d ''` end with status 1. `PHP_BINARY` is the `php` beside `ripht`, or `ripht` itself when there is none.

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

## Common commands

| To | Run |
|---|---|
| Run a PHP script | `ripht run hello/public/index.php` |
| Serve a Composer app | `ripht serve hello`, after `composer --working-dir=hello update` writes its lock file |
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
