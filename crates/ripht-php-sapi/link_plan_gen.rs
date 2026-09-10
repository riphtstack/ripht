//! Derives a schema-5 link plan from a PHP prefix, without a build tool.
//!
//! A prefix carries everything the plan describes: `bin/php-config` reports the
//! libraries PHP was linked against, `lib/` holds the archives, and the target
//! is Cargo's own. Nothing here is guessed — the rules below were derived by
//! diffing generated output against a plan produced by an external tool, and
//! they reproduce it directive for directive, in order.
//!
//! # The rules
//!
//! ```text
//! rustc-link-search=native={prefix}/lib                  ← php-config --ldflags
//! rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a   ← whole archive
//! …php-config --libs, token by token:
//!     -framework X  (two tokens) → rustc-link-lib=framework=X
//!     -lstdc++                   → replaced by the macOS libc++ floor
//!     -pthread                   → rustc-link-arg=-pthread
//!     -l<name>                   → rustc-link-lib=dylib=<name>
//! missing macOS platform inputs  → libc++ + required system frameworks
//! rustc-link-arg={prefix}/lib/libclang_rt*.a             ← compiler-rt, last
//! ```
//!
//! **`libphp.a` is force-loaded** because PHP's extensions register themselves
//! from constructors and module tables the linker would otherwise discard as
//! unreferenced.
//!
//! **The macOS platform floor is explicit.** Fresh static builds can end in
//! `-lstdc++` without naming libc++ or the frameworks their archives use.
//! Modern macOS SDKs no longer ship libstdc++, so the legacy token is dropped
//! and any missing verified platform directives are appended once.
//!
//! **compiler-rt is linked explicitly.** `libphp.a` references three builtins —
//! `__chkstk_darwin`, `__clear_cache`, `__isPlatformVersionAtLeast` — that
//! clang resolves from its own resource directory. When *Rust* drives the final
//! link that directory is not on the command line, so the archive has to be
//! named. Linked plainly rather than force-loaded, so only the needed objects
//! are pulled in, and kept last to match the canonical staged plan.
//!
//! **`dylib=` links static archives.** `rustc-link-lib=dylib=z` against a
//! search path of `{prefix}/lib` finds no `libz.dylib` and falls back to
//! `libz.a`. That is how a static prefix resolves its dependencies, and it is
//! why the mapping is not `static=` — the contract rejects that spelling
//! outright.
//!
//! # Platform
//!
//! macOS only. Every rule above was verified on macOS arm64 and nowhere else;
//! Linux needs archive spellings the contract currently refuses. On any other
//! target this refuses and says a plan file is required, because a wrong plan
//! that happens to link is far worse than an honest refusal.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::build_contract::complete_generated_platform_directives;

/// Why a plan could not be derived from a prefix.
#[derive(Debug)]
pub enum GenerateError {
    /// The target is not one whose linking rules have been verified.
    UnsupportedTarget {
        /// Cargo's `CARGO_CFG_TARGET_OS`.
        os: String,
    },
    /// The prefix ships no `bin/php-config`.
    NoPhpConfig,
    /// `php-config` could not be run, or failed.
    PhpConfigFailed(String),
    /// `php-config --libs` named nothing to link against.
    NoLibs(PathBuf),
    /// A token in `php-config --libs` has no mapping.
    UnknownToken(String),
    /// The prefix's `lib/` holds other than exactly one `libclang_rt*.a`.
    CompilerRt {
        /// How many matched.
        found: usize,
    },
    /// The prefix's `lib/` could not be read.
    Archives(String),
}

impl std::fmt::Display for GenerateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedTarget { os } => write!(
                f,
                "link-plan generation is verified on macOS only; target OS is {os}. \
                 Supply a schema-5 plan in the prefix instead"
            ),
            Self::NoPhpConfig => write!(
                f,
                "the prefix has no bin/php-config, so a plan cannot be derived from it"
            ),
            Self::PhpConfigFailed(why) => write!(f, "php-config failed: {why}"),
            Self::NoLibs(prefix) => write!(
                f,
                "php-config --libs named no libraries for the prefix at {}, and \
                 a static PHP links against several. A plan built from nothing \
                 satisfies the contract and then fails the link with undefined \
                 symbols",
                prefix.display()
            ),
            Self::UnknownToken(token) => write!(
                f,
                "php-config emitted {token:?}, which has no mapping. Refusing rather \
                 than dropping it: a silently missing linker input surfaces as an \
                 undefined symbol with no trail back to here"
            ),
            Self::CompilerRt { found } => write!(
                f,
                "the prefix's lib/ holds {found} libclang_rt*.a archives and \
                 exactly one is required: libphp.a resolves __chkstk_darwin, \
                 __clear_cache and __isPlatformVersionAtLeast from it, and \
                 neither a missing archive nor an ambiguous choice can be \
                 guessed at"
            ),
            Self::Archives(why) => write!(f, "reading the prefix's lib/: {why}"),
        }
    }
}

/// Derives a plan for `prefix`, returning it as schema-5 JSON.
///
/// The bytes are validated by the same `cargo_plan_from_bytes` a file-supplied
/// plan goes through; nothing here is trusted on its own.
pub fn generate(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    prefix: &Path,
) -> Result<Vec<u8>, GenerateError> {
    if target_os != "macos" {
        return Err(GenerateError::UnsupportedTarget {
            os: target_os.to_string(),
        });
    }

    let php_config = prefix.join("bin/php-config");
    if !php_config.is_file() {
        return Err(GenerateError::NoPhpConfig);
    }

    let libs = run(&php_config, "--libs")?;
    let directives = directives(&libs, prefix)?;
    let archives = archives(prefix)?;

    let plan = json!({
        "schema_version": 5,
        "target": { "os": target_os, "arch": target_arch, "env": target_env },
        "archives": archives,
        "directives": directives,
        "directives_sha256": directives_digest(&directives),
        // Both keys are required by the contract and empty is legal. Ripht
        // records no compiler or SDK identity because it did not build the
        // prefix and will not claim to know what did.
        "platform_inputs": { "compiler_sha256": "", "sdk_sha256": "" },
    });

    Ok(plan.to_string().into_bytes())
}

fn run(php_config: &Path, arg: &str) -> Result<String, GenerateError> {
    let output = Command::new(php_config)
        .arg(arg)
        .output()
        .map_err(|error| GenerateError::PhpConfigFailed(error.to_string()))?;

    if !output.status.success() {
        return Err(GenerateError::PhpConfigFailed(format!(
            "{arg} exited {}",
            output.status
        )));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| GenerateError::PhpConfigFailed(error.to_string()))
}

/// Maps `php-config --libs` onto Cargo directives.
///
/// An unrecognised token is refused rather than skipped. Dropping one would
/// remove a linker input and surface later as an undefined symbol with nothing
/// pointing back here. Empty output is refused for the same reason: the two
/// directives above it are structural, so a plan derived from no libraries at
/// all still passes the contract.
fn directives(libs: &str, prefix: &Path) -> Result<Vec<String>, GenerateError> {
    let mut out = vec![
        "rustc-link-search=native={prefix}/lib".to_string(),
        "rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a".to_string(),
    ];

    let tokens: Vec<&str> = libs
        .split_whitespace()
        .collect();
    if tokens.is_empty() {
        return Err(GenerateError::NoLibs(prefix.to_path_buf()));
    }

    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        match token {
            "-framework" => {
                let name = tokens
                    .get(index + 1)
                    .ok_or_else(|| {
                        GenerateError::UnknownToken(token.to_string())
                    })?;
                out.push(format!("rustc-link-lib=framework={name}"));
                index += 2;
            }
            // Absent from modern macOS SDKs; the platform floor below supplies libc++.
            "-lstdc++" => index += 1,
            "-pthread" => {
                out.push("rustc-link-arg=-pthread".to_string());
                index += 1;
            }
            _ if token.starts_with("-l") && token.len() > 2 => {
                out.push(format!("rustc-link-lib=dylib={}", &token[2..]));
                index += 1;
            }
            _ => return Err(GenerateError::UnknownToken(token.to_string())),
        }
    }

    // Rust drives the final link, so clang's resource directory is not on the
    // command line and its builtins have to be named after the prefix archives.
    complete_generated_platform_directives("macos", &mut out);
    let builtins = compiler_rt(prefix)?;
    out.push(format!("rustc-link-arg={{prefix}}/lib/{builtins}"));

    Ok(out)
}

/// The one compiler-rt archive in the prefix, by name.
///
/// Neither zero nor several is answerable. Zero leaves the builtins unresolved,
/// several leaves no basis for choosing, and both are the kind of guess that
/// surfaces at link time in another crate.
fn compiler_rt(prefix: &Path) -> Result<String, GenerateError> {
    let mut found: Vec<String> = read_lib(prefix)?
        .into_iter()
        .filter(|name| name.starts_with("libclang_rt"))
        .collect();

    if found.len() == 1 {
        return Ok(found.remove(0));
    }

    Err(GenerateError::CompilerRt { found: found.len() })
}

fn read_lib(prefix: &Path) -> Result<Vec<String>, GenerateError> {
    let mut names = Vec::new();
    let entries = std::fs::read_dir(prefix.join("lib"))
        .map_err(|error| GenerateError::Archives(error.to_string()))?;

    for entry in entries {
        let entry = entry
            .map_err(|error| GenerateError::Archives(error.to_string()))?;
        if let Some(name) = archive_name(&entry.file_name())? {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// The archive an entry names, or `None` when the entry is not one.
///
/// The suffix is matched on the raw bytes so that an unrelated file with an
/// undecodable name stays none of this module's business. An *archive* whose
/// name will not decode is refused: it belongs in the plan, the plan is JSON,
/// and skipping it would drop a linker input silently.
pub fn archive_name(entry: &OsStr) -> Result<Option<String>, GenerateError> {
    if !entry
        .as_encoded_bytes()
        .ends_with(b".a")
    {
        return Ok(None);
    }

    entry
        .to_str()
        .map(|name| Some(name.to_string()))
        .ok_or_else(|| {
            GenerateError::Archives(format!(
                "{} is not valid UTF-8, and an archive that cannot be named \
                 cannot be declared in a plan",
                entry.to_string_lossy()
            ))
        })
}

/// Every `lib/*.a`, with its digest.
///
/// All of them, not only the ones directives name: the archive list is also
/// what the build script watches for changes, and a prefix whose contents moved
/// without a rebuild is the failure this pins down.
fn archives(prefix: &Path) -> Result<Vec<serde_json::Value>, GenerateError> {
    read_lib(prefix)?
        .into_iter()
        .map(|name| {
            let bytes = std::fs::read(prefix.join("lib").join(&name))
                .map_err(|error| GenerateError::Archives(error.to_string()))?;
            Ok(json!({
                "path": format!("lib/{name}"),
                "sha256": format!("{:x}", Sha256::digest(&bytes)),
            }))
        })
        .collect()
}

/// sha256 over each directive followed by a newline — the contract's own
/// definition, restated here because the plan has to carry the seal it will be
/// checked against.
fn directives_digest(directives: &[String]) -> String {
    let mut hasher = Sha256::new();
    for directive in directives {
        hasher.update(directive.as_bytes());
        hasher.update(b"\n");
    }
    format!("{:x}", hasher.finalize())
}
