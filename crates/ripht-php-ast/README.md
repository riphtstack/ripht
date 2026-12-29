# ripht-php-ast

[![Crates.io](https://img.shields.io/crates/v/ripht-php-ast)](https://crates.io/crates/ripht-php-ast)
[![docs.rs](https://docs.rs/ripht-php-ast/badge.svg)](https://docs.rs/ripht-php-ast)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**Parse PHP files and index entire codebases from Rust with no PHP installed—powered by [Mago](https://github.com/carthage-software/mago)'s parser.**

Ideal for linters, codemods, dependency maps, docs generators, and CI checks that need fast, typed answers about PHP source without booting PHP.

> Most applications depend on [`ripht`](https://github.com/riphtstack/ripht) (`ast` feature, enabled by default). Use `ripht-php-ast` directly for standalone static-analysis tools. Pre-1.0 beta.

---

## What you can query

| Query | Returns |
| --- | --- |
| `DeclarationQuery` | Classes, interfaces, traits, enums, functions, constants, methods, and properties with FQN and spans |
| `TypeQuery` | Class modifiers (`abstract`, `final`, `readonly`), `extends`, `implements`, and trait `use`s |
| `ReferenceQuery` | Where functions, methods, constants, properties, and variables appear |
| `TokenQuery` / `NodeQuery` | Lexer tokens and syntax tree nodes with exact byte/line spans |
| `SourceFactQuery` | Structured facts extracted according to your `SourceFactPolicy` |
| Parse errors | Per-file syntax diagnostics (`ParseErrorRecord`) |

References are syntactic—they tell you where a name appears in code without resolving dynamic runtime dispatch across files.

---

## Quick examples

### Parse a PHP snippet in memory (portable)

```rust
use ripht_php_ast::SourceEngine;

fn main() {
    let engine = SourceEngine::builder().build();
    let source = b"<?php namespace Acme; function greet(string $name): string { return $name; }";
    let parsed = engine.parse(source, Some("greet.php"));

    for decl in &parsed.declarations {
        println!("{} {} (line {})", decl.kind, decl.fqn, decl.span.start_line);
    }
}
```

### Index a full PHP project directory (macOS & Linux)

`ProjectIndex` walks the repository without following symlinks, skips `vendor/` by default, and reuses the cached index while no file has changed (tokens are read from disk on each query):

```rust
use std::path::Path;
use ripht_php_ast::{DeclarationKind, DeclarationQuery, SourceEngine, VendorScope};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let engine = SourceEngine::builder().build();
    let index = engine.index(Path::new("."), VendorScope::Exclude, None)?;
    let classes = index.query_declarations(&DeclarationQuery {
        kind: Some(DeclarationKind::Class),
        ..DeclarationQuery::default()
    });

    println!("found {} classes", classes.declarations.len());
    Ok(())
}
```

Guide: [Reading PHP source →](https://github.com/riphtstack/ripht/blob/main/docs/reading-source.md) · Runnable example: [`inspect_source.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/inspect_source.rs)

---

## Install

```sh
cargo add ripht-php-ast
```

Or via `ripht` with zero PHP linked:

```sh
cargo add ripht --no-default-features --features app,ast
```

## Platform & license

- **Parsing** (`parse`, `parse_file`) works everywhere. **Project indexing** (`index`, `refresh_index`) runs on macOS and Linux.
- Rust 1.96+. MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)).
