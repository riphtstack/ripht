# Changelog

## [0.4.0-beta.15] - 2026-12-30

### Added

- The feature `composer`, also part of `full`, puts Composer in your program.
  `ripht::composer::Composer` runs it on the PHP your program carries, and the
  project's scripts stay on that PHP.
- `ripht::command::run_if_named_php` runs PHP when your program is started under
  the name `php`. Call it first in `main`.

### Fixed

- On macOS, a program that runs in the background also gets PHP's
  `max_execution_time` error as soon as a wait such as `ripht_fd_poll(null)`
  returns. Before, the error could come up to 0.1 seconds later, after more of
  the script had run.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- Names in these modules changed or are gone. The changelog of the crate that
  defines them lists each one and what to use instead:
  - `ripht::Config`, `ripht::app`, `ripht::config`, `ripht::env_vars`:
    [`ripht-app`](../ripht-app/CHANGELOG.md)
  - `ripht::host`, `ripht::process`, `ripht::advanced::serve`,
    `ripht::advanced::process`, `ripht::advanced::watch`, `ripht::PhpBuild`,
    `ripht::RollOutcome`, `ripht::TracePatterns`:
    [`ripht-host`](../ripht-host/CHANGELOG.md)
  - `ripht::advanced::serve::php_worker`:
    [`ripht-php-worker`](../ripht-php-worker/CHANGELOG.md)
  - `ripht::advanced::serve::WorkerProtocolError`, there `ProtocolError`:
    [`ripht-php-protocol`](../ripht-php-protocol/CHANGELOG.md)
  - `ripht::execution`, `ripht::advanced::execution`:
    [`ripht-php-sapi`](../ripht-php-sapi/CHANGELOG.md)
  - `ripht::build`, `ripht::advanced::build`:
    [`ripht-build`](../ripht-build/CHANGELOG.md) and
    [`ripht-runtime-manifest`](../ripht-runtime-manifest/CHANGELOG.md)
  - `ripht::runtime`:
    [`ripht-runtime-manifest`](../ripht-runtime-manifest/CHANGELOG.md)
  - `ripht::ast`, `ripht::advanced::ast`:
    [`ripht-php-ast`](../ripht-php-ast/CHANGELOG.md)
  - `ripht::terminal`: [`ripht-terminal`](../ripht-terminal/CHANGELOG.md)
- Cargo features: `native-functions` is `native`, and `runtime-bundle` is
  `php-build`.
- `ripht_process_run` starts PHP children only once the program sets a method
  for them with `App::children` or `EngineProcess::child_boot`. Until then it
  returns `child_boot_unavailable` with a `message` that says so. The default
  `\Ripht\Runtime\ForkChild` is gone.
- One process runs at most 8 PHP children at once unless `ChildBoot::max_active`
  or `ChildBoot::unlimited` says otherwise. Past the limit `ripht_process_run`
  returns `child_capacity`. A child that ended does not count, and children
  still running when their request or script ends are ended with it.
- The `ripht_*` functions, `Ripht\Host\Native\call` and
  `Ripht\Stream\Native\publish` check their arguments as PHP's own functions do
  and throw `TypeError` or `ArgumentCountError`. A name that is not UTF-8 throws
  `ValueError` in the `ripht_*` functions. The refusal reason `internal_error`
  is gone.
- A PHP page that is not an event stream runs to its end when its client leaves,
  and keeps its worker busy until it ends or reaches the request timeout.
- A server closes a connection whose client reads no response bytes for 60
  seconds, and one without an open request after 75. It has up to 1,024
  connections open at once, plus one for each held stream allowed.
- Every worker that ends is replaced.
- `PhpRegistry::register_function(name, arg_info, num_args, handler)` takes no
  fallback value: an `Err` from the handler is thrown, and a panic becomes PHP's
  `Error`.
- `DuplexSocket::into_std` returns a `DuplexStdStream` on every system. `into()`
  turns it into a `UnixStream` or, on Windows, a `TcpStream`.
- `AppWebRequest::header` and `AppWebRequest::headers` take bytes
  (`impl AsRef<[u8]>`).
- `EmbedError::Exclude::reason` is a `String`.
- `CommandAction`, `PreparedCommand`, `ReflectionTarget`, `CommandStartup` and
  `IniSelection` are `#[non_exhaustive]`.
- Host calls need the Cargo feature `native` as well as `serve`. Without it, an
  extension that declares them fails with
  `ExtensionError::CapabilityNotCompiled`.
- `DevelopmentServer::start` refuses an extension with routes or host calls,
  which the development server does not run.
- The text of an error holds its cause, and `source()` returns only a cause the
  text leaves out. A program that prints the whole chain prints each cause once.
- The codes of `Error` and `ExtensionError` have underscores instead of dots,
  such as `app_invalid_plan` for `app.invalid_plan`.
- The extension that `App::serve` registers for held streams is
  `"ripht-held-streams"`. It was `"held-streams"`.

#### Renamed or moved

| Old | New |
| --- | --- |
| `App::descriptor` | `App::project` |
| `AppRequestError` | `RequestError` |
| `EmbedApp` | `AppEmbedder` |
| `EmbedAppError` | `EmbedError` |
| `EmbedAppError::Io::source` | `EmbedError::Io::error` |
| `EmbeddedAppError::Damaged::source` | `EmbeddedAppError::Damaged::reason` |
| `PhpFunctionError` | `PhpNativeError` |
| `PhpFunctionError::Arity` | `PhpNativeError::ParameterCountMismatch` |
| `PhpFunctionError::Class` | `PhpNativeError::InvalidClass` |
| `PhpFunctionError::Duplicate` | `PhpNativeError::DuplicateFunction` |
| `PhpFunctionError::Method` | `PhpNativeError::InvalidMethod` |
| `PhpFunctionError::Name` | `PhpNativeError::InvalidFunction` |
| `PhpFunctionError::Namespace` | `PhpNativeError::InvalidNamespace` |
| `PhpFunctionError::Parameter` | `PhpNativeError::InvalidParameter` |
| `EngineExtension` | `Extension` |
| `ExtensionSet::extension` | `ExtensionSet::add` |
| `ExtensionRegistry::declared` | `ExtensionRegistry::capabilities` |
| `HostCallRegistry::handler` | `HostCallRegistry::register` |
| `DuplexRegistry::endpoint` | `DuplexRegistry::register` |
| `OffloadRegistry::job` | `OffloadRegistry::register` |
| `PhpRegistry::function`, `PhpRegistry::function_throwing` | `PhpRegistry::register_function` |
| `PhpRegistry::functions` | `PhpRegistry::register_functions` |
| `SignalEndpoint` | `SignalEndpointExtension` |
| `ForkBoot` | `ChildBoot` |
| `ForkBoot::autoload(path)`, `ForkBoot::entry` | `ChildBoot::new(autoload, entry)` |
| `EngineProcess::fork_boot` | `EngineProcess::child_boot` |
| `EngineProcessError::AutoloadPath` | `EngineProcessError::InvalidChildBoot` |
| `EngineProcessError::ForkBootAlreadySet` | `EngineProcessError::ChildBootAlreadySet` |
| `EngineProcessError::ForkIniBound` | `EngineProcessError::ChildIniTooLarge` |
| `EngineProcessError::ForkCompileTransforms` | `EngineProcessError::ChildCompileTransforms` |
| `AppServer::router` | `AppServer::router_transform` |
| `ServeBuilder` | `PhpBuildServer`, which also has `new` and `directory` |
| `ServeBuilder::router` | `PhpBuildServer::router_config` |
| `ServeBuilder::trace_selection` | `PhpBuildServer::trace_patterns` |
| `ServeBuilder::fork_ini_fits` | `PhpBuildServer::fits_child_ini` |
| `ConfiguredServeBuilder` | `ConfiguredPhpBuildServer` |
| `ServerControl` | `HostControl` |
| `ServerControl::set_trace_selection` | `HostControl::set_trace_patterns` |
| `ServerControl::wait_stopped` | `HostControl::wait` |
| `DevelopmentServer::router` | `DevelopmentServer::router_script` |
| `ServeErrorKind::RuntimePathNotUtf8` | `ServeErrorKind::PhpBuildPathNotUtf8` |
| `Command::parse_with_trace` | `Command::parse_ripht_run`, which also reads `--child-entry` |
| `CommandAction::Serve::router` | `CommandAction::Serve::router_script` |
| `CommandTraceSelection` | `CommandTracePatterns` |
| `CommandParseError::NonUnicodeTracePattern` | `CommandParseError::NonUtf8TracePattern` |
| `OptionError::char` | `OptionError::column` |
| `ForwardedHeader`, `ProxyNetwork`, `ProxyNetworkError` and `TrustedProxies` in `ripht::advanced::serve` | the same names in `ripht` |
| `TraceError` and `TracePatterns` in `ripht::advanced::execution` | the same names in `ripht::execution` |
| `MountPrefix`, `MountPrefixError` and `RouteMount` in `ripht::advanced::extension` | the same names in `ripht::advanced::serve` |
| `ripht::host::ManagedServiceExit` | `ripht::advanced::serve::managed_service::Exit` |
| `ripht::host::ManagedServiceOutcome` | `ripht::advanced::serve::managed_service::Outcome` |
| `ripht::host::ManagedServiceReadiness` | `ripht::advanced::serve::managed_service::Readiness` |
| `ripht::host::ManagedServiceRefusal` | `ripht::advanced::serve::managed_service::Refusal` |
| `ripht::advanced::serve::worker` | `ripht::advanced::serve::php_worker` |
| `ripht::advanced::serve::is_worker_process` | `ripht::advanced::serve::php_worker::is_worker_process` |

What `ripht_process_run` returns and what a PHP child finds in its environment:

| Old | New |
| --- | --- |
| `fork_entry_unwired`, `fork_boot_unavailable` | `child_boot_unavailable` |
| `fork_ini_unavailable` | `child_ini_unavailable` |
| `fork_ini_bound` | `child_ini_too_large` |
| `fork_preamble_bound` | `child_preamble_too_large` |
| `RIPHT_FORK_CHILD_HANDLE` | `RIPHT_CHILD_HANDLE` |
| `RIPHT_FORK_CHILD` | `RIPHT_CHILD_PROCESS` |
| `RIPHT_FORK_CHILD_FD` | `RIPHT_CHILD_FD` |
| `RIPHT_FORK_EMBEDDED_CACHE` | `RIPHT_CHILD_EMBEDDED_CACHE` |
| `RIPHT_FORK_OWNER` | `RIPHT_CHILD_OWNER` |
| `RIPHT_FORK_SPARE` | `RIPHT_CHILD_SPARE` |

#### Removed

- `Capability::Commands` and `Capability::Build`, which every build refused,
  with `ExtensionError::UnsupportedCapability`.
- `REGISTRY_API`, `ExtensionDescriptor::registry_api`,
  `ExtensionDescriptor::targeting_registry_api` and
  `ExtensionError::IncompatibleRegistryApi`.
- `ripht::advanced::extension::signal_subscriber`. The
  `SignalEndpointExtension` extension registers the `"signals"` endpoint.
- `ForkBoot::autoload_path` and `ripht::advanced::extension::CapabilityEvent`.
- The PHP function `ripht_offload_thread`, which ran a busy loop. Register a
  Rust job and call it with `ripht_offload_call`.

### Added

- `AppServer` and `PhpBuildServer` have `connection_idle_timeout`,
  `max_connections`, `request_body_limit`, `request_body_budget`,
  `request_body_timeout`, `response_buffer_limit`, `response_buffer_budget` and
  `trusted_proxies`. `[serve]` and `[serve.trusted_proxies]` in `ripht.toml` set
  the same after `App::load_config`, and a method overrides them.
- `[serve] request_timeout` in `ripht.toml` sets how long a PHP request may take.
  `AppServer::request_timeout`, `AppPool::request_timeout` and
  `PhpBuildServer::pool` override it.
- `PhpBuildServer::http_settings` applies the limits and trusted proxies of a
  `Config`. A setting the `Config` lacks keeps its value.
- A served app's PHP errors and `error_log()` lines arrive as `tracing` events
  on `ripht::php`. Install a subscriber to see them.
- `ChildBoot::unlimited` lets a program run any number of PHP children at once,
  and `ChildBoot::is_valid_entry` checks the name of their method.
- `DevelopmentServer::child_entry`, `DevelopmentServer::child_autoload` and
  `PhpBuildServer::child_entry` set the method PHP children run, and
  `ripht::advanced::serve::take_worker_child_entry` and
  `take_worker_child_autoload` read it in a worker.
- `EngineProcess::before_forced_exit` runs a function before a signal ends the
  process (macOS and Linux).
- `ServeError::get_ref` returns the error a `ServeError` was made from. For one
  of the HTTP server, match `ripht::advanced::serve::HostServeError`.
- `ExtensionError::InvalidRegistration::key`, the refused name, which the text
  shows too. An invalid host call name is refused with it.
- `ripht::worker::is_worker_or_child` tells a program that Ripht started it as a
  PHP worker or a PHP child, before it reads its own arguments.
- `PhpClass::new`, `PhpClass::namespace`, `PhpNamespace::name` and
  `ExtensionSet::new`.
- New exports: `ripht::terminal::{TerminalInputWait, TerminalInputWaker}`,
  `ripht::env_vars::DotenvProblem`, `ripht::build::BuildVerification`,
  `ripht::config::{ServeLimits, ValueError, MAX_BODY_BYTES, parse_size,
  parse_count, parse_network}`, `ripht::advanced::extension::HostCallNameError`
  and `ripht::advanced::serve::ServerListener`.
- Cargo feature `embed` for `EmbeddedApp` without `php-build`. `serve` and
  `full` enable it.
- `ripht::advanced::execution::php_path` is documented: programs on Windows need
  it for each path they give to PHP.
- The `tally` example serves an app and runs PHP scripts from one executable.

### Changed

- On macOS and Linux, closing the terminal of a server that `AppServer::run`
  started stops it as Ctrl-C does. Under `nohup` or a service manager it keeps
  running, and `SIGHUP` always reloads it.
- A roll, `SIGHUP` and `reload_on_change` start missing workers and serve the
  release that a link in the application's path names at that moment.
- A PHP child starts in the application's root, or in the directory a command
  was started from. It passes its limit and the files it unpacked on to children
  of its own.
- A child that a served request started leaves `SIGINT` and `SIGTERM` to the
  server. `ripht_process_kill` ends it.
- A prespawned child that fails to start is tried again after 100 ms, doubling
  up to 10 seconds, and the worker logs each reason once.
- `ripht_fd_poll` and `ripht_reactor_wait` end when `max_execution_time` or the
  request timeout is over, so PHP reports its own error or the client gets a
  `504`. `ripht_process_run` waits for a child no longer than `timeout_ms`,
  those two limits or 5 seconds.
- An in-process web request (`App::get`, `App::post`, `App::request`) follows
  the error settings of `App::php_ini` and `[php.ini]`.
- `CommandStartup::sapi_config` sets `implicit_flush = 1` at startup and leaves
  `output_buffering` to `php.ini` and `-d`.
- When a PHP worker is not ready in time, the error of the server says so and
  gives the limit.
- A write timeout of zero is `ServeErrorKind::Pool` instead of `Host`.
- `ServeErrorKind::RuntimeIdentityMismatch` names both values, the
  application's and the PHP build's.
- `ExtensionError::CapabilityNotCompiled` names the Cargo features to turn on.

### Fixed

- **On Windows, stopping a server or replacing a worker could end programs that
  Ripht did not start,** because Windows gives the process ID of a program that
  has ended to a new one. If you run Ripht on Windows, upgrade.
- On Windows, closing the console after Ctrl-C lets the open requests finish,
  and Ctrl-C and Ctrl-Break leave the PHP children of such a request running.
- On Windows, a PHP child ends when the process that started it ends, even when
  that process is killed. Programs the child started end with the worker of a
  server and keep running under `ripht run`.
- A server whose workers could not start responds again once they can.
- Ctrl-C and `SIGTERM` stop `AppServer::run` at once while its workers are still
  starting. The start had to finish first.
- `reload_on_change` stops reloading for a file that PHP writes at each start,
  and logs a warning that names it (`reload.file_ignored`).
- An app can `send()` a request before it serves, and its workers still use the
  serving settings. With `held_streams`, the server refuses to start and names
  `ripht::worker::dispatch_with`, which has to come first.
- `serve(plan, build)` follows all of `[serve]` in the plan's `ripht.toml` but
  the address.
- `App::php_ini` and `[php.ini]` accept `extension` and `zend_extension`.
- The workers of a separate PHP build inherit the server's environment, and
  start without the tracer unless the app configures a trace. An error for one
  that never got ready names the Ripht version its PHP build needs.
- Under `nohup`, workers and the programs PHP starts keep running when the
  terminal closes.
- An engine failure has the same `code()` from a command and from a request, and
  a refused function registration repeats its reason each time.
- The application's environment cannot set the variables Ripht starts workers
  and children with.
- On macOS, Ctrl-Z and `fg` in `ripht run` keep a PHP child that
  `ripht_process_reap` waits for. The wait failed with "child still running after
  its wait", and the child ended with the script.
- A PHP child that cannot load its autoload file, class or method says which,
  and its entry can have any name PHP allows. An entry that returns nothing ends
  with status 0.
- All output of a PHP child arrives, and programs a child starts do not inherit
  its socket.
- On Windows, `ripht_process_reap` returns the exit code 1 of a PHP child that
  ended by itself before its `timeout_ms`. It could report `timed_out: true`.
- On Linux and Windows, PHP children start from the running program after an
  update replaced its file. On macOS, `ripht_process_run` refuses them until the
  program restarts.
- The first `ripht_fd_poll` waits as long as it is asked to, and `ripht_fd_read`
  returns at once when asked for 0 bytes.
- On Linux, `ripht_fd_poll` no longer returns early without an event after a
  process that the script forked with `pcntl_fork` has ended.
- On macOS, a signal sent right after `pcntl_fork` ends only the child. It could
  end your program or a worker instead, or neither.
- `ripht_net_connect` tries every address of a name, and
  `ripht_net_connect_result` names each one and why it failed. Before the
  connection is open it returns `connect_pending`.
- On macOS, a duplex handler and `ripht_fd_read` see every
  `ripht_fd_shutdown_write`, and a signal does not end a waiting
  `ripht_fd_read`.
- PHP's Reflection shows the default values of the `ripht_*` functions'
  parameters.
- A `PhpClass` method can have a PHP keyword as its name, such as `list` or
  `print`.
- An object of a `PhpClass` equals only itself with `==`. Two different objects
  of a class were equal, also for `in_array` and `switch`.
- `App::discover` takes a path of only spaces as a directory with that name.
- The fixes of [`ripht-host`](../ripht-host/CHANGELOG.md),
  [`ripht-php-sapi`](../ripht-php-sapi/CHANGELOG.md) and the other crates above.

## [0.4.0-beta.13] - 2026-12-28

### Added

- `AppRequestError::UnreadableIniDirective` names a directive whose value PHP
  can't read and where it was set.

### Changed

- An app doesn't start with a value in `[php.ini]` or `App::php_ini` that PHP
  can't read. Previously, PHP dropped every setting after it and started anyway.
- An INI value set through `ConfigBuilder::cli` is read as `php -d` reads it, so
  `/logs/a;b` arrives whole.

### Security

- `App::serve` and the development server run a PHP file whatever the letter case
  of its extension, and treat a symlink as the file it leads to. Previously, on
  macOS, Linux and Windows, they answered `/legacy.PHP` with its source and a
  symlink to `.env` with its content. On macOS and Windows, `/index.PHP` answered
  with source too.

## [0.4.0-beta.12] - 2026-12-27

### Removed

- `CommandAction::prepare` takes no arguments. It ignored the working directory
  it was given: PHP runs in the host process's current directory.

## [0.4.0-beta.11] - 2026-12-27

### Added
- An executable can carry its PHP application, on macOS and Linux.
  `ripht::build::embed_app("hello")` packs a directory from `build.rs`, without
  `vendor/bin` and `.git`, and `App::embedded(ripht::include_app!())` opens it.
  The first start unpacks the files into the user's cache, and later starts reuse
  them. A server sets `EmbeddedApp::cache_dir`, and
  `EmbeddedApp::verify_on_start` checks the files on each start. `App::embedded`
  needs the `serve` feature, or `runtime-bundle` beside the default ones.
- `ripht::build::EmbedApp` leaves paths out of the executable with `exclude`.
  The build stops at `.env`, `.env.*` and Composer's `auth.json` until `exclude`
  or `include` names the file, and at an application with an invalid
  `composer.json` or nothing to run.
- `App::transform` (feature `transform`, part of `full`) runs a Rust
  `Transform` on each PHP file as PHP compiles it, in in-process requests,
  linked workers and their PHP children. It gets the file as a `SourceFile` and
  returns the `Edit`s to make, or a `Rejection` that PHP throws as a
  `CompileError` at the line it names. Every line keeps its number. OPcache
  stores the edited file, apart from those compiled under another
  `Transform::cache_key`. A worker or a PHP child with other transforms than
  its server is refused, and so is a request of an app with other transforms
  than PHP started with. Runtime bundles and application plans refuse an app
  that has any.
- `EngineProcess` refuses `SapiConfig::compile_transform` together with a fork
  boot (`EngineProcessError::ForkCompileTransforms`).

### Fixed
- A `-d` directive in `CommandStartup::directives` keeps a path such as
  `/logs/a~1` whole, as `php -d` does. PHP used to cut it at the `~` and drop
  every directive after it.
- An app without the `native-functions` feature can send a request before it
  serves. Its workers used to stop with "PHP initialization was already
  attempted".
- When a request sent before serving started PHP with other INI entries than
  the server's, the worker reports the first one that differs. It used to serve
  with the request's.
- An app without Rust functions or classes gets PHP's own error on each request
  when PHP was already configured or started. It used to say that the
  application functions could not be registered.
- On Windows, served PHP opens relative paths, and `getcwd()` returns `C:\app`.
  A worker's working directory used to be a `\\?\C:\app` path, and most of
  PHP's file functions refuse those.
- On Windows, an app or a PHP build on a network share works for PHP child
  processes and `extension_dir`: PHP gets `\\server\share`.
- On Windows, `ripht_host_status`, `ripht_host_drain`,
  `ripht_host_recycle_worker`, host calls and publishing to held streams work
  in a request with a `max_execution_time`. They used to answer that no
  execution time was left.

## [0.4.0-beta.10] - 2026-12-26

### Changed
- On Windows, closing the console gives the requests in flight 3 seconds to
  finish before the server stops.

### Fixed
- On Windows, a worker roll starts the new workers on a fresh OPcache. With
  `opcache.validate_timestamps=0` and two or more workers, a rolled server used
  to keep serving the code it had cached.

## [0.4.0-beta.9] - 2026-12-26

### Added
- On Windows, `AppServer::run`, `ServeBuilder` and `DevelopmentServer` serve
  PHP. Under `AppServer::run`, Ctrl-C and Ctrl-Break drain the requests in
  flight, a second one stops the server at once, and closing the console stops
  it before Windows ends the process. A script can't send console events to the server:
  `sapi_windows_generate_ctrl_event` is disabled in every worker. The workers
  of one server share one OPcache, apart from any other server's.
- `AppServer::run` logs a `server.stopping` event (target `ripht::server`)
  when a stop signal arrives, naming the signal and whether the server drains.
- `ripht::advanced::build` exports `BuildLease`, `BuildStore`,
  `BuildStoreError`, `RuntimePublicationOutcome` and
  `RuntimePublicationStoreError` with the `runtime-bundle` feature alone.

### Fixed
- On Windows, an app's entry script reaches PHP without the `\\?\` prefix, so
  `App` requests no longer fail with "Failed opening required".

## [0.4.0-beta.8] - 2026-12-26

### Added
- `App::children` (features `serve` and `native-functions`) configures
  single-use PHP children for linked servers and pools with
  `RuntimeFloorExtension`. `ForkBoot` names the Composer autoloader each child
  requires, plus an optional bootstrap file, the public static method each
  child runs (required, set with `.entry("Class::method")`), how many run at
  once in each worker (default 8), and how many each worker keeps booted ahead
  of time (none by default).
- `ripht_process_run` accepts a `timeout_ms` option. When the deadline kills
  the child, `ripht_process_reap` reports `timed_out: true`.

### Fixed
- On Linux, a `ripht_process_run` child starts with an empty signal mask, as on
  macOS. Before, it inherited the mask of the script's thread, so a script that
  blocked SIGINT and SIGTERM gave its child the same block.
- A descriptor `ripht_fd_arm` arms again keeps reporting readable while unread
  bytes remain, so reading a reply one chunk at a time no longer stalls after the
  first chunk.
- A request for a PHP child that arrives while a prespawned spare is still
  booting waits for that spare (up to 5 s) instead of starting a cold child.

## [0.4.0-beta.6] - 2026-12-21

### Added
- `AppServer::write_timeout` and `ServeBuilder::write_timeout` close a
  connection whose writes stay pending that long with none completing; off
  unless set. Either wins over `[serve] write_timeout` in the configuration
  the app or application plan carries.

### Changed
- `DevelopmentServer` serves with `SymlinkPolicy::Allow`, so a directory linked
  into the document root is served wherever it leads, as `php -S` does.
  `ScriptPath` is re-exported beside `PhpPlan`.
- **Breaking:** `PhpPlan::script_filename`, reached through `ripht::advanced`,
  is a `ScriptPath`; `as_path()` reads it.
- A process that an offload job or a duplex handler starts with
  `std::process::Command` starts with every signal except the synchronous
  faults blocked, so `SIGTERM` and Ctrl-C do not end it and a shell's `wait`
  can hang. Clear the mask with `pre_exec`, as `OffloadJob`'s documentation
  shows.

### Fixed
- A `ripht_process_run` child whose autoload file is missing or unreadable, or
  doesn't provide `Ripht\Runtime\ForkChild`, exits 98 with a message on
  stderr naming the file and the `ripht/ripht-php` package, instead of a
  fatal error.
- The threads the runtime floor starts (the signal watcher, offload jobs and
  duplex handlers) block every signal except the synchronous faults, so PHP
  receives the signals it blocks on its own thread.

## [0.4.0-beta.5] - 2026-12-20

### Added
- A bundled PHP server start logs `worker.commands_checked` (workers,
  `duration_ms`) once it has checked the PHP build for every worker command.

### Changed

- A bundled PHP server checks the PHP build once while preparing its worker
  commands, not once per worker.
- An uncaught fatal error in a web request (`app.get(...).send()` or a
  served request) changes an unsent `200` response to `500` with
  `display_errors` on or off. An explicitly selected non-200 status or
  a status already sent stays in place.

## [0.4.0-beta.4] - 2026-12-18

### Added
- `PhpBuild::open_in_worker` and the `WorkerBuild` it returns: a worker's load
  of the generation its host started it from, without re-reading the
  executables and archives the host hashed.
- `App::serve` accepts an already bound TCP listener. `AppServer::acceptor`
  and `ServeBuilder::acceptor` support caller-provided TLS and ALPN.
- `Capability::HostCall` and `ExtensionRegistry::host_calls`:
  `registry.host_calls()?.handler(name, |call: HostCall| async move { .. })`
  registers an async handler in the host that PHP calls with
  `Ripht\Host\Native\call(string $name, string $payload = '', ?float $timeout = null): string`.
  A failure throws `RuntimeException` whose message starts with the reason and
  whose code is its number. `App::serve`, `App::pool` and
  `ServeBuilder::extensions` run the handlers, and a worker without the
  extension is refused at its handshake. `ripht::advanced::extension` exports
  `HostCallRegistry`, `HostCall`, `HostCalls`, `Bytes` and `host_calls`.
- Held streams: `AppServer::held_streams`, `AppPool::held_streams` and
  `ServeBuilder::held_streams` let PHP hand a server-sent event stream to the
  host with a `Ripht-Stream: <channel>` header, so the worker is free while
  the client stays connected. `RunningServer::streams` and `PhpPool::streams`
  publish from Rust, and linked workers register
  `Ripht\Stream\Native\publish(string $channel, string $data, ?string $event = null, ?string $id = null): int`.
  The crate root exports `HeldStreams`, `HeldStreamsError`, `StreamHub`,
  `StreamMessage` and `StreamError`, and `ripht::advanced::extension` exports
  `HeldStreamsExtension` for processes Ripht doesn't start.
- `App::pool` starts linked PHP workers for a caller-owned Tower server and
  returns a `PhpPool`. `ripht::tower::PhpService::fallback_for` offers PHP
  requests with unmatched routes or methods. `Connection` is available in
  the crate root and `ripht::tower`.
- `AppServer::router` and `ServeBuilder::router_transform` add Rust routes
  and middleware before Ripht binds the listener and starts PHP workers.
- `AppServer::traced_workers(n)` and `AppPool::traced_workers(n)` start only
  `n` workers with the function tracer, and `trace_sample(TraceSample)`
  chooses which requests they record (every request by default, one in `n`,
  or a function of the request). Sampled requests prefer a traced worker and
  the others an untraced one, and neither waits for its kind. Served traces
  carry each call's start offset and the trace's Unix start time, and
  `TracePatterns::capture_types(true)` on `App::trace` adds each function's
  argument and return types: `ripht::execution::{FunctionTypes, TypeSet,
  ValueKind}` in process, and `ripht::host::{TraceFunctionTypes, TraceTypeSet,
  TraceValueKind}` in served traces.
- `ServerControl::roll_workers` replaces every PHP worker without closing
  the listener; `PhpPool::control` rolls a pool behind a caller-owned server
  the same way. `RollRequest`, `RollOutcome` and `RollError` are in the crate
  root. A roll reads PHP's startup files and OPcache afresh; `App::php_ini`,
  `[php.ini]` and the worker executable stay as the server started.
- `AppServer::run` replaces every worker on SIGHUP, one at a time, and logs
  the outcome through `tracing`; a SIGINT or SIGTERM during the roll still
  drains.
- `AppServer::reload_on_change(paths)`, with the `watch` feature, replaces
  every worker after files under `paths` change, keeping one old worker
  serving until a replacement is ready. `ServeErrorKind::Watch` reports a
  path that could not be watched.
- `AppServer::process_model` and `ProcessModel`. Served workers fork from one
  process that started PHP once, by default on macOS and Linux, and share its
  OPcache: a worker that replaces another serves its first request from the
  shared cache. `ProcessModel::Exec`, the default on Windows, starts each
  worker as its own run of the executable. Under `Fork`, output a program
  writes to stdout before dispatching no longer reaches a worker's protocol
  stream.
- `PhpNamespace` builds typed functions under one validated PHP namespace
  (`let php = PhpNamespace::new("Acme\\Text")?; php.function("slugify", ..)`),
  and `App::functions` registers several at once.
- `PhpFunction::name`, `PhpFunction::namespace` and
  `PhpFunction::php_declaration`, which prints the PHP stub declaration
  (`function slugify(string $text): string {}`).
- `PhpFunctionError::ExtensionDuplicate`: `App::serve` refuses an app
  function whose PHP name an extension of the app also registers.
- `PhpClass<T>`: a final PHP class built from closures, whose objects each
  hold one Rust `T` that Rust drops when PHP frees the object
  (`php.class::<Quote>("Quote")?.constructor(..)?.method(..)?.static_method(..)?`).
  `App::class` and `App::classes` register it in-process and in served linked
  workers, and `PhpClass::php_declaration` prints its PHP stub. PHP refuses to
  clone, serialize or extend it. New `PhpFunctionError` variants: `Class`,
  `Method`, `DuplicateMethod`, `MissingConstructor` and `DuplicateClass`.
- A typed function or method can return `&'static str`.
- `App::php_ini(name, value) -> App` and the application's `[php.ini]` table:
  INI entries PHP starts with, in-process and in every served worker, over
  php.ini, `PHPRC` and `PHP_INI_SCAN_DIR`, so `PHP_INI_SYSTEM` directives
  apply. `App::php_ini` wins over `[php.ini]` whichever is set first. A
  directive PHP does not know fails the request or the server's startup with
  `AppRequestError::UnknownIniDirective`, naming it and where it was set.
- `ServeBuilder::php_ini` starts a `serve_directory` server's workers with a
  configuration's INI entries; `serve` takes them from the plan's configuration.
  `ServeBuilder::fork_ini_fits` says whether a worker whose PHP forks can hand
  them to its children.
- `AppRequestError::PhpIniConflict { directive }`: an in-process request of an
  app whose INI entries differ from those PHP in the process was configured
  with.

### Changed
- Plain TCP listeners accept HTTP/2 with prior knowledge as well as HTTP/1.1.
- **Breaking:** `NativeFunction` is `PhpFunction` and `NativeFunctionError` is
  `PhpFunctionError`.
- **Breaking:** `advanced::build` re-exports `LINK_PLAN_SCHEMA_VERSION`,
  `LinkPlanSchema` and `link_plan_schema`, and no longer re-exports
  `validate_static_runtime_contract`.
- A typed function's name may be namespaced (`Acme\Text\slugify`); one leading
  `\` is dropped. Function, extension native and parameter names follow PHP's
  rules for names a script could declare: a keyword short name, a first segment
  `namespace` and the parameter name `$this` are refused, and identifiers may
  use bytes `0x80`-`0xff`.
- **Breaking:** `ApplicationWorkerInit` carries the worker's INI entries, and
  the worker protocol is version 9: a worker built by an earlier Ripht refuses
  this Ripht's init frame. A served app's worker that fails to start sends its
  error to the host, and the startup error names it with
  `ServeErrorKind::WorkerNotReady`, as it does for a bundle's worker that ends
  before its handshake.

### Fixed
- A served worker no longer reads and hashes its own executable, the php
  executable and the static PHP archives at startup; the host checks them
  before it starts the worker. On a slow machine those reads could use up the
  worker startup deadline.

## [0.4.0-beta.3] - 2026-12-13

### Fixed
- A served app's `php.ini` decides `display_errors` and `log_errors`, as under
  PHP-FPM. Without one, both stay on.

### Added
- The README and the guides under `docs/`: calling PHP, Rust functions,
  serving, migrating from nginx and PHP-FPM, observing, extending, shipping,
  Ripht as `php`, reading source, configuration, how it works and limits.
- `App::trace(TracePatterns)` traces the PHP functions it selects in the app's
  requests: `send()` and `output()` results carry the call tree, and a served
  app publishes `HostFact::RequestTrace`. It replaces `[serve.trace]` and
  works beside `App::function`. `ripht::execution` re-exports `TracePatterns`
  and `TraceError`, and `Error::Trace` (code `trace.failed`) reports a refused
  selection or an engine started without the tracer.
- `App::extensions(build)` serves an app with extensions: Rust routes mounted
  beside PHP and, with `native-functions`, offload jobs, duplex endpoints and
  extension native functions in the linked workers. The parent and every worker
  call `build` for their own set, and a worker whose set differs is refused at
  its handshake. `send()` and `output()` on such an app return
  `AppRequestError::ExtensionsNeedServe`; a bundled worker source refuses it
  with `ServeErrorKind::Extensions`.
- `ripht::worker::dispatch_with` is available with `serve`, without
  `native-functions`.
- First release: the public facade for embedded PHP execution and serving.
- `extension_dir` defaults to `lib/php/extensions` under the install root for
  a PHP command on Unix (the directory above the executable's `bin`) and under
  the runtime bundle's root for a serve worker; `php.ini`, and a command's `-c`
  and `-d`, override it. A root whose `lib/php/extensions` path is not UTF-8 refuses to
  start: a PHP command with `CommandConfigError::NonUtf8ExtensionDir`, and a
  serve worker with an `ApplicationWorkerErrorKind::Configure` error whose
  source is that error.
- A runtime bundle that records a PHP release other than the one the binary
  links, compared as the whole `PHP_VERSION` (`8.6.0RC6` is not `8.6.0`), is
  refused by name: serve startup fails with `ServeErrorKind::PhpVersionMismatch`
  before any worker starts, and the standard worker refuses it before announcing
  readiness.
