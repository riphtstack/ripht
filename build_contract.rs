use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const PHP_PREFIX_ENV: &str = "RIPHT_PHP_SAPI_PREFIX";
pub const CONSUMER_LINKS_STATIC_PHP_FEATURE_ENV: &str =
    "CARGO_FEATURE_CONSUMER_LINKS_STATIC_PHP";

pub fn sapi_shim_defines(target_os: &str) -> &'static [&'static str] {
    match target_os {
        "linux" => &["_GNU_SOURCE"],
        _ => &[],
    }
}
/// The link plan Ripht writes and prefers to read.
///
/// A staged plan is **advisory**. Ripht derives the linker directives from
/// `bin/php-config` itself, so a prefix needs only PHP's own install layout —
/// `lib/libphp.a`, the other archives, the headers, and `php-config`. Where a
/// plan is staged it is used and cross-checked; where it is absent nothing is
/// missing.
pub const LINK_PLAN: &str = "ripht-link-plan.json";

/// The name a prefix built by an external tool may still carry.
///
/// Accepted, with a one-line warning naming both. Removal waits on Ripht being
/// able to compose a generation under its own name, not on a date — until then,
/// refusing this would break every prefix in existence to no purpose.
pub const LEGACY_LINK_PLAN: &str = "consumer-link-plan.json";
const LINK_PLAN_SCHEMA: u32 = 5;
/// The verified macOS floor, including the static-Swoole platform inputs.
pub(crate) const MACOS_REQUIRED_LINK_DIRECTIVES: [&str; 4] = [
    "rustc-link-lib=dylib=c++",
    "rustc-link-lib=framework=CoreFoundation",
    "rustc-link-lib=framework=CoreServices",
    "rustc-link-lib=framework=SystemConfiguration",
];

pub(crate) const LINUX_REQUIRED_LINK_DIRECTIVES: [&str; 5] = [
    "rustc-link-arg=-Wl,--whole-archive",
    "rustc-link-arg=-Wl,--no-whole-archive",
    "rustc-link-arg=-lstdc++",
    "rustc-link-lib=dylib=c",
    "rustc-link-lib=dylib=resolv",
];
/// Headers a prefix must ship for this crate to build against it.
///
/// Exported because consumers validate prefixes too — `ripht-host` checks a
/// runtime generation before spawning workers against it. A second copy of
/// this list is how the shim came to include `Zend/zend_observer.h` while the
/// contract did not require it, and how a host could accept a prefix its own
/// SAPI dependency rejects. There is one list.
pub const REQUIRED_PHP_HEADERS: [&str; 6] = [
    "main/SAPI.h",
    "main/php.h",
    "main/php_streams.h",
    "main/php_variables.h",
    "Zend/zend_call_stack.h",
    // The SAPI shim's module entry and observer registration include this
    // directly. Without it the prefix still validates, is selected, and then
    // fails as a raw C compile error that names nothing actionable.
    "Zend/zend_observer.h",
];

#[derive(Deserialize)]
struct LinkPlan {
    schema_version: u32,
    target: LinkTarget,
    archives: Vec<LinkArchive>,
    directives: Vec<String>,
    directives_sha256: String,
    platform_inputs: PlatformInputs,
    #[serde(default)]
    source_inputs: Option<SourceInputs>,
}

/// Identity of the PHP source a prefix was built from.
///
/// Every other digest in the plan covers an *output* — the archives, the
/// directives, the compiler that produced them. None covers the input, so a
/// prefix built from a different php-src, or from a tree whose patches
/// silently stopped applying, is indistinguishable from a correct one.
///
/// Optional because prefixes produced before this field existed remain
/// loadable. It becomes required when every producer emits it.
#[derive(Deserialize)]
struct SourceInputs {
    /// Resolved PHP version, e.g. `8.5.9` — not the requested `8.5`.
    php_version: String,
    /// Release tarball the source was extracted from.
    php_tarball: String,
    /// Upstream digest of that tarball, as published. SHA-1 today, so this
    /// is checked for non-emptiness rather than a fixed width.
    php_tarball_hash: String,
    /// Digest over the source files the build pipeline patches, taken after
    /// patching. A patch that stops matching changes this value.
    patched_files_sha256: String,
}

#[derive(Deserialize)]
struct LinkTarget {
    os: String,
    arch: String,
    env: String,
}

#[derive(Deserialize)]
struct LinkArchive {
    path: String,
    sha256: String,
}

#[derive(Deserialize)]
struct PlatformInputs {
    compiler_sha256: String,
    sdk_sha256: String,
}

/// Resolved linker inputs from a validated static-prefix link plan.
pub struct LinkPlanOutput {
    /// Linker directives with `{prefix}` expanded to the validated prefix.
    pub directives: Vec<String>,
    /// Archive paths relative to the validated prefix.
    pub archives: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StaticPhpLinkOwner {
    Ripht,
    Consumer,
}

impl StaticPhpLinkOwner {
    pub const fn from_consumer_feature(enabled: bool) -> Self {
        if enabled {
            Self::Consumer
        } else {
            Self::Ripht
        }
    }

    pub const fn metadata_value(self) -> &'static str {
        match self {
            Self::Ripht => "ripht",
            Self::Consumer => "consumer",
        }
    }

    pub fn directives(self, plan: &LinkPlanOutput) -> &[String] {
        match self {
            Self::Ripht => &plan.directives,
            Self::Consumer => &[],
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum PrefixSelectionError {
    ExplicitInvalid(PathBuf),
    NoUsableFallback,
}

pub fn docs_rs_enabled(value: Option<&str>) -> bool {
    value.is_some()
}

pub fn fallback_prefixes(home: &str) -> [PathBuf; 3] {
    [
        PathBuf::from(home)
            .join(".ripht")
            .join("php"),
        PathBuf::from(home)
            .join(".local")
            .join("php"),
        PathBuf::from("/usr/local"),
    ]
}

/// Whether a prefix carries what this crate builds against.
///
/// A staged link plan is deliberately **not** required. Ripht derives the
/// linker directives from the prefix itself, so demanding a file produced by
/// one particular build tool would reject prefixes that link perfectly well —
/// including one built by hand with `./configure --enable-embed=static`.
///
/// What is required is that the directives be obtainable *somehow*: either
/// staged, or derivable from `bin/php-config`. A prefix carrying neither is
/// selected here and then refused by the build, which is the same rejection
/// arriving too late to try the next fallback.
pub fn validate_php_prefix(prefix: &Path) -> bool {
    regular_file(&prefix.join("lib/libphp.a"))
        && php_include_dir(prefix).is_some()
        && link_directives_obtainable(prefix)
}

/// Whether linker directives can be had for a prefix at all.
///
/// Follows symlinks for `php-config`, matching the generator's own test: a
/// prefix whose `bin/` is a link farm still runs the program it names.
fn link_directives_obtainable(prefix: &Path) -> bool {
    staged_link_plan(prefix).is_some()
        || prefix
            .join("bin/php-config")
            .is_file()
}

pub fn select_php_prefix(
    explicit: Option<&Path>,
    fallbacks: &[PathBuf],
) -> Result<PathBuf, PrefixSelectionError> {
    if let Some(prefix) = explicit {
        return validate_php_prefix(prefix)
            .then(|| prefix.to_path_buf())
            .ok_or_else(|| {
                PrefixSelectionError::ExplicitInvalid(prefix.to_path_buf())
            });
    }

    fallbacks
        .iter()
        .find(|prefix| validate_php_prefix(prefix))
        .cloned()
        .ok_or(PrefixSelectionError::NoUsableFallback)
}

pub fn missing_prefix_message() -> String {
    format!(
        "Could not locate a static PHP build to link against.\n\
         \n\
         {PHP_PREFIX_ENV} is unset, and no fallback prefix was usable:\n\
         - ~/.ripht/php\n\
         - ~/.local/php\n\
         - /usr/local\n\
         \n\
         Set {PHP_PREFIX_ENV} to a prefix containing:\n\
         - lib/libphp.a (embed SAPI built as a static, non-symlink archive)\n\
         - lib/*.a (the archives PHP was linked against)\n\
         - include/php/\n\
         - bin/php-config\n\
         \n\
         That is ordinary PHP install layout; any builder produces it. The linker\n\
         directives are derived from bin/php-config, so no separate link plan is\n\
         required — a staged lib/{LINK_PLAN} is used when present.\n\
         \n\
         See README.md \"Getting a PHP prefix\"."
    )
}

/// Explains a prefix that was named explicitly but cannot be used.
pub fn invalid_prefix_message(prefix: &Path) -> String {
    format!(
        "{PHP_PREFIX_ENV} points to an unusable PHP prefix: {}\n\
         ripht-php-sapi requires a non-symlink lib/libphp.a and PHP headers under\n\
         include/php/. Linker directives come from bin/php-config, so a prefix built\n\
         by hand (./configure --enable-embed=static --prefix=...) satisfies this\n\
         contract; a staged lib/{LINK_PLAN} is optional and used when present.\n\
         See README.md \"Getting a PHP prefix\".",
        prefix.display()
    )
}

/// Validates and resolves a schema-5 link plan read from disk.
pub fn cargo_plan(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    prefix: &Path,
    plan_path: &Path,
) -> Result<LinkPlanOutput, String> {
    let bytes = fs::read(plan_path)
        .map_err(|error| format!("read {}: {error}", plan_path.display()))?;

    cargo_plan_from_bytes(
        target_os,
        target_arch,
        target_env,
        prefix,
        &bytes,
        &plan_path
            .display()
            .to_string(),
    )
}

/// Validates and resolves a schema-5 link plan already in memory.
///
/// The same validation whatever produced the plan — a file staged by a build
/// tool, or one Ripht derived from the prefix itself. A generated plan that
/// skipped any of this would be a second, weaker contract wearing the first
/// one's name.
///
/// `label` names the source in error messages.
pub fn cargo_plan_from_bytes(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    prefix: &Path,
    bytes: &[u8],
    label: &str,
) -> Result<LinkPlanOutput, String> {
    let plan: LinkPlan = serde_json::from_slice(bytes)
        .map_err(|error| format!("parse {label}: {error}"))?;

    if plan.schema_version != LINK_PLAN_SCHEMA {
        return Err(format!(
            "link plan schema {} is unsupported",
            plan.schema_version
        ));
    }

    if plan.target.os != target_os
        || plan.target.arch != target_arch
        || plan.target.env != target_env
    {
        return Err(format!(
            "link plan targets {}/{}/{} but Cargo targets {target_os}/{target_arch}/{target_env}",
            plan.target.os, plan.target.arch, plan.target.env
        ));
    }

    if plan.archives.is_empty() || plan.directives.is_empty() {
        return Err(
            "link plan must declare archives and directives".to_string()
        );
    }

    if !is_sha256(&plan.directives_sha256)
        || !optional_sha256(
            &plan
                .platform_inputs
                .compiler_sha256,
        )
        || !optional_sha256(
            &plan
                .platform_inputs
                .sdk_sha256,
        )
        || directives_sha256(&plan.directives) != plan.directives_sha256
    {
        return Err(
            "link plan has invalid directive or platform identity".to_string()
        );
    }

    validate_platform_directives(target_os, target_arch, &plan.directives)?;

    if let Some(source) = &plan.source_inputs {
        if source
            .php_version
            .trim()
            .is_empty()
            || source
                .php_tarball
                .trim()
                .is_empty()
            || source
                .php_tarball_hash
                .trim()
                .is_empty()
            || !is_sha256(&source.patched_files_sha256)
        {
            return Err(
                "link plan declares invalid source identity".to_string()
            );
        }
    }

    let mut paths = BTreeSet::new();
    for archive in &plan.archives {
        let path = Path::new(&archive.path);
        if !safe_relative(path)
            || !archive
                .path
                .starts_with("lib/")
            || !is_sha256(&archive.sha256)
            || !paths.insert(&archive.path)
        {
            return Err(format!(
                "link plan archive {} is invalid or unavailable",
                archive.path
            ));
        }
        let archive_path = prefix.join(path);
        if !regular_file(&archive_path)
            || sha256_file(&archive_path)? != archive.sha256
        {
            return Err(format!(
                "link plan archive {} is invalid or unavailable",
                archive.path
            ));
        }
    }

    // Expanded once rather than per directive: a real prefix carries upwards of
    // a hundred, and every one of them substitutes the same string.
    let expanded = prefix.display().to_string();
    let directives = plan
        .directives
        .iter()
        .map(|directive| {
            resolve_directive(
                directive,
                &expanded,
                &paths,
                target_os,
                target_arch,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let directives = propagating_directives(directives)?;

    Ok(LinkPlanOutput {
        directives,
        archives: paths
            .into_iter()
            .map(PathBuf::from)
            .collect(),
    })
}

fn validate_platform_directives(
    target_os: &str,
    _target_arch: &str,
    directives: &[String],
) -> Result<(), String> {
    let required = match target_os {
        "macos" => MACOS_REQUIRED_LINK_DIRECTIVES.to_vec(),
        "linux" => LINUX_REQUIRED_LINK_DIRECTIVES.to_vec(),
        _ => Vec::new(),
    };
    let invalid = required
        .into_iter()
        .filter(|required| {
            directives
                .iter()
                .filter(|directive| directive.as_str() == *required)
                .count()
                != 1
        })
        .collect::<Vec<_>>();

    if invalid.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{target_os} link plan must declare these directives exactly once: {}",
            invalid.join(", ")
        ))
    }
}

/// Completes platform inputs while producing a canonical link plan.
///
/// Consumers validate the hashed plan exactly as supplied and never call this:
/// repairing directives after identity verification would make the emitted
/// linker inputs differ from the plan whose provenance was authenticated.
pub(crate) fn complete_generated_platform_directives(
    target_os: &str,
    directives: &mut Vec<String>,
) {
    if target_os != "macos" {
        return;
    }

    for required in MACOS_REQUIRED_LINK_DIRECTIVES {
        if !directives
            .iter()
            .any(|directive| directive == required)
        {
            directives.push(required.to_string());
        }
    }
}

/// Validates every artifact required by the runtime static-prefix contract.
///
/// Consumers validate prefixes too — `ripht-host` checks a runtime generation
/// before spawning workers against it — so this is the one place that answers
/// "will this prefix work".
///
/// A staged link plan is validated when present and **not required** when
/// absent: the directives are derivable from `bin/php-config`, so a missing
/// file is not a missing capability. Requiring one would mean rejecting a
/// generation this crate builds against without complaint. A prefix with
/// neither is refused, since accepting it would hand a host a generation its
/// own SAPI dependency cannot build against.
#[allow(dead_code)]
pub fn validate_runtime_prefix(
    prefix: &Path,
    target_os: &str,
    target_arch: &str,
    target_env: &str,
) -> Result<(), String> {
    if !regular_file(&prefix.join("lib/libphp.a")) {
        return Err("lib/libphp.a is not a regular file".to_string());
    }

    if php_include_dir(prefix).is_none() {
        return Err("required PHP headers are missing".to_string());
    }

    match staged_link_plan(prefix) {
        Some(plan) => {
            cargo_plan(target_os, target_arch, target_env, prefix, &plan)
                .map(|_| ())
        }
        None if link_directives_obtainable(prefix) => Ok(()),
        None => Err(
            "bin/php-config is missing and no link plan is staged, so the \
             linker directives cannot be obtained"
                .to_string(),
        ),
    }
}

fn resolve_directive(
    directive: &str,
    prefix: &str,
    archives: &BTreeSet<&String>,
    target_os: &str,
    _target_arch: &str,
) -> Result<String, String> {
    if !directive.starts_with("rustc-link-") || directive.contains(['\n', '\r'])
    {
        return Err("link plan contains an invalid Cargo directive".to_string());
    }
    let linux_toolchain_library =
        target_os == "linux" && directive == "rustc-link-arg=-lstdc++";
    let values = directive
        .split([',', '='])
        .collect::<Vec<_>>();
    if directive.starts_with("rustc-link-lib=")
        && !directive.starts_with("rustc-link-lib=dylib=")
        && !directive.starts_with("rustc-link-lib=framework=")
        || directive.starts_with("rustc-link-lib=static=")
        || !linux_toolchain_library
            && values
                .iter()
                .any(|value| value.starts_with("-l"))
        || directive.contains("..")
        || values
            .iter()
            .any(|value| value.contains('/') && !value.starts_with("{prefix}/"))
    {
        return Err("link plan contains a host filesystem path".to_string());
    }
    for value in values {
        let Some(path) = value.strip_prefix("{prefix}/") else {
            continue;
        };
        if path == "lib" && directive.starts_with("rustc-link-search=native=") {
            continue;
        }
        let archive = path.to_string();
        if !archive.starts_with("lib/")
            || !archive.ends_with(".a")
            || !safe_relative(Path::new(&archive))
            || !archives
                .iter()
                .any(|declared| declared.as_str() == archive)
        {
            return Err(
                "link plan references an undeclared static archive".to_string()
            );
        }
    }
    let resolved = directive.replace("{prefix}", prefix);
    if resolved.contains("{prefix}") {
        return Err(
            "link plan contains an unresolved or machine-specific path"
                .to_string(),
        );
    }
    Ok(resolved)
}

/// Rewrites archive-bearing linker args into propagating `-l` directives.
///
/// `rustc-link-arg` reaches only this package's own linkable targets, while
/// `rustc-link-lib` reaches the lib target and every dependent link — the two
/// scopes are disjoint outside the lib itself, which breaks any target on one
/// side only (a downstream binary loses `libphp.a`; a same-package test that
/// never touches the lib still force-loads it without its support libraries).
/// The plan stays the authority on WHAT links; emission owns HOW. `-bundle`
/// keeps the archives out of the rlib so the final link resolves them through
/// the propagated search path, and is required for `+whole-archive` in rlibs.
///
/// The complete macOS `-force_load` form and GNU
/// `--whole-archive,<archive>,--no-whole-archive` form are normalized to the
/// same propagating directive. Any other archive-bearing linker arg is a hard
/// error rather than a pass-through: an untranslated raw arg would silently
/// reinstate the disjoint-scope breakage for that plan's target.
fn propagating_directives(
    resolved: Vec<String>,
) -> Result<Vec<String>, String> {
    let mut propagated = Vec::with_capacity(resolved.len());
    let mut index = 0;

    while index < resolved.len() {
        if resolved[index] == "rustc-link-arg=-Wl,--whole-archive" {
            let archive = resolved
                .get(index + 1)
                .ok_or_else(|| {
                    "whole-archive marker is missing its archive".to_string()
                })?;
            let close = resolved
                .get(index + 2)
                .ok_or_else(|| {
                    "whole-archive marker is missing --no-whole-archive"
                        .to_string()
                })?;
            if close != "rustc-link-arg=-Wl,--no-whole-archive" {
                return Err(
                    "whole-archive sequence must close immediately after its archive"
                        .to_string(),
                );
            }
            let path = archive
                .strip_prefix("rustc-link-arg=")
                .and_then(static_archive_name)
                .ok_or_else(|| {
                    "whole-archive sequence must contain one static archive"
                        .to_string()
                })?;
            propagated.push(format!(
                "rustc-link-lib=static:+whole-archive,-bundle={path}"
            ));
            index += 3;
            continue;
        }

        propagated.push(propagating_directive(resolved[index].clone())?);
        index += 1;
    }

    Ok(propagated)
}

pub fn propagating_directive(resolved: String) -> Result<String, String> {
    let Some(argument) = resolved.strip_prefix("rustc-link-arg=") else {
        return Ok(resolved);
    };
    let archive = if let Some(path) = argument.strip_prefix("-Wl,-force_load,")
    {
        Some(("+whole-archive,-bundle", path))
    } else {
        argument
            .strip_prefix("-Wl,--whole-archive,")
            .and_then(|path| path.strip_suffix(",--no-whole-archive"))
            .map(|path| ("+whole-archive,-bundle", path))
    };

    if let Some((modifiers, archive)) = archive {
        if let Some(name) = static_archive_name(archive) {
            return Ok(format!("rustc-link-lib=static:{modifiers}={name}"));
        }
    }

    if !argument.starts_with("-Wl,") {
        if let Some(name) = static_archive_name(argument) {
            return Ok(format!("rustc-link-lib=static:-bundle={name}"));
        }
    }

    let carries_archive = argument
        .split(',')
        .any(|token| {
            token.ends_with(".a")
                || token.contains("force_load")
                || token.contains("whole-archive")
        });
    if carries_archive {
        return Err(format!(
            "unsupported archive-bearing linker argument: {argument}"
        ));
    }
    Ok(resolved)
}

fn static_archive_name(path: &str) -> Option<&str> {
    Path::new(path)
        .file_name()?
        .to_str()?
        .strip_prefix("lib")?
        .strip_suffix(".a")
}

fn safe_relative(path: &Path) -> bool {
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

pub fn php_include_dir(php_prefix: &Path) -> Option<PathBuf> {
    let include_candidates = [
        php_prefix
            .join("include")
            .join("php"),
        php_prefix.join("php"),
    ];

    include_candidates
        .into_iter()
        .find(|include_dir| {
            REQUIRED_PHP_HEADERS
                .iter()
                .all(|header| {
                    fs::metadata(include_dir.join(header))
                        .map(|metadata| metadata.is_file())
                        .unwrap_or(false)
                })
        })
}

/// The staged plan for a prefix, under either accepted name, if one exists.
///
/// Preferring the current name means a prefix carrying both is read the way its
/// most recent writer intended. Returning `None` is not a failure: a plan is
/// advisory, and its absence is answered by deriving one.
pub fn staged_link_plan(prefix: &Path) -> Option<PathBuf> {
    let lib = prefix.join("lib");

    [LINK_PLAN, LEGACY_LINK_PLAN]
        .into_iter()
        .map(|name| lib.join(name))
        .find(|path| regular_file(path))
}

fn regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
}

fn sha256_file(path: &Path) -> Result<String, String> {
    fs::read(path)
        .map(|bytes| format!("{:x}", Sha256::digest(bytes)))
        .map_err(|error| format!("read {}: {error}", path.display()))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn optional_sha256(value: &str) -> bool {
    value.is_empty() || is_sha256(value)
}

fn directives_sha256(directives: &[String]) -> String {
    let mut digest = Sha256::new();
    for directive in directives {
        digest.update(directive);
        digest.update(b"\n");
    }
    format!("{:x}", digest.finalize())
}
