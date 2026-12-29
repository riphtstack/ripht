# Changelog

## [Unreleased]

### Added

- `ResponseHeader::value_bytes` returns the raw bytes PHP sent for a header
  value.
- `CliRequest::without_ini_overrides` drops PHP's command defaults
  (`html_errors`, `max_execution_time` and `max_input_time`), so the engine's
  own settings apply.
- `getlastmod()`, `getmyinode()`, and `get_current_user()` read the running
  script file.
- Web requests populate `PHP_AUTH_USER`, `PHP_AUTH_PW`, and `PHP_AUTH_DIGEST`
  from the `Authorization` header.

### Changed

- **Breaking:** `native::OwnedFunction::new(name, arg_info, num_args, handler)`
  is the one constructor. PHP checks the arguments first, as for its own
  functions, and throws `ArgumentCountError` or `TypeError`. An `Err` from the
  handler is thrown, and a panic becomes PHP's `Error`.
- **Breaking:** `native::invoke` takes no fallback value and throws an `Err`
  from its closure.
- **Breaking:** Cargo feature `serde` -> `serde-json`.
- **Breaking:** `ExecutionControl::is_cancelled` -> `is_canceled`;
  `deadline_exceeded` -> `expire_if_past`.
- **Breaking:** `ExecutionReport::php_success` -> `succeeded`;
  `ExecutionResult::router_declined` -> `is_router_declined`;
  `ScriptRouter::then_script` -> `runs_script_on_decline`.
- **Breaking:** `TracePatterns::validate` -> `ensure_valid`;
  `TypeSet::overflowed` -> `is_overflowed`; `Engine::trace_capability` ->
  `can_trace_functions`.
- **Breaking:** `validate_ini_directive` -> `ensure_valid_ini_directive`;
  `Compiled::Reject` -> `Compiled::Rejected`.
- **Breaking:** `native::Handler` -> `native::Callback`;
  `Function::required_num_args` -> `num_args`; `Call::expect_argc` ->
  `ensure_arg_count`; `native::class_declared` / `Call::class_declared` ->
  `is_class_declared`; `PhpException::{raised, fell_back}` -> `{is_raised,
  is_fallback}`.
- **Breaking:** `native::Registrations` replaces `native::{configure,
  configure_owned, configure_classes, configure_owned_classes}`.
- **Breaking:** `PhpKey::Index(i64)` and `From<i64>` replace unsigned integer
  array keys.
- **Breaking:** `ResponseHeader::new`, `WebRequest::header`, and
  `WebRequest::headers` accept raw byte slices (`impl AsRef<[u8]>`).
- **Breaking:** `WebRequest::build` returns `WebRequestError`, and
  `CliRequest::build` returns `CliRequestError`.
- **Breaking:** `PhpException::source` returns the `NativeError` only when the
  text leaves out the type or the number of arguments PHP passed.
  `PhpException::native_error` always returns it.
- `WebRequest` keeps `display_errors`, `log_errors`, `html_errors`,
  `implicit_flush`, and `output_buffering` from PHP's startup settings, and
  `CliRequest` keeps the last two.
- A response sink, execution hook, or native callback on the script thread can
  call `Engine::set_ini` and `Engine::set_trace_patterns` while the script runs.
- An unreadable startup INI entry fails startup before `opcache.preload` runs.
- Web requests run each script in the script directory and restore the process
  working directory afterwards, even when the original directory is renamed
  during the request.
- The function tracer records each generator resume as one call entry and omits
  type profiles for generators.
- Cargo stops when `RIPHT_PHP_SAPI_PREFIX`, `RIPHT_PHP_BUILD`, or `ripht use`
  selects a PHP branch different from `RIPHT_PHP_VERSION`, refuses an unknown
  `RIPHT_PHP_VERSION`, and refuses a `RIPHT_BUILD_STORE` that does not name an
  existing directory.
- `examples/tracing_demo.rs` -> `examples/sapi_tracing_logs.rs`.

### Removed

- **Breaking:** `native::OwnedFunction::throwing` and `throwing_parsed`. Use
  `OwnedFunction::new`.
- **Breaking:** `native::invoke_throwing`. Use `native::invoke`.
- **Breaking:** `PhpSapiAdapter` and `AdapterError`. Call `WebRequest::build` or
  `CliRequest::build`.
- **Breaking:** `Executor` and `Engine::executor`. `Engine` has the same
  `execute*` methods and starts PHP on the first call.
- **Breaking:** `StreamingCallback`. Use `Engine::execute_streaming` for chunks,
  or read `ExecutionResult::body`.
- **Breaking:** `CliRequest::build_interpreter_probe`. Run `php -v` and the like
  through `Engine::execute_cli`.
- **Breaking:** `Default` for `WebRequest`, and
  `WebRequestError::MissingMethod`.
- **Breaking:** `WebRequest::raw_cookie_header`. Use `header("Cookie", value)`.
- **Breaking:** `ExecutionResult::is_redirect`, `is_client_error` and
  `is_server_error`. Compare `status()`.
- **Breaking:** `ExecutionResult::has_message_level` and
  `ExecutionMessage::is_warning`. Compare the `level` of each of
  `ExecutionResult::messages`.
- **Breaking:** `ExecutionMessage::from_syslog` and `SyslogLevel::from_raw`. Use
  `SyslogLevel::from`.
- **Breaking:** `ExecutionContext::path_as_cstring`. Read `script_path`.
- **Breaking:** `Call::current_trace_context` and `TraceContext`.
  `begin_trace_session` returns the session, and each `TraceNode` has its
  `fiber`.
- **Breaking:** `native::zend_string`, `native::ZendType`, and the methods of
  `native::ReturnValue` (`set_long`, `set_bool`, `set_string`, `set_null`,
  `ztype`, `as_long` and `as_str`). Return a `PhpValue` from `native::invoke`.
- **Breaking:** `SapiError::LibraryNotFound` and
  `WebRequestError::InvalidMethod`. `Method::try_from` returns the
  `InvalidMethod` struct for an unknown method.
- **Breaking:** `ExecutionHooks::is_connection_alive` and
  `ResponseSink::is_finished`. To tell PHP that the client is gone, call
  `ExecutionControl::mark_client_closed` or return `SinkResult::Closed` from a
  sink.
- **Breaking:** The `SAPI_INIT_BUF` and `SAPI_BUF_GROWTH` environment variables.
  A buffered response starts at 64 KiB and grows fourfold.
- **Breaking:** `LINK_PLAN`, `REQUIRED_PHP_HEADERS`, `LinkPlanOutput`,
  `GenerateError`, `PhpConfigQueryError`, `generate_link_plan`,
  `staged_link_plan`, `cargo_plan`, `cargo_plan_from_bytes`, `query_libs` and
  `validate_runtime_prefix` from the crate root. `ripht-runtime-manifest`
  exports all but `staged_link_plan` and `cargo_plan`, with `GenerateError`
  named `LinkPlanGenerateError` and `validate_runtime_prefix` named
  `ensure_php_prefix`.

### Fixed

- On macOS and Linux, a script can be a pipe, a FIFO or `/dev/stdin`.
- A router script whose return value throws in its destructor returns status 500
  instead of terminating the process.
- Decimal integer strings such as `"42"` returned from Rust map to integer array
  keys in PHP.
- One invalid response header is skipped by
  `ExecutionResult::into_http_response` instead of dropping the response.
- Repeated request headers join into one `$_SERVER` value (`Cookie` with `; `,
  others with `, `); when both hyphen and underscore spellings are present, the
  hyphen spelling wins.
- PHP log messages are captured when stderr is closed.
- A closed stdout or stderr reader during CLI request startup leaves the engine
  usable (exiting 255 when the script writes).
- `Engine::configure` inside a startup hook returns an error instead of silently
  succeeding.
- Static native classes are carried on `SapiConfig` and cannot be dropped during
  startup.
- Output written inside a response sink or hook callback is delivered in order;
  a second panic while draining pending output loses only that write and still
  calls `finish`.
- Messages logged after a fatal error in a `tracing` subscriber are preserved.
- A refused startup INI entry leaves no file descriptor open.
- Child programs spawned by a script read from stdin do not inherit the
  temporary stdin descriptor.
- Closures declared on separate lines are traced under their distinct names, and
  fiber switches scale in constant time with live fiber count.
- Execution deadlines remain active after another thread panicked while holding
  the deadline lock.
- On Windows, scripts on UNC network shares resolve to a PHP-readable working
  directory (`\\host\share\...`).

## [0.4.0-beta.13] - 2026-12-28

### Added

- `SapiConfig::ignore_ini_errors` starts PHP even if it can't read a startup INI
  entry, as PHP's own command line does. PHP then ignores every entry after it.
- `SapiError::UnreadableIniDirective` names the startup INI entry PHP can't read.

### Changed

- `Engine::start` fails when PHP can't read the value of a startup INI entry.
  Previously, PHP dropped every entry after it, `disable_functions` among them,
  and started anyway.
- `Debug` output of `ExecutionContext`, `WebRequest`, `CliRequest` and
  `ResponseHeader` shows names and lengths instead of values, `CliCommand` and
  `CliLineAction` show the length of inline code, and `WebRequest` shows the path
  of its URL. Log lines show the path too.

### Removed

- `Display` for `ExecutionContext`, which printed cookies and authorization
  headers.

### Security

- PHP code that runs while a Rust function reads its arguments, throws, or
  finishes the response can't switch fibers; PHP throws a `FiberError`.
  Previously, two fibers suspended there could let a second thread start PHP
  while the first was running it. The same holds for PHP's error handler while
  `Engine::set_ini` changes a setting.

### Fixed

- A fatal error in the script's error handler while `Engine::set_ini` changes a
  setting makes the change fail, or ends the script when PHP code called it.
  Previously, it could end the process or make the engine refuse later requests.
  This includes a change made in a response sink, a compile transform or the
  `Drop` of a value that an `OwnedClass` object holds.
- A request whose INI override warns after its CLI reader closed fails with
  `IniOverrideFailed`. Previously, the process exited.

## [0.4.0-beta.12] - 2026-12-27

### Removed

- `CliRequest::working_dir`, which had no effect: PHP runs in the host process's
  current directory.

## [0.4.0-beta.11] - 2026-12-27

### Added

- `SapiConfig::compile_transform` registers a `CompileTransform`: Rust that
  sees each PHP file before PHP compiles it and returns `Compiled::Unchanged`,
  `Compiled::Source` with another source, or `Compiled::Reject`, which PHP
  throws as a `CompileError`. It covers includes, phars and `opcache.preload`,
  and `CompileTransform::cache_key` separates its output in OPcache.
  `SapiConfig::compile_transform_identity` returns the names and cache keys
  configured.

### Fixed

- On Windows, a script, router or document root on a network share runs when it
  is named by a `\\?\UNC\server\share` path: PHP gets `\\server\share`.
- On Windows, `Call::execution_time_remaining` returns the time left under
  `max_execution_time`. It used to return zero as soon as a limit was set.

## [0.4.0-beta.10] - 2026-12-26

### Fixed

- On Windows, a script, router or document root named by a `\\?\C:\` path runs:
  PHP gets the path as `C:\`.

## [0.4.0-beta.9] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.8] - 2026-12-26

### Changed

- A raw native (`native::Function`), a function or a `native::Class` static
  method, registers behind a C trampoline that finds its handler in one of
  PHP's reserved function slots, the slot owned natives use, so raw natives
  now take that slot; `SapiError::NativeSlotUnavailable` covers both.
  `native::invoke` and `native::invoke_throwing` return after a fatal error
  instead of re-raising it, and the trampoline re-raises it once the handler
  returns, so they no longer have to be the handler's tail. Once a fatal error
  has ended the script they run nothing: `invoke` returns the new
  `NativeError::ScriptEnded`, and `invoke_throwing` a `PhpException` whose
  `native_error()` is that error.

### Fixed

- On Windows, `Engine::start_with_isolated_ini` hides `PHPRC` and
  `PHP_INI_SCAN_DIR` from PHP too: they are cleared and restored in the C
  runtime's environment, which PHP's `getenv` reads, as well as the process
  environment, so an ambient scan directory's ini no longer loads.
- On Windows, PHP's fatal errors count as errors: `ExecutionMessage::from_syslog`
  reads the level PHP passes the SAPI as `win32/syslog.h` numbers it, where
  `LOG_ERR` is 4, so `ExecutionResult::errors()` and `has_errors()` no longer
  see every fatal as a warning. `SyslogLevel::from_raw` keeps syslog's numbers.
- A fatal error under a raw native no longer aborts the process on Windows
  ("panic in a function that cannot unwind"): PHP's `longjmp` no longer crosses
  the handler's Rust frame, which MSVC unwinds. On every platform the
  handler's locals now drop.
- The build finds managed PHP builds under the home directory
  `std::env::home_dir` reports, the one the `ripht` command uses: on Windows
  `%USERPROFILE%` even with `HOME` set, as Git Bash sets it, and on macOS and
  Linux the account's home when `HOME` is unset.

## [0.4.0-beta.6] - 2026-12-21

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.5] - 2026-12-20

### Added

- Each release carries the static Windows x86_64 prefix per PHP version,
  `ripht-prefix-<v>-php<version>-windows-x86_64.zip`; a Windows build links
  it through `RIPHT_PHP_SAPI_PREFIX` with `-C target-feature=+crt-static`.
  Its iconv is win-iconv, so `ICONV_VERSION` reads `0.0`.

### Changed

- An uncaught fatal error in a web request (`app.get(...).send()` or a
  served request) changes an unsent `200` response to `500` with
  `display_errors` on or off. An explicitly selected non-200 status or
  a status already sent stays in place.

## [0.4.0-beta.4] - 2026-12-18

### Added
- `FunctionTrace::started_unix_ns`: the Unix time a trace started, read with
  the start its node offsets (`started_ns`) count from.
- `ExecutionOptions::trace_session(false)` runs a request without the
  engine's automatic trace session, for a host that samples its requests.
- `TracePatterns::capture_types(true)` records what each selected function is
  called with and returns: `FunctionTrace::types` gives one `FunctionTypes`
  per function, with a `TypeSet` per argument position (the first eight;
  extra arguments count toward the eighth) and one for the return, each
  listing the `ValueKind`s seen and up to four object classes. A return set is
  empty when every call threw. Capture adds about 1 ns per call, 2 ns when an
  object is passed; off, it adds nothing.
- `ArgInfo::optional` builds an optional argument row whose default is a PHP
  constant expression, such as `''`.
- `native::php_name_problem` says why a PHP script could not declare a function
  or class of a given name, and `native::is_php_identifier` checks one
  identifier.
- `native::OwnedClass` and `native::configure_owned_classes` register final
  classes whose methods are owned closures. A class with a `__construct` method
  is instantiable: `Call::construct_this` stores the object's Rust value,
  `Call::this_state` borrows it, and PHP's `free_obj` drops it. Its objects
  refuse `clone`. `ArgInfo::constructor` builds a constructor's untyped return
  row, and `native::class_name_problem` gives the class name rule.

### Changed
- **Breaking:** while PHP runs, a native callback from a thread other than the
  one running it is refused with `SapiError::WrongThread`. Executions may still
  use different threads one after another.
- Request shutdown no longer clears `PHP_STREAM_FLAG_NO_CLOSE` on the request's
  STDOUT and STDERR copies. An extension that sets it in its RSHUTDOWN leaks
  those copies.
- Native functions, owned functions and native classes share one name rule.
  Configuration refuses a native function name a PHP script could not
  declare, and a class short-named `readonly`.
- **Breaking:** a web request whose client disconnects stops at its next
  output attempt unless `ignore_user_abort` is set, as php-fpm's does. A write
  or flush the sink refuses as `SinkResult::Closed`, or any write or flush
  after `ExecutionControl::mark_client_closed`, calls
  `php_handle_aborted_connection`: `connection_aborted()` reports 1, and
  shutdown functions and destructors run. The exit status is unchanged.
  `SinkResult::Abort`, and a close once the response has finished, still
  leave the script running. Three cases differ from php-fpm:
  - php-fpm notices a gone client only when it writes out its 8 KiB FastCGI
    buffer or on `flush()`, so a `fastcgi_finish_request()` that drains a few
    buffered bytes stops the script here and not under php-fpm.
  - With the client gone before `fastcgi_finish_request()`, a call that
    doesn't stop the script returns false; php-fpm's returns true.
  - Once `fastcgi_finish_request()` has returned true, later output is
    discarded and never stops the script; php-fpm can stop it with
    `connection_aborted()` 1.

### Fixed

- OPcache starts under the embed SAPI on PHP 8.4, whose OPcache accepts only listed SAPI names. `PHP_SAPI` stays `embed`.

## [0.4.0-beta.3] - 2026-12-13

Changes since `0.1.0-rc.9`.

### Added
- `ExecutionContext::trace_patterns` traces functions for one request on
  buffered, streaming and response-sink execution; the engine's own selection
  and armed state are back after the request, and a request carrying patterns
  records a trace even with automatic trace sessions off. A malformed selection
  refuses the request with `ExecutionError::Trace` and changes nothing.
  `Engine::set_trace_patterns`, `clear_trace_patterns` and `set_trace_enabled`
  called during such a request take effect when it ends.
- `NativeType::Void` declares a void return type. `ArgInfo::default_null` declares a nullable parameter with a null default.
- `OwnedFunction::throwing_parsed` applies PHP's scalar argument and arity rules before calling Rust.

### Changed
- **Breaking.** `$_SERVER` values are bytes, as PHP's are.
  `ExecutionContext::server_vars()` yields `(&str, &[u8])` instead of
  `(&str, &str)`, and `ExecutionContext::var` and `vars` bound a value by
  `AsRef<[u8]>`: `&str`, `String`, `&String`, `Vec<u8>`, byte slices and byte
  arrays satisfy it, and a `Cow<str>` or `Box<str>` passes as `&*value`. On
  Unix, a web request's `SCRIPT_FILENAME`, `DOCUMENT_ROOT` and
  `PATH_TRANSLATED` carry the path's own bytes instead of its UTF-8 spelling
  with replacement characters, and a CLI request's `PHP_SELF`, `SCRIPT_NAME`,
  `SCRIPT_FILENAME` and `PATH_TRANSLATED` are the script argument byte for
  byte, as php-cli registers them. A value holding a NUL byte reaches PHP whole
  instead of being dropped. A NUL in a name, or in the value of
  `REQUEST_METHOD`, `QUERY_STRING`, `CONTENT_TYPE` or `HTTP_COOKIE`, which PHP
  reads as C strings, refuses the request before it starts with the new
  `ExecutionError::InvalidServerVariable { name }`, where the variable was
  dropped and `REQUEST_METHOD` read as `GET`.
- **Breaking.** An environment variable or per-request INI override whose name
  or value holds a NUL byte refuses the request before it starts, before any
  hook fires or `ExecutionControl` is consumed, with the new
  `ExecutionError::InvalidEnvironmentVariable { name }` or
  `ExecutionError::InvalidIniOverride { key }`, where the entry was dropped and
  the script ran without it.
- **Breaking.** A failed per-request INI override fails the request with
  `ExecutionError::IniOverrideFailed` instead of running the script without
  the override; override keys intern per request.
- **Breaking.** `SapiConfig`'s default `sapi_name` is `"embed"` instead of
  `"ripht"`, so `php_sapi_name()` returns `embed`. Keep the value one of
  `embed`, `cli`, `phpdbg`, or `micro`: Swoole gates every runtime capability
  on exactly that comparison and silently disables `Swoole\Server`, `Process`,
  `Event` and the curl hook for anything else, turning
  `Swoole\Runtime::enableCoroutine()` into a fatal. Branding belongs in
  `pretty_name` and `server_software`.
- **Breaking. `RiphtSapi` is a namespace, not a handle.** Execution, INI, and trace
  operations are associated functions (`RiphtSapi::execute(ctx)`,
  `RiphtSapi::set_ini(…)`, …) rather than methods on a minted value. The
  execution methods and `RiphtSapi::executor()` start the engine on demand; the
  INI and trace methods require a prior `RiphtSapi::start()` and report
  `NotInitialized` (or `None` for `get_ini`) otherwise. `Executor` no longer
  carries a lifetime parameter.
- **Breaking.** Lazy execution startup failures return
  `ExecutionError::Initialization(SapiError)` with their exact cause instead
  of `ExecutionError::NotInitialized`, which is removed.
  `SapiError::NotInitialized` remains for lifecycle operations that require a
  live engine.
- **Breaking.** Native PHP handlers enter through the fallible,
  panic-contained `native::invoke` wrapper. Its callback-scoped `Call<'_>`
  owns engine authority through argument reads, manual trace/request-finish
  operations, and the final PHP return write.
- **Breaking.** `Method` is `#[non_exhaustive]`; its
  `TryFrom<&str>`/`TryFrom<String>` conversions return the typed
  `InvalidMethod` error instead of `String`.
- Host-side hook panics tear the request down cleanly (engine stays usable)
  and propagate to the caller; PHP-driven callback panics are contained and
  recorded on the result instead of being silently swallowed.
- Engine calls are mutually exclusive, not pinned to a thread. A second
  thread inside the engine is refused with `SapiError::WrongThread` /
  `ExecutionError::WrongThread`, a call from a request hook or native with
  `ReentrantCall`, and an idle engine accepts any thread.
  `RiphtSapi::shutdown()` is idempotent and permanent: later calls fail with
  `SapiError::ShutDown` / `ExecutionError::ShutDown`.
- **`X-Powered-By` is no longer generated.** `expose_php` is `0` among the
  default ini entries, so PHP does not emit the header rather than something
  removing it afterwards. A host that wants it back passes its own
  `ini_entry("expose_php", "1")`; note that the replacing form,
  `ini_entries`, drops the whole default set including this one.
- `fastcgi_finish_request()` finalizes through the shared response
  lifecycle, preserves pre-finish output, discards late output/headers, and
  allows PHP shutdown/post-finish code to continue.
- Streaming and hook execution align with the same sink lifecycle used by
  buffered and host-sink execution.
- `CliRequest` registers CLI-compatible `$argv`/`$argc` globals and
  `$_SERVER` values without relying on PHP embed's query-string argv
  derivation.
- The `serde` feature is what adds `TryFrom<serde_json::Value>` for
  `PhpValue`, and `serde_json` is a dependency only with it; `serde` itself is
  no longer a dependency.
- **Breaking.** The prefix must hold a non-thread-safe PHP 8.4, 8.5, or 8.6
  at or above its branch's security floor (`PHP_SECURITY_FLOOR` in
  `ripht-runtime-manifest`). The build refuses a ZTS build
  (`RIPHT_PHP_ZTS_UNSUPPORTED`) and an older release
  (`RIPHT_PHP_SECURITY_FLOOR`), and requires the PHP headers the contract
  lists, `Zend/zend_observer.h` among them. An invalid explicit
  `RIPHT_PHP_SAPI_PREFIX` fails the build; docs.rs builds need no prefix.
- **Breaking.** The build links PHP through a validated static-link plan.
  Linux requires a staged schema-5 `lib/ripht-link-plan.json`. macOS uses a
  staged plan when one exists and otherwise derives one from `bin/php-config`
  and `lib/`; with a staged plan it also attempts a diagnostic derivation and
  warns `RIPHT_LINK_PLAN_DIVERGENCE` when the two differ,
  `RIPHT_LINK_PLAN_DERIVED_INVALID` when `php-config`'s output derives no valid
  plan, and `RIPHT_LINK_PLAN_CROSS_CHECK_UNAVAILABLE` when `php-config` cannot
  be queried. A manual `./configure --enable-embed=static` prefix satisfies the
  macOS contract after it is supplemented with exactly one
  `lib/libclang_rt*.a` archive. Plan archives are emitted as propagating link
  directives so downstream crates link `libphp.a`; unrecognized
  archive-bearing linker arguments are rejected. `cargo_plan_from_bytes`
  validates an in-memory plan through the same contract a staged one goes
  through.
- A Linux link plan links one `lib/libripht_php_deps.a` holding every
  dependency archive, and its `-lstdc++` and `-pthread` become
  `rustc-link-lib` directives, so a binary downstream of this crate links
  under GNU ld as well as lld. A plan that groups archives with
  `--start-group`/`--end-group` is refused with "stage the prefix again";
  `ripht-prefix stage` writes the supported layout.
- **A fallback prefix whose `bin/php-config` cannot run to completion stops the
  build.** With neither `RIPHT_PHP_SAPI_PREFIX` nor `RIPHT_PHP_VERSION`
  selecting a prefix, a macOS fallback that derives its plan from `php-config`
  fails the build, naming that prefix, when `php-config --libs` cannot be
  started, read or waited on (a non-executable `php-config` among them) or does
  not finish within its deadline (`RIPHT_PHP_CONFIG_UNAVAILABLE`). A later
  fallback holding another PHP is never linked in its place. A fallback the
  contract refuses is skipped, and when none is usable the build fails listing
  each with its reason.
- The environment variable `RIPHT_PHP_SAPI_LINK_OWNER` selects who emits the
  static-PHP link plan: `ripht`, the default when unset, or `consumer`. Any
  other value fails the build. A consumer that emits the plan itself still
  links Ripht's SAPI shim.
- Minimum supported Rust version: 1.96.

### Added
- Typed native zval bridge in `native`: `PhpValue`, `PhpKey`, `Call` with
  1-based argument accessors, `ZvalRef` typed readers (byte-preserving
  strings included), list/map array read/write with integer-key
  preservation, and crate-owned `ArgInfo`/`NativeType` arginfo helpers, so
  hosts pass PHP values directly instead of JSON-string payloads.
  `NativeError` is `#[non_exhaustive]`; `Call::expect_argc` reports
  `ArgumentCountMismatch { expected, actual }`.
- `native::OwnedFunction` is a native function whose handler is an owned
  closure (`Fn(&Call) -> NativeResult<PhpValue> + Send + Sync + 'static`, or
  `PhpResult<PhpValue>` through `OwnedFunction::throwing`), so a handler holds
  values the host hands it instead of reaching for a static. Both constructors
  are `unsafe`: their `arg_info` carries the arginfo contract of
  `Function::new_unchecked`, because PHP reads each parameter row's name as a C
  string and a safe check cannot tell a return-type row from a parameter row.
  `native::configure_owned(config, functions, owned)` registers them beside a
  `&'static [Function]` table, under the same name rules and startup collision
  check. Every owned function shares one C handler that reads its closure from
  a reserved slot of PHP's internal function struct; the slot is taken in
  Ripht's MINIT, after the `configure_startup` hook, and only when owned
  functions are configured. The closures are bound from a
  `zend_post_startup_cb` that MINIT chains, which opcache calls before it
  preloads, so a first-class callable an `opcache.preload` script creates is
  bound; a call from preload itself is refused like any native's, since the
  engine reports ready only once startup returns. When
  `zend_get_resource_handle` has no slot left, startup fails with
  `SapiError::NativeSlotUnavailable`, and a binding that panics fails module
  startup instead of leaving the slots unbound. A closure runs under
  `invoke` or `invoke_throwing`, so a panic is contained as in any native and
  leaves the closure registered; the SAPI keeps every closure for the life of
  the process. A malformed name or arginfo fails with
  `SapiError::InvalidNativeFunction`. Crate `ripht` exposes them as the `unsafe`
  `PhpRegistry::function` and `PhpRegistry::function_throwing`, and
  `ripht::advanced::extension::owned_native_functions` for a consumer that
  configures the SAPI itself.
- `PHP_VERSION_ID: u32`, the linked prefix's `PHP_VERSION_ID` (`80600` for PHP
  8.6.0), usable in a `const` assert so a dependent crate refuses the wrong PHP at
  compile time. Re-exported as `ripht::advanced::execution::PHP_VERSION_ID`. A
  docs.rs build links no PHP, and there it is `0`.
- `ripht_sapi_efree(void *)` is exported beside `ripht_sapi_emalloc`: a host that
  allocates with `ripht_sapi_emalloc` releases with it, without probing for a
  debug engine (whose `_efree` takes four more arguments). A null pointer is a
  no-op.
- `native::configure_startup(extern "C" fn())` runs a host hook once inside
  Ripht's module MINIT, after the configured classes are registered, so a host
  installs engine-level hooks such as a `zend_compile_file` wrapper from Rust
  without a C shim or module of its own. It is skipped when startup is already
  failing on a class collision. Opcache wraps `zend_compile_file` after the hook,
  so a host wrapper sees cache misses only; overriding `zend_execute_ex`
  disables the JIT. `native::class_declared` (unsafe) checks a class from inside
  the hook; `Call::class_declared` is its safe form inside a native callback.
- `native::configure_classes(&'static [Class])` registers internal classes
  whose public static methods are native handlers, so PHP calls
  `Host\Registry::slot(...)` on a class no PHP file declares. Ripht's module MINIT
  registers them final and abstract, without dynamic properties or
  serialization, so `new Host\Registry()` fails while static calls work. Build
  methods with `Function::static_method_unchecked` and end each table with
  `Function::end()`. A malformed table (an invalid or reserved class name, a
  repeated class or method name, a missing terminator) fails with
  `SapiError::InvalidNativeClass`; a name PHP or a statically built extension
  already declares fails startup with `SapiError::NativeClassCollision` instead
  of silently replacing that class. A call once startup has begun fails with
  `SapiError::AlreadyInitialized`.
- `native::invoke_throwing` runs a native whose errors are thrown into PHP
  instead of written back as a fallback value. Its handler returns
  `PhpResult<PhpValue>`; `PhpException` builds PHP's own refusals:
  `argument_type` (`TypeError`: `…(): Argument #n ($name) must be of type
  int, string given`, PHP's own wording), `argument_value` (`ValueError`
  naming the argument), `argument_count` (`ArgumentCountError`),
  `missing_argument` (`…(): Argument #n ($name) not passed` for a missing
  optional argument), `type_error`, `value_error`, `error`, and `of_class` for
  any declared `Throwable` class, constructed as `new $class($message, $code)`.
  `with_code` sets the code on every variant. A class that cannot be
  constructed that way (not an instantiable `Throwable`, or a constructor that
  is not public or cannot take `(string, int)`) throws `Error` instead, which
  `PhpException::fell_back` reports. Building the object runs with fiber
  switches blocked, a constructor that throws never has its destructor run (as
  with `new`), and an `exit()` inside it stands. A pending exception becomes the new one's `previous`; while `exit()`
  unwinds, nothing is thrown and `PhpException::raised` is `false`.
  `NativeError` converts with `?`, keeping its PHP meaning, and
  `Call::typed_arg(n, ZvalRef::int)` reports a wrong type with the argument's
  position so it throws the standard argument `TypeError`.
- `ExecutionOptions::with_request_state` attaches an `Arc<T>` (`T: Send +
  Sync`) to one request, keyed by type, and `Call::request_state::<T>()` lets a
  native borrow it as `Option<&T>`. The borrow is tied to the `Call`, so it
  cannot leave the handler. The state is `None` outside a request, when no
  value of that type was attached, and on every execute path that takes no
  `ExecutionOptions`. The request releases its reference in teardown, after
  `php_request_shutdown`; `T::drop` must not panic.
- `Call::execution_time_remaining` reports what is left of the timeout timer
  PHP armed for `max_execution_time`: `None` for no limit, `Some(Duration::ZERO)`
  for an expired limit or a build whose timer cannot be read. It reads the
  timer itself, so `set_time_limit`, `ini_set`, and per-request INI overrides
  are reflected. **The SAPI does not clamp a native's wait.** PHP keeps
  counting while a native is parked, and once `max_execution_time` plus
  `hard_timeout` (default 2 s) has passed the engine calls `_exit(124)` and the
  process dies without unwinding; a native that blocks must bound its wait by
  this value minus a margin. On Apple Silicon the timer is wall clock; where
  PHP arms `ITIMER_PROF` the value counts CPU time and is only an upper bound.
- `ExecutionControl::deadline_remaining(now)` reads the time left to the
  request deadline (`None` when unset, zero once passed or latched) without
  latching it, so a native's wait can end at the request deadline as well.
- Ripht registers a PHP module of its own. `extension_loaded('ripht')` is
  true, and `ripht` appears in `phpinfo()` and `get_loaded_extensions()` with
  the crate version. The module exists to open a MINIT window —
  `zend_observer_fcall_register` is legal nowhere else — and is registered on
  every build whether or not anything uses it, so the seam is exercised by the
  whole test battery rather than only by opt-in configurations.
- Per-function tracing. With the capability registered, `RiphtSapi::set_trace_patterns`
  selects functions by `Scope::method` pattern — either half optional, either half
  allowing one trailing `*` — and the resulting call tree arrives on
  `ExecutionResult::trace` and `ExecutionReport::trace`. Selection changes take
  effect on the next request with no restart, because the engine re-decides it
  once per distinct function per request. Exclude wins over include, an empty
  include list selects nothing, matching is case-sensitive, and internal
  functions are selectable — `PDO::query` is what separates a tracer from a
  profiler. Truncation is reported through `FunctionTrace::dropped`, never
  silent. Also `clear_trace_patterns`, `set_trace_enabled`, and
  `trace_capability`.
- `SapiConfig::function_tracing` requests registration of the per-function
  tracer at engine startup. **Default `false`.** It is a boot-time decision:
  MINIT runs inside `php_module_startup`, so a process that starts without the
  capability cannot gain it later, and declining to register is the only true
  zero cost. Startup fails with `InitializationFailed` when the capability is
  requested but nothing registered.
- `native::Function::name` returns a registered function's name as a
  `&'static CStr`, or `None` for an entry without one, so a registry can compare
  names without dereferencing the raw pointer.
- `native::builtin_function_names` lists the functions Ripht registers itself,
  currently `fastcgi_finish_request`. The names PHP and its extensions register
  are not known before startup, which is why startup verifies the table.
- `SapiError::NativeFunctionCollision { name }`, raised when a configured
  native function shares a name with another PHP function: a duplicate inside
  the configured table is raised before PHP starts, and a name PHP or an
  extension already registered is raised after module startup.
- Byte-faithful CLI argv: `CliRequest::with_arg`/`with_args` accept
  `impl Into<Vec<u8>>`, so arguments that are not valid UTF-8 reach PHP
  unchanged, `argv[0]` included.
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

### Removed
- **`RiphtSapi::instance()`** and the handle it returned, replaced by
  `RiphtSapi::start()` and the `unsafe` `RiphtSapi::start_with_isolated_ini()`,
  which return `Result<(), SapiError>`. Configure before the first explicit
  start or execution; call `RiphtSapi::start()?` explicitly only when startup
  itself is the boundary being established.
- `SapiConfig::native_functions`; register a `&'static [native::Function]`
  table with `native::configure(config, functions)`.
- `Call::from_execute_data`, `Call::arg`, `native::set_null`, and
  `native::set_string`. A handler reads its arguments through the `Call`
  `native::invoke` gives it and returns a `PhpValue`.

### Fixed
- **A native function whose name is already a PHP function (built-in or
  extension) no longer silently drops the whole additional-function table.**
  PHP registers the table all or none: one taken name unregisters every
  function added from it, Ripht's own `fastcgi_finish_request` included, and
  `php_module_startup` discards the failure, leaving an `E_CORE_WARNING` as the
  only signal. Engine startup now looks every configured name up in PHP's
  function table and fails with `SapiError::NativeFunctionCollision`, after
  running the same module shutdown as the other startup failures. A name that is
  absent is skipped, so `disable_functions` can still remove a native on
  purpose. Two names in one table that differ at most in ASCII case, or a host
  `fastcgi_finish_request` while `fastcgi_finish_request_compatibility` is on,
  are refused before PHP starts. Swoole function names collide the same way by
  source reading; that is not measured.
- Engine startup paths that fail *after* `php_module_startup` succeeds now run
  `php_module_shutdown` before `sapi_shutdown`. They previously tore down as if
  module startup had failed, stranding live module state and skipping
  MSHUTDOWN.
- `SapiConfig` startup INI entries (`ini_entry`/`ini_entries`) take effect:
  PHP parses them at the end of module startup, and they override any
  discovered `php.ini`. The default `output_buffering` entry is `0`, so output
  reaches sinks and streaming callbacks as PHP writes it, and cooperative
  controls keep their per-write observation points.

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
- Default sapi_name is `"ripht"`.
  Call `RiphtSapi::configure(SapiConfig::new().sapi_name("cli"))` for
  Swoole compatibility.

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
