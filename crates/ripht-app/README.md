# ripht-app

[![Crates.io](https://img.shields.io/crates/v/ripht-app)](https://crates.io/crates/ripht-app)
[![docs.rs](https://docs.rs/ripht-app/badge.svg)](https://docs.rs/ripht-app)
![Status: Beta](https://img.shields.io/badge/status-beta-orange)

**Inspect any PHP/Composer project, load `ripht.toml` with source history, and resolve layered `.env` variables—with zero PHP runtime required.**

> Most applications depend on [`ripht`](https://github.com/riphtstack/ripht), which re-exports this crate by default (`app` and `env` features). Use `ripht-app` directly when building lightweight PHP developer tools that never run PHP. Pre-1.0 beta.

---

## What it discovers

| Capability | Main types | What you get |
| --- | --- | --- |
| **Composer project layout** | `App`, `ProjectDescriptor`, `ComposerProject` | Package name, PSR-0 / PSR-4 roots, and declared requirements from `composer.json` |
| **Entrypoints** | `Entrypoints`, `WebEntrypoint`, `ConsoleEntrypoint` | `public/index.php` front controller and console script paths |
| **`ripht.toml` configuration** | `ConfigBuilder`, `RiphtConfig`, `ConfigOrigin` | Typed settings plus which layer (default, file, env, override) won |
| **Layered environment variables** | `EnvVars`, `EnvVarsBuilder`, `Redactor` | Ordered `.env`/override layers without mutating your process environment |

---

## Quick examples

### Discover a Composer project

```rust,no_run
use ripht_app::App;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let app = App::discover(".")?;
    let descriptor = app.descriptor();

    println!("package: {}", descriptor.composer().package().unwrap_or("<unnamed>"));
    if let Some(web) = descriptor.entrypoints().web() {
        println!("public: {}", web.public_root().declared().display());
    }
    if let Some(console) = descriptor.entrypoints().console() {
        println!("console: {}", console.script().declared().display());
    }
    Ok(())
}
```

### Load `ripht.toml` and see where each setting came from

```rust
use ripht_app::{ConfigBuilder, ConfigKey};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cwd = std::env::current_dir()?;
    let config = ConfigBuilder::new(".", &cwd)
        .environment(std::env::vars_os())
        .build()?;

    println!("public: {}", config.public_root().display());
    println!("workers: {}", config.workers());
    println!("workers came from: {:?}", config.origin(ConfigKey::Workers).winner().source);
    Ok(())
}
```

### Layer environment variables cleanly

```rust
use ripht_app::EnvVars;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let env = EnvVars::builder()
        .values("defaults", [("APP_ENV", "local"), ("WORKERS", "2")])
        .values("production", [("APP_ENV", "production")])
        .build()?;

    let mode = env.get("APP_ENV").expect("APP_ENV is set");
    println!("APP_ENV={} (from {})", mode.value().as_os_str().to_string_lossy(), mode.source().name());
    Ok(())
}
```

Run log text through `Redactor` before you print it: it hides URL credentials, `Authorization` and `Cookie` headers, and the values of names such as `DB_PASSWORD` or `api_key`. It matches on key names, so a secret stored under an unrecognized name still prints. Full config guide: [Configuration →](https://github.com/riphtstack/ripht/blob/main/docs/configuration.md)

---

## Install

```sh
cargo add ripht-app
```

Or via the `ripht` facade with zero PHP linked:

```sh
cargo add ripht --no-default-features --features app
```

## Requirements & license

Rust 1.96+. MIT licensed (see [`LICENSE`](https://github.com/riphtstack/ripht/blob/main/LICENSE)).
