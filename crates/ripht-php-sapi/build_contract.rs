use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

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
pub const LINK_PLAN: &str = "ripht-link-plan.json";

/// The name a prefix built by an external tool may still carry.
///
/// Accepted, with a one-line warning naming both. Removal waits on Ripht being
/// able to compose a generation under its own name, not on a date — until then,
/// refusing this would break every prefix in existence to no purpose.
pub const LEGACY_LINK_PLAN: &str = "consumer-link-plan.json";
const LEGACY_LINK_PLAN_WARNING: &str =
    "RIPHT_LINK_PLAN_LEGACY_NAME: the prefix stages lib/consumer-link-plan.json; \
     migrate its producer to lib/ripht-link-plan.json. The schema-5 \
     compatibility input remains accepted";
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

const PHP_CONFIG_HEADER: &str = "main/php_config.h";
const PHP_ARCHIVE_MAGIC: &[u8; 8] = b"!<arch>\n";
const ARCHIVE_HEADER_LEN: u64 = 60;
const MAX_ARCHIVE_MEMBER_NAME_LEN: usize = 4_096;
const JIT_ARCHIVE_MEMBER: &str = "zend_jit.o";
const STDEXT_ARCHIVE_MEMBER: &str = "swoole_stdext.o";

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
#[derive(Debug, Eq, PartialEq)]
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
    ExplicitInvalid {
        prefix: PathBuf,
        cause: PrefixValidationError,
    },
    NoUsableFallback,
    UnsupportedTarget(String),
}

#[derive(Debug, Eq, PartialEq)]
pub enum PrefixValidationError {
    MissingStaticLibrary,
    MissingHeaders,
    StaticRuntimeContract(String),
    LinkPlanSource(String),
    InvalidDerivedLinkPlan(String),
    InvalidLinkPlan { path: PathBuf, detail: String },
}

impl std::fmt::Display for PrefixValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingStaticLibrary => {
                formatter.write_str("lib/libphp.a is not a regular file")
            }
            Self::MissingHeaders => {
                formatter.write_str("required PHP headers are missing")
            }
            Self::StaticRuntimeContract(detail) => formatter.write_str(detail),
            Self::LinkPlanSource(detail) => formatter.write_str(detail),
            Self::InvalidDerivedLinkPlan(detail) => {
                write!(
                    formatter,
                    "RIPHT_LINK_PLAN_INVALID: derived plan {detail}"
                )
            }
            Self::InvalidLinkPlan { path, detail } => write!(
                formatter,
                "RIPHT_LINK_PLAN_INVALID: {}: {detail}",
                path.display()
            ),
        }
    }
}

/// A warning attached to one accepted link-plan input.
///
/// The optional value on [`StagedLinkPlan`] makes the compatibility input's
/// single warning an invariant rather than a convention in `build.rs`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkPlanWarning {
    LegacyName,
}

impl LinkPlanWarning {
    pub const fn message(self) -> &'static str {
        match self {
            Self::LegacyName => LEGACY_LINK_PLAN_WARNING,
        }
    }
}

/// One staged schema-5 plan selected from a prefix.
#[derive(Debug, Eq, PartialEq)]
pub struct StagedLinkPlan {
    path: PathBuf,
    warning: Option<LinkPlanWarning>,
}

impl StagedLinkPlan {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub const fn warning(&self) -> Option<LinkPlanWarning> {
        self.warning
    }
}

/// Target-qualified source of static PHP linker directives.
#[derive(Debug, Eq, PartialEq)]
pub enum LinkPlanInput {
    Derived,
    Staged(StagedLinkPlan),
}

/// One prefix admitted with the exact linker inputs the build will emit.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct PhpPrefix {
    path: PathBuf,
    input: LinkPlanInput,
    plan: LinkPlanOutput,
}

impl PhpPrefix {
    /// The admitted installation prefix.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The target-qualified source of the admitted link plan.
    pub(crate) const fn input(&self) -> &LinkPlanInput {
        &self.input
    }

    /// The exact validated linker inputs the build may emit.
    pub(crate) const fn plan(&self) -> &LinkPlanOutput {
        &self.plan
    }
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

fn validate_php_prefix_result(
    prefix: &Path,
    target_os: &str,
    target_arch: &str,
    target_env: &str,
) -> Result<PhpPrefix, PrefixValidationError> {
    if !regular_file(&prefix.join("lib/libphp.a")) {
        return Err(PrefixValidationError::MissingStaticLibrary);
    }
    if php_include_dir(prefix).is_none() {
        return Err(PrefixValidationError::MissingHeaders);
    }
    validate_static_runtime_contract(prefix)
        .map_err(PrefixValidationError::StaticRuntimeContract)?;

    let input = link_plan_input(prefix, target_os)
        .map_err(PrefixValidationError::LinkPlanSource)?;
    let plan = match &input {
        LinkPlanInput::Derived => {
            let bytes = crate::link_plan_gen::generate(
                target_os,
                target_arch,
                target_env,
                prefix,
            )
            .map_err(|error| {
                PrefixValidationError::LinkPlanSource(format!(
                    "RIPHT_LINK_PLAN_REQUIRED: the prefix stages no link plan, and one could not be derived from it: {error}"
                ))
            })?;

            cargo_plan_from_bytes(
                target_os,
                target_arch,
                target_env,
                prefix,
                &bytes,
                "derived plan",
            )
            .map_err(PrefixValidationError::InvalidDerivedLinkPlan)?
        }
        LinkPlanInput::Staged(plan) => {
            cargo_plan(target_os, target_arch, target_env, prefix, plan.path())
                .map_err(|detail| PrefixValidationError::InvalidLinkPlan {
                    path: plan.path().to_path_buf(),
                    detail,
                })?
        }
    };

    Ok(PhpPrefix {
        path: prefix.to_path_buf(),
        input,
        plan,
    })
}

/// Selects the only link-plan source supported for `target_os`.
pub fn link_plan_input(
    prefix: &Path,
    target_os: &str,
) -> Result<LinkPlanInput, String> {
    if !matches!(target_os, "macos" | "linux") {
        return Err(format!(
            "RIPHT_STATIC_PHP_TARGET_UNSUPPORTED: static PHP linking is \
             supported on macos and linux, not {target_os}"
        ));
    }

    if let Some(plan) = staged_link_plan_entry(prefix) {
        return Ok(LinkPlanInput::Staged(plan));
    }

    if target_os == "linux" {
        return Err(format!(
            "RIPHT_LINK_PLAN_REQUIRED: Linux requires a staged schema-5 \
             lib/{LINK_PLAN}; bin/php-config derivation is unavailable"
        ));
    }

    let php_config = prefix.join("bin/php-config");
    if php_config.is_file() {
        validate_php_config(&php_config)?;
        return Ok(LinkPlanInput::Derived);
    }

    Err(format!(
        "RIPHT_LINK_PLAN_REQUIRED: macOS requires bin/php-config when no \
         schema-5 lib/{LINK_PLAN} is staged"
    ))
}

fn validate_php_config(path: &Path) -> Result<(), String> {
    let output = Command::new(path)
        .arg("--libs")
        .output()
        .map_err(|error| {
            format!(
                "RIPHT_PHP_CONFIG_INVALID: execute {} --libs: {error}",
                path.display()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "RIPHT_PHP_CONFIG_INVALID: {} --libs exited with {}",
            path.display(),
            output.status
        ));
    }

    let stdout = std::str::from_utf8(&output.stdout).map_err(|error| {
        format!(
            "RIPHT_PHP_CONFIG_INVALID: {} --libs returned non-UTF-8 output: {error}",
            path.display()
        )
    })?;
    if stdout
        .split_whitespace()
        .next()
        .is_none()
    {
        return Err(format!(
            "RIPHT_PHP_CONFIG_INVALID: {} --libs returned no linker inputs",
            path.display()
        ));
    }

    Ok(())
}

pub(crate) fn select_php_prefix(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    explicit: Option<&Path>,
    fallbacks: &[PathBuf],
) -> Result<PhpPrefix, PrefixSelectionError> {
    if !matches!(target_os, "macos" | "linux") {
        return Err(PrefixSelectionError::UnsupportedTarget(
            target_os.to_string(),
        ));
    }

    if let Some(prefix) = explicit {
        return validate_php_prefix_result(
            prefix,
            target_os,
            target_arch,
            target_env,
        )
        .map_err(|cause| PrefixSelectionError::ExplicitInvalid {
            prefix: prefix.to_path_buf(),
            cause,
        });
    }

    fallbacks
        .iter()
        .find_map(|prefix| {
            validate_php_prefix_result(
                prefix,
                target_os,
                target_arch,
                target_env,
            )
            .ok()
        })
        .ok_or(PrefixSelectionError::NoUsableFallback)
}

pub fn missing_prefix_message(target_os: &str) -> String {
    let directive_source = match target_os {
        "macos" => {
            format!("- bin/php-config, or a staged schema-5 lib/{LINK_PLAN}")
        }
        "linux" => format!("- staged schema-5 lib/{LINK_PLAN}"),
        _ => "- a supported macos or linux Cargo target".to_string(),
    };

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
         {directive_source}\n\
         \n\
         macOS may derive linker directives from bin/php-config. Linux requires\n\
         the staged current-name schema-5 plan.\n\
         \n\
         See README.md \"Getting a PHP prefix\"."
    )
}

/// Explains a prefix that was named explicitly but cannot be used.
pub fn invalid_prefix_message(prefix: &Path, target_os: &str) -> String {
    let directive_source = match target_os {
        "macos" => {
            format!("bin/php-config or a valid schema-5 lib/{LINK_PLAN}")
        }
        "linux" => format!("a valid schema-5 lib/{LINK_PLAN}"),
        _ => "a supported macos or linux Cargo target".to_string(),
    };

    format!(
        "{PHP_PREFIX_ENV} points to an unusable PHP prefix: {}\n\
         ripht-php-sapi requires a non-symlink lib/libphp.a and PHP headers under\n\
         include/php/. Target {target_os} requires {directive_source}.\n\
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
    if !matches!(target_os, "macos" | "linux") {
        return Err(format!(
            "static PHP link plans are unsupported for target OS {target_os}"
        ));
    }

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
        let mut retained = false;
        directives.retain(|directive| {
            if directive != required {
                return true;
            }
            if retained {
                return false;
            }

            retained = true;
            true
        });
        if !retained {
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
#[allow(dead_code)]
pub fn validate_runtime_prefix(
    prefix: &Path,
    target_os: &str,
    target_arch: &str,
    target_env: &str,
) -> Result<(), String> {
    validate_php_prefix_result(prefix, target_os, target_arch, target_env)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Validates the compiled JIT and Swoole stdext relationship promised by the
/// installed runtime. Whether JIT is enabled is an engine-state assertion and
/// is intentionally verified by executing PHP rather than by reading ini.
pub fn validate_static_runtime_contract(prefix: &Path) -> Result<(), String> {
    let include_dir = php_include_dir(prefix).ok_or_else(|| {
        "RIPHT_STATIC_PHP_HEADERS_MISSING: required PHP headers are missing"
            .to_string()
    })?;
    let config_path = include_dir.join(PHP_CONFIG_HEADER);
    let config = fs::read_to_string(&config_path).map_err(|error| {
        format!(
            "RIPHT_STATIC_PHP_JIT_HEADER_MISSING: {}: {error}",
            config_path.display()
        )
    })?;
    let have_jit = config.lines().any(|line| {
        line.split_whitespace()
            .eq(["#define", "HAVE_JIT", "1"])
    });

    if !have_jit {
        return Err(format!(
            "RIPHT_STATIC_PHP_JIT_HEADER_MISMATCH: {} must declare #define HAVE_JIT 1",
            config_path.display()
        ));
    }

    let archive_path = prefix.join("lib/libphp.a");
    let members = archive_members(&archive_path)?;

    for required in [JIT_ARCHIVE_MEMBER, STDEXT_ARCHIVE_MEMBER] {
        if !members.contains(required) {
            return Err(format!(
                "RIPHT_STATIC_PHP_ARCHIVE_MEMBER_MISSING: {} must contain {required}",
                archive_path.display()
            ));
        }
    }

    Ok(())
}

fn archive_members(path: &Path) -> Result<BTreeSet<String>, String> {
    let mut archive =
        fs::File::open(path).map_err(|error| invalid_archive(path, error))?;
    let archive_len = archive
        .metadata()
        .map_err(|error| invalid_archive(path, error))?
        .len();
    let mut magic = [0_u8; 8];
    archive
        .read_exact(&mut magic)
        .map_err(|error| invalid_archive(path, error))?;

    if &magic != PHP_ARCHIVE_MAGIC {
        return Err(format!(
            "RIPHT_STATIC_PHP_ARCHIVE_INVALID: {} is not an ar archive",
            path.display()
        ));
    }

    let mut members = BTreeSet::new();
    let mut long_names = None;

    loop {
        let header_start = archive
            .stream_position()
            .map_err(|error| invalid_archive(path, error))?;
        if header_start == archive_len {
            break;
        }
        if archive_len.saturating_sub(header_start) < ARCHIVE_HEADER_LEN {
            return Err(invalid_archive(path, "has a truncated member header"));
        }

        let mut header = [0_u8; 60];
        archive
            .read_exact(&mut header)
            .map_err(|error| invalid_archive(path, error))?;
        if &header[58..] != b"`\n" {
            return Err(invalid_archive(path, "has a malformed member header"));
        }

        let size = std::str::from_utf8(&header[48..58])
            .ok()
            .and_then(|value| {
                value
                    .trim()
                    .parse::<u64>()
                    .ok()
            })
            .ok_or_else(|| {
                invalid_archive(path, "has a malformed member size")
            })?;
        let data_start = header_start + ARCHIVE_HEADER_LEN;
        let next_header = data_start
            .checked_add(size)
            .and_then(|end| end.checked_add(size % 2))
            .filter(|end| *end <= archive_len)
            .ok_or_else(|| {
                invalid_archive(path, "has a truncated member body")
            })?;
        let raw_name = std::str::from_utf8(&header[..16])
            .map_err(|error| invalid_archive(path, error))?
            .trim();

        if raw_name == "//" {
            long_names = Some((data_start, size));
        } else if let Some(length) = raw_name.strip_prefix("#1/") {
            let length = length
                .parse::<usize>()
                .map_err(|error| invalid_archive(path, error))?;
            if length > MAX_ARCHIVE_MEMBER_NAME_LEN || length as u64 > size {
                return Err(invalid_archive(
                    path,
                    "has an invalid BSD member name length",
                ));
            }
            let mut name = vec![0_u8; length];
            archive
                .read_exact(&mut name)
                .map_err(|error| invalid_archive(path, error))?;
            let name = String::from_utf8(name)
                .map_err(|error| invalid_archive(path, error))?;
            members.insert(
                name.trim_end_matches('\0')
                    .to_string(),
            );
        } else if let Some(offset) = raw_name.strip_prefix('/') {
            if !offset.is_empty()
                && offset
                    .bytes()
                    .all(|byte| byte.is_ascii_digit())
            {
                let offset = offset
                    .parse::<u64>()
                    .map_err(|error| invalid_archive(path, error))?;
                members.insert(read_gnu_archive_name(
                    &mut archive,
                    path,
                    long_names,
                    offset,
                )?);
            }
        } else {
            let name = raw_name
                .strip_suffix('/')
                .unwrap_or(raw_name);
            members.insert(name.to_string());
        }

        archive
            .seek(SeekFrom::Start(next_header))
            .map_err(|error| invalid_archive(path, error))?;
    }

    Ok(members)
}

fn read_gnu_archive_name(
    archive: &mut fs::File,
    path: &Path,
    long_names: Option<(u64, u64)>,
    offset: u64,
) -> Result<String, String> {
    let (table_start, table_len) = long_names
        .filter(|(_, length)| offset < *length)
        .ok_or_else(|| {
            invalid_archive(path, "has an unavailable GNU name offset")
        })?;
    archive
        .seek(SeekFrom::Start(table_start + offset))
        .map_err(|error| invalid_archive(path, error))?;

    let remaining = table_len - offset;
    let mut source = archive.take(remaining);
    let mut name = Vec::new();
    let mut chunk = [0_u8; 256];
    'name: loop {
        let read = source
            .read(&mut chunk)
            .map_err(|error| invalid_archive(path, error))?;
        if read == 0 {
            break;
        }
        for byte in &chunk[..read] {
            if *byte == b'/' {
                break 'name;
            }
            if *byte == b'\n' || name.len() == MAX_ARCHIVE_MEMBER_NAME_LEN {
                return Err(invalid_archive(
                    path,
                    "has an invalid GNU member name",
                ));
            }
            name.push(*byte);
        }
    }

    String::from_utf8(name).map_err(|error| invalid_archive(path, error))
}

fn invalid_archive(path: &Path, detail: impl std::fmt::Display) -> String {
    format!(
        "RIPHT_STATIC_PHP_ARCHIVE_INVALID: {} {detail}",
        path.display()
    )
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
/// most recent writer intended. Returning `None` describes filesystem state;
/// [`link_plan_input`] applies the target policy to that absence.
#[allow(dead_code)]
pub fn staged_link_plan(prefix: &Path) -> Option<PathBuf> {
    staged_link_plan_entry(prefix).map(|plan| plan.path)
}

/// The staged plan and its complete warning classification.
pub fn staged_link_plan_entry(prefix: &Path) -> Option<StagedLinkPlan> {
    let lib = prefix.join("lib");

    let current = lib.join(LINK_PLAN);
    if regular_file(&current) {
        return Some(StagedLinkPlan {
            path: current,
            warning: None,
        });
    }

    let legacy = lib.join(LEGACY_LINK_PLAN);
    regular_file(&legacy).then_some(StagedLinkPlan {
        path: legacy,
        warning: Some(LinkPlanWarning::LegacyName),
    })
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
