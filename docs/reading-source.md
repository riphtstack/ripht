# Reading PHP source

Ripht can read a PHP project from Rust without running any of it: which classes, functions and constants it declares, and where names are referred to. It's for tools: a linter, a code map, a docs generator, a check in CI. It uses [Mago](https://github.com/carthage-software/mago)'s parser and needs no PHP build.

## Declarations and references

This program lists where a function is declared and where it's called:

```rust,no_run
use ripht::App;
use ripht::ast::DeclarationKind;

fn main() -> ripht::Result<()> {
    let index = App::discover("hello")?.index()?;
    for function in index.declarations_of_kind(DeclarationKind::Function) {
        println!("{}() declared on line {} of {}", function.name, function.span.start_line, function.file.as_deref().unwrap_or("?"));
    }
    for reference in index.references().iter().filter(|reference| reference.name == "greet") {
        println!("{} call on line {} of {}", reference.name, reference.span.start_line, reference.file.as_deref().unwrap_or("?"));
    }
    Ok(())
}
```

```text
greet() declared on line 12 of public/index.php
greet call on line 22 of public/index.php
```

`App::index()` parses the PHP files under the app root and skips `vendor/`, `node_modules/`, `__pycache__/`, and hidden entries at any depth, plus `build/`, `cache/`, `coverage/`, `dist/`, `storage/`, `target/`, `tmp/`, and `var/` directly below the project root (so `src/cache/` is indexed). Because it skips `vendor/`, it runs before any Composer install. A second `index()` reuses the parse while the files are unchanged.

## What the index holds

- **Declarations** by kind: classes, anonymous classes, interfaces, traits, enums, enum cases, functions, constants, class constants, methods and properties, each with its fully qualified name and source span.
- **Types**: whether a class is abstract, final or readonly, and what it extends, implements and uses.
- **References**: each place a function, method, constant, property, static property access, callable (such as `strlen(...)`), or variable name appears, with its receiver and the declaration it appears in. These are syntactic: the index records that `greet` is called on line 22, and it does not resolve which `greet` a call reaches across files or through runtime indirection.
- **Parse errors** and unreadable directories or non-UTF-8/non-regular files below the root, per file.

The index produces no type-checking or lint diagnostics of its own.

## No PHP build needed

With default features off, `app` and `ast` are enough, and the binary links no PHP at all:

```toml
[dependencies]
ripht = { version = "<latest>", default-features = false, features = ["app", "ast"] }
```

The program above builds and runs that way with no PHP prefix set. Project indexing runs on macOS and Linux.

## Lower level

To parse one file or a string instead of a whole app, `ripht::SourceEngine` parses single files and strings and answers the same queries without an `App`; the [`inspect_source` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/inspect_source.rs) shows it. `SourceEngine::parse` runs on the calling thread (expressions with more than about 10,000 operators need more than 2 MiB of stack), while project indexing runs on a worker pool with a larger stack.
