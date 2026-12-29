# Changelog

## [Unreleased]

### Added

- `ripht run`, `ripht serve` and `ripht doctor` accept
  `--child-entry <CLASS::METHOD>`, the static method PHP children run for
  `ripht_process_run`. They load the project's `vendor/autoload.php`; for a
  script reached through a link, that is the project of the script it leads to,
  and `ripht run -S -t DIR` uses the project in `DIR`. `ripht run` takes the
  option before the script and sets no limit on children. `ripht serve` and
  `ripht run -S` allow 8 per worker. A name PHP cannot call, a missing
  `composer.json` and a missing autoload file (`child_autoload_missing`) are
  refused before PHP starts.
- `ripht serve` takes `--connection-idle-timeout`, `--write-timeout`,
  `--max-connections`, `--request-body-limit`, `--request-body-budget`,
  `--request-body-timeout`, `--response-buffer-limit` and
  `--response-buffer-budget`. `[serve]` in `ripht.toml` has a key for each, such
  as `max_connections`, and each key a variable, such as
  `RIPHT_SERVE_MAX_CONNECTIONS`.
- Behind a reverse proxy, `ripht serve --trusted-proxy <NETWORK>
  --trusted-proxy-header <NAME>` shows PHP the client that the proxy names.
  `[serve.trusted_proxies]` in `ripht.toml` sets the same.
- `ripht run` runs a script from a pipe, a FIFO or `/dev/stdin`, such as
  `ripht run <(…)`.
- `ripht run --help` lists Ripht's own options.
- `ripht serve` and `ripht doctor` warn about `RIPHT_` variables that Ripht does
  not read.
- `ripht clean` removes the downloads of other Ripht versions.
- `ripht serve` logs `server.log_lines_lost`, with the number of `lines`, when
  the reader of its standard error falls more than 4 MiB behind. The server
  never waits for that reader.
- JSON keys: `builds[].made_by_newer_ripht` in `ripht builds --json`,
  `downloads` and `leftovers[].detail` in `ripht clean --json`, `build_store` in
  `ripht use --json`, and `unknown_variables` in `ripht doctor --json`.

### Changed

- **Breaking:** No PHP child starts without `--child-entry <CLASS::METHOD>`, not
  even when the script defines `\Ripht\Runtime\ForkChild`. Without it,
  `ripht_process_run` answers `child_boot_unavailable` with a `message` that
  names the option. The other refusals are `child_capacity`,
  `child_ini_unavailable`, `child_ini_too_large` and `child_preamble_too_large`.
- **Breaking:** The `schema_version` of JSON reports is `3`.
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
  - `ripht::server` log events: `elapsed_ms` -> `duration_ms`, `slot` ->
    `slot_id`, and `"cancelling"` / `"cancelled"` -> `"canceling"` /
    `"canceled"`.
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
- **Breaking:** `ripht run`, `serve`, `doctor`, `use`, `add` and `ext` refuse a
  PHP build made by an older Ripht and name the command that replaces it, with
  your settings file and build store. A build made by a newer Ripht is refused
  with "Update Ripht to use it." `ripht builds` marks both.
- **Breaking:** `ripht serve` queues up to 64 requests that wait for a worker,
  and replaces a worker after 500 requests.
- **Breaking:** The `server.workers_rolled` log event has no `retired` or
  `stopped_by_policy` field.
- `ripht serve` closes a connection whose client reads no response bytes for 60
  seconds, unless `--write-timeout` or `[serve] write_timeout` sets another
  time.
- On macOS and Linux, closing the terminal of `ripht serve` stops the server as
  Ctrl-C does. Under `nohup` it keeps running, and `SIGHUP` always reloads it.
- `ripht run -S` finishes the open requests on `SIGHUP` and exits with status
  129, unless it runs under `nohup`.
- `ripht use` replaces a damaged build that Ripht installed. It keeps a build
  you made and names `ripht remove NAME`.
- `ripht use --build-store DIR` says what other commands need to find that
  store.
- `ripht use` and build installs wait for a running install to finish and say
  so; `ripht clean` fails immediately with `store_busy` ("Another Ripht command
  is changing your PHP builds. Try again when it finishes.").
- `ripht remove` says when a PHP build is in use.
- `ripht setup --from` refuses the release of another Ripht with
  `setup_release_mismatch` and names the one that fits.
- `ripht clean` prints "would remove", "removed" and "nothing to clean".
- `ripht clean` reports PHP links it cannot remove (`not_removed` with `detail`
  in JSON, `leftover <name>: not removed: <reason>` in text) and continues
  cleaning remaining entries.
- `ripht doctor --json` and `ripht ext --json` give the exact reason in
  `error.code`.
- The Composer check of `ripht serve` and `ripht doctor` names a missing
  extension or version, and runs without your home directory and Composer
  plugins.
- `ripht serve` and `ripht doctor` name the setting, where it was set and the
  path when the public directory or front controller cannot be served.
  `ripht serve` also names an address in use and a worker program it cannot
  start.
- Errors name the path that failed, and `RIPHT_DEBUG=1` shows their technical
  cause.
- Every command that needs your home directory reports a missing or relative one
  as `php_home_unavailable` and names `RIPHT_HOME`.
- CLI help and diagnostics say `static-php-cli` instead of `StaticPHP`, and the
  invalid log-filter hint cites `--log-level or RUST_LOG`.

### Removed

- **Breaking:** The `serve_address_invalid`, `preflight_failed`,
  `provider_output_invalid`, `config_scripts_conflict`,
  `config_path_not_portable` and `spc_home_unavailable` error codes. An invalid
  `--address` or `[serve] address` reports `config_value_invalid`, a failed PHP
  build `php_build_failed`, and a missing home directory `php_home_unavailable`.

### Fixed

- **On Windows, `ripht serve` could end programs that Ripht did not start** when
  it stopped or replaced a worker. Windows gives the process ID of a program
  that has ended to a new one, and Ripht took such a program for one of its own.
  Now it ends only what its workers started. If you run Ripht on Windows,
  upgrade.
- `ripht run -S … -v`, `-i` and `-m` answer and exit, `-t` is accepted without
  `-S`, and `--trace` with `-S` says that tracing needs a PHP program.
- `-d html_errors`, `-d max_execution_time` and `-d max_input_time` take effect
  in `ripht run`, and `output_buffering` from `php.ini` or `-d` does too.
- `ripht run` keeps php's exit status when nobody reads its output, works from a
  deleted directory, and ends with status 0 for a directory, as php does.
- `ripht run --config FILE` reads that file, and a missing one is named.
- `ripht run` gives the terminal back at every end: a normal exit, Ctrl-C,
  `SIGTERM`, `SIGHUP` and `SIGQUIT`, also while PHP waits in `sleep()` or
  `stream_select()` and while a `pcntl_fork` child is alive.
- The help of `ripht run` leaves out `--repeat`, which Ripht refuses.
- `ripht serve` answers again once a PHP build that could not start works again.
- `SIGHUP` makes `ripht serve` serve the release that a link in the
  application's path names at that moment.
- A second Ctrl-C ends `ripht serve` while it starts a worker.
- A `SIGHUP` while `ripht serve` starts, also during its Composer check, reloads
  the workers once the server listens.
- Ctrl-C and `SIGTERM` during the Composer check of `ripht serve`, `ripht
  doctor` and `ripht ext check` also end Composer and what it started. On
  Windows, Composer also ends when `ripht` is killed.
- `ripht serve` prints why it could not start even with logging off, and as JSON
  with `--log-format json`.
- `ripht doctor` prints only its report on standard output. What the application
  prints goes to standard error.
- `ripht use` waits up to 30 seconds for a new PHP build's first start, since
  macOS checks a new program before it runs.
- `ripht clean` keeps a build that is being installed.
- `ripht setup` names a `php` link whose target is gone.
- `ripht build` checks Cargo before disk space and before it creates
  directories.
- Pressing Ctrl-C ends `ripht build` while it waits for another install or
  selects with `--use`.
- An interrupted build-store transaction names its directory and the `rm -r`
  command that removes it.
- `ripht build` shows Git's error message on an unreadable `static-php-cli`
  checkout and preserves build flags in its suggested recovery command.
- License ingestion errors name the library that failed.
- On Windows, `ripht doctor --cargo` works, and `PHP_BINARY` is `php.exe`, so
  Composer's `@php` works.
- On Windows, closing the console after Ctrl-C lets `ripht serve` finish the
  open requests, and a PHP child ends with the process that started it.
- On Windows, `ripht use` names the PHP build store and the next command when a
  selected PHP build is not installed, and messages show a path as `C:\app`
  instead of `\\?\C:\app`.
- `ripht serve` and `ripht run` include the HTTP, PHP engine, configuration and
  process fixes of `ripht`, `ripht-host`, `ripht-php-sapi` and `ripht-app`.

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
