# Changelog

## [Unreleased]

### Added

- `ripht run`, `ripht serve`, and `ripht doctor` accept
  `--child-entry <CLASS::METHOD>` to enable `ripht_process_run` children using
  the project's `vendor/autoload.php`. Without the flag, no child boot is
  attached and `ripht_process_run` answers `child_boot_unavailable`. Invalid
  entry names and missing autoload files are refused before PHP or workers
  start.

### Changed

- **Breaking:** No PHP child starts without `--child-entry <CLASS::METHOD>`
  (scripts that relied on `\Ripht\Runtime\ForkChild` now receive
  `child_boot_unavailable`). Child processes receive their IPC descriptor via
  `RIPHT_CHILD_HANDLE`; refusal codes are `child_entry_unwired`,
  `child_boot_unavailable`, `child_ini_unavailable`, `child_ini_too_large`, and
  `child_preamble_too_large`.
- **Breaking:** `schema_version` bumped from `2` to `3`.
- **Breaking:** CLI flags renamed:
  - `--runtime-store` -> `--build-store`
  - `--document-root` -> `--public`
  - `--entry-script` -> `--front-controller` (relative to the application root,
    for example `public/index.php`; a bare value like `index.php` is refused
    when the public directory is `public`)
  - `--addr` -> `--address`
  - `--composer-bin` -> `--composer`
  - `ripht ext check --app <APP>` -> `ripht ext check [APP]` (positional)
- **Breaking:** `RIPHT_RUNTIME_STORE` -> `RIPHT_BUILD_STORE` and `[runtime]
  store` -> `[build] store`.
- **Breaking:** CLI JSON report and log field renames:
  - stored-build `generation` -> `build_id` (`stored_builds[].id` -> `build_id`)
  - `ripht builds --json`: `generations` -> `stored_builds`
  - `ripht clean --json`: `retired` -> `removed`
  - `ripht doctor --json`: `runtime` -> `profile`
  - error `phase`: `"runtime"` -> `"build"`
  - `ripht::server` log events: `elapsed_ms` -> `duration_ms`, `slot` -> `slot_id`,
    and `"cancelling"` / `"cancelled"` -> `"canceling"` / `"canceled"`.
- **Breaking:** CLI and library error codes renamed from `runtime_*` to
  `build_*`: `runtime_load_failed` -> `build_load_failed`,
  `runtime_store_unavailable` -> `build_store_unavailable`,
  `global_runtime_store_conflict` -> `global_build_store_conflict`,
  `runtime_not_found` -> `build_not_found`, `runtime_identity_mismatch` ->
  `build_identity_mismatch`, `runtime_invalid` -> `build_invalid`,
  `runtime_not_ready` -> `build_not_ready`, `runtime_tree_invalid` ->
  `build_tree_invalid`, `runtime_build_failed` -> `build_failed`,
  `runtime_file_unavailable` -> `build_file_unavailable`,
  `runtime_manifest_invalid` -> `build_manifest_invalid`,
  `runtime_licenses_invalid` -> `build_licenses_invalid`,
  `runtime_link_plan_invalid` -> `build_link_plan_invalid`,
  `runtime_built_by_older_ripht` -> `build_from_older_ripht`,
  `runtime_built_by_newer_ripht` -> `build_from_newer_ripht`,
  `runtime_artifact_invalid` -> `build_artifact_invalid`,
  `runtime_lease_failed` -> `build_lease_failed`, `runtime_changed` ->
  `build_changed`, `runtime_target_mismatch` -> `build_target_mismatch`,
  `runtime_host_unsupported` -> `build_host_unsupported`,
  `runtime_php_unsupported` -> `build_php_unsupported`, `runtime_worker_failed`
  -> `build_worker_failed`; and `php_build_cancelled` -> `php_build_canceled`.
- `ripht clean` stdout text says `"would remove"`, `"removed"`, and `"nothing
  to clean"`.
- CLI help and diagnostics say `static-php-cli` instead of `StaticPHP`, and the
  invalid log-filter hint cites `--log-level or RUST_LOG`.
- `ripht use` and build installs wait for a running install to finish;
  `ripht clean` fails immediately with `store_busy` (`"Another Ripht command is
  changing your PHP builds. Try again when it finishes."`).
- `ripht clean` reports PHP links it cannot remove (`not_removed` with `detail`
  in JSON, `leftover <name>: not removed: <reason>` in text) and continues
  cleaning remaining entries.
- `ripht serve` and `ripht run` inherit the HTTP, PHP engine, app configuration,
  and process fixes from `ripht-host`, `ripht-php-sapi`, and `ripht-app`
  (including `output_buffering` in `ripht run`, per-request script working
  directories, `PHP_AUTH_*`, raw header bytes, `/.well-known/` static serving,
  request-body budgets and timeouts, and status `499` access logging for early
  disconnects).

### Fixed

- `ripht use` waits up to 30 seconds for a new PHP build's first start, since
  macOS checks a new program before it runs.
- Pressing Ctrl-C ends `ripht build` while it waits for another install or
  selects with `--use`.
- An interrupted build-store transaction names its directory and the `rm -r`
  command that removes it.
- `ripht build` shows Git's error message on an unreadable `static-php-cli`
  checkout and preserves build flags in its suggested recovery command.
- License ingestion errors name the library that failed.

### Removed

- The `provider_output_invalid`, `config_scripts_conflict`, and
  `config_path_not_portable` error codes. `ripht build` reports a failed PHP
  build as `php_build_failed`.
- **Breaking:** `serve_address_invalid` error code; invalid `--address` /
  `[serve] address` values now report `config_value_invalid`.

## [0.4.0-beta.13] - 2026-12-28

### Changed

- `ripht serve` refuses to start when PHP can't read a value in `[php.ini]` or
  `-d`, and names the directive and where it was set. `ripht run -S` does the
  same for `-d`. Previously, PHP dropped every setting after it and started
  anyway. `ripht run -d` still prints PHP's error and runs the script, as
  `php -d` does.
- `ripht serve -d` puts a value such as `/logs/a~1` in quotes, as `php -d` does.

### Security

- `ripht serve` runs a PHP file whatever the letter case of its extension.
  Previously, `/legacy.PHP` answered with the PHP source on macOS, Linux and
  Windows, and `/index.PHP` on macOS and Windows.
- `ripht serve` answers 403 for a symlink to a hidden file such as `.env`, and on
  Windows for its short name, `/ENV~1`. Previously, both answered with the
  content.
- On Windows, `ripht run -S` treats `/index.php::$DATA` as a missing file.
  Previously, it answered with the PHP source.

## [0.4.0-beta.12] - 2026-12-27

### Fixed

- `ripht serve` logs each finished request (`ripht::access`), and with `--trace`
  or `[serve.trace]` the request's call tree (`ripht::trace`) just before it. It
  logged neither. `--log-level info,ripht::access=off` turns the request lines
  off.

## [0.4.0-beta.11] - 2026-12-27

### Fixed

- `ripht run -d` keeps a path such as `/logs/a~1` whole, as `php -d` does. PHP
  used to cut it at the `~` and drop every directive after it.
- On Windows, `--document-root` and `--entry-script` accept `\`, as in
  `.\public\`, which PowerShell's tab completion writes. `ripht serve` and
  `ripht doctor` used to refuse it.
- On Windows, `ripht serve` runs an application on a network share
  (`\\server\share`). Every request used to fail to open its script.
- On Windows, the Composer check runs a `composer.bat` for an application on a
  network share. It used to look for `composer.json` in `C:\Windows`.
- The Composer check no longer runs `git`, `hg`, `fossil` and `svn` to guess the
  application's own version. On one Windows machine it takes 0.2 s where it took
  1.9 s.
- On Windows, `ripht serve --entry-script start.php` works. It used to stop with
  "Check the PHP entry script."
- On Windows, PHP under `ripht serve` opens relative paths, and `getcwd()`
  returns `C:\app`. The working directory used to be a `\\?\C:\app` path, and
  most of PHP's file functions refuse those.

## [0.4.0-beta.10] - 2026-12-26

### Fixed
- On Windows, `ripht serve`, `ripht doctor` and `ripht ext check` find Composer
  as its Windows installer sets it up, and run a `composer.phar` from the
  application or `--composer-bin`.
- The Composer check compares the application with the PHP build Ripht serves
  when `composer` on `PATH` or `--composer-bin` is an executable PHAR. It used
  the `php` on `PATH`. A PHP build without the `phar` extension still does.
- On Windows, errors about a missing, unusable or mismatched PHP build name
  `ripht setup --from <release-dir>`, and a command Windows doesn't have points
  to the release zip.
- `ripht setup` installs the release's PHP build again when the files of the one
  it installed before are gone. It used to stop with "The requested PHP build
  is missing."

### Changed
- On Windows, `ripht setup --from <release-dir>` makes the build named for the
  release's PHP version the default, so `ripht serve` works after installing a
  release with another PHP version.
- On Windows, closing the console window under `ripht serve` gives the requests
  in flight 3 seconds to finish before the server stops.

## [0.4.0-beta.9] - 2026-12-26

### Added
- On Windows, `ripht serve` and `ripht doctor` run the selected PHP build's
  workers, and `ripht ext` reads its extensions. Under `ripht serve`, Ctrl-C and
  Ctrl-Break drain, a second one stops at once, and closing the console stops
  the server.
- On Windows, `ripht run -S` serves PHP's built-in development server, and each
  running server keeps its own OPcache.
- On Windows, `ripht setup --from <release-dir>` installs the release's PHP
  build into `<RIPHT_HOME>\runtimes` and makes it the default when none is
  set. It makes no links, refuses `--bin`, and running it again reports the
  build already installed. `ripht use` and Cargo keep using
  `<RIPHT_HOME>\builds`. With no PHP build ready, `ripht serve`, `doctor` and
  `ext` name this command.
- On Windows, `ripht doctor` shows where the served build lives, and compares
  it with Cargo's build by PHP version.

## [0.4.0-beta.8] - 2026-12-26

### Added
- `ripht use <version>` on Windows downloads Ripht's Windows PHP build, pins it
  in the project's `ripht.toml`, and in a Cargo workspace writes
  `RIPHT_PHP_PROJECT` and `-C target-feature=+crt-static` into its
  `.cargo/config.toml`, so
  `cargo build` links it with no environment variables. `--global` sets the
  default for projects that pin no build, and a bare `ripht use` reports the
  build Ripht selects. `ripht run` keeps the PHP built into `ripht.exe`.

### Fixed
- On Linux, a `ripht serve` request that blocks SIGTERM, SIGINT or another
  signal keeps it pending until the request unblocks it, through a drain too.
  Before, a worker thread took it and PHP's handler ran while the request still
  blocked it.
- `ripht build` and `ripht spc` give each `cargo --version` and
  `spc --version` check 10 seconds. A Cargo that fails or times out its check is
  reported as `cargo_version_unavailable` with its path and stderr, not as a
  Cargo too old to build with, and `cargo_version_unsupported` names the Cargo
  and the version it reported.

## [0.4.0-beta.6] - 2026-12-21

### Added
- `[serve] write_timeout = "30s"` in `ripht.toml` (or
  `RIPHT_SERVE_WRITE_TIMEOUT`) makes `ripht serve` close a connection whose
  writes stay stuck that long, a whole number of `ms`, `s`, `m` or `h`; the
  `--write-timeout` flag overrides it. Off unless set.

### Fixed
- `ripht use <version>` and `ripht build` download release files without
  GitHub's API, whose hourly limit per IP failed CI runners with HTTP 403.
  They retry a failed DNS lookup, a connection timeout, HTTP 429 or a server
  error up to three times.
- `ripht run -S` serves through a directory linked into the document root, as
  `php -S` does.
- On Linux, a script under `ripht run` that blocks SIGINT or SIGTERM and reads
  them from a signalfd receives every one. Some went to a Ripht thread instead,
  and the script kept running.

## [0.4.0-beta.5] - 2026-12-20

### Added
- Windows x86_64 release zips, `ripht-<v>-php<version>-windows-x86_64.zip`
  for PHP 8.4, 8.5 and 8.6, hold `bin\ripht.exe` and its notices.
  `install.ps1` installs `ripht.exe` and a `php.exe` hard link from a release.
  On Windows, commands other than `ripht run` still refuse with
  `unsupported_platform`.
- `ripht serve` logs each startup step as it finishes: `server.build_checked`
  (with the PHP version) and `server.composer_checked` (with its status), and
  `server.starting` and `server.ready` now carry `elapsed_ms`, the time since
  serve began.

### Fixed
- `ripht use`, `ripht add` and `ripht setup` extract a file whose long name
  the archive's header field cuts at a `/` as that file. They used to make it a
  directory with the file's mode, so the build failed verification for any user
  but root. This affected the Linux x86_64 PHP 8.6.1 build and the Linux
  arm64 PHP 8.4 and 8.5 builds.

## [0.4.0-beta.4] - 2026-12-18

### Added
- Release builds, the installer and `ripht use` downloads for macOS x86_64
  and Linux glibc arm64.
- `[php.ini]` in `ripht.toml` sets the INI entries `ripht serve` and
  `ripht doctor` start PHP with, and `ripht serve -d NAME[=VALUE]` sets one
  over it. `ripht run` and `php` ignore `[php.ini]`. For an application with a
  Composer autoload, entries too long to hand the processes a worker forks are
  refused before any worker starts.
- `ripht doctor --cargo` reports the PHP prefix Cargo will link and how to
  fix a missing or unusable prefix.
- `ripht serve` replaces every PHP worker on SIGHUP, one at a time, without
  closing its listener, so a deploy can pick up a new release, php.ini or
  OPcache state with `kill -HUP`. A SIGINT or SIGTERM during the roll still
  drains.

### Changed
- **Breaking:** `RIPHT_HOME` and `RIPHT_RUNTIME_STORE` require absolute paths.
- **Breaking:** `ripht serve` listens on `127.0.0.1:8747` by default instead
  of `127.0.0.1:8080`. `[serve] address` in `ripht.toml` overrides it.
- **Breaking:** a PHP build made by an earlier Ripht cannot serve: its worker
  cannot read this Ripht's init frame. `ripht serve` reports the worker ended
  before it was ready, with `ripht use` and `ripht build` to replace or rebuild
  the build. A worker that fails to start reports why.
- **Breaking:** the PHP 8.5 build that comes with Ripht no longer includes
  Swoole; no PHP build Ripht ships does. A recipe that adds `swoole` still
  builds but is unsupported: it leaks the request's STDOUT and STDERR copies on
  every request, and Swoole's coroutine callbacks are refused.
- A PHP build made by an older Ripht is refused when selected, with the
  `ripht use` command that replaces it. `ripht setup`, `ripht use` and
  `ripht add` replace a build of the same name made by an older Ripht, and the
  default moves with it; `ripht setup --json` reports `replaced`.
- `ripht builds` marks builds made by an older Ripht (`made_by_older_ripht` in
  JSON). A build made by a newer Ripht is refused and never replaced.

### Fixed
- `ripht use --global` changes the default in `RIPHT_RUNTIME_STORE` when set
  and leaves the project's Cargo pin alone. `ripht setup --from` refreshes the
  worker from a previous setup install and preserves custom builds unless
  `--replace-existing` is passed.
- `ripht ext list` works outside a project and gives a recovery command when
  the selected build is unusable.
- `ripht add` reports why staged PHP verification failed and, when available,
  the command to rebuild the worker against the staged prefix.
- `ripht serve` and `ripht doctor` give a PHP worker 30 seconds to become
  ready, so a slow first start after a PHP build is installed no longer
  fails. A worker that still isn't ready in time is reported as a startup
  timeout (`serve_worker_startup_timeout`) instead of a worker that ended.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: the installed `ripht` command, which also runs as `php`.

### Fixed
- `ripht serve` gives PHP workers five seconds to finish active requests after Ctrl-C or SIGTERM. Subprocesses launched by PHP can still receive the signal. Send a second signal to force shutdown. If queued requests are dropped, Ripht reports the count and exits with an error. Workers from earlier Ripht releases can still stop active requests when the signal reaches them. Rebuild or re-download those PHP builds for graceful shutdown.
- Ctrl-C or SIGTERM during worker startup stops the server and reaps the workers before exit.
