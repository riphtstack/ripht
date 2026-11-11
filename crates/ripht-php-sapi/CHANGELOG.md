# Changelog

## [0.3.0-beta.1] - Unreleased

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
- **A fallback prefix whose `bin/php-config` cannot run to completion stops the
  build.** With neither `RIPHT_PHP_SAPI_PREFIX` nor `RIPHT_PHP_VERSION`
  selecting a prefix, a macOS fallback that derives its plan from `php-config`
  fails the build, naming that prefix, when `php-config --libs` cannot be
  started, read or waited on (a non-executable `php-config` among them) or does
  not finish within its deadline (`RIPHT_PHP_CONFIG_UNAVAILABLE`). A later
  fallback holding another PHP is never linked in its place. A fallback the
  contract refuses is skipped, and when none is usable the build fails listing
  each with its reason.
- The `serde` feature is what adds `TryFrom<serde_json::Value>` for
  `PhpValue`, and `serde_json` is a dependency only with it; `serde` itself is
  no longer a dependency.
- **Breaking.** The `consumer-links-static-php` feature is gone, from this crate
  and from `ripht`; the environment variable `RIPHT_PHP_SAPI_LINK_OWNER`
  (`ripht`, the default when unset, or `consumer`) selects who emits the
  static-PHP link plan, so `--all-features` builds link. Any other value fails
  the build. `ripht-runtime-manifest` exports `LINK_OWNER_ENV` and
  `StaticPhpLinkOwner::from_env_value` in place of
  `CONSUMER_LINKS_STATIC_PHP_FEATURE_ENV` and `from_consumer_feature`.
- **Breaking, for Linux prefixes.** A Linux link plan links one
  `lib/libripht_php_deps.a` holding every dependency archive, and its
  `-lstdc++` and `-pthread` become `rustc-link-lib` directives, so a binary
  downstream of this crate links under GNU ld as well as lld. A plan that
  groups archives with `--start-group`/`--end-group` is refused with
  "stage the prefix again"; `ripht-prefix stage` writes the new layout.
- **Breaking, only for a host that relied on fork children ignoring its INI.**
  `ripht::EngineProcess::start` (crate `ripht`, which keeps no changelog of its
  own) now records the `SapiConfig` it is given, and every process spawned by
  `ripht_process_run` starts with that config's INI entries, `ignore_php_ini`,
  `ignore_cwd_ini`, `ini_path`, `executable_location`, `pretty_name` and
  `server_software` instead of Ripht's defaults. The child also requires the
  value of `ini_get('auto_prepend_file')` before its boot code. A host that needs
  a child to differ sets those values per child in its boot file. When those settings
  encode to more than 2 KiB, `EngineProcess::start` fails with `ForkIniBound` if
  a fork boot is already set, and `EngineProcess::fork_boot` fails with it if the
  engine config is already recorded. Details: `php/ripht-php/SURFACE.md` v1.27.

### Added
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
  position so it throws the standard argument `TypeError`. `native::invoke` is
  unchanged.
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
- On macOS, Ripht derives a static-link plan from `bin/php-config` and `lib/`
  when no plan is staged. A staged plan remains authoritative; the build also
  attempts a diagnostic derivation, warns when the two disagree, and warns
  when the cross-check is unavailable. Linux requires a staged schema-5 plan.
  `cargo_plan_from_bytes` validates an in-memory plan through the same contract
  a staged one goes through.
- Ripht now registers a PHP module of its own. `extension_loaded('ripht')` is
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
  zero cost. Startup now fails with `InitializationFailed` when the capability
  is requested but nothing registered — previously the only symptom of that
  would have been an engine that traced nothing, silently, forever.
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

### Changed
- **Breaking.** Lazy execution startup failures now return
  `ExecutionError::Initialization(SapiError)` with their exact cause instead
  of the misleading `ExecutionError::NotInitialized`. The obsolete execution
  variant is removed; `SapiError::NotInitialized` remains for lifecycle
  operations that require a live engine. Simple execution examples therefore
  call `execute*` directly, while process-readiness and live-engine boundaries
  still call `start()` explicitly.
- Native PHP handlers now enter through the fallible, panic-contained
  `native::invoke` wrapper. Its callback-scoped `Call<'_>` owns engine
  authority through argument reads, manual trace/request-finish operations,
  and the final PHP return write; the former free helpers and unchecked
  constructor are removed.
- **`X-Powered-By` is no longer generated.** `expose_php` is `0` among the
  default ini entries, so PHP does not emit the header rather than something
  removing it afterwards. A host that wants it back passes its own
  `ini_entry("expose_php", "1")`; note that the replacing form,
  `ini_entries`, drops the whole default set including this one.
- **`sapi_name` is a compatibility contract, not a branding surface.** The
  value extensions branch on must stay one of `embed`, `cli`, `phpdbg`, or
  `micro` — Swoole gates every runtime capability on exactly that comparison
  and silently disables `Swoole\Server`, `Process`, `Event` and the curl hook
  for anything else, turning `Swoole\Runtime::enableCoroutine()` into a fatal.
  Branding belongs in `pretty_name` and `server_software`. The default is
  unchanged pending the engine-thread work that a rename depends on; the
  constraint is recorded so a future change does not reintroduce the hazard.

- **Static-link plan admission is target-specific.** macOS derives linker
  directives from `bin/php-config` when no plan is staged; a staged plan is
  used, with a best-effort diagnostic cross-check that warns
  `RIPHT_LINK_PLAN_DIVERGENCE` when the derived plan differs,
  `RIPHT_LINK_PLAN_DERIVED_INVALID` when `php-config`'s output derives no valid
  plan, and `RIPHT_LINK_PLAN_CROSS_CHECK_UNAVAILABLE` when `php-config` cannot
  be queried. Linux requires a staged
  schema-5 `lib/ripht-link-plan.json`. The older `lib/consumer-link-plan.json`
  remains warning-bearing compatibility input. A manual
  `./configure --enable-embed=static` prefix satisfies the macOS contract after
  it is supplemented with exactly one `lib/libclang_rt*.a` archive.
- **Breaking.** `TraceNode::name` is `Arc<str>` rather than `String`. A request
  can produce tens of thousands of nodes across a few hundred distinct
  functions; one allocation per node reintroduced at the boundary exactly the
  cost the engine-side interning exists to avoid.
- **Breaking.** `ArgInfo::return_type` and `ArgInfo::return_type_nullable` now
  take a `required_num_args` count. PHP overlays arginfo row 0 with
  `zend_internal_function_info`, whose first field shares bytes with the row's
  `name` pointer and is read as an integer. That slot previously held
  `ptr::dangling()` — the address `1` for an align-1 type — so every native
  built through these constructors reported exactly one required argument
  regardless of what it declared, including zero-parameter functions, which
  reported requiring more arguments than they accept. The count is now stated
  explicitly. Callers add one argument per call site; see
  `examples/native_bridge.rs`.
- The C shim moved out of a `build.rs` string literal into tracked sources
  under `csrc/`. No behavior change — the extraction was verified
  byte-identical with an unchanged exported-symbol set. A raw string delimited
  by `r#"` ends at the byte sequence `"#`, which C code containing it would
  have closed silently.
- **`RiphtSapi` is now a namespace, not a handle.** Execution, INI, and trace
  operations are associated functions (`RiphtSapi::execute(ctx)`,
  `RiphtSapi::set_ini(…)`, …) rather than methods on a minted value. The
  execution methods and `RiphtSapi::executor()` start the engine on demand; the
  INI and trace methods require a prior `RiphtSapi::start()` and report
  `NotInitialized` (or `None` for `get_ini`) otherwise. `Executor` no longer
  carries a lifetime parameter.

### Removed
- **`RiphtSapi::instance()`, `RiphtSapi::try_instance()`, and
  `RiphtSapi::try_instance_with_isolated_ini()`** — replaced by
  `RiphtSapi::start()` and `RiphtSapi::start_with_isolated_ini()`, which return
  `Result<(), SapiError>` instead of a handle. Configure before the first
  explicit start or execution; call `RiphtSapi::start()?` explicitly only when
  startup itself is the boundary being established.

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
- The tracer accounts for every frame it enters rather than matching function
  names when a call ends. The name comparison was a weaker approximation and it
  was wrong under recursion: a recursive frame whose start was not recorded has
  the same name as the frame above it, so the end closed the outer frame early.
  It also meant every observed return paid a hash lookup it did not need. The
  new `FunctionTrace::unbalanced` reports ends with no matching beginning, and
  is zero in a correct engine.
- A traced call nested beneath one the tracer could not record now joins the
  tree instead of becoming a root partway down it. The parent was read from the
  frame stack, which holds no node for an unrecorded frame, and the depth
  counted frames rather than recorded calls — so a tree could contain a fragment
  with no path to any root. An unrecorded frame now carries its own ancestor
  forward, and depth is derived from the parent.
- A traced call left open when a request ends — a fatal, or an engine path that
  skips the return hook — no longer reports its raw start timestamp as a
  duration.
- Engine startup paths that fail *after* `php_module_startup` succeeds now run
  `php_module_shutdown` before `sapi_shutdown`. They previously tore down as if
  module startup had failed, stranding live module state and skipping
  MSHUTDOWN.
- The build contract requires `Zend/zend_observer.h`. A prefix missing it
  passed prefix validation and then failed as a raw C compile error naming
  nothing actionable. The test fixture now sources its header list from the
  contract instead of restating it, which is how the two drifted apart.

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
