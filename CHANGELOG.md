# Changelog

## [0.2.0-beta.1] - 2026-08-01

### Added
- Typed native zval bridge in `native`: `PhpValue`, `PhpKey`, `Call` with
  1-based argument accessors, `ZvalRef` typed readers (byte-preserving
  strings included), list/map array read/write with integer-key
  preservation, crate-owned `ArgInfo`/`NativeType` arginfo helpers, and
  panic-safe `respond_with_value`/`respond_with_string` response helpers —
  hosts pass PHP values directly instead of JSON-string payloads.
- Byte-faithful CLI argv: `CliRequest::with_arg`/`with_args` accept
  `impl Into<Vec<u8>>`, so arguments that are not valid UTF-8 reach PHP
  unchanged, `argv[0]` included.
- `RiphtSapi::try_instance()` — fallible engine initialization alongside the
  panicking `instance()`.
- Engine state machine: `RiphtSapi::shutdown()` is idempotent and latches;
  post-shutdown execution fails with typed `ExecutionError::ShutDown`
  instead of being undefined behavior, and cross-thread use of the non-ZTS
  engine fails with `ExecutionError::WrongThread`/`SapiError::WrongThread`.
- `SapiConfig` controls: `phpinfo_as_text`, `executable_location`,
  `ignore_cwd_ini`, plus CLI-parity shims (shebang skip, CLI file handles
  `STDIN`/`STDOUT`/`STDERR`, script-directory chdir disabled to match PHP
  CLI).
- `WebRequest::with_script_name()` and extended `$_SERVER`/http-parts
  mapping; `CliRequest::build_interpreter_probe()`.
- Examples: `sink_and_control` (response sink + deadline + report) and
  `early_finish` (`fastcgi_finish_request()` observed from the host);
  `native_function` and `native_bridge` for the native boundary.
- Host sink execution APIs for observing response headers, body chunks,
  flushes, finish, and abort outcomes.
- `ExecutionControl` and execution options for request-scoped host
  cancellation, client-closed state, and deadlines. Deadlines are
  documented as cooperative: observed at output edges, not preemptive.
- `ExecutionReport` fields for PHP success, exit status, timeout,
  client-closed state, and post-finish continuation duration.
- A gauntlet verification crate covering Ripht execution modes, lifecycle,
  resiliency, reporting, PHP CLI argv/argc parity, PHP-FPM parity,
  FrankenPHP parity, and the composed battery gate.

### Fixed
- `SapiConfig` startup INI entries (`ini_entry`/`ini_entries`) were never
  parsed by PHP: the blob was assigned before `sapi_startup()`, whose first
  statement nulls the field. The assignment now follows `sapi_startup()`
  (php_embed.c ordering), making startup INI live — entries are parsed at
  the end of module startup and override any discovered `php.ini`. The
  default `output_buffering` entry is `0` (previously an inert `4096`), so
  effective delivery behavior is unchanged: output reaches sinks and
  streaming callbacks as PHP writes it, and cooperative controls keep their
  per-write observation points.

### Changed (breaking against 0.1.0-rc.9)
- `NativeError` is `#[non_exhaustive]` and gains
  `ArgumentCountMismatch { expected, actual }`; `Call::expect_argc` returns
  it instead of a mislabeled type-mismatch error.
- `Method` is `#[non_exhaustive]`; its `TryFrom<&str>`/`TryFrom<String>`
  conversions return the typed `InvalidMethod` error instead of `String`.
- A failed per-request INI override now fails the request with
  `ExecutionError::IniOverrideFailed` instead of silently running the
  script without the override; override keys intern per-request instead of
  leaking process-lifetime allocations.
- Host-side hook panics tear the request down cleanly (engine stays usable)
  and propagate to the caller; PHP-driven callback panics are contained and
  recorded on the result instead of being silently swallowed.
- The engine's thread contract is liveness-pinned: cross-thread calls are
  refused while the pinned thread lives, and the engine migrates between
  requests once it has exited. Stack-limit bounds are recomputed per request
  for the executing thread, so migration cannot leave the engine checking a
  dead thread's stack range.
- Minimum supported Rust version: 1.87.

### Changed
- `fastcgi_finish_request()` now finalizes through the shared response
  lifecycle, preserves pre-finish output, discards late output/headers, and
  allows PHP shutdown/post-finish code to continue.
- Streaming and hook execution now align with the same sink lifecycle used by
  buffered and host-sink execution.
- `CliRequest` now registers CLI-compatible `$argv`/`$argc` globals and
  `$_SERVER` values without relying on PHP embed's query-string argv
  derivation.
- Build discovery now requires schema-4 `lib/consumer-link-plan.json`, fails
  invalid explicit `RIPHT_PHP_SAPI_PREFIX` values, and keeps docs.rs builds
  from requiring a local PHP prefix. Plan archives are emitted as
  propagating link directives so downstream crates link `libphp.a`
  correctly; unrecognized archive-bearing linker args are rejected; missing
  PHP headers are a hard error instead of a silent shim skip.

## [0.1.0-rc.9] - 2026-06-12

### Added
- `ExecutionResult::exit_status()` exposes PHP's engine exit status after
  script execution.

### Changed
- `ExecutionResult::new(...)` now requires an `exit_status` argument.

## [0.1.0-rc.8] - 2026-05-27

### Added
- `SapiConfig` for configuring SAPI identity and PHP startup behavior
- `RiphtSapi::configure()` to apply custom settings before initialization
- Configurable: sapi_name, pretty_name, server_software, module-level INI
  entries, php.ini path, ignore_php_ini, ignore_cwd_ini
- `SapiError::AlreadyInitialized` and `SapiError::AlreadyConfigured` variants
- `SapiError::InvalidSapiName`, `InvalidPrettyName`, `InvalidServerSoftware`,
  and `InvalidIniPath` variants for per-field config validation

### Changed
- Default sapi_name is `"ripht"` (was `"cli"` in unreleased rc.7 local build).
  Call `RiphtSapi::configure(SapiConfig::new().sapi_name("cli"))` for
  Swoole/OpenSwoole compatibility.

## [0.1.0-rc.*] - 2025-12-21

Initial release candidate.

### Features

- Safe Rust bindings to PHP's Server API (SAPI)
- Execute PHP scripts from Rust with full request lifecycle management
- Web and CLI request builders for different execution contexts
- Execution hooks for streaming output and custom processing
- Comprehensive error handling and message capture
- Support for INI overrides, environment variables, and custom headers

### API

- `RiphtSapi`: Main SAPI instance for script execution
- `WebRequest` / `CliRequest`: Request builders for different contexts
- `ExecutionContext`: Builder for execution parameters
- `ExecutionResult`: Result containing status, headers, body, and messages
- `ExecutionHooks`: Trait for customizing execution behavior
