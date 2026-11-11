# ripht-cli

The installed `ripht` command for PHP applications. This crate ships only the binary; the Rust API behind it is the [`ripht`](https://docs.rs/ripht) crate.

| Command | What it does |
| --- | --- |
| `ripht run` | Run PHP code or a PHP script, with php-cli's options (`-r`, `-d`, `-a`, …), or php's development server (`-S`) |
| `ripht serve` | Serve a PHP application |
| `ripht runtime` | Manage the installed PHP runtimes (`list`, `install`, `build`, `use`, `show`, `gc`, `link-php`) |
| `ripht ext` | Inspect the extensions selected by a runtime bundle |
| `ripht doctor` | Validate the runtime bundle and the application's Composer platform |

Run under the name `php` (`ripht runtime link-php DIR` makes `DIR/php`), it takes php-cli's arguments directly, so `php -v` and `php script.php` behave as php-cli does.

`ripht run -S ADDR [-t ROOT] [ROUTER]` is php's development server on the Ripht host: it resolves requests as `php -S` does, runs `ROUTER` first when given, honors `PHP_CLI_SERVER_WORKERS`, and logs in php's format. `PHP_SAPI` is `cli`, not `cli-server`, and `-S` runs on macOS and Linux only.

`ripht run` is proven on macOS arm64 and Linux glibc x86_64; Windows is unproven on native hardware in this release. `serve`, `ext`, `doctor`, and `runtime` run a static-php-cli runtime generation, which exists on macOS and Linux only; elsewhere they refuse with the `unsupported_platform` error.

## Install

Release tarballs for macOS arm64 and Linux glibc x86_64 hold `bin/ripht`, `bin/php -> ripht`, and the notices of everything linked into it.

`cargo install ripht-cli --version =0.3.0-beta.1` builds against a static PHP prefix you provide: set `RIPHT_PHP_SAPI_PREFIX` to it, as the [`ripht-php-sapi`](https://docs.rs/ripht-php-sapi) README describes.

## Features

| Feature | Default | Effect |
| --- | --- | --- |
| `console` | yes | Registers the `"console"` duplex endpoint, so PHP under `ripht run` opens a [`ripht-console`](https://docs.rs/ripht-console) terminal session |
| `test-support` | no | Test-only, for this crate's own tests: builds the `ripht-cli-test-worker` binary and adds a hidden `ripht runtime build --provider-pin` that replaces the reviewed provider pin. Never enable it in an installed `ripht` |

## Requirements

Rust 1.96 or newer to build. MIT licensed (see `LICENSE`).
