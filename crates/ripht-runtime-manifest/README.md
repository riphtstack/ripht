# ripht-runtime-manifest

[![Crates.io](https://img.shields.io/crates/v/ripht-runtime-manifest)](https://crates.io/crates/ripht-runtime-manifest)
[![docs.rs](https://docs.rs/ripht-runtime-manifest/badge.svg)](https://docs.rs/ripht-runtime-manifest)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**Validate static PHP builds, enforce PHP security floors, and resolve extension lists—with zero PHP runtime linked.**

> Most applications depend on [`ripht`](https://github.com/riphtstack/ripht), which re-exports this crate by default (`runtime` feature). Pre-1.0 beta.

---

## What it validates

| Area | Main types | Purpose |
| --- | --- | --- |
| **Extension profiles** | `ExtensionInputs`, `BuiltExtensions`, `PhpExtensionName` | Deduplicates and normalizes baseline, Composer, and extra PHP extensions |
| **Security floors** | `PHP_SECURITY_FLOOR`, `check_php_release` | Refuses PHP builds older than `8.4.29`, `8.5.14`, or `8.6.1` on their branch |
| **Runtime identity** | `RuntimeProfileMetadata`, `RuntimeLicenseManifest` | Records target triple, SAPI, thread model, digests, and license notices |
| **Static link plans** | `ValidatedLinkPlan`, `LINK_PLAN_SCHEMA_VERSION` | Verifies the schema-6 `lib/ripht-link-plan.json` archive list before linking |

---

## Quick example: resolve an extension list

Runs without PHP installed:

```rust
use ripht_runtime_manifest::{ExtensionInputs, PHP_SECURITY_FLOOR};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let extensions = ExtensionInputs {
        baseline: vec!["curl".into(), "PDO_MYSQL".into()],
        composer_required: vec!["ext-mbstring".into(), "ext-pdo_mysql".into()],
        explicit_additions: vec!["redis".into(), "curl".into()],
    }
    .resolve()?;

    for ext in &extensions {
        println!("{}", ext.name());
    }
    println!("security floors: {PHP_SECURITY_FLOOR:?}");
    Ok(())
}
```

Full runnable example: [`runtime_profile.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/runtime_profile.rs). Architecture overview: [How Ripht works →](https://github.com/riphtstack/ripht/blob/main/docs/how-it-works.md)

---

## Install & license

```sh
cargo add ripht-runtime-manifest
```

Or via `ripht` (enabled by default):

```sh
cargo add ripht --no-default-features --features runtime
```

Rust 1.96+. MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)).
