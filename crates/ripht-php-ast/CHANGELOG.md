# Changelog

## [Unreleased]

### Changed

- **Breaking:** `SOURCE_SCHEMA_VERSION` bumped from `1` to `2`:
  `SourceMetadata::generation` -> `revision`, `TypeRecord::relative_file` ->
  `file`, and `TypeQuery::relative_file` -> `file` (direct JSON keys, no
  alias to the old spellings).
- **Breaking:** `ProjectIndex::{all_declarations -> declarations,
  declarations -> declarations_of_kind, generation -> revision}`;
  `SourceError::GenerationOverflow` -> `RevisionOverflow`;
  `SourceEngine::index_project` -> `project_summary`.
- **Breaking:** Replaced `include_vendor: bool` with closed `VendorScope`
  (`Exclude` / `Include`) across `SourceEngine`, `SourceRequest`,
  `ProjectSourcePolicy`, `project_php_files`, and `project_watch_directories`.
- **Breaking:** Replaced closed-set `&'static str` / `Option<String>` `kind`
  fields with closed typed enums (preserving the exact JSON strings):
  `DeclarationKind` (now `Serialize`/`Deserialize`), `TypeKind`, `CodeNodeKind`,
  `ReferenceKind`, `SourceFactKind`, `TargetKind`, `TypeQueryFilter`,
  `Visibility`, `WriteVisibility`, and `PropertyShape`.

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
