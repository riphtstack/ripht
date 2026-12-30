# Changelog

## [0.4.0-beta.15] - 2026-12-30

### Changed

- Released at the workspace version; the public API is unchanged.

## [0.4.0-beta.14] - 2026-12-29

### Breaking changes

- `SOURCE_SCHEMA_VERSION` is `2`. In JSON, `generation` is `revision`,
  `relative_file` is `file`, and `include_vendor` is `vendor_scope`, which takes
  `"include"` or `"exclude"`.
- `VendorScope` (`Exclude`, `Include`) replaces `include_vendor: bool` in
  `SourceEngine`, `SourceRequest`, `ProjectSourcePolicy`, `project_php_files`
  and `project_watch_directories`.
- Fields that held a kind as a string hold an enum: `DeclarationKind`,
  `TypeKind`, `CodeNodeKind`, `ReferenceKind`, `SourceFactKind`, `TargetKind`,
  `TypeQueryFilter`, `Visibility`, `WriteVisibility` or `PropertyShape`. Their
  JSON strings are the same.
- The `file` of a record is an `Option<Arc<str>>`, left out of the JSON when it
  is `None`.
- JSON requests (`SourceRequest` and the query structs) refuse unknown fields.
- `SourceEngineBuilder::build` returns a `SourceEngine` instead of a `Result`.
- `ProjectIndex::query_tokens` returns `Result<TokenQueryPayload, SourceError>`
  and reads the tokens from the files on each call. `ProjectIndex::tokens` and
  `ProjectSummaryPayload::token_count` are gone.
- `ProjectIndex::declarations` returns every declaration, as
  `all_declarations` did. For one kind, call `declarations_of_kind`.
- The text of `SourceError` holds the cause, also the system's error for an
  invalid project root, and `source()` does not repeat it.

#### Renamed or replaced

| Old | New |
| --- | --- |
| `ProjectIndex::declarations(kind)` | `ProjectIndex::declarations_of_kind` |
| `ProjectIndex::all_declarations` | `ProjectIndex::declarations` |
| `ProjectIndex::generation` | `ProjectIndex::revision` |
| `ProjectIndex::types_matching` | `ProjectIndex::query_types` |
| `ProjectIndex::tokens_matching` | `ProjectIndex::query_tokens` |
| `ProjectIndex::declarations_matching` | `ProjectIndex::query_declarations` |
| `ProjectIndex::nodes_matching` | `ProjectIndex::query_nodes` |
| `ProjectIndex::references_matching` | `ProjectIndex::query_references` |
| `ProjectIndex::source_facts_matching` | `ProjectIndex::query_source_facts` |
| `SourceEngine::index_project` | `SourceEngine::project_summary` |
| `SourceEngine::process_id` | `SourceEngine::is_current_process` |
| `SourceError::GenerationOverflow` | `SourceError::RevisionOverflow` |
| `SourceMetadata::generation` | `SourceMetadata::revision` |
| `TypeRecord::relative_file` | `TypeRecord::file` |
| `TypeQuery::relative_file` | `TypeQuery::file` |
| `DiagnosticRecord` | `ParseErrorRecord`, with the public fields `message`, `span` and `file` instead of methods |
| `dispatch_query_json`, `error_json`, `JsonSourceAdapter::dispatch_named` | `JsonSourceAdapter::dispatch` |

#### Removed

- `DiagnosticSeverity`, `DiagnosticSpan`, `DiagnosticLocation`,
  `DiagnosticSource`, `DiagnosticProvenance`, `DiagnosticLocationError`,
  `DiagnosticRecordError` and `DiagnosticRecordField`, which the parser and the
  index never returned or took.
- `ErrorPayload`. For a failed request, `JsonSourceAdapter::dispatch` still
  returns a JSON object with `"ok": false` and a `"message"`.
- `SourceMetadata::source`, `SourceMetadata::project`,
  `TypeRecord::with_relative_file`, and `with_file` on the other records. The
  fields are public.
- `ProjectSourcePolicy::excluding_extension` and
  `SourceError::{PathContainsNul, NotRegularFile}`.

### Added

- The index has nested declarations, anonymous classes (`App\Base@anonymous`,
  `class@anonymous`), promoted constructor properties, enum cases
  (`DeclarationKind::EnumCase`), the interfaces of enums, callables such as
  `strlen(...)`, and accesses to static properties
  (`CodeNodeKind::StaticPropertyAccess`).

### Changed

- Source facts hold fully qualified attribute names, and rules match them by
  full or short name.
- The class, interface, trait and attribute filters of `TypeQuery` ignore letter
  case.
- `build`, `cache`, `coverage`, `dist`, `storage`, `target`, `tmp` and `var` are
  skipped only directly below the project root. `vendor`, `node_modules`,
  `__pycache__` and hidden entries are skipped at any depth.
- A directory that cannot be read, a file name that is not UTF-8 and anything
  that is not a regular file is listed in `ProjectIndex::errors`, and the rest
  of the project is indexed.
- The engine keeps one index for each root and `VendorScope`, and drops the one
  used longest ago first.

### Fixed

- Property declarations are not listed as symbol references, visibility does not
  depend on the order of modifiers, and a property with only `private(set)` or
  the like has `visibility: null`.
- `namespace\...` class names resolve as in PHP.
- Source that starts with a UTF-8 byte-order mark parses from memory as it does
  from disk, also without `<?php`.
- Very long expressions, up to about 100,000 terms, are indexed instead of
  overflowing the stack.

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
