# ripht-build

[![Crates.io](https://img.shields.io/crates/v/ripht-build)](https://crates.io/crates/ripht-build)
[![docs.rs](https://docs.rs/ripht-build/badge.svg)](https://docs.rs/ripht-build)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**Compile reproducible static PHP runtimes with your own extensions, manage installed PHP builds, and pack PHP apps into deterministic single-file app bundles.**

> Most users interact with this crate through [`ripht-cli`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-cli) (`ripht build`, `ripht builds`, `ripht app pack`) or [`ripht`](https://github.com/riphtstack/ripht) (`build` feature). Pre-1.0 beta.

---

## Three jobs it handles

| Job | Main types | CLI shortcut |
| --- | --- | --- |
| **Custom static PHP recipes** | `RuntimeRecipe`, `RuntimeBuildLock`, `static_php_cli::SourceBuild` | `ripht build craft.yml --spc /path/to/static-php-cli --use` |
| **Content-addressed build store** | `BuildStore`, `BuildEntry`, `BuildSelection` | `ripht builds`, `ripht add`, `ripht remove`, `ripht clean` |
| **Deterministic app bundles** | `ApplicationBundle`, `ApplicationCache` | `ripht app pack --output app.bundle ./app` |

---

## Quick example: define a PHP runtime recipe

Needs no PHP installed to construct or validate a recipe:

```rust
use ripht_build::{BuildSapi, PackageSourcePolicy, RuntimeRecipe};
use ripht_runtime_manifest::{ExtensionInputs, RuntimeTargetTriple};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let target = RuntimeTargetTriple::new("aarch64-apple-darwin")?;
    let extensions = ExtensionInputs {
        baseline: vec!["curl".into(), "mbstring".into(), "pdo_sqlite".into()],
        ..ExtensionInputs::new()
    }
    .resolve()?;

    let recipe = RuntimeRecipe::builder("8.5.14", target, extensions)
        .sapi(BuildSapi::Cli)
        .sapi(BuildSapi::Embed)
        .package("php")
        .package_source_policy(PackageSourcePolicy::SourceOnly)
        .build()?;

    println!("PHP {} for {}", recipe.php_version(), recipe.target().as_str());
    Ok(())
}
```

Full runnable example with lockfile generation: [`runtime_recipe.rs`](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/runtime_recipe.rs). Custom extension guide: [Shipping →](https://github.com/riphtstack/ripht/blob/main/docs/shipping.md#php-with-your-own-extensions)

---

## Features & platform support

| Feature | Adds |
| --- | --- |
| `custom-build` | Importing `static-php-cli` `craft.yml` files and driving custom builds |
| `cli` | Builds the `ripht-prefix` helper binary for staging finished static PHP builds |

Installing, naming, and reading build stores works on **macOS, Linux, and Windows** (building custom PHP runtimes with `static-php-cli` requires **macOS or Linux**).

---

## Install & license

```sh
cargo add ripht-build
```

Or via `ripht` (installing, naming, and reading build stores works on macOS, Linux, and Windows; building custom PHP runtimes with `static-php-cli` requires macOS or Linux):

```sh
cargo add ripht --features build
```

Rust 1.96+. MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)).
