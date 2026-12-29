# ripht-cli

[![Crates.io](https://img.shields.io/crates/v/ripht-cli)](https://crates.io/crates/ripht-cli)
[![Status: Beta](https://img.shields.io/badge/status-beta-orange)](https://github.com/riphtstack/ripht)

**Run PHP scripts, switch PHP 8.4/8.5/8.6 builds on demand, trace slow calls, and serve Composer apps on a worker pool—with zero Rust and no system PHP install.**

This crate ships the `ripht` (and drop-in `php`) binary. Embedding PHP in Rust code? Start at the main [`ripht`](https://github.com/riphtstack/ripht) repository.

> Ripht is in **beta** (pre-1.0). Commands and flags may evolve before 1.0.

---

## Install

Each release installer sets up `ripht` and a drop-in `php` in `~/.ripht/bin`, plus a default static PHP 8.5 build under `~/.ripht`.

**macOS & Linux**

```sh
curl -fsSL https://github.com/riphtstack/ripht/releases/latest/download/install.sh | sh
```

**Windows (PowerShell)**

```powershell
irm https://github.com/riphtstack/ripht/releases/latest/download/install.ps1 | iex
```

**Building from source:** Once Ripht's managed PHP is installed (or with `RIPHT_PHP_SAPI_PREFIX` pointing to your own static PHP build), install via Cargo:

```sh
cargo install ripht-cli --version '>=0.4.0-beta.0'
```

On Windows, first run `ripht use 8.5 --global` and set `$env:RUSTFLAGS = '-C target-feature=+crt-static'`.

---

## Four things you can do right now

### 1. Run standalone PHP scripts or the dev server (no Composer needed)

`ripht run` and the linked `php` command accept familiar PHP CLI flags (`-r`, `-d`, `-a`, `-S`):

```sh
ripht run script.php
php -r 'echo PHP_SAPI, " ", PHP_VERSION, "\n";'
php -S 127.0.0.1:8000 -t public
```

```text
cli 8.5.14
[Sun Dec 13 04:27:34 2026] PHP 8.5.14 Development Server (http://127.0.0.1:8000) started
```

### 2. Switch PHP versions and check extensions

`ripht use` downloads the prebuilt static PHP runtime on first use, pins it in `ripht.toml`, and configures Cargo to link it automatically.

```sh
ripht use 8.6          # switches this project to PHP 8.6
ripht ext list         # prints built-in extensions (curl, gd, intl, pdo_mysql, redis, ...)
ripht doctor ./app     # checks your app's locked Composer requirements against this build
```

On Windows, `ripht use` selects the PHP that Cargo links; `ripht run`, `php`, `ripht composer` and `ripht serve` use the version built into `ripht.exe`.

### 3. Serve a Composer app on a PHP worker pool

No nginx, no Apache, no PHP-FPM daemon to configure, and no Composer to install:

```sh
ripht composer --working-dir=app install   # installs the app's packages and writes composer.lock
ripht serve ./app
```

Listens on `http://127.0.0.1:8747`, serves static files (including `.br`, `.gz`, and `.zst` variants), and routes requests across isolated PHP workers with shared OPcache. The app needs a `composer.lock`.

### 4. Trace slow PHP calls straight from the terminal

Pass `--trace` and `--trace-exclude` patterns before your script to see a nested, per-fiber call tree on **stderr** (up to 200 displayed calls) while **stdout** and exit status stay untouched—with zero extensions to install:

```sh
ripht run --trace='Acme\TraceDemo\*' --trace='PDO*' --trace='json_encode' --trace-exclude='Acme\TraceDemo\Internal\*' report.php
```

```text
--- Function trace (20 selected calls) ---
...
#7 [fiber 1, root] Acme\TraceDemo\Checkout::submit (32542 ns)
  #8 [fiber 1, parent #7] Acme\TraceDemo\Pricing::quote (22041 ns)
    #9 [fiber 1, parent #8] PDO::prepare (6292 ns)
    #10 [fiber 1, parent #8] PDOStatement::execute (4875 ns)
    #11 [fiber 1, parent #8] PDOStatement::fetch (2209 ns)
  #12 [fiber 1, parent #7] json_encode (2625 ns)
#13 [fiber 2, root] Acme\TraceDemo\LineItem::__construct (250 ns)
#14 [fiber 2, root] Acme\TraceDemo\Checkout::submit (8209 ns)
```

`PDO*` matches both `PDO` and `PDOStatement` (use `--trace-exclude` to skip noisy helpers; excludes win over includes). See [Seeing what PHP did →](https://github.com/riphtstack/ripht/blob/main/docs/observing.md).

---

## Custom PHP builds & app bundles

- **Compile PHP with your own extensions:** `ripht build craft.yml --spc /path/to/static-php-cli --use` builds a reproducible static PHP runtime and selects it for your project.
- **Pack an app directory into one archive:** `ripht app pack --output app.bundle ./app` and `ripht app unpack --cache DIR app.bundle`.

---

## Command reference

| Command | What it does |
| --- | --- |
| `ripht run` | Run PHP code or scripts (`-r`, `-d`, `-a`), trace calls (`--trace`), start PHP children (`--child-entry`), or start the dev server (`-S`) |
| `ripht composer` | Run the Composer that Ripht carries, on the selected PHP build |
| `ripht serve` | Serve a Composer app on a PHP worker pool (optional `--child-entry`) |
| `ripht use` | Show or select the PHP build (`8.4`, `8.5`, `8.6`, or exact version) |
| `ripht doctor` | Verify the selected PHP build matches an app's Composer lock file |
| `ripht ext` | List built-in PHP extensions or check them against an app |
| `ripht setup` | Configure the drop-in `php` link (macOS/Linux) or install an unpacked release (`--from DIR`) |
| `ripht builds`, `add`, `remove`, `clean` | Manage installed PHP builds in the local store |
| `ripht build`, `spc` | Build a custom static PHP runtime via `static-php-cli` |
| `ripht app` | Pack or unpack deterministic PHP app bundles |

Every command supports `--help`, and most support `--json` for scripting. Full walkthrough: [Ripht as your `php` →](https://github.com/riphtstack/ripht/blob/main/docs/php-command.md).

---

## Platform, features & license

- **Targets:** macOS and Linux (glibc) on arm64 and x86_64, and Windows x86_64. On Windows, `php.exe`, `ripht run`, `ripht composer` and `ripht serve` use the PHP built into `ripht.exe`; `ripht app`, `build`, `builds`, `add`, `remove`, `clean`, and `spc` are macOS/Linux only.
- **Features:** `composer` (default) adds `ripht composer` and the Composer that checks an app; without it, pass `--composer PATH` or keep a `composer.phar` in the app. `console` (default) registers the `"console"` duplex endpoint for PHP scripts under `ripht run` (`ripht_duplex_open('console')`). While a `pcntl_fork` child holds a copy of the console, `ripht_fd_close` does not end it: the console ends with that child or with the process, whichever comes first. Ctrl-Z with an open console leaves the terminal as the console set it. `test-support` is internal to this crate's tests.
- **Requirements:** Rust 1.96+ to build from source. MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)).
