# Changelog

## [0.3.0-beta.1] - Unreleased

### Added
- First release: the public facade for embedded PHP execution and serving.
- `extension_dir` defaults to `lib/php/extensions` under the install root for
  a PHP command on Unix (the directory above the executable's `bin`) and under
  the runtime bundle's root for a serve worker; `php.ini`, and a command's `-c`
  and `-d`, override it. A root whose `lib/php/extensions` path is not UTF-8 refuses to
  start: a PHP command with `CommandConfigError::NonUtf8ExtensionDir`, and a
  serve worker with an `ApplicationWorkerErrorKind::Configure` error whose
  source is that error.
