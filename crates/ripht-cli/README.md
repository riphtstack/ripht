# ripht-cli

The installed `ripht` command for PHP applications.

| Command | What it does |
| --- | --- |
| `ripht run` | Run PHP code or a PHP script, with php-cli's options (`-r`, `-d`, `-S`, `-a`, …) |
| `ripht serve` | Serve a PHP application |
| `ripht runtime` | Manage the installed PHP runtimes (`list`, `install`, `build`, `use`, `show`, `gc`, `link-php`) |
| `ripht ext` | Inspect the extensions selected by a runtime bundle |
| `ripht doctor` | Validate the runtime bundle and the application's Composer platform |

Run under the name `php` (`ripht runtime link-php DIR` makes `DIR/php`), it takes php-cli's arguments directly, so `php -v` and `php script.php` behave as php-cli does.

`ripht run` works on every platform. `serve`, `ext`, `doctor`, and `runtime` run a static-php-cli runtime generation, which exists on macOS and Linux only; elsewhere they refuse with the `unsupported_platform` error.

## Install

Release tarballs for macOS arm64 and Linux glibc x86_64 hold `bin/ripht`, `bin/php -> ripht`, and the notices of everything linked into it.

`cargo install ripht-cli --version =0.3.0-beta.1` builds against a static PHP prefix you provide: set `RIPHT_PHP_SAPI_PREFIX` to it, as the [`ripht-php-sapi`](https://docs.rs/ripht-php-sapi) README describes.

## Requirements

Rust 1.96 or newer to build. MIT licensed (see `LICENSE`).
