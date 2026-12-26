# ripht-cli

The installed `ripht` command for PHP applications. This crate ships only the binary; the Rust API behind it is the [`ripht`](https://docs.rs/ripht) crate, and the [guides](https://github.com/riphtstack/ripht/blob/main/docs/php-command.md) cover the command in depth.

| Command | What it does |
| --- | --- |
| `ripht run` | Run PHP code or a PHP script, with php-cli's options (`-r`, `-d`, `-a`, …), or php's development server (`-S`) |
| `ripht serve` | Serve a PHP application |
| `ripht use` | Show or select the PHP build for this project |
| `ripht builds`, `add`, `remove`, `clean` | List, install, remove and clean up PHP builds |
| `ripht setup` | Set up the `php` command |
| `ripht build`, `spc` | Build a PHP build with your extensions through static-php-cli |
| `ripht app` | Pack or unpack a PHP application bundle |
| `ripht ext` | List or check the PHP extensions in the selected build |
| `ripht doctor` | Check that the app's PHP build meets its Composer requirements |

Run under the name `php` (`ripht setup` links one on macOS and Linux, `install.ps1` on Windows), it takes php-cli's arguments directly, so `php -v` and `php script.php` behave as php-cli does.

`ripht run -S ADDR [-t ROOT] [ROUTER]` is php's development server on the Ripht host: it resolves requests as `php -S` does, runs `ROUTER` first when given, honors `PHP_CLI_SERVER_WORKERS`, and logs in php's format. `PHP_SAPI` is `cli`, not `cli-server`.

Release builds target macOS and Linux glibc, each on arm64 and x86_64, and Windows x86_64. On Windows, `ripht app`, `build`, `builds`, `add`, `remove`, `clean` and `spc` refuse with the `unsupported_platform` error.

## Install

Release tarballs for macOS and Linux hold `bin/ripht`, `bin/php -> ripht`, the PHP build `ripht serve` runs in `runtime/`, and the notices of everything linked into it. The Windows zips hold `bin/ripht.exe`, the same `runtime/`, and the notices; `install.ps1` installs that build with `ripht setup --from` and hard-links `php.exe` to `ripht.exe`.

`cargo install ripht-cli --version =0.4.0-beta.9` builds against a static PHP prefix you provide: set `RIPHT_PHP_SAPI_PREFIX` to it, as the [`ripht-php-sapi`](https://docs.rs/ripht-php-sapi) README describes.

## Features

| Feature | Default | Effect |
| --- | --- | --- |
| `console` | yes | Registers the `"console"` duplex endpoint, so PHP under `ripht run` opens a [`ripht-console`](https://docs.rs/ripht-console) terminal session |
| `test-support` | no | Test-only, for this crate's own tests: builds the test worker binaries. Never enable it in an installed `ripht` |

## Requirements

Rust 1.96 or newer to build. MIT licensed (see `LICENSE`).
