# Changelog

## [Unreleased]

### Removed

- `DiagnosticRecord`, `DiagnosticSeverity`, `DiagnosticSpan`,
  `DiagnosticLocation`, `DiagnosticSource`, `DiagnosticProvenance`,
  `DiagnosticLocationError`, `DiagnosticRecordError` and
  `DiagnosticRecordField`, which the parser and the index never returned or
  took. Syntax errors are `ParseErrorRecord`.
- `dispatch_query_json` and `JsonSourceAdapter::dispatch_named`. Use
  `JsonSourceAdapter::dispatch`.
- `error_json` and `ErrorPayload`. `JsonSourceAdapter::dispatch` still returns a
  JSON object with `"ok": false` and a `"message"` for a failed request.
- `ProjectIndex::types_matching`. Use `ProjectIndex::query_types`.
- `SourceEngine::process_id`. Use `SourceEngine::is_current_process`.
- `SourceMetadata::source`, `SourceMetadata::project`,
  `TypeRecord::with_relative_file`, and `with_file` on the other records. The
  fields are public.

## [0.4.0-beta.13] - 2026-12-28

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.12] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.11] - 2026-12-27

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.10] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.9] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.8] - 2026-12-26

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.6] - 2026-12-21

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.5] - 2026-12-20

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.4] - 2026-12-18

### Changed
- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.3] - 2026-12-13

### Added
- First release: typed PHP source parsing, indexing, and queries.
