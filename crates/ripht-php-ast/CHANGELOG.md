# Changelog

## [Unreleased]

### Added

- `DeclarationKind::EnumCase` (`"enum-case"`) and
  `CodeNodeKind::StaticPropertyAccess` (`"static-property-access"`).
- Indexing covers nested declarations, anonymous classes
  (`App\Base@anonymous` / `class@anonymous`), promoted constructor properties,
  enum cases, enum interfaces, callables (such as `strlen(...)`), and static
  property accesses.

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
- **Breaking:** `SourceEngineBuilder::build()` returns `SourceEngine` directly
  instead of `Result<SourceEngine, SourceError>`.
- **Breaking:** `ProjectIndex::query_tokens` returns
  `Result<TokenQueryPayload, SourceError>` and reads tokens from files on demand
  (removing `ProjectSummaryPayload::token_count` and `ProjectIndex::tokens`).
- **Breaking:** `file` fields on AST records are `Option<Arc<str>>` (omitted in
  JSON when `None`).
- **Breaking:** JSON requests (`SourceRequest` and query structs) reject unknown
  fields (`deny_unknown_fields`), `vendor_scope` in `SourceRequest::ParseFile`
  included.
- **Breaking:** The text of `SourceError` holds the cause, also the system's
  error for an invalid project root, and `source()` does not repeat it.
- Source facts carry fully qualified attribute names and match rules by full or
  short name.
- `TypeQuery` class, interface, trait, and attribute filters match
  case-insensitively.
- Generic build and cache directories (`build`, `cache`, `coverage`, `dist`,
  `storage`, `target`, `tmp`, `var`) are skipped only directly below the project
  root; `vendor`, `node_modules`, `__pycache__`, and hidden entries stay skipped
  at any depth.
- Unreadable directories, non-UTF-8 filenames, and non-regular files below the
  root are recorded in `ProjectIndex::errors()` while indexing continues for the
  rest of the project.
- Project cache keeps one entry per `(root, vendor_scope)` and evicts
  least-recently-used indexes first.

### Fixed

- Property declarations are not listed as symbol references, visibility does not
  depend on modifier order, and a property with only asymmetric write
  visibility (`private(set)`) reports `visibility: null`.
- `namespace\...` class names resolve according to PHP rules.
- Parsing from memory and from disk strips UTF-8 BOMs identically.
- Files with very long expressions (up to ~100,000 terms) are indexed on the
  engine's larger worker stack instead of overflowing the caller stack.

### Removed

- **Breaking:** `DiagnosticRecord`, `DiagnosticSeverity`, `DiagnosticSpan`,
  `DiagnosticLocation`, `DiagnosticSource`, `DiagnosticProvenance`,
  `DiagnosticLocationError`, `DiagnosticRecordError` and
  `DiagnosticRecordField`, which the parser and the index never returned or
  took. Syntax errors are `ParseErrorRecord`.
- **Breaking:** `dispatch_query_json` and `JsonSourceAdapter::dispatch_named`.
  Use `JsonSourceAdapter::dispatch`.
- **Breaking:** `error_json` and `ErrorPayload`. `JsonSourceAdapter::dispatch`
  still returns a JSON object with `"ok": false` and a `"message"` for a failed
  request.
- **Breaking:** `ProjectIndex::types_matching`. Use `ProjectIndex::query_types`.
- **Breaking:** `SourceEngine::process_id`. Use
  `SourceEngine::is_current_process`.
- **Breaking:** `SourceMetadata::source`, `SourceMetadata::project`,
  `TypeRecord::with_relative_file`, and `with_file` on the other records. The
  fields are public.
- **Breaking:** `ProjectSourcePolicy::excluding_extension`,
  `ProjectIndex::{tokens, tokens_matching, declarations_matching,
  nodes_matching, references_matching, source_facts_matching}` (use `query_*`),
  and `SourceError::{PathContainsNul, NotRegularFile}`.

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
