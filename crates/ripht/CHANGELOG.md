# Changelog

## [0.4.0-beta.4] - Unreleased

### Added
- `NativeNamespace` builds typed functions under one validated PHP namespace,
  and `App::functions` registers several at once.
- `NativeFunction::name`, `NativeFunction::namespace` and
  `NativeFunction::php_declaration`, which prints the PHP stub declaration
  (`function slugify(string $text): string {}`).
- `NativeFunctionError::ExtensionDuplicate`: `App::serve` refuses an app
  function whose PHP name an extension of the app also registers.

### Changed
- **Breaking:** `advanced::build` re-exports `LINK_PLAN_SCHEMA_VERSION`,
  `LinkPlanSchema` and `link_plan_schema`, and no longer re-exports
  `validate_static_runtime_contract`.
- A typed function's name may be namespaced (`Acme\Text\slugify`); one leading
  `\` is dropped. Function, extension native and parameter names follow PHP's
  rules for names a script could declare: a keyword short name, a first segment
  `namespace` and the parameter name `$this` are refused, and identifiers may
  use bytes `0x80`-`0xff`.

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
