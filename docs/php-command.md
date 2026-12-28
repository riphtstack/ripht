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

`php -S` resolves files, runs a router script and logs the way PHP's built-in server does; on macOS and Linux, Ripht's tests compare it against stock PHP. Unlike PHP's server, it doesn't start with a `-d` value PHP can't read. `PHP_SAPI` reports `cli` under it, not `cli-server`.

`ripht run` takes the same arguments as `php`, so `ripht run -r …` works when `php` isn't linked. On macOS and Linux, `php` and `ripht run` pick their PHP build from `RIPHT_PHP_BUILD`, then the project's `ripht use` selection, then your global default; a server executable you built keeps the PHP it was built with.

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

On macOS and Linux, `ripht_process_run` starts a PHP child process only when `--child-entry <CLASS::METHOD>` is passed to `ripht run`, `ripht serve`, or `ripht doctor`. Without the flag, no child boot is attached and `ripht_process_run` answers `child_boot_unavailable`.

Define a static entry method reachable through the project's `vendor/autoload.php`:

```php
<?php

declare(strict_types=1);

namespace App;

final class ChildTask
{
    public static function run(): void
    {
        $handle = getenv('RIPHT_CHILD_HANDLE');
        // Open $handle to exchange framed messages with the parent script.
    }
}
```

Run the parent script with the entry class and method:

```sh
ripht run --child-entry 'App\ChildTask::run' parent.php
```

Inside the child, `RIPHT_CHILD_HANDLE` names the IPC descriptor for talking back to the parent. In the parent, `ripht_process_run` returns the child's handle so both processes can exchange messages and wait for exit.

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

Every command takes `--help`, and most take `--json` for scripts. On Windows, `ripht app`, `build`, `builds`, `add`, `remove`, `clean` and `spc` aren't available ([Limits](limits.md)).
