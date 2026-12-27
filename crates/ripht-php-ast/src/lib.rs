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
//! use ripht_php_ast::{DeclarationKind, SourceEngine};
//!
//! let engine = SourceEngine::builder().build()?;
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
//!     d.kind == DeclarationKind::Method.as_str() && d.fqn == "App\\Greeter::greet"
//! }));
//! assert!(parsed.references.iter().any(|r| {
//!     r.kind == "function" && r.name == "sprintf"
//! }));
//! # Ok::<(), ripht_php_ast::SourceError>(())
//! ```
//!
//! # What the parser and index extract
//!
//! Every parse ([`ParsePayload`]) and project snapshot (`ProjectIndex`, on macOS and Linux)
//! collects the same structured records:
//!
//! - **Declarations** ([`DeclarationRecord`], [`DeclarationKind`], [`DeclarationQuery`]): classes,
//!   interfaces, traits, enums, functions, constants, class constants, methods, and properties,
//!   each with its namespace, fully qualified name, and line/column span.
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
//! use ripht_php_ast::{DeclarationKind, ProjectSourcePolicy, SourceEngine};
//!
//! let engine = SourceEngine::builder()
//!     .project_policy(ProjectSourcePolicy::common())
//!     .build()?;
//!
//! let index = engine.index(project_root, false, None)?;
//! let functions = index.declarations(DeclarationKind::Function);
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
//!   `project_php_files`, `project_watch_directories`), where every directory component is opened
//!   relative to an open directory descriptor without following symbolic links.
//!
//! # JSON adapter and REPL helper
//!
//! - Use [`JsonSourceAdapter`] or [`dispatch_query_json`] to accept tagged [`SourceRequest`] JSON
//!   objects and return serialized query payloads.
//! - Use [`final_expression_range`] to locate a trailing PHP expression in a snippet (for example,
//!   when wrapping REPL input to `return` its last value).

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;

use mago_allocator::LocalArena;
use mago_database::file::File;
use mago_span::{HasSpan, Span};
use mago_syntax::cst::{
    ClassLikeMember, Constant, Enum, Function, Identifier, LocalIdentifier, Method, Modifier,
    Namespace, Program, Property, PropertyItem, Statement, Trait, UseItem, UseItems,
};
use mago_syntax::lexer::Lexer;
use mago_syntax::parser::parse_file;
use mago_syntax::settings::LexerSettings;
use mago_syntax_core::input::Input;
use serde::Serialize;

mod engine;
mod error;
mod inline;
mod policy;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod project;
mod projection;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod query;
mod records;
mod request;
mod source_facts;

pub use engine::{
    JsonSourceAdapter, SourceEngine, SourceEngineBuilder, dispatch_query_json, error_json,
};
pub use error::{InvalidRootReason, SourceError, SourceInputError};
pub use inline::final_expression_range;
pub use policy::{ProjectSourcePolicy, SourceFactPolicy};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use project::{ProjectIndex, project_php_files, project_watch_directories};
pub use records::{
    CodeNodeRecord, DeclarationKind, DeclarationQueryPayload, DeclarationRecord,
    DiagnosticLocation, DiagnosticLocationError, DiagnosticProvenance, DiagnosticRecord,
    DiagnosticRecordError, DiagnosticRecordField, DiagnosticSeverity, DiagnosticSource,
    DiagnosticSpan, ErrorPayload, NodeQueryPayload, ParseErrorRecord, ParsePayload,
    ProjectIndexPayload, ReferenceQueryPayload, ReferenceRecord, SignatureParameterRecord,
    SourceFactQueryPayload, SourceFactRecord, SourceFileIdentityRecord, SourceFileRecord,
    SourceMetadata, SpanRecord, TokenQueryPayload, TokenRecord, TypeQueryPayload,
    TypeQueryWarningRecord, TypeRecord,
};
pub use request::{
    DeclarationQuery, NodeQuery, ReferenceQuery, SourceFactQuery, SourceRequest, TokenQuery,
    TypeQuery,
};

const INLINE_PREFIX: &str = "<?php\n";
const DEFAULT_INLINE_NAME: &str = "ripht://source.php";
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAGO_VERSION: &str = "1.43.0";

struct AnalysisSource {
    file: File,
    map: SourceMap,
}

struct SourceMap {
    original: Vec<u8>,
    lines: Vec<u32>,
    prefix_len: u32,
    wrapped: bool,
}

#[derive(Clone, Default)]
struct DeclarationContext {
    namespace: Option<String>,
    declaring_type: Option<String>,
}

#[derive(Clone, Default)]
struct TypeContext {
    namespace: Option<String>,
    imports: BTreeMap<String, String>,
}

fn parse_source_bytes(
    source: &[u8],
    name: Option<&str>,
    fact_policy: &SourceFactPolicy,
) -> ParsePayload {
    let name = name
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(DEFAULT_INLINE_NAME);

    let (source, map) = SourceMap::inline(source);

    let file = File::ephemeral(Cow::Owned(name.as_bytes().to_vec()), Cow::Owned(source));

    let source = AnalysisSource { file, map };

    parse_file_payload_record(&source, fact_policy)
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
    let file = File::ephemeral(Cow::Owned(name.as_bytes().to_vec()), Cow::Owned(contents));

    let source = AnalysisSource {
        map: SourceMap::file(&file),
        file,
    };

    Ok(parse_file_payload_record(&source, fact_policy))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn parse_project_file_payload(
    relative: &str,
    contents: Vec<u8>,
    fact_policy: &SourceFactPolicy,
) -> ParsePayload {
    let source = AnalysisSource {
        map: SourceMap::new(contents.clone(), 0, false),
        file: File::ephemeral(
            Cow::Owned(relative.as_bytes().to_vec()),
            Cow::Owned(contents),
        ),
    };

    parse_file_payload_record(&source, fact_policy)
}

fn parse_file_payload_record(
    source: &AnalysisSource,
    fact_policy: &SourceFactPolicy,
) -> ParsePayload {
    let arena = LocalArena::new();

    let file = &source.file;

    let program = parse_file(&arena, file);

    let (tokens, lexer_errors) = collect_tokens(source);

    let errors = dedupe_errors(
        collect_errors(source, program)
            .into_iter()
            .chain(lexer_errors)
            .collect(),
    );

    let declarations = collect_declarations(source, program);
    let types = collect_types(source, program);

    let (nodes, references) = projection::collect_search_projection(source, program);
    let source_facts = source_facts::collect_source_facts(source, program, fact_policy);

    ParsePayload {
        meta: SourceMetadata::source(source_fingerprint(source.map.original.as_slice())),
        ok: true,
        file: SourceFileRecord {
            id: file.id.as_u64().to_string(),
            name: String::from_utf8_lossy(&file.name).into_owned(),
            wrapped: source.map.wrapped,
        },
        has_errors: program.has_errors() || !errors.is_empty(),
        errors,
        tokens,
        declarations,
        types,
        nodes,
        references,
        source_facts,
    }
}

pub(crate) fn encode_json<T>(payload: &T) -> String
where
    T: Serialize,
{
    serde_json::to_string(payload)
        .unwrap_or_else(|error| error_json(format!("failed to encode code query result: {error}")))
}

impl SourceMap {
    fn inline(source: &[u8]) -> (Vec<u8>, Self) {
        let trimmed = trim_start_ascii(source);
        if trimmed.starts_with(b"<?php")
            || trimmed.starts_with(b"<?=")
            || trimmed.starts_with(b"<? ")
        {
            return (source.to_vec(), Self::new(source.to_vec(), 0, false));
        }

        let mut wrapped = INLINE_PREFIX.as_bytes().to_vec();
        wrapped.extend_from_slice(source);

        (
            wrapped,
            Self::new(source.to_vec(), INLINE_PREFIX.len() as u32, true),
        )
    }

    fn file(file: &File) -> Self {
        Self::new(file.contents.as_ref().to_vec(), 0, false)
    }

    fn new(original: Vec<u8>, prefix_len: u32, wrapped: bool) -> Self {
        let mut lines = vec![0];

        for (offset, byte) in original.iter().enumerate() {
            if *byte == b'\n' {
                lines.push((offset + 1) as u32);
            }
        }

        Self {
            original,
            lines,
            prefix_len,
            wrapped,
        }
    }

    fn contains_source_span(&self, span: Span) -> bool {
        !self.wrapped || span.end.offset > self.prefix_len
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
        if self.wrapped {
            parsed_offset.saturating_sub(self.prefix_len)
        } else {
            parsed_offset
        }
    }

    fn line_number(&self, offset: u32) -> u32 {
        let offset = offset.min(self.original.len() as u32);

        self.lines
            .binary_search(&offset)
            .unwrap_or_else(|next_line| next_line.saturating_sub(1)) as u32
    }

    fn column_number(&self, offset: u32) -> u32 {
        let offset = offset.min(self.original.len() as u32);
        let line = self.line_number(offset) as usize;

        offset - self.lines[line]
    }

    fn source_text(&self, span: Span) -> Option<String> {
        if !self.contains_source_span(span) {
            return None;
        }

        let start = self.source_offset(span.start.offset) as usize;
        let end = self.source_offset(span.end.offset) as usize;

        if start > end || end > self.original.len() {
            return None;
        }

        Some(String::from_utf8_lossy(&self.original[start..end]).into_owned())
    }
}

fn trim_start_ascii(source: &[u8]) -> &[u8] {
    let first_non_space = source
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(source.len());

    &source[first_non_space..]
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
            span: source.map.span_record(error.span()),
            file: None,
        })
        .collect()
}

fn collect_tokens(source: &AnalysisSource) -> (Vec<TokenRecord>, Vec<ParseErrorRecord>) {
    let file = &source.file;
    let input = Input::new(file.id, file.contents.as_ref());
    let mut lexer = Lexer::new(input, LexerSettings::default());
    let mut tokens = Vec::new();
    let mut errors = Vec::new();

    while let Some(token) = lexer.advance() {
        let token = match token {
            Ok(token) => token,
            Err(error) => {
                errors.push(ParseErrorRecord {
                    message: error.to_string(),
                    span: source.map.span_record(error.span()),
                    file: None,
                });

                continue;
            }
        };

        let span = token.span_for(file.id);
        if !source.map.contains_source_span(span) {
            continue;
        }

        tokens.push(TokenRecord {
            kind: token.kind.to_string(),
            text: String::from_utf8_lossy(token.value).into_owned(),
            span: source.map.span_record(span),
            file: None,
        });
    }

    (tokens, errors)
}

fn collect_declarations(source: &AnalysisSource, program: &Program<'_>) -> Vec<DeclarationRecord> {
    let mut declarations = Vec::new();
    collect_statement_declarations(
        source,
        &DeclarationContext::default(),
        program.statements.as_slice(),
        &mut declarations,
    );
    declarations
}

fn collect_statement_declarations(
    source: &AnalysisSource,
    context: &DeclarationContext,
    statements: &[Statement<'_>],
    declarations: &mut Vec<DeclarationRecord>,
) {
    for statement in statements {
        match statement {
            Statement::Namespace(namespace) => {
                collect_namespace_declarations(source, namespace, declarations)
            }
            Statement::Class(class) => {
                let name = local_name(&class.name);

                let fqn = qualified_name(context.namespace.as_deref(), &name);

                declarations.push(declaration(
                    source,
                    DeclarationKind::Class,
                    &name,
                    context.namespace.clone(),
                    None,
                    fqn.clone(),
                    class.span(),
                    class.name.span(),
                ));

                collect_member_declarations(
                    source,
                    &context.for_type(fqn),
                    class.members.as_slice(),
                    declarations,
                );
            }
            Statement::Interface(interface) => {
                let name = local_name(&interface.name);

                let fqn = qualified_name(context.namespace.as_deref(), &name);

                declarations.push(declaration(
                    source,
                    DeclarationKind::Interface,
                    &name,
                    context.namespace.clone(),
                    None,
                    fqn.clone(),
                    interface.span(),
                    interface.name.span(),
                ));

                collect_member_declarations(
                    source,
                    &context.for_type(fqn),
                    interface.members.as_slice(),
                    declarations,
                );
            }
            Statement::Trait(r#trait) => {
                collect_trait_declarations(source, r#trait, context, declarations)
            }
            Statement::Enum(r#enum) => {
                collect_enum_declarations(source, r#enum, context, declarations)
            }
            Statement::Function(function) => {
                collect_function_declaration(source, function, context, declarations)
            }
            Statement::Constant(constant) => {
                collect_constant_declarations(source, constant, context, declarations)
            }
            _ => {}
        }
    }
}

fn collect_namespace_declarations(
    source: &AnalysisSource,
    namespace: &Namespace<'_>,
    declarations: &mut Vec<DeclarationRecord>,
) {
    let context = DeclarationContext {
        namespace: namespace.name.as_ref().map(identifier_name),
        declaring_type: None,
    };

    collect_statement_declarations(
        source,
        &context,
        namespace.statements().as_slice(),
        declarations,
    );
}

fn collect_types(source: &AnalysisSource, program: &Program<'_>) -> Vec<TypeRecord> {
    let mut types = Vec::new();
    collect_statement_types(
        source,
        &TypeContext {
            namespace: None,
            imports: collect_imports(program.statements.as_slice()),
        },
        program.statements.as_slice(),
        &mut types,
    );
    types
}

fn collect_statement_types(
    source: &AnalysisSource,
    context: &TypeContext,
    statements: &[Statement<'_>],
    types: &mut Vec<TypeRecord>,
) {
    for statement in statements {
        match statement {
            Statement::Namespace(namespace) => collect_namespace_types(source, namespace, types),
            Statement::Class(class) => {
                let name = local_name(&class.name);
                let fqn = qualified_name(context.namespace.as_deref(), &name);
                let members = collect_type_members(context, class.members.as_slice());

                types.push(type_record(
                    source,
                    "class",
                    &name,
                    context.namespace.clone(),
                    fqn,
                    class.span(),
                    class.name.span(),
                    class.modifiers.as_slice(),
                    class
                        .extends
                        .as_ref()
                        .map(|extends| {
                            extends
                                .types
                                .iter()
                                .map(|name| resolve_type_name(context, &identifier_name(name)))
                                .collect()
                        })
                        .unwrap_or_default(),
                    class
                        .implements
                        .as_ref()
                        .map(|implements| {
                            implements
                                .types
                                .iter()
                                .map(|name| resolve_type_name(context, &identifier_name(name)))
                                .collect()
                        })
                        .unwrap_or_default(),
                    members.traits,
                    collect_attribute_names(context, class.attribute_lists.as_slice()),
                    members.methods,
                    members.properties,
                    members.constants,
                ));
            }
            Statement::Interface(interface) => {
                let name = local_name(&interface.name);
                let fqn = qualified_name(context.namespace.as_deref(), &name);
                let members = collect_type_members(context, interface.members.as_slice());

                types.push(type_record(
                    source,
                    "interface",
                    &name,
                    context.namespace.clone(),
                    fqn,
                    interface.span(),
                    interface.name.span(),
                    &[],
                    interface
                        .extends
                        .as_ref()
                        .map(|extends| {
                            extends
                                .types
                                .iter()
                                .map(|name| resolve_type_name(context, &identifier_name(name)))
                                .collect()
                        })
                        .unwrap_or_default(),
                    Vec::new(),
                    members.traits,
                    collect_attribute_names(context, interface.attribute_lists.as_slice()),
                    members.methods,
                    members.properties,
                    members.constants,
                ));
            }
            Statement::Trait(r#trait) => {
                let name = local_name(&r#trait.name);
                let fqn = qualified_name(context.namespace.as_deref(), &name);
                let members = collect_type_members(context, r#trait.members.as_slice());

                types.push(type_record(
                    source,
                    "trait",
                    &name,
                    context.namespace.clone(),
                    fqn,
                    r#trait.span(),
                    r#trait.name.span(),
                    &[],
                    Vec::new(),
                    Vec::new(),
                    members.traits,
                    collect_attribute_names(context, r#trait.attribute_lists.as_slice()),
                    members.methods,
                    members.properties,
                    members.constants,
                ));
            }
            Statement::Enum(r#enum) => {
                let name = local_name(&r#enum.name);
                let fqn = qualified_name(context.namespace.as_deref(), &name);
                let members = collect_type_members(context, r#enum.members.as_slice());

                types.push(type_record(
                    source,
                    "enum",
                    &name,
                    context.namespace.clone(),
                    fqn,
                    r#enum.span(),
                    r#enum.name.span(),
                    &[],
                    Vec::new(),
                    Vec::new(),
                    members.traits,
                    collect_attribute_names(context, r#enum.attribute_lists.as_slice()),
                    members.methods,
                    members.properties,
                    members.constants,
                ));
            }
            _ => {}
        }
    }
}

fn collect_namespace_types(
    source: &AnalysisSource,
    namespace: &Namespace<'_>,
    types: &mut Vec<TypeRecord>,
) {
    let statements = namespace.statements();
    let context = TypeContext {
        namespace: namespace.name.as_ref().map(identifier_name),
        imports: collect_imports(statements.as_slice()),
    };

    collect_statement_types(source, &context, statements.as_slice(), types);
}

#[derive(Default)]
struct TypeMembers {
    traits: Vec<String>,
    methods: Vec<String>,
    properties: Vec<String>,
    constants: Vec<String>,
}

fn collect_type_members(context: &TypeContext, members: &[ClassLikeMember<'_>]) -> TypeMembers {
    let mut collected = TypeMembers::default();

    for member in members {
        match member {
            ClassLikeMember::TraitUse(trait_use) => {
                collected.traits.extend(
                    trait_use
                        .trait_names
                        .iter()
                        .map(|name| resolve_type_name(context, &identifier_name(name))),
                );
            }
            ClassLikeMember::Method(method) => {
                collected.methods.push(local_name(&method.name));
            }
            ClassLikeMember::Property(property) => match property {
                Property::Plain(plain) => {
                    collected
                        .properties
                        .extend(plain.items.iter().map(type_property_item_name));
                }
                Property::Hooked(hooked) => {
                    collected
                        .properties
                        .push(type_property_item_name(&hooked.item));
                }
            },
            ClassLikeMember::Constant(constant) => {
                collected
                    .constants
                    .extend(constant.items.iter().map(|item| local_name(&item.name)));
            }
            ClassLikeMember::EnumCase(enum_case) => {
                collected.constants.push(local_name(enum_case.item.name()));
            }
        }
    }

    collected.traits.sort();
    collected.methods.sort();
    collected.properties.sort();
    collected.constants.sort();

    collected
}

fn type_property_item_name(item: &PropertyItem<'_>) -> String {
    let variable = match item {
        PropertyItem::Abstract(item) => &item.variable,
        PropertyItem::Concrete(item) => &item.variable,
    };

    String::from_utf8_lossy(variable.name).into_owned()
}

fn collect_imports(statements: &[Statement<'_>]) -> BTreeMap<String, String> {
    let mut imports = BTreeMap::new();

    for statement in statements {
        let Statement::Use(use_statement) = statement else {
            continue;
        };

        match &use_statement.items {
            UseItems::Sequence(sequence) => {
                for item in sequence.items.iter() {
                    collect_use_item(&mut imports, None, item);
                }
            }
            UseItems::MixedList(list) => {
                let prefix = identifier_name(&list.namespace);
                for item in list.items.iter() {
                    if item
                        .r#type
                        .as_ref()
                        .is_some_and(|r#type| r#type.is_function() || r#type.is_const())
                    {
                        continue;
                    }

                    collect_use_item(&mut imports, Some(&prefix), &item.item);
                }
            }
            UseItems::TypedSequence(sequence)
                if sequence.r#type.is_function() || sequence.r#type.is_const() => {}
            UseItems::TypedList(list) if list.r#type.is_function() || list.r#type.is_const() => {}
            UseItems::TypedSequence(sequence) => {
                for item in sequence.items.iter() {
                    collect_use_item(&mut imports, None, item);
                }
            }
            UseItems::TypedList(list) => {
                let prefix = identifier_name(&list.namespace);
                for item in list.items.iter() {
                    collect_use_item(&mut imports, Some(&prefix), item);
                }
            }
        }
    }

    imports
}

fn collect_use_item(
    imports: &mut BTreeMap<String, String>,
    prefix: Option<&str>,
    item: &UseItem<'_>,
) {
    let name = identifier_name(&item.name);
    let fqn = prefix
        .map(|prefix| format!("{prefix}\\{name}"))
        .unwrap_or(name)
        .trim_start_matches('\\')
        .to_string();
    let alias = item
        .alias
        .as_ref()
        .map(|alias| local_name(&alias.identifier))
        .unwrap_or_else(|| fqn.rsplit('\\').next().unwrap_or(&fqn).to_string());

    imports.insert(alias, fqn);
}

fn collect_attribute_names(
    context: &TypeContext,
    attribute_lists: &[mago_syntax::cst::AttributeList<'_>],
) -> Vec<String> {
    let mut attributes = attribute_lists
        .iter()
        .flat_map(|list| list.attributes.iter())
        .map(|attribute| resolve_type_name(context, &identifier_name(&attribute.name)))
        .collect::<Vec<_>>();
    attributes.sort();
    attributes
}

fn resolve_type_name(context: &TypeContext, name: &str) -> String {
    if let Some(name) = name.strip_prefix('\\') {
        return name.to_string();
    }

    let (head, tail) = name.split_once('\\').unwrap_or((name, ""));
    if let Some(imported) = context.imports.get(head) {
        return if tail.is_empty() {
            imported.clone()
        } else {
            format!("{imported}\\{tail}")
        };
    }

    qualified_name(context.namespace.as_deref(), name)
}

#[allow(clippy::too_many_arguments)]
fn type_record(
    source: &AnalysisSource,
    kind: &'static str,
    name: &str,
    namespace: Option<String>,
    fqn: String,
    span: Span,
    name_span: Span,
    modifiers: &[Modifier<'_>],
    extends: Vec<String>,
    implements: Vec<String>,
    traits: Vec<String>,
    attributes: Vec<String>,
    methods: Vec<String>,
    properties: Vec<String>,
    constants: Vec<String>,
) -> TypeRecord {
    TypeRecord {
        kind,
        name: name.to_string(),
        namespace,
        fqn,
        span: source.map.span_record(span),
        name_span: source.map.span_record(name_span),
        is_abstract: modifiers.iter().any(Modifier::is_abstract),
        is_final: modifiers.iter().any(Modifier::is_final),
        is_readonly: modifiers.iter().any(Modifier::is_readonly),
        extends,
        implements,
        traits,
        attributes,
        methods,
        properties,
        constants,
        relative_file: None,
    }
}

fn collect_trait_declarations(
    source: &AnalysisSource,
    r#trait: &Trait<'_>,
    context: &DeclarationContext,
    declarations: &mut Vec<DeclarationRecord>,
) {
    let name = local_name(&r#trait.name);

    let fqn = qualified_name(context.namespace.as_deref(), &name);

    declarations.push(declaration(
        source,
        DeclarationKind::Trait,
        &name,
        context.namespace.clone(),
        None,
        fqn.clone(),
        r#trait.span(),
        r#trait.name.span(),
    ));

    collect_member_declarations(
        source,
        &context.for_type(fqn),
        r#trait.members.as_slice(),
        declarations,
    );
}

fn collect_enum_declarations(
    source: &AnalysisSource,
    r#enum: &Enum<'_>,
    context: &DeclarationContext,
    declarations: &mut Vec<DeclarationRecord>,
) {
    let name = local_name(&r#enum.name);

    let fqn = qualified_name(context.namespace.as_deref(), &name);

    declarations.push(declaration(
        source,
        DeclarationKind::Enum,
        &name,
        context.namespace.clone(),
        None,
        fqn.clone(),
        r#enum.span(),
        r#enum.name.span(),
    ));

    collect_member_declarations(
        source,
        &context.for_type(fqn),
        r#enum.members.as_slice(),
        declarations,
    );
}

fn collect_function_declaration(
    source: &AnalysisSource,
    function: &Function<'_>,
    context: &DeclarationContext,
    declarations: &mut Vec<DeclarationRecord>,
) {
    let name = local_name(&function.name);
    declarations.push(declaration(
        source,
        DeclarationKind::Function,
        &name,
        context.namespace.clone(),
        None,
        qualified_name(context.namespace.as_deref(), &name),
        function.span(),
        function.name.span(),
    ));
}

fn collect_constant_declarations(
    source: &AnalysisSource,
    constant: &Constant<'_>,
    context: &DeclarationContext,
    declarations: &mut Vec<DeclarationRecord>,
) {
    for item in &constant.items {
        let name = local_name(&item.name);
        declarations.push(declaration(
            source,
            DeclarationKind::Constant,
            &name,
            context.namespace.clone(),
            None,
            qualified_name(context.namespace.as_deref(), &name),
            item.span(),
            item.name.span(),
        ));
    }
}

fn collect_member_declarations(
    source: &AnalysisSource,
    context: &DeclarationContext,
    members: &[ClassLikeMember<'_>],
    declarations: &mut Vec<DeclarationRecord>,
) {
    let Some(declaring_type) = context.declaring_type.as_deref() else {
        return;
    };

    for member in members {
        match member {
            ClassLikeMember::Method(method) => {
                collect_method_declaration(source, context, method, declarations)
            }
            ClassLikeMember::Property(property) => {
                collect_property_declarations(source, context, property, declarations)
            }
            ClassLikeMember::Constant(constant) => {
                for item in &constant.items {
                    let name = local_name(&item.name);
                    declarations.push(declaration(
                        source,
                        DeclarationKind::ClassConstant,
                        &name,
                        context.namespace.clone(),
                        Some(declaring_type.to_string()),
                        member_name(declaring_type, &name),
                        item.span(),
                        item.name.span(),
                    ));
                }
            }
            _ => {}
        }
    }
}

fn collect_method_declaration(
    source: &AnalysisSource,
    context: &DeclarationContext,
    method: &Method<'_>,
    declarations: &mut Vec<DeclarationRecord>,
) {
    let Some(declaring_type) = context.declaring_type.as_deref() else {
        return;
    };

    let name = local_name(&method.name);

    declarations.push(declaration(
        source,
        DeclarationKind::Method,
        &name,
        context.namespace.clone(),
        Some(declaring_type.to_string()),
        member_name(declaring_type, &name),
        method.span(),
        method.name.span(),
    ));
}

fn collect_property_declarations(
    source: &AnalysisSource,
    context: &DeclarationContext,
    property: &Property<'_>,
    declarations: &mut Vec<DeclarationRecord>,
) {
    match property {
        Property::Plain(plain) => {
            for item in &plain.items {
                collect_property_item(source, context, item, declarations);
            }
        }
        Property::Hooked(hooked) => {
            collect_property_item(source, context, &hooked.item, declarations)
        }
    }
}

fn collect_property_item(
    source: &AnalysisSource,
    context: &DeclarationContext,
    item: &PropertyItem<'_>,
    declarations: &mut Vec<DeclarationRecord>,
) {
    let Some(declaring_type) = context.declaring_type.as_deref() else {
        return;
    };

    let variable = match item {
        PropertyItem::Abstract(item) => &item.variable,
        PropertyItem::Concrete(item) => &item.variable,
    };

    let name = String::from_utf8_lossy(variable.name).into_owned();

    declarations.push(declaration(
        source,
        DeclarationKind::Property,
        &name,
        context.namespace.clone(),
        Some(declaring_type.to_string()),
        member_name(declaring_type, &name),
        item.span(),
        variable.span(),
    ));
}

#[allow(clippy::too_many_arguments)]
fn declaration(
    source: &AnalysisSource,
    kind: DeclarationKind,
    name: &str,
    namespace: Option<String>,
    declaring_type: Option<String>,
    fqn: String,
    span: Span,
    name_span: Span,
) -> DeclarationRecord {
    DeclarationRecord {
        kind: kind.as_str(),
        name: name.to_string(),
        namespace,
        declaring_type,
        fqn,
        span: source.map.span_record(span),
        name_span: source.map.span_record(name_span),
        file: None,
    }
}

fn local_name(identifier: &LocalIdentifier<'_>) -> String {
    String::from_utf8_lossy(identifier.value).into_owned()
}

fn identifier_name(identifier: &Identifier<'_>) -> String {
    String::from_utf8_lossy(identifier.value()).into_owned()
}

fn qualified_name(namespace: Option<&str>, name: &str) -> String {
    match namespace {
        Some(namespace) if !namespace.is_empty() => format!("{namespace}\\{name}"),
        _ => name.to_string(),
    }
}

fn member_name(declaring_type: &str, name: &str) -> String {
    format!("{declaring_type}::{name}")
}

impl DeclarationContext {
    fn for_type(&self, declaring_type: String) -> Self {
        Self {
            namespace: self.namespace.clone(),
            declaring_type: Some(declaring_type),
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::MAGO_VERSION;

    /// `MAGO_VERSION` keys the on-disk index fingerprint, so it has to move with
    /// the workspace pin or a stale index stays valid under a new parser.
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
