//! Generates a schema-6 `ripht-link-plan.json` directly from a static PHP
//! installation prefix.
//!
//! - On macOS, [`generate`] turns `bin/php-config --libs` output plus the
//!   prefix's `lib/*.a` files into link-plan JSON.
//! - On Windows MSVC, [`generate_windows`] turns `spc spc-config --libs`
//!   output plus `lib/*.lib` files into link-plan JSON.
//!
//! # macOS rules
//!
//! ```text
//! rustc-link-search=native={prefix}/lib                  ← library search path
//! rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a   ← force-load PHP + extensions
//! …php-config --libs, token by token:
//!     -framework X  (two tokens) → rustc-link-lib=framework=X
//!     -lstdc++                   → dropped; replaced by libc++ below
//!     -pthread                   → rustc-link-arg=-pthread
//!     -l<name>                   → rustc-link-lib=dylib=<name>
//! missing macOS platform inputs  → libc++ + required system frameworks
//! rustc-link-arg={prefix}/lib/libclang_rt*.a             ← compiler-rt builtins, last
//! ```
//!
//! - **`libphp.a` is force-loaded** so the linker keeps PHP extension module
//!   tables and constructors that appear unreferenced from Rust code.
//! - **The macOS platform floor is explicit.** `-lstdc++` is replaced by
//!   `libc++` and any missing required Apple frameworks are added once each.
//! - **`compiler-rt` is linked last.** `libphp.a` calls clang builtins
//!   (`__chkstk_darwin`, `__clear_cache`, `__isPlatformVersionAtLeast`) that
//!   `rustc` does not supply automatically.
//! - **`dylib=` resolves static archives in `{prefix}/lib`.** For example,
//!   `rustc-link-lib=dylib=z` against `-L native={prefix}/lib` finds `libz.a`
//!   when no `libz.dylib` is present.
//!
//! # Windows MSVC rules
//!
//! Windows prefixes do not ship `php-config`, so [`generate_windows`] maps
//! `spc spc-config --libs` instead:
//!
//! ```text
//! rustc-link-search=native={prefix}/lib
//! …spc-config --libs, token by token:
//!     /LIBPATH:"…"               → skipped; replaced by the search path above
//!     X.lib in {prefix}/lib      → rustc-link-arg={prefix}/lib/X.lib
//!                                  (prefers X_a.lib over X.lib when both exist)
//!     any other X.lib            → rustc-link-lib=dylib=x
//! Windows floor + system libraries omitted by spc, once each
//! ```
//!
//! Preferring `X_a.lib` avoids accidentally linking a DLL import stub when a
//! static library sits next to it. System library names are lowercased so they
//! match [`WINDOWS_REQUIRED_LINK_DIRECTIVES`](crate::WINDOWS_REQUIRED_LINK_DIRECTIVES).
//!
//! # Supported targets
//!
//! [`generate`] supports macOS only; Linux builds require a staged
//! `lib/ripht-link-plan.json` file. [`generate_windows`] supports Windows MSVC
//! only.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde_json::json;
use sha2::{Digest, Sha256};

use crate::build_contract::complete_generated_platform_directives;

/// File name of the Windows embed SAPI library inside the prefix's `lib/`.
const EMBED_LIBRARY: &str = "php8embed.lib";

/// What to do about a prefix no plan can be derived from.
const REBUILD: &str = "Rebuild the prefix with this Ripht";

const PHP_CONFIG_LIBS: &str = "php-config --libs";
const SPC_CONFIG_LIBS: &str = "spc spc-config --libs";

/// Error returned by [`generate`], [`generate_windows`], or [`archive_name`]
/// when a schema-6 link plan cannot be derived from a prefix.
#[derive(Debug)]
#[non_exhaustive]
pub enum LinkPlanGenerateError {
    /// `target_os` is not supported by [`generate`] (only `"macos"` is
    /// supported).
    UnsupportedTarget {
        /// Cargo's `CARGO_CFG_TARGET_OS`.
        os: String,
    },
    /// The command that lists the prefix's libraries produced no tokens.
    NoLibs {
        /// The PHP prefix the plan is for.
        prefix: PathBuf,
        /// `php-config --libs` or `spc spc-config --libs`.
        command: &'static str,
    },
    /// A token in the library list has no known Cargo link-directive mapping.
    UnknownToken {
        /// The token as the command printed it.
        token: String,
        /// `php-config --libs` or `spc spc-config --libs`.
        command: &'static str,
    },
    /// `<prefix>/lib/` contains zero or more than one `libclang_rt*.a` file on
    /// macOS.
    CompilerRt {
        /// Number of matching `libclang_rt*.a` files found.
        found: usize,
    },
    /// Reading `<prefix>/lib/` or hashing an archive failed, or an archive
    /// filename is not valid UTF-8.
    Archives(String),
    /// `spc spc-config --libs` did not reference a `php8embed.lib` present in
    /// `<prefix>/lib/`.
    NoEmbedLibrary,
    /// [`generate_windows`] was called with a `target_env` other than
    /// `"msvc"`.
    UnsupportedWindowsEnv {
        /// Cargo's `CARGO_CFG_TARGET_ENV`.
        env: String,
    },
}

impl std::fmt::Display for LinkPlanGenerateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnsupportedTarget { os } => write!(
                f,
                "link-plan generation is verified on macOS only; target OS is {os}. \
                 Supply a staged plan in the prefix instead"
            ),
            Self::NoLibs { prefix, command } => write!(
                f,
                "{command} names no libraries for the PHP prefix at {}. {REBUILD}",
                prefix.display()
            ),
            Self::UnknownToken { token, command } => write!(
                f,
                "{command} names '{token}', which Ripht can't link. {REBUILD}"
            ),
            Self::CompilerRt { found } => write!(
                f,
                "the prefix's lib/ holds {found} libclang_rt*.a archives, and libphp.a \
                 needs exactly one. {REBUILD}"
            ),
            Self::Archives(why) => {
                write!(f, "reading the prefix's lib/: {why}")
            }
            Self::NoEmbedLibrary => write!(
                f,
                "{SPC_CONFIG_LIBS} names no {EMBED_LIBRARY} present in the prefix's lib/. {REBUILD}"
            ),
            Self::UnsupportedWindowsEnv { env } => write!(
                f,
                "Windows link-plan generation supports the msvc target environment only, not {env:?}"
            ),
        }
    }
}

impl std::error::Error for LinkPlanGenerateError {}

/// Generates a schema-6 macOS link plan as JSON bytes from `prefix` and its
/// `php-config --libs` output.
///
/// Does not spawn any external processes — pass output captured via
/// [`query_libs`](crate::query_libs). Reads `<prefix>/lib/*.a` to record each
/// archive's SHA-256 digest and locate `libclang_rt*.a`. Callers validate the
/// returned bytes with [`cargo_plan_from_bytes`](crate::cargo_plan_from_bytes).
///
/// # Errors
///
/// Returns [`LinkPlanGenerateError`] if `target_os != "macos"`, `php_config_libs` is
/// empty or contains an unmapped flag, `libclang_rt*.a` is missing or
/// ambiguous, or reading `<prefix>/lib/` fails.
pub fn generate(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    prefix: &Path,
    php_config_libs: &str,
) -> Result<Vec<u8>, LinkPlanGenerateError> {
    if target_os != "macos" {
        return Err(LinkPlanGenerateError::UnsupportedTarget {
            os: target_os.to_string(),
        });
    }

    let directives = directives(php_config_libs, prefix)?;
    let archives = archives(prefix)?;

    let plan = json!({
        "schema_version": crate::LINK_PLAN_SCHEMA_VERSION,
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

/// Maps `php-config --libs` onto Cargo directives.
///
/// An unrecognized token is refused rather than skipped. Dropping one would
/// remove a linker input and surface later as an undefined symbol with nothing
/// pointing back here. Empty output is refused for the same reason: the two
/// directives above it are structural, so a plan derived from no libraries at
/// all still passes the contract.
fn directives(libs: &str, prefix: &Path) -> Result<Vec<String>, LinkPlanGenerateError> {
    let mut out = vec![
        "rustc-link-search=native={prefix}/lib".to_string(),
        "rustc-link-arg=-Wl,-force_load,{prefix}/lib/libphp.a".to_string(),
    ];

    let tokens: Vec<&str> = libs.split_whitespace().collect();
    if tokens.is_empty() {
        return Err(LinkPlanGenerateError::NoLibs {
            prefix: prefix.to_path_buf(),
            command: PHP_CONFIG_LIBS,
        });
    }

    let unknown = |token: &str| LinkPlanGenerateError::UnknownToken {
        token: token.to_owned(),
        command: PHP_CONFIG_LIBS,
    };
    let mut index = 0;
    while index < tokens.len() {
        let token = tokens[index];
        match token {
            "-framework" => {
                let name = tokens.get(index + 1).ok_or_else(|| unknown(token))?;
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
            _ => return Err(unknown(token)),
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
fn compiler_rt(prefix: &Path) -> Result<String, LinkPlanGenerateError> {
    let mut found: Vec<String> = read_lib(prefix)?
        .into_iter()
        .filter(|name| name.starts_with("libclang_rt"))
        .collect();

    if found.len() == 1 {
        return Ok(found.remove(0));
    }

    Err(LinkPlanGenerateError::CompilerRt { found: found.len() })
}

fn read_lib(prefix: &Path) -> Result<Vec<String>, LinkPlanGenerateError> {
    let mut names = Vec::new();
    let entries = std::fs::read_dir(prefix.join("lib"))
        .map_err(|error| LinkPlanGenerateError::Archives(error.to_string()))?;

    for entry in entries {
        let entry = entry.map_err(|error| LinkPlanGenerateError::Archives(error.to_string()))?;
        if let Some(name) = archive_name(&entry.file_name())? {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// Returns `Some(filename)` when `entry` ends with `".a"` and is valid UTF-8,
/// or `Ok(None)` for any other filename (even if non-UTF-8).
///
/// # Errors
///
/// Returns [`LinkPlanGenerateError::Archives`] if `entry` ends with `".a"` but is not
/// valid UTF-8, since static archives must be representable in JSON.
pub fn archive_name(entry: &OsStr) -> Result<Option<String>, LinkPlanGenerateError> {
    suffixed_archive_name(entry, ".a")
}

/// [`archive_name`] for a given archive suffix: `.a` on Unix, `.lib` for MSVC.
fn suffixed_archive_name(
    entry: &OsStr,
    suffix: &str,
) -> Result<Option<String>, LinkPlanGenerateError> {
    if !entry.as_encoded_bytes().ends_with(suffix.as_bytes()) {
        return Ok(None);
    }

    entry
        .to_str()
        .map(|name| Some(name.to_string()))
        .ok_or_else(|| {
            LinkPlanGenerateError::Archives(format!(
                "the archive name {} is not valid UTF-8",
                entry.to_string_lossy()
            ))
        })
}

/// Every `lib/*.a`, with its digest.
///
/// All of them, not only the ones directives name: the archive list is also
/// what the build script watches for changes, and a prefix whose contents moved
/// without a rebuild is the failure this pins down.
fn archives(prefix: &Path) -> Result<Vec<serde_json::Value>, LinkPlanGenerateError> {
    read_lib(prefix)?
        .iter()
        .map(|name| archive_record(prefix, name))
        .collect()
}

/// One `lib/<name>` archive record with its digest.
fn archive_record(prefix: &Path, name: &str) -> Result<serde_json::Value, LinkPlanGenerateError> {
    let bytes = std::fs::read(prefix.join("lib").join(name))
        .map_err(|error| LinkPlanGenerateError::Archives(error.to_string()))?;
    Ok(json!({
        "path": format!("lib/{name}"),
        "sha256": format!("{:x}", Sha256::digest(&bytes)),
    }))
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

/// Generates a schema-6 Windows MSVC link plan as JSON bytes from `prefix` and
/// `spc spc-config --libs` output.
///
/// Does not spawn any external processes. Reads `<prefix>/lib/*.lib` to record
/// each library's SHA-256 digest and prefer static `X_a.lib` libraries over
/// `X.lib` import stubs. Callers validate the returned bytes with
/// [`cargo_plan_from_bytes`](crate::cargo_plan_from_bytes).
///
/// # Errors
///
/// Returns [`LinkPlanGenerateError`] if `target_env != "msvc"`, `spc_libs` is empty or
/// contains an unrecognized token, `php8embed.lib` is missing, or reading
/// `<prefix>/lib/` fails.
pub fn generate_windows(
    target_arch: &str,
    target_env: &str,
    prefix: &Path,
    spc_libs: &str,
) -> Result<Vec<u8>, LinkPlanGenerateError> {
    if target_env != "msvc" {
        return Err(LinkPlanGenerateError::UnsupportedWindowsEnv {
            env: target_env.to_string(),
        });
    }

    let tokens = windows_tokens(spc_libs);
    if tokens.is_empty() {
        return Err(LinkPlanGenerateError::NoLibs {
            prefix: prefix.to_path_buf(),
            command: SPC_CONFIG_LIBS,
        });
    }

    let libraries = read_windows_lib(prefix)?;
    let mut directives = vec!["rustc-link-search=native={prefix}/lib".to_string()];
    let mut embed = false;

    for token in tokens {
        if token
            .get(..9)
            .is_some_and(|flag| flag.eq_ignore_ascii_case("/LIBPATH:"))
        {
            continue;
        }
        let Some(stem) = msvc_library_stem(&token) else {
            return Err(LinkPlanGenerateError::UnknownToken {
                token,
                command: SPC_CONFIG_LIBS,
            });
        };

        let static_first = [format!("{stem}_a.lib"), format!("{stem}.lib")];
        let staged = static_first.iter().find_map(|candidate| {
            libraries
                .iter()
                .find(|library| library.eq_ignore_ascii_case(candidate))
        });
        let directive = match staged {
            Some(library) => {
                embed |= library.eq_ignore_ascii_case(EMBED_LIBRARY);
                format!("rustc-link-arg={{prefix}}/lib/{library}")
            }
            None => format!("rustc-link-lib=dylib={}", stem.to_ascii_lowercase()),
        };
        if !directives.contains(&directive) {
            directives.push(directive);
        }
    }

    if !embed {
        return Err(LinkPlanGenerateError::NoEmbedLibrary);
    }
    complete_generated_platform_directives("windows", &mut directives);

    let archives = libraries
        .iter()
        .map(|name| archive_record(prefix, name))
        .collect::<Result<Vec<_>, _>>()?;
    let plan = json!({
        "schema_version": crate::LINK_PLAN_SCHEMA_VERSION,
        "target": { "os": "windows", "arch": target_arch, "env": target_env },
        "archives": archives,
        "directives": directives,
        "directives_sha256": directives_digest(&directives),
        // Ripht records no compiler or SDK identity; the prefix's provenance
        // lives beside it, not in the plan.
        "platform_inputs": { "compiler_sha256": "", "sdk_sha256": "" },
    });

    Ok(plan.to_string().into_bytes())
}

/// Splits `spc-config` output on whitespace outside double quotes, so a
/// quoted `/LIBPATH:"C:\Program Files\…"` stays one token.
fn windows_tokens(libs: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quoted = false;

    for character in libs.chars() {
        match character {
            '"' => {
                quoted = !quoted;
                current.push(character);
            }
            _ if character.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(character),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// The stem of a bare `X.lib` token, or `None` for anything else — a flag, a
/// path, or a Unix spelling.
fn msvc_library_stem(token: &str) -> Option<&str> {
    let split = token.len().checked_sub(4)?;
    if !token.is_char_boundary(split) || !token[split..].eq_ignore_ascii_case(".lib") {
        return None;
    }
    let stem = &token[..split];
    let plain = !stem.is_empty()
        && stem.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
        });
    plain.then_some(stem)
}

/// Every `lib/*.lib` in the prefix, sorted.
fn read_windows_lib(prefix: &Path) -> Result<Vec<String>, LinkPlanGenerateError> {
    let mut names = Vec::new();
    let entries = std::fs::read_dir(prefix.join("lib"))
        .map_err(|error| LinkPlanGenerateError::Archives(error.to_string()))?;

    for entry in entries {
        let entry = entry.map_err(|error| LinkPlanGenerateError::Archives(error.to_string()))?;
        if let Some(name) = suffixed_archive_name(&entry.file_name(), ".lib")? {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}
