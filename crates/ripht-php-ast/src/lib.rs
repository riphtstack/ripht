#![warn(missing_docs)]

//! Parse PHP source code and index entire PHP projects from Rust without PHP installed.
//!
//! `ripht-php-ast` uses [Mago](https://github.com/carthage-software/mago)'s PHP parser to inspect
//! PHP files, code snippets, and full project directories with zero PHP binary or runtime
//! dependencies. Use it to build linters, architecture checks in CI, code maps, documentation
//! generators, or editor tools.
//!
//! # Quick start: parse a PHP snippet
//!
//! Create a [`SourceEngine`] and call [`SourceEngine::parse`] to inspect declarations, types,
//! references, tokens, and parse errors in one pass:
//!
//! ```rust
//! use ripht_php_ast::{DeclarationKind, ReferenceKind, SourceEngine};
//!
//! let engine = SourceEngine::builder().build();
//! let parsed = engine.parse(
//!     br#"<?php
//! namespace App;
//!
//! final class Greeter {
//!     public function greet(string $name): string {
//!         return sprintf('Hello, %s', $name);
//!     }
//! }
//! "#,
//!     Some("src/Greeter.php"),
//! );
//!
//! assert!(!parsed.has_errors);
//! assert!(parsed.declarations.iter().any(|d| {
//!     d.kind == DeclarationKind::Method && d.fqn == "App\\Greeter::greet"
//! }));
//! assert!(parsed.references.iter().any(|r| {
//!     r.kind == ReferenceKind::Function && r.name == "sprintf"
//! }));
//! ```
//!
//! # What the parser and index extract
//!
//! Every parse ([`ParsePayload`]) and project snapshot (`ProjectIndex`, on macOS and Linux)
//! collects the same structured records:
//!
//! - **Declarations** ([`DeclarationRecord`], [`DeclarationKind`], [`DeclarationQuery`]): classes,
//!   interfaces, traits, enums, functions, constants, class constants, methods, properties, and
//!   enum cases, at any depth in the file, each with its namespace, fully qualified name, and
//!   line/column span.
//! - **Types** ([`TypeRecord`], [`TypeQuery`]): `abstract`, `final`, and `readonly` modifiers,
//!   parent classes/interfaces (`extends`), implemented interfaces (`implements`), used traits,
//!   PHP attributes, and declared member names.
//! - **References** ([`ReferenceRecord`], [`ReferenceQuery`]): every variable, function call,
//!   method call, static method call, constant access, property access, and class constant access,
//!   along with its receiver text (such as `$this` or `Order`) and enclosing declaration.
//! - **Syntax nodes & tokens** ([`CodeNodeRecord`], [`NodeQuery`], [`TokenRecord`], [`TokenQuery`]):
//!   structural AST nodes and raw lexer tokens with exact byte offsets and line/column spans.
//! - **Attributes & conventions** ([`SourceFactRecord`], [`SourceFactPolicy`], [`SourceFactQuery`]):
//!   PHP attributes on declarations and parameters, plus optional caller-configured patterns such
//!   as injection attributes, validation attributes, and entrypoint method signatures.
//! - **Parse errors** ([`ParseErrorRecord`]): lexer and parser errors per file. This crate does
//!   not run type checking or lint rules of its own.
//!
//! # What is resolved vs. syntactic-only
//!
//! - **Resolved from source**: Declaration `fqn` values include their enclosing namespace and
//!   declaring type. Type relationships on [`TypeRecord`] (`extends`, `implements`, `traits`, and
//!   `attributes`) resolve short names against the file's `namespace` and `use` imports. When
//!   querying a project index, [`TypeQuery::implements`] walks `implements` and `extends` chains
//!   transitively across all indexed types.
//! - **Syntactic only**: [`ReferenceRecord`] entries record what was written in source — for
//!   example, that `greet` is called on line 22 inside `App\Controller::index`, or that
//!   `$repo->findByEmail()` is called with receiver `$repo`. References do not resolve cross-file
//!   call targets, infer variable types, or trace runtime indirection.
//!
//! # Indexing a whole PHP project
//!
//! On macOS and Linux, [`SourceEngine`] indexes every PHP file under a project root in parallel,
//! caches immutable `ProjectIndex` snapshots, and skips `vendor/` by default so you can inspect a
//! repository before running `composer install`. Calling `index` again while files are unchanged
//! reuses the cached snapshot without reparsing.
//!
//! ```rust
//! # #[cfg(any(target_os = "linux", target_os = "macos"))]
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! # let dir = tempfile::tempdir()?;
//! # std::fs::create_dir_all(dir.path().join("src"))?;
//! # std::fs::write(
//! #     dir.path().join("src/Greeter.php"),
//! #     "<?php\nnamespace App;\nfunction greet(string $name): string { return $name; }\n",
//! # )?;
//! # let project_root = dir.path();
//! use ripht_php_ast::{DeclarationKind, ProjectSourcePolicy, SourceEngine, VendorScope};
//!
//! let engine = SourceEngine::builder()
//!     .project_policy(ProjectSourcePolicy::common())
//!     .build();
//!
//! let index = engine.index(project_root, VendorScope::Exclude, None)?;
//! let functions = index.declarations_of_kind(DeclarationKind::Function);
//!
//! assert_eq!(functions.len(), 1);
//! assert_eq!(functions[0].fqn, "App\\greet");
//! assert_eq!(functions[0].file.as_deref(), Some("src/Greeter.php"));
//! # Ok(())
//! # }
//! # #[cfg(not(any(target_os = "linux", target_os = "macos")))]
//! # fn main() {}
//! ```
//!
//! # Platform support
//!
//! - **macOS, Linux, and Windows**: Single-file and in-memory parsing ([`SourceEngine::parse`],
//!   [`SourceEngine::parse_file`]), inline expression detection ([`final_expression_range`]), and
//!   all record/query types.
//! - **macOS and Linux**: Whole-project indexing (`SourceEngine::index`, `ProjectIndex`,
//!   `project_php_files`, `project_watch_directories`). Symbolic links below the root are never
//!   followed.
//!
//! # JSON adapter and REPL helper
//!
//! - Use [`JsonSourceAdapter`] to accept tagged [`SourceRequest`] JSON objects and return
//!   serialized query payloads.
//! - Use [`final_expression_range`] to locate a trailing PHP expression in a snippet (for example,
//!   when wrapping REPL input to `return` its last value).

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::Path;

use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::Program;
use mago_syntax::lexer::Lexer;
use mago_syntax::parser::parse_file;
use mago_syntax::settings::LexerSettings;
use mago_syntax::token::Token;
use mago_syntax_core::input::Input;
use serde::Serialize;

mod collector;
mod engine;
mod error;
mod inline;
mod names;
mod policy;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod project;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod query;
mod records;
mod request;
mod source_facts;
mod type_syntax;

pub use engine::{JsonSourceAdapter, SourceEngine, SourceEngineBuilder};
pub use error::{InvalidRootReason, SourceError, SourceInputError};
pub use inline::final_expression_range;
pub use policy::{ProjectSourcePolicy, SourceFactPolicy};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use project::{ProjectIndex, project_php_files, project_watch_directories};
pub use records::{
    CodeNodeKind, CodeNodeRecord, DeclarationKind, DeclarationQueryPayload, DeclarationRecord,
    NodeQueryPayload, ParseErrorRecord, ParsePayload, ProjectIndexPayload, PropertyShape,
    ReferenceKind, ReferenceQueryPayload, ReferenceRecord, SignatureParameterRecord,
    SourceFactKind, SourceFactQueryPayload, SourceFactRecord, SourceFileIdentityRecord,
    SourceFileRecord, SourceMetadata, SpanRecord, TargetKind, TokenQueryPayload, TokenRecord,
    TypeKind, TypeQueryFilter, TypeQueryPayload, TypeQueryWarningRecord, TypeRecord, VendorScope,
    Visibility, WriteVisibility,
};
pub use request::{
    DeclarationQuery, NodeQuery, ReferenceQuery, SourceFactQuery, SourceRequest, TokenQuery,
    TypeQuery,
};

const INLINE_PREFIX: &str = "<?php\n";
const BYTE_ORDER_MARK: &[u8] = b"\xef\xbb\xbf";
const DEFAULT_INLINE_NAME: &str = "ripht://source.php";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAGO_VERSION: &str = "1.43.0";

struct AnalysisSource {
    file: File,
    /// Offsets in the caller's source at which a line starts.
    lines: Vec<u32>,
    /// Length of the `<?php\n` put before a snippet; `0` for a whole file.
    prefix_len: u32,
}

fn parse_source_bytes(
    source: &[u8],
    name: Option<&str>,
    fact_policy: &SourceFactPolicy,
) -> ParsePayload {
    let name = name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(DEFAULT_INLINE_NAME);

    parse_payload(&AnalysisSource::inline(name, source), fact_policy)
}

pub(crate) fn source_bytes(
    source: Option<String>,
    source_hex: Option<String>,
) -> Result<Vec<u8>, SourceInputError> {
    match (source, source_hex) {
        (_, Some(source_hex)) => decode_hex(&source_hex),
        (Some(source), None) => Ok(source.into_bytes()),
        (None, None) => Err(SourceInputError::Missing),
    }
}

fn decode_hex(hex: &str) -> Result<Vec<u8>, SourceInputError> {
    if !hex.len().is_multiple_of(2) {
        return Err(SourceInputError::OddHexLength);
    }

    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[high, low]| {
            let high = decode_hex_digit(high)?;

            let low = decode_hex_digit(low)?;

            Ok((high << 4) | low)
        })
        .collect()
}

fn decode_hex_digit(byte: u8) -> Result<u8, SourceInputError> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(SourceInputError::InvalidHexDigit),
    }
}

fn parse_file_path(
    path: &Path,
    fact_policy: &SourceFactPolicy,
) -> Result<ParsePayload, SourceError> {
    let name = path.to_str().ok_or_else(|| SourceError::NonUtf8Path {
        path: path.to_path_buf(),
        description: "PHP source path",
    })?;
    let contents = std::fs::read(path).map_err(|source| SourceError::SourceRead {
        path: path.to_path_buf(),
        source,
    })?;

    Ok(parse_payload(
        &AnalysisSource::new(name, contents, 0),
        fact_policy,
    ))
}

/// Parses a file without its tokens, which an index leaves out.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn parse_project_file(
    relative: &str,
    contents: Vec<u8>,
    fact_policy: &SourceFactPolicy,
) -> ParsePayload {
    let source = AnalysisSource::new(relative, contents, 0);
    let lexer_errors = lex(&source, |_, _| {});

    parse_without_tokens(&source, lexer_errors, fact_policy)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn project_file_tokens(relative: &str, contents: Vec<u8>, query: &TokenQuery) -> Vec<TokenRecord> {
    let source = AnalysisSource::new(relative, contents, 0);
    let relative = std::sync::Arc::from(relative);
    let mut tokens = Vec::new();
    lex(&source, |token, span| {
        if query.matches(token.kind, &String::from_utf8_lossy(token.value)) {
            tokens.push(token_record(&source, token, span).with_file(&relative));
        }
    });

    tokens
}

fn parse_payload(source: &AnalysisSource, fact_policy: &SourceFactPolicy) -> ParsePayload {
    let mut tokens = Vec::new();
    let lexer_errors = lex(source, |token, span| {
        tokens.push(token_record(source, token, span));
    });

    ParsePayload {
        tokens,
        ..parse_without_tokens(source, lexer_errors, fact_policy)
    }
}

fn parse_without_tokens(
    source: &AnalysisSource,
    lexer_errors: Vec<ParseErrorRecord>,
    fact_policy: &SourceFactPolicy,
) -> ParsePayload {
    let arena = LocalArena::new();
    let file = &source.file;
    let program = parse_file(&arena, file);
    let errors = dedupe_errors(
        collect_errors(source, program)
            .into_iter()
            .chain(lexer_errors)
            .collect(),
    );
    let collected = collector::collect(source, program, fact_policy);

    ParsePayload {
        meta: SourceMetadata::source(source_fingerprint(source.original())),
        ok: true,
        file: SourceFileRecord {
            id: file.id.as_u64().to_string(),
            name: String::from_utf8_lossy(&file.name).into_owned(),
            wrapped: source.is_wrapped(),
        },
        has_errors: program.has_errors() || !errors.is_empty(),
        errors,
        tokens: Vec::new(),
        declarations: collected.declarations,
        types: collected.types,
        nodes: collected.nodes,
        references: collected.references,
        source_facts: collected.source_facts,
    }
}

pub(crate) fn encode_json<T>(payload: &T) -> String
where
    T: Serialize,
{
    serde_json::to_string(payload).unwrap_or_else(|error| {
        engine::error_json(format!("failed to encode code query result: {error}"))
    })
}

impl AnalysisSource {
    fn inline(name: &str, source: &[u8]) -> Self {
        if is_whole_file(source) {
            return Self::new(name, source.to_vec(), 0);
        }

        Self::new(name, wrap_snippet(source), INLINE_PREFIX.len() as u32)
    }

    fn new(name: &str, contents: Vec<u8>, prefix_len: u32) -> Self {
        let mut lines = vec![0];

        for (offset, byte) in contents[prefix_len as usize..].iter().enumerate() {
            if *byte == b'\n' {
                lines.push((offset + 1) as u32);
            }
        }

        Self {
            file: File::ephemeral(Cow::Owned(name.as_bytes().to_vec()), Cow::Owned(contents)),
            lines,
            prefix_len,
        }
    }

    /// The caller's source, without the opening tag put before a snippet.
    fn original(&self) -> &[u8] {
        &self.file.contents[self.prefix_len as usize..]
    }

    fn is_wrapped(&self) -> bool {
        self.prefix_len > 0
    }

    fn contains_source_span(&self, span: Span) -> bool {
        span.end.offset > self.prefix_len || !self.is_wrapped()
    }

    fn span_record(&self, span: Span) -> SpanRecord {
        let start_offset = self.source_offset(span.start.offset);

        let end_offset = self.source_offset(span.end.offset);

        SpanRecord {
            start_offset,
            end_offset,
            start_line: self.line_number(start_offset) + 1,
            start_column: self.column_number(start_offset) + 1,
            end_line: self.line_number(end_offset) + 1,
            end_column: self.column_number(end_offset) + 1,
        }
    }

    fn source_offset(&self, parsed_offset: u32) -> u32 {
        parsed_offset.saturating_sub(self.prefix_len)
    }

    fn line_number(&self, offset: u32) -> u32 {
        let offset = offset.min(self.original().len() as u32);

        self.lines
            .binary_search(&offset)
            .unwrap_or_else(|next_line| next_line.saturating_sub(1)) as u32
    }

    fn column_number(&self, offset: u32) -> u32 {
        let offset = offset.min(self.original().len() as u32);
        let line = self.line_number(offset) as usize;

        offset - self.lines[line]
    }

    fn source_text(&self, span: Span) -> Option<String> {
        if !self.contains_source_span(span) {
            return None;
        }

        let start = self.source_offset(span.start.offset) as usize;
        let end = self.source_offset(span.end.offset) as usize;

        if start > end || end > self.original().len() {
            return None;
        }

        Some(String::from_utf8_lossy(&self.original()[start..end]).into_owned())
    }
}

/// `snippet` after an opening tag. PHP code cannot start with a byte order mark, so spaces take its
/// place and every offset stays the same.
fn wrap_snippet(snippet: &[u8]) -> Vec<u8> {
    let tag = INLINE_PREFIX.as_bytes();

    match snippet.strip_prefix(BYTE_ORDER_MARK) {
        Some(code) => [tag, b"   ", code].concat(),
        None => [tag, snippet].concat(),
    }
}

/// Whether `source` starts outside PHP code, as a file does. The only PHP code that starts with
/// `<` is a heredoc.
fn is_whole_file(source: &[u8]) -> bool {
    let source = source.strip_prefix(BYTE_ORDER_MARK).unwrap_or(source);
    let after_shebang = match source.strip_prefix(b"#!") {
        Some(line) => line.splitn(2, |byte| *byte == b'\n').nth(1).unwrap_or(b""),
        None => source,
    };
    let start = after_shebang.trim_ascii_start();

    start.starts_with(b"<") && !start.starts_with(b"<<<")
}

fn dedupe_errors(errors: Vec<ParseErrorRecord>) -> Vec<ParseErrorRecord> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();

    for error in errors {
        let key = (
            error.message.clone(),
            error.span.start_offset,
            error.span.end_offset,
        );
        if seen.insert(key) {
            deduped.push(error);
        }
    }

    deduped
}

fn source_fingerprint(contents: &[u8]) -> String {
    blake3::hash(contents).to_hex().to_string()
}

fn collect_errors(source: &AnalysisSource, program: &Program<'_>) -> Vec<ParseErrorRecord> {
    program
        .errors
        .iter()
        .map(|error| ParseErrorRecord {
            message: error.to_string(),
            span: source.span_record(error.span()),
            file: None,
        })
        .collect()
}

/// Calls `on_token` for each token of the caller's source and returns the lexer's errors.
fn lex(
    source: &AnalysisSource,
    mut on_token: impl FnMut(&Token<'_>, Span),
) -> Vec<ParseErrorRecord> {
    let file = &source.file;
    let input = Input::new(file.id, file.contents.as_ref());
    let mut lexer = Lexer::new(input, LexerSettings::default());
    let mut errors = Vec::new();

    while let Some(token) = lexer.advance() {
        let token = match token {
            Ok(token) => token,
            Err(error) => {
                errors.push(ParseErrorRecord {
                    message: error.to_string(),
                    span: source.span_record(error.span()),
                    file: None,
                });

                continue;
            }
        };

        let span = token.span_for(file.id);
        if source.contains_source_span(span) {
            on_token(&token, span);
        }
    }

    errors
}

fn token_record(source: &AnalysisSource, token: &Token<'_>, span: Span) -> TokenRecord {
    TokenRecord {
        kind: token.kind.to_string(),
        text: String::from_utf8_lossy(token.value).into_owned(),
        span: source.span_record(span),
        file: None,
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::MAGO_VERSION;

    /// The parser version is part of an index's fingerprint, so it has to be the one in use.
    #[test]
    fn mago_version_matches_workspace_pin() {
        let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
        let Ok(workspace) = std::fs::read_to_string(manifest) else {
            // A packaged crate has no workspace manifest beside it.
            return;
        };
        let pin = workspace
            .lines()
            .find_map(|line| line.strip_prefix("mago-syntax = \"="))
            .and_then(|rest| rest.strip_suffix('"'))
            .expect("workspace Cargo.toml pins mago-syntax exactly");

        assert_eq!(MAGO_VERSION, pin);
    }
}
