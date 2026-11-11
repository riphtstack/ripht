use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::php_config::{PHP_CONFIG, PhpConfigQueryError};
use crate::php_release::{
    PHP_SECURITY_FLOOR, PhpRelease, PrefixReleaseError, check_prefix_release, php_version,
};
use sha2::{Digest, Sha256};

/// Environment variable selecting the static PHP installation prefix.
pub const PHP_PREFIX_ENV: &str = "RIPHT_PHP_SAPI_PREFIX";
/// Environment variable selecting a PHP version's prefix when
/// [`PHP_PREFIX_ENV`] is unset.
pub const PHP_VERSION_ENV: &str = "RIPHT_PHP_VERSION";
/// The values [`PHP_VERSION_ENV`] accepts.
pub const PHP_VERSION_SELECTORS: [&str; 3] = ["8.4", "8.5", "8.6"];
/// Environment variable naming who emits the static-PHP link plan: `ripht`
/// (the default when unset) or `consumer`.
pub const LINK_OWNER_ENV: &str = "RIPHT_PHP_SAPI_LINK_OWNER";

/// Returns preprocessor definitions required by the SAPI shim on a target OS.
///
/// Every entry is a define as the compiler receives it (`NAME` or `NAME=value`).
/// The same list reaches bindgen as `-D` flags, so the shim and the layout
/// validation read the headers identically.
///
/// On Windows, php-src passes these as compiler flags rather than defining them
/// in a header (`win32/build/confutils.js`): `ZEND_WIN32`/`PHP_WIN32`, the
/// release-build `NDEBUG` and `ZEND_DEBUG=0`, and
/// `ENABLE_INTSAFE_SIGNED_FUNCTIONS`, which exposes the `<intsafe.h>`
/// `LongLongAdd`/`LongLongSub` that `zend_operators.h` calls. The `*_EXPORTS`
/// defines turn `PHPAPI`, `ZEND_API`, `SAPI_API` and `TSRM_API` from
/// `dllimport` into plain declarations — the prefix is one static
/// `php8embed.lib`, with no DLL to import from.
pub fn sapi_shim_defines(target_os: &str) -> &'static [&'static str] {
    match target_os {
        "linux" => &["_GNU_SOURCE"],
        "windows" => &[
            "ZEND_WIN32",
            "PHP_WIN32",
            "WIN32",
            "_WINDOWS",
            "WINDOWS",
            "_MBCS",
            "_USE_MATH_DEFINES",
            "PHP_EXPORTS",
            "LIBZEND_EXPORTS",
            "SAPI_EXPORTS",
            "TSRM_EXPORTS",
            "NDEBUG",
            "ZEND_DEBUG=0",
            "ENABLE_INTSAFE_SIGNED_FUNCTIONS",
        ],
        _ => &[],
    }
}

/// The static PHP library a prefix must carry for `target_os`, relative to
/// the prefix.
pub fn php_static_library(target_os: &str) -> &'static str {
    match target_os {
        "windows" => WINDOWS_EMBED_LIBRARY,
        _ => UNIX_STATIC_LIBRARY,
    }
}

const UNIX_STATIC_LIBRARY: &str = "lib/libphp.a";

/// The static-CRT requirement of the Windows MSVC target.
///
/// `target_features` is Cargo's comma-separated `CARGO_CFG_TARGET_FEATURE`.
/// The prefix is built `/MT`; a dynamic-CRT Rust binary would carry a second C
/// runtime, and file descriptors PHP opens would be invisible to the other.
pub fn windows_crt_static_required(target_features: &str) -> Result<(), String> {
    if target_features
        .split(',')
        .any(|feature| feature == "crt-static")
    {
        return Ok(());
    }

    Err(
        "RIPHT_WINDOWS_CRT_STATIC_REQUIRED: the Windows PHP prefix is built with the static \
         CRT (/MT), so the Rust target must link it too; build with \
         -C target-feature=+crt-static (the workspace .cargo/config.toml sets it for \
         x86_64-pc-windows-msvc; a RUSTFLAGS environment variable replaces that setting)"
            .to_string(),
    )
}
/// The link plan Ripht writes and prefers to read.
pub const LINK_PLAN: &str = "ripht-link-plan.json";
const LINK_PLAN_SCHEMA: u32 = 5;
/// The verified macOS floor, including the static-Swoole platform inputs.
pub const MACOS_REQUIRED_LINK_DIRECTIVES: [&str; 4] = [
    "rustc-link-lib=dylib=c++",
    "rustc-link-lib=framework=CoreFoundation",
    "rustc-link-lib=framework=CoreServices",
    "rustc-link-lib=framework=SystemConfiguration",
];

/// The verified Linux floor, including whole-archive PHP linkage.
pub const LINUX_REQUIRED_LINK_DIRECTIVES: [&str; 5] = [
    "rustc-link-arg=-Wl,--whole-archive",
    "rustc-link-arg=-Wl,--no-whole-archive",
    "rustc-link-arg=-lstdc++",
    "rustc-link-lib=dylib=c",
    "rustc-link-lib=dylib=resolv",
];

/// The verified Windows MSVC floor: the system import libraries
/// `php8embed.lib` references.
pub const WINDOWS_REQUIRED_LINK_DIRECTIVES: [&str; 10] = [
    "rustc-link-lib=dylib=kernel32",
    "rustc-link-lib=dylib=user32",
    "rustc-link-lib=dylib=advapi32",
    "rustc-link-lib=dylib=shell32",
    "rustc-link-lib=dylib=ole32",
    "rustc-link-lib=dylib=ws2_32",
    "rustc-link-lib=dylib=dnsapi",
    "rustc-link-lib=dylib=psapi",
    "rustc-link-lib=dylib=bcrypt",
    "rustc-link-lib=dylib=pathcch",
];

/// System libraries a generated Windows plan adds beyond the floor.
///
/// `spc spc-config --libs` omits them while the extension archives reference
/// them. They are completed at generation time and not required by validation,
/// because a prefix built without those extensions does not need them.
const WINDOWS_GENERATED_LINK_DIRECTIVES: [&str; 4] = [
    "rustc-link-lib=dylib=secur32",
    "rustc-link-lib=dylib=crypt32",
    "rustc-link-lib=dylib=gdi32",
    "rustc-link-lib=dylib=userenv",
];

/// The static embed SAPI library of a Windows prefix, relative to the prefix.
pub const WINDOWS_EMBED_LIBRARY: &str = "lib/php8embed.lib";

/// Headers a Windows prefix must ship beyond [`REQUIRED_PHP_HEADERS`].
///
/// The PHP headers themselves include these on `PHP_WIN32`, and an spc install
/// tree omits some of them, so a prefix missing one is refused here rather
/// than failing as a C compile error.
pub const WINDOWS_REQUIRED_PHP_HEADERS: [&str; 4] = [
    "main/php_version.h",
    "win32/ioutil.h",
    "main/streams/php_stream_context.h",
    "ext/standard/info.h",
];

/// Configuration headers a Windows prefix may carry, in the order they are read.
///
/// php-src's Windows build generates `main/config.w32.h`; static-php-cli's
/// header install copies it to `main/php_config.h`
/// (`src/Package/Target/php/windows.php:861-864` at `932096fe`), so that copy is
/// read first and the generated original is the fallback.
const WINDOWS_CONFIG_HEADERS: [&str; 2] = [PHP_CONFIG_HEADER, "main/config.w32.h"];
/// Headers a prefix must ship for this crate to build against it.
///
/// Exported because consumers validate prefixes too — `ripht-host` checks a
/// runtime generation before spawning workers against it. One list keeps the
/// shim's includes and every host's check in agreement, so a host never accepts
/// a prefix its own SAPI dependency rejects.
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
/// The header declaring `PHP_VERSION_ID`, relative to the PHP include directory.
pub const PHP_VERSION_HEADER: &str = "main/php_version.h";
/// The first `PHP_VERSION_ID` carrying the PHP 8.5 layouts.
pub const PHP_8_5_VERSION_ID: u32 = 80_500;
/// The first `PHP_VERSION_ID` carrying the PHP 8.6 layouts and runtime contract.
pub const PHP_8_6_VERSION_ID: u32 = 80_600;
const PHP_ARCHIVE_MAGIC: &[u8; 8] = b"!<arch>\n";
const ARCHIVE_HEADER_LEN: u64 = 60;
const MAX_ARCHIVE_MEMBER_NAME_LEN: usize = 4_096;
const JIT_ARCHIVE_MEMBER: &str = "zend_jit.o";

/// php-cli's own SAPI object. Some static builds archive it into `libphp.a`,
/// and the embed shim then must not define its symbols again.
const CLI_SAPI_ARCHIVE_MEMBER: &str = "php_cli.o";

/// Whether `libphp.a` under `prefix` archives php-cli's own SAPI object.
///
/// # Errors
///
/// Returns why the archive could not be read.
pub fn libphp_archives_cli_sapi(prefix: &Path) -> Result<bool, String> {
    Ok(archive_members(&prefix.join("lib/libphp.a"))?.contains(CLI_SAPI_ARCHIVE_MEMBER))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkPlan {
    schema_version: u32,
    target: LinkPlanTarget,
    archives: Vec<LinkPlanArchive>,
    directives: Vec<String>,
    directives_sha256: String,
    platform_inputs: LinkPlanPlatformInputs,
    #[serde(default)]
    source_inputs: Option<LinkPlanSourceInputs>,
}

/// Identity of the PHP source a prefix was built from.
///
/// Every other digest in the plan covers an *output* — the archives, the
/// directives, the compiler that produced them. None covers the input, so a
/// prefix built from a different php-src, or from a tree whose patches
/// silently stopped applying, is indistinguishable from a correct one.
///
/// Optional: a plan without it still loads.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LinkPlanSourceInputs {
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
    /// Digest of the canonical runtime build lock, when the producer records it.
    #[serde(default)]
    build_lock_sha256: Option<String>,
    /// Digest of the provider executable, when the producer records it.
    #[serde(default)]
    staticphp_builder_sha256: Option<String>,
    /// Swoole coroutine context implementation recorded by the producer.
    #[serde(default)]
    swoole_coroutine_context: Option<String>,
}

/// Cargo target recorded by a validated schema-5 link plan.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct LinkPlanTarget {
    os: String,
    arch: String,
    env: String,
}

/// One final-prefix archive recorded by a validated schema-5 link plan.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct LinkPlanArchive {
    path: String,
    sha256: String,
}

/// Platform toolchain identity recorded by a validated schema-5 link plan.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct LinkPlanPlatformInputs {
    compiler_sha256: String,
    sdk_sha256: String,
}

/// Validated identity and provenance from one schema-5 static PHP link plan.
#[derive(Debug, Eq, PartialEq)]
pub struct ValidatedLinkPlan {
    sha256: String,
    target: LinkPlanTarget,
    archives: Vec<LinkPlanArchive>,
    directives_sha256: String,
    platform_inputs: LinkPlanPlatformInputs,
    source_inputs: Option<LinkPlanSourceInputs>,
    output: LinkPlanOutput,
}

impl LinkPlanTarget {
    /// Returns the target operating system.
    pub fn os(&self) -> &str {
        &self.os
    }

    /// Returns the target architecture.
    pub fn arch(&self) -> &str {
        &self.arch
    }

    /// Returns the target ABI environment, or an empty string when absent.
    pub fn env(&self) -> &str {
        &self.env
    }
}

impl LinkPlanArchive {
    /// Returns the archive path relative to the validated prefix.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns the lowercase SHA-256 digest of the archive contents.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

impl LinkPlanPlatformInputs {
    /// Returns the compiler digest, or an empty string when it was not recorded.
    pub fn compiler_sha256(&self) -> &str {
        &self.compiler_sha256
    }

    /// Returns the SDK digest, or an empty string when it was not recorded.
    pub fn sdk_sha256(&self) -> &str {
        &self.sdk_sha256
    }
}

impl LinkPlanSourceInputs {
    /// Returns the resolved PHP version.
    pub fn php_version(&self) -> &str {
        &self.php_version
    }

    /// Returns the PHP source tarball name.
    pub fn php_tarball(&self) -> &str {
        &self.php_tarball
    }

    /// Returns the upstream PHP source tarball digest.
    pub fn php_tarball_hash(&self) -> &str {
        &self.php_tarball_hash
    }

    /// Returns the SHA-256 digest of the patched PHP source inputs.
    pub fn patched_files_sha256(&self) -> &str {
        &self.patched_files_sha256
    }

    /// Returns the optional canonical runtime build-lock digest.
    pub fn build_lock_sha256(&self) -> Option<&str> {
        self.build_lock_sha256.as_deref()
    }

    /// Returns the optional Static PHP CLI executable digest.
    pub fn staticphp_builder_sha256(&self) -> Option<&str> {
        self.staticphp_builder_sha256.as_deref()
    }

    /// Returns the optional Swoole coroutine context implementation.
    pub fn swoole_coroutine_context(&self) -> Option<&str> {
        self.swoole_coroutine_context.as_deref()
    }
}

impl ValidatedLinkPlan {
    /// Returns the SHA-256 digest of the raw link-plan bytes.
    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    /// Returns the Cargo target recorded by the plan.
    pub fn target(&self) -> &LinkPlanTarget {
        &self.target
    }

    /// Returns the validated final-prefix archive records.
    pub fn archives(&self) -> &[LinkPlanArchive] {
        &self.archives
    }

    /// Returns the digest over the plan's unexpanded Cargo directives.
    pub fn directives_sha256(&self) -> &str {
        &self.directives_sha256
    }

    /// Returns the optional compiler and SDK identities.
    pub fn platform_inputs(&self) -> &LinkPlanPlatformInputs {
        &self.platform_inputs
    }

    /// Returns the optional PHP source identity.
    pub fn source_inputs(&self) -> Option<&LinkPlanSourceInputs> {
        self.source_inputs.as_ref()
    }

    /// Returns the resolved PHP version when source identity was recorded.
    pub fn resolved_php_version(&self) -> Option<&str> {
        self.source_inputs
            .as_ref()
            .map(|source| source.php_version())
    }

    fn into_output(self) -> LinkPlanOutput {
        self.output
    }
}

/// Resolved linker inputs from a validated static-prefix link plan.
#[derive(Debug, Eq, PartialEq)]
pub struct LinkPlanOutput {
    /// Linker directives with `{prefix}` expanded to the validated prefix.
    pub directives: Vec<String>,
    /// Archive paths relative to the validated prefix.
    pub archives: Vec<PathBuf>,
}

/// Owner responsible for emitting validated static PHP linker directives.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StaticPhpLinkOwner {
    /// The SAPI crate emits the directives.
    Ripht,
    /// The final binary consumer emits the directives.
    Consumer,
}

impl StaticPhpLinkOwner {
    /// Resolves link ownership from the value of [`LINK_OWNER_ENV`].
    ///
    /// # Errors
    ///
    /// Returns the reason when the value is neither `ripht` nor `consumer`.
    pub fn from_env_value(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("ripht") => Ok(Self::Ripht),
            Some("consumer") => Ok(Self::Consumer),
            Some(other) => Err(format!(
                "{LINK_OWNER_ENV} must be `ripht` or `consumer`, not {other:?}"
            )),
        }
    }

    /// Returns the stable Cargo metadata value for this owner.
    pub const fn metadata_value(self) -> &'static str {
        match self {
            Self::Ripht => "ripht",
            Self::Consumer => "consumer",
        }
    }

    /// Returns the directives this owner is responsible for emitting.
    pub fn directives(self, plan: &LinkPlanOutput) -> &[String] {
        match self {
            Self::Ripht => &plan.directives,
            Self::Consumer => &[],
        }
    }
}

/// Failure while selecting an explicit, version-selected, or fallback static
/// PHP prefix.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PrefixSelectionError {
    /// The explicitly selected prefix failed validation.
    ExplicitInvalid {
        /// Prefix selected by the caller.
        prefix: PathBuf,
        /// Validation failure for that prefix.
        cause: PrefixValidationError,
    },
    /// The prefix a [`PHP_VERSION_ENV`] selector names failed validation.
    SelectedInvalid {
        /// The accepted selector value.
        version: &'static str,
        /// Prefix the selector names.
        prefix: PathBuf,
        /// Validation failure for that prefix.
        cause: PrefixValidationError,
    },
    /// A fallback prefix could not be verified, so no later fallback stands in
    /// for it.
    FallbackUnverified {
        /// The fallback that could not be verified.
        prefix: PathBuf,
        /// Why it could not be verified.
        cause: PrefixValidationError,
    },
    /// No fallback prefix satisfied the contract.
    NoUsableFallback {
        /// Each fallback in lookup order, with why it was refused.
        rejected: Vec<(PathBuf, PrefixValidationError)>,
    },
    /// Static PHP linking is unsupported for the target OS.
    UnsupportedTarget(String),
}

/// Failure while validating one static PHP prefix.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PrefixValidationError {
    /// `lib/libphp.a` is absent or is not a regular file.
    MissingStaticLibrary,
    /// `lib/php8embed.lib` is absent or is not a regular file.
    MissingWindowsEmbedLibrary,
    /// The required PHP headers are absent.
    MissingHeaders,
    /// Headers from [`WINDOWS_REQUIRED_PHP_HEADERS`] are absent.
    MissingWindowsHeaders(Vec<&'static str>),
    /// The compiled JIT or Swoole stdext contract for the prefix's PHP version
    /// is invalid.
    StaticRuntimeContract(String),
    /// The prefix's PHP is unsupported, unpatched, or thread-safe.
    PhpRelease(PrefixReleaseError),
    /// A [`PHP_VERSION_ENV`] selector named a prefix holding another branch.
    BranchMismatch {
        /// The selected branch.
        selected: &'static str,
        /// The release the prefix holds.
        found: PhpRelease,
    },
    /// No target-supported link-plan source is available.
    LinkPlanSource(String),
    /// `php-config` did not start, its output could not be read, or it did not
    /// finish within the deadline.
    PhpConfigUnavailable(String),
    /// A plan derived from `php-config` failed schema validation.
    InvalidDerivedLinkPlan(String),
    /// A staged plan failed schema validation.
    InvalidLinkPlan {
        /// Path to the invalid staged plan.
        path: PathBuf,
        /// Exact validation failure.
        detail: String,
    },
}

impl std::fmt::Display for PrefixValidationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingStaticLibrary => formatter.write_str("lib/libphp.a is not a regular file"),
            Self::MissingWindowsEmbedLibrary => {
                write!(formatter, "{WINDOWS_EMBED_LIBRARY} is not a regular file")
            }
            Self::MissingHeaders => formatter.write_str("required PHP headers are missing"),
            Self::MissingWindowsHeaders(headers) => write!(
                formatter,
                "RIPHT_STATIC_PHP_HEADERS_MISSING: the Windows prefix is missing include/php/{}",
                headers.join(", include/php/")
            ),
            Self::StaticRuntimeContract(detail) => formatter.write_str(detail),
            Self::PhpRelease(error) => error.fmt(formatter),
            Self::BranchMismatch { selected, found } => write!(
                formatter,
                "RIPHT_PHP_VERSION_BRANCH_MISMATCH: {PHP_VERSION_ENV}={selected} selected a \
                 prefix holding PHP {found}"
            ),
            Self::LinkPlanSource(detail) => formatter.write_str(detail),
            Self::PhpConfigUnavailable(detail) => {
                write!(formatter, "RIPHT_PHP_CONFIG_UNAVAILABLE: {detail}")
            }
            Self::InvalidDerivedLinkPlan(detail) => {
                write!(formatter, "RIPHT_LINK_PLAN_INVALID: derived plan {detail}")
            }
            Self::InvalidLinkPlan { path, detail } => write!(
                formatter,
                "RIPHT_LINK_PLAN_INVALID: {}: {detail}",
                path.display()
            ),
        }
    }
}

/// One staged schema-5 plan selected from a prefix.
#[derive(Debug, Eq, PartialEq)]
pub struct StagedLinkPlan {
    path: PathBuf,
}

impl StagedLinkPlan {
    /// Returns the canonical staged plan path.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Target-qualified source of static PHP linker directives.
#[derive(Debug, Eq, PartialEq)]
pub enum LinkPlanInput {
    /// Linker inputs derived from the macOS prefix's `php-config`.
    Derived,
    /// Linker inputs read from the canonical staged schema-5 plan.
    Staged(StagedLinkPlan),
}

/// One prefix admitted with the exact linker inputs the build will emit.
#[derive(Debug, Eq, PartialEq)]
pub struct PhpPrefix {
    path: PathBuf,
    input: LinkPlanInput,
    plan: LinkPlanOutput,
}

impl PhpPrefix {
    /// The admitted installation prefix.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The target-qualified source of the admitted link plan.
    pub const fn input(&self) -> &LinkPlanInput {
        &self.input
    }

    /// The exact validated linker inputs the build may emit.
    pub const fn plan(&self) -> &LinkPlanOutput {
        &self.plan
    }
}

/// Returns whether a docs.rs build requested native discovery bypass.
pub fn docs_rs_enabled(value: Option<&str>) -> bool {
    value.is_some()
}

/// Returns static PHP prefix candidates in lookup order.
pub fn fallback_prefixes(home: &str) -> [PathBuf; 3] {
    [
        PathBuf::from(home).join(".ripht").join("php"),
        PathBuf::from(home).join(".local").join("php"),
        PathBuf::from("/usr/local"),
    ]
}

/// The prefixes one build may link, and whether any of them may be skipped.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrefixCandidates {
    /// The prefix [`PHP_PREFIX_ENV`] names. It is used or the build fails.
    Explicit(PathBuf),
    /// The prefix a [`PHP_VERSION_ENV`] selector names. It is used or the
    /// build fails; no fallback stands in for another PHP version.
    Selected {
        /// The accepted selector value.
        version: &'static str,
        /// Prefix the selector names.
        prefix: PathBuf,
    },
    /// Prefixes tried in order. One the contract refuses is skipped; one that
    /// cannot be verified ends the search.
    Fallbacks(Vec<PathBuf>),
}

impl PrefixCandidates {
    /// Every candidate path in lookup order.
    pub fn paths(&self) -> &[PathBuf] {
        match self {
            Self::Explicit(prefix) | Self::Selected { prefix, .. } => std::slice::from_ref(prefix),
            Self::Fallbacks(prefixes) => prefixes,
        }
    }
}

/// Failure while reading a [`PHP_VERSION_ENV`] selector.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PhpVersionSelectionError {
    /// The selector value is not one of [`PHP_VERSION_SELECTORS`].
    Unsupported(String),
    /// The selector names a prefix under `HOME`, and `HOME` is unset.
    HomeUnset {
        /// The accepted selector value.
        version: &'static str,
    },
}

impl std::fmt::Display for PhpVersionSelectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(value) => write!(
                formatter,
                "RIPHT_PHP_VERSION_UNSUPPORTED: {PHP_VERSION_ENV}={value:?} is not accepted; \
                 accepted values: {}",
                PHP_VERSION_SELECTORS.join(", ")
            ),
            Self::HomeUnset { version } => write!(
                formatter,
                "RIPHT_PHP_VERSION_HOME_UNSET: {PHP_VERSION_ENV}={version} selects a \
                 prefix under HOME, and HOME is unset"
            ),
        }
    }
}

impl std::error::Error for PhpVersionSelectionError {}

/// Resolves which prefixes a build may link.
///
/// An explicit prefix wins over any selector. `8.4` names `~/.ripht/php84`
/// alone and `8.6` names `~/.ripht/php86` alone. `8.5` and an unset selector search [`fallback_prefixes`], or
/// `/usr/local` alone when `home` is unknown.
pub fn prefix_candidates(
    home: Option<&str>,
    version: Option<&str>,
    explicit: Option<&Path>,
) -> Result<PrefixCandidates, PhpVersionSelectionError> {
    if let Some(prefix) = explicit {
        return Ok(PrefixCandidates::Explicit(prefix.to_path_buf()));
    }

    match version {
        None | Some("8.5") => Ok(PrefixCandidates::Fallbacks(home.map_or_else(
            || vec![PathBuf::from("/usr/local")],
            |home| fallback_prefixes(home).to_vec(),
        ))),
        Some(selector @ ("8.4" | "8.6")) => {
            let (version, directory) = if selector == "8.4" {
                ("8.4", "php84")
            } else {
                ("8.6", "php86")
            };
            let home = home.ok_or(PhpVersionSelectionError::HomeUnset { version })?;
            Ok(PrefixCandidates::Selected {
                version,
                prefix: PathBuf::from(home).join(".ripht").join(directory),
            })
        }
        Some(other) => Err(PhpVersionSelectionError::Unsupported(other.to_string())),
    }
}

fn validate_php_prefix_result(
    prefix: &Path,
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    query_libs: &mut dyn FnMut(&Path) -> Result<String, PhpConfigQueryError>,
) -> Result<PhpPrefix, PrefixValidationError> {
    if target_os == "windows" {
        validate_windows_prefix(prefix)?;
        check_prefix_release(prefix, &WINDOWS_CONFIG_HEADERS)
            .map_err(PrefixValidationError::PhpRelease)?;
    } else {
        if !regular_file(&prefix.join(UNIX_STATIC_LIBRARY)) {
            return Err(PrefixValidationError::MissingStaticLibrary);
        }
        if php_include_dir(prefix).is_none() {
            return Err(PrefixValidationError::MissingHeaders);
        }
        check_prefix_release(prefix, &[PHP_CONFIG_HEADER])
            .map_err(PrefixValidationError::PhpRelease)?;
        // Prefix consumption/selection carries no recipe, and the SAPI does not
        // depend on Swoole/stdext/JIT — a usable prefix needs only libphp.a, the
        // headers, and a link plan. The Swoole runtime requirements are enforced
        // at build time, keyed on the recipe; only the version-keyed refusal of
        // stdext on PHP 8.6 applies here.
        validate_static_runtime_contract(prefix, false)
            .map_err(PrefixValidationError::StaticRuntimeContract)?;
    }

    let input =
        link_plan_input(prefix, target_os).map_err(PrefixValidationError::LinkPlanSource)?;
    let plan = match &input {
        LinkPlanInput::Derived => {
            derive_link_plan(prefix, target_os, target_arch, target_env, &mut *query_libs)?
        }
        LinkPlanInput::Staged(plan) => {
            cargo_plan(target_os, target_arch, target_env, prefix, plan.path()).map_err(
                |detail| PrefixValidationError::InvalidLinkPlan {
                    path: plan.path().to_path_buf(),
                    detail,
                },
            )?
        }
    };

    Ok(PhpPrefix {
        path: prefix.to_path_buf(),
        input,
        plan,
    })
}

/// Derives the link plan for a macOS `prefix` from its `php-config --libs`,
/// which `query_libs` runs (normally [`query_libs`](crate::query_libs)), and
/// validates it.
///
/// # Errors
///
/// [`PrefixValidationError::PhpConfigUnavailable`] when the query does not run
/// to completion, [`PrefixValidationError::LinkPlanSource`] when its output is
/// refused or derives no plan, and
/// [`PrefixValidationError::InvalidDerivedLinkPlan`] when the derived plan
/// fails the contract.
pub fn derive_link_plan(
    prefix: &Path,
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    mut query_libs: impl FnMut(&Path) -> Result<String, PhpConfigQueryError>,
) -> Result<LinkPlanOutput, PrefixValidationError> {
    let php_config = prefix.join(PHP_CONFIG);
    let libs = query_libs(&php_config).map_err(|error| match error {
        PhpConfigQueryError::Spawn { .. }
        | PhpConfigQueryError::Read { .. }
        | PhpConfigQueryError::Wait { .. }
        | PhpConfigQueryError::TimedOut { .. } => {
            PrefixValidationError::PhpConfigUnavailable(error.to_string())
        }
        PhpConfigQueryError::OutputTooLarge { .. }
        | PhpConfigQueryError::Failed { .. }
        | PhpConfigQueryError::NotUtf8 { .. } => {
            PrefixValidationError::LinkPlanSource(format!("RIPHT_PHP_CONFIG_INVALID: {error}"))
        }
    })?;
    if libs.split_whitespace().next().is_none() {
        return Err(PrefixValidationError::LinkPlanSource(format!(
            "RIPHT_PHP_CONFIG_INVALID: {} --libs returned no linker inputs",
            php_config.display()
        )));
    }
    let bytes = crate::link_plan_gen::generate(target_os, target_arch, target_env, prefix, &libs)
        .map_err(|error| {
        PrefixValidationError::LinkPlanSource(format!(
            "RIPHT_LINK_PLAN_REQUIRED: no link plan could be derived from the prefix: {error}"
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
    .map_err(PrefixValidationError::InvalidDerivedLinkPlan)
}

/// The Windows prefix contract: `php8embed.lib`, the complete header tree, and
/// compiled JIT without Swoole stdext.
///
/// The JIT capability is read from the configuration header only. The Unix
/// archive-member check cannot apply: an MSVC `.lib` is not an `ar` archive
/// this contract parses, so it is never opened here.
fn validate_windows_prefix(prefix: &Path) -> Result<(), PrefixValidationError> {
    if !regular_file(&prefix.join(WINDOWS_EMBED_LIBRARY)) {
        return Err(PrefixValidationError::MissingWindowsEmbedLibrary);
    }
    let include_dir = php_include_dir(prefix).ok_or(PrefixValidationError::MissingHeaders)?;
    let missing = WINDOWS_REQUIRED_PHP_HEADERS
        .into_iter()
        .filter(|header| !regular_file(&include_dir.join(header)))
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        return Err(PrefixValidationError::MissingWindowsHeaders(missing));
    }

    let Some(config_path) = WINDOWS_CONFIG_HEADERS
        .into_iter()
        .map(|header| include_dir.join(header))
        .find(|path| regular_file(path))
    else {
        return Err(PrefixValidationError::StaticRuntimeContract(format!(
            "RIPHT_STATIC_PHP_JIT_HEADER_MISSING: {} has neither include/php/{}",
            prefix.display(),
            WINDOWS_CONFIG_HEADERS.join(" nor include/php/")
        )));
    };
    let config = fs::read_to_string(&config_path).map_err(|error| {
        PrefixValidationError::StaticRuntimeContract(format!(
            "RIPHT_STATIC_PHP_JIT_HEADER_MISSING: {}: {error}",
            config_path.display()
        ))
    })?;

    if config
        .lines()
        .any(|line| line.split_whitespace().take(2).eq(["#define", "SW_STDEXT"]))
    {
        return Err(PrefixValidationError::StaticRuntimeContract(format!(
            "RIPHT_STATIC_PHP_STDEXT_ENABLED: {} defines SW_STDEXT; the Windows runtime \
             carries no Swoole",
            config_path.display()
        )));
    }
    if !config
        .lines()
        .any(|line| line.split_whitespace().eq(["#define", "HAVE_JIT", "1"]))
    {
        return Err(PrefixValidationError::StaticRuntimeContract(format!(
            "RIPHT_STATIC_PHP_JIT_HEADER_MISMATCH: {} must declare #define HAVE_JIT 1",
            config_path.display()
        )));
    }

    Ok(())
}

/// Selects the only link-plan source supported for `target_os`.
pub fn link_plan_input(prefix: &Path, target_os: &str) -> Result<LinkPlanInput, String> {
    if !matches!(target_os, "macos" | "linux" | "windows") {
        return Err(format!(
            "RIPHT_STATIC_PHP_TARGET_UNSUPPORTED: static PHP linking is \
             supported on macos, linux and windows-msvc, not {target_os}"
        ));
    }

    if let Some(plan) = staged_link_plan_entry(prefix) {
        return Ok(LinkPlanInput::Staged(plan));
    }

    if target_os == "linux" {
        return Err(format!(
            "RIPHT_LINK_PLAN_REQUIRED: Linux requires a staged schema-5 \
             lib/{LINK_PLAN}; {PHP_CONFIG} derivation is unavailable"
        ));
    }
    if target_os == "windows" {
        return Err(format!(
            "RIPHT_LINK_PLAN_REQUIRED: Windows requires a staged schema-5 lib/{LINK_PLAN}"
        ));
    }

    if prefix.join(PHP_CONFIG).is_file() {
        return Ok(LinkPlanInput::Derived);
    }

    Err(format!(
        "RIPHT_LINK_PLAN_REQUIRED: macOS requires {PHP_CONFIG} when no \
         schema-5 lib/{LINK_PLAN} is staged"
    ))
}

/// Validates the explicit or selected prefix, or picks the first usable
/// fallback.
///
/// `query_libs` runs a candidate's `bin/php-config --libs` (normally
/// [`query_libs`](crate::query_libs)); it is called only for a macOS candidate
/// that stages no plan. A fallback the contract refuses is skipped; one whose
/// query does not run to completion ends the search, because a later fallback
/// may hold a different PHP.
pub fn select_php_prefix(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    candidates: &PrefixCandidates,
    mut query_libs: impl FnMut(&Path) -> Result<String, PhpConfigQueryError>,
) -> Result<PhpPrefix, PrefixSelectionError> {
    if target_os == "windows" && target_env != "msvc" {
        return Err(PrefixSelectionError::UnsupportedTarget(format!(
            "windows-{target_env}"
        )));
    }
    if !matches!(target_os, "macos" | "linux" | "windows") {
        return Err(PrefixSelectionError::UnsupportedTarget(
            target_os.to_string(),
        ));
    }

    match candidates {
        PrefixCandidates::Explicit(prefix) => {
            validate_php_prefix_result(prefix, target_os, target_arch, target_env, &mut query_libs)
                .map_err(|cause| PrefixSelectionError::ExplicitInvalid {
                    prefix: prefix.clone(),
                    cause,
                })
        }
        PrefixCandidates::Selected { version, prefix } => {
            let invalid = |cause| PrefixSelectionError::SelectedInvalid {
                version,
                prefix: prefix.clone(),
                cause,
            };
            let selected = validate_php_prefix_result(
                prefix,
                target_os,
                target_arch,
                target_env,
                &mut query_libs,
            )
            .map_err(invalid)?;
            match php_version(prefix).as_deref().and_then(PhpRelease::parse) {
                Some(found) if found.branch() == *version => Ok(selected),
                Some(found) => Err(invalid(PrefixValidationError::BranchMismatch {
                    selected: version,
                    found,
                })),
                None => Err(invalid(PrefixValidationError::PhpRelease(
                    PrefixReleaseError::VersionUnreadable(prefix.clone()),
                ))),
            }
        }
        PrefixCandidates::Fallbacks(prefixes) => {
            let mut rejected = Vec::new();
            for prefix in prefixes {
                match validate_php_prefix_result(
                    prefix,
                    target_os,
                    target_arch,
                    target_env,
                    &mut query_libs,
                ) {
                    Ok(selected) => return Ok(selected),
                    Err(cause @ PrefixValidationError::PhpConfigUnavailable(_)) => {
                        return Err(PrefixSelectionError::FallbackUnverified {
                            prefix: prefix.clone(),
                            cause,
                        });
                    }
                    Err(cause) => rejected.push((prefix.clone(), cause)),
                }
            }
            Err(PrefixSelectionError::NoUsableFallback { rejected })
        }
    }
}

/// What a Windows prefix carries, shared by every Windows prefix diagnostic.
const WINDOWS_PREFIX_REQUIREMENTS: &str = "\
- lib/php8embed.lib (the embed SAPI, core and extensions as one static /MT library)
- lib/*.lib (the static libraries PHP was linked against)
- include/php/ (the complete header tree, including win32/ and ext/standard/)
- a staged schema-5 lib/ripht-link-plan.json (no derivation on Windows)
The windows-php-prefix CI workflow artifact is such a prefix. The Cargo target
must be x86_64-pc-windows-msvc with -C target-feature=+crt-static.";

/// Builds the diagnostic shown when no fallback prefix is usable.
pub fn missing_prefix_message(target_os: &str) -> String {
    let floor = security_floor_requirement();
    if target_os == "windows" {
        return format!(
            "Could not locate a static PHP build to link against.\n\
             \n\
             {PHP_PREFIX_ENV} is unset, and no fallback prefix was usable:\n\
             - %USERPROFILE%\\.ripht\\php\n\
             - %USERPROFILE%\\.local\\php\n\
             \n\
             Set {PHP_PREFIX_ENV} to a prefix containing:\n\
             {WINDOWS_PREFIX_REQUIREMENTS}\n\
             {floor}\n\
             \n\
             See README.md \"Getting a PHP prefix\"."
        );
    }

    let directive_source = match target_os {
        "macos" => {
            format!("- {PHP_CONFIG}, or a staged schema-5 lib/{LINK_PLAN}")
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
         {floor}\n\
         \n\
         macOS may derive linker directives from {PHP_CONFIG}. Linux requires\n\
         the staged current-name schema-5 plan.\n\
         \n\
         See README.md \"Getting a PHP prefix\"."
    )
}

/// The release every prefix must hold, as one requirement line.
fn security_floor_requirement() -> String {
    let floors = PHP_SECURITY_FLOOR
        .iter()
        .map(|(_, floor)| *floor)
        .collect::<Vec<_>>()
        .join(", ");
    format!("- a non-thread-safe PHP at or above its branch's security floor: {floors}")
}

/// Explains a prefix that was named explicitly but cannot be used.
pub fn invalid_prefix_message(prefix: &Path, target_os: &str) -> String {
    if target_os == "windows" {
        return format!(
            "{PHP_PREFIX_ENV} points to an unusable PHP prefix: {}\n\
             Target windows requires:\n\
             {WINDOWS_PREFIX_REQUIREMENTS}\n\
             See README.md \"Getting a PHP prefix\".",
            prefix.display()
        );
    }

    let directive_source = match target_os {
        "macos" => {
            format!("{PHP_CONFIG} or a valid schema-5 lib/{LINK_PLAN}")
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

/// Explains a prefix that a [`PHP_VERSION_ENV`] selector names but cannot be
/// used.
pub fn selected_prefix_message(version: &str, prefix: &Path, target_os: &str) -> String {
    if target_os == "windows" {
        return format!(
            "{PHP_VERSION_ENV}={version} selects an unusable PHP prefix: {}\n\
             No other prefix stands in for PHP {version}; set {PHP_PREFIX_ENV} to\n\
             link one elsewhere. Target windows requires:\n\
             {WINDOWS_PREFIX_REQUIREMENTS}\n\
             See README.md \"Getting a PHP prefix\".",
            prefix.display()
        );
    }

    let directive_source = match target_os {
        "macos" => {
            format!("{PHP_CONFIG} or a valid schema-5 lib/{LINK_PLAN}")
        }
        "linux" => format!("a valid schema-5 lib/{LINK_PLAN}"),
        _ => "a supported macos or linux Cargo target".to_string(),
    };

    format!(
        "{PHP_VERSION_ENV}={version} selects an unusable PHP prefix: {}\n\
         No other prefix stands in for PHP {version}; set {PHP_PREFIX_ENV} to\n\
         link one elsewhere. ripht-php-sapi requires a non-symlink lib/libphp.a\n\
         and PHP headers under include/php/. Target {target_os} requires\n\
         {directive_source}.\n\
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
    inspect_link_plan(target_os, target_arch, target_env, prefix, plan_path)
        .map(ValidatedLinkPlan::into_output)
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
    inspect_link_plan_from_bytes(target_os, target_arch, target_env, prefix, bytes, label)
        .map(ValidatedLinkPlan::into_output)
}

/// Validates and inspects a schema-5 link plan read from disk.
pub fn inspect_link_plan(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    prefix: &Path,
    plan_path: &Path,
) -> Result<ValidatedLinkPlan, String> {
    let bytes =
        fs::read(plan_path).map_err(|error| format!("read {}: {error}", plan_path.display()))?;

    inspect_link_plan_from_bytes(
        target_os,
        target_arch,
        target_env,
        prefix,
        &bytes,
        &plan_path.display().to_string(),
    )
}

/// Validates and inspects a schema-5 link plan already in memory.
///
/// The returned identity contains only plan-owned values: relative archive
/// paths, target values, digests, and optional PHP source identity. Expanded
/// machine paths remain private to the linker output.
///
/// `label` names the source in error messages.
pub fn inspect_link_plan_from_bytes(
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    prefix: &Path,
    bytes: &[u8],
    label: &str,
) -> Result<ValidatedLinkPlan, String> {
    if !matches!(
        (target_os, target_env),
        ("macos" | "linux", _) | ("windows", "msvc")
    ) {
        return Err(format!(
            "static PHP link plans are unsupported for target {target_os}/{target_env}"
        ));
    }

    let plan: LinkPlan =
        serde_json::from_slice(bytes).map_err(|error| format!("parse {label}: {error}"))?;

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
        return Err("link plan must declare archives and directives".to_string());
    }

    if !is_sha256(&plan.directives_sha256)
        || !optional_sha256(&plan.platform_inputs.compiler_sha256)
        || !optional_sha256(&plan.platform_inputs.sdk_sha256)
        || directives_sha256(&plan.directives) != plan.directives_sha256
    {
        return Err("link plan has invalid directive or platform identity".to_string());
    }

    validate_platform_directives(target_os, target_arch, &plan.directives)?;

    if let Some(source) = &plan.source_inputs
        && (source.php_version.trim().is_empty()
            || source.php_tarball.trim().is_empty()
            || source.php_tarball_hash.trim().is_empty()
            || !is_sha256(&source.patched_files_sha256)
            || source
                .build_lock_sha256
                .as_deref()
                .is_some_and(|digest| !is_sha256(digest))
            || source
                .staticphp_builder_sha256
                .as_deref()
                .is_some_and(|digest| !is_sha256(digest))
            || source
                .swoole_coroutine_context
                .as_deref()
                .is_some_and(|context| context != "boost asm"))
    {
        return Err("link plan declares invalid source identity".to_string());
    }

    let mut paths = BTreeSet::new();
    for archive in &plan.archives {
        let path = Path::new(&archive.path);
        if !safe_relative(path)
            || !archive.path.starts_with("lib/")
            || !is_sha256(&archive.sha256)
            || !paths.insert(archive.path.clone())
        {
            return Err(format!(
                "link plan archive {} is invalid or unavailable",
                archive.path
            ));
        }
        let archive_path = prefix.join(path);
        if !regular_file(&archive_path) || sha256_file(&archive_path)? != archive.sha256 {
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
        .map(|directive| resolve_directive(directive, &expanded, &paths, target_os, target_arch))
        .collect::<Result<Vec<_>, _>>()?;
    let directives = propagating_directives(target_os, directives)?;

    Ok(ValidatedLinkPlan {
        sha256: format!("{:x}", Sha256::digest(bytes)),
        target: plan.target,
        archives: plan.archives,
        directives_sha256: plan.directives_sha256,
        platform_inputs: plan.platform_inputs,
        source_inputs: plan.source_inputs,
        output: LinkPlanOutput {
            directives,
            archives: paths.into_iter().map(PathBuf::from).collect(),
        },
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
        "windows" => WINDOWS_REQUIRED_LINK_DIRECTIVES.to_vec(),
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
///
/// On Windows this appends the [`WINDOWS_REQUIRED_LINK_DIRECTIVES`] floor and
/// the system libraries `spc spc-config --libs` omits, each exactly once.
pub fn complete_generated_platform_directives(target_os: &str, directives: &mut Vec<String>) {
    let required: Vec<&str> = match target_os {
        "macos" => MACOS_REQUIRED_LINK_DIRECTIVES.to_vec(),
        "windows" => WINDOWS_REQUIRED_LINK_DIRECTIVES
            .into_iter()
            .chain(WINDOWS_GENERATED_LINK_DIRECTIVES)
            .collect(),
        _ => return,
    };

    for required in required {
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
/// "will this prefix work". `query_libs` runs `bin/php-config --libs` for a
/// macOS prefix that stages no plan, as in [`select_php_prefix`].
pub fn validate_runtime_prefix(
    prefix: &Path,
    target_os: &str,
    target_arch: &str,
    target_env: &str,
    mut query_libs: impl FnMut(&Path) -> Result<String, PhpConfigQueryError>,
) -> Result<(), String> {
    validate_php_prefix_result(prefix, target_os, target_arch, target_env, &mut query_libs)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Returns the `PHP_VERSION_ID` declared by the prefix's `main/php_version.h`.
///
/// `None` when the prefix has no complete include directory, no version header,
/// or no parsable `#define PHP_VERSION_ID` line. Prefix selection refuses such a
/// prefix; [`validate_static_runtime_contract`] alone treats `None` as pre-8.6.
pub fn php_version_id(prefix: &Path) -> Option<u32> {
    let header = php_include_dir(prefix)?.join(PHP_VERSION_HEADER);
    let text = fs::read_to_string(header).ok()?;

    text.lines().find_map(|line| {
        let mut tokens = line.split_whitespace();
        match (tokens.next(), tokens.next(), tokens.next(), tokens.next()) {
            (Some("#define"), Some("PHP_VERSION_ID"), Some(value), None) => value.parse().ok(),
            _ => None,
        }
    })
}

/// Validates the compiled JIT and Swoole stdext relationship promised by the
/// installed runtime. Whether JIT is enabled is an engine-state assertion and
/// is intentionally verified by executing PHP rather than by reading ini.
///
/// The rules are keyed on the prefix's `PHP_VERSION_ID` (see [`php_version_id`]):
///
/// | PHP version | Required with `require_swoole_runtime` | Refused for every caller |
/// |---|---|---|
/// | below 8.6, or no version header | `HAVE_JIT 1`, `zend_jit.o` | nothing |
/// | 8.6 and later | `HAVE_JIT 1`, `zend_jit.o` | a `#define SW_STDEXT` line |
///
/// Swoole 6.3 removed stdext, so no runtime requires it. With stdext compiled
/// in, PHP 8.6 crashes entering a Swoole coroutine, so an 8.6 prefix defining
/// `SW_STDEXT` is refused even when the Swoole runtime is not required. Stdext
/// is detected by its configured macro, not its object: `swoole_stdext.o` is
/// archived whether or not `SW_STDEXT` is defined.
///
/// The remaining requirements are opt-in via `require_swoole_runtime`.
/// `ripht-php-sapi` has no runtime dependence on Swoole, stdext, or JIT — those
/// objects are only whole-archive-linked, never called — so a generic
/// Swoole-free prefix is valid. The requirement belongs to a Swoole-bundling
/// product runtime, so a build keys it on whether its own resolved extension
/// set includes `swoole`; a caller with no such set (prefix
/// consumption/selection) passes `false`.
///
/// Every caller passing `true` builds a Unix prefix: the member check parses
/// `lib/libphp.a` as an `ar` archive. A Windows prefix is validated by prefix
/// selection instead, which reads the configuration header and never opens the
/// MSVC library.
pub fn validate_static_runtime_contract(
    prefix: &Path,
    require_swoole_runtime: bool,
) -> Result<(), String> {
    let php_8_6 = php_version_id(prefix).filter(|id| *id >= PHP_8_6_VERSION_ID);

    if !require_swoole_runtime && php_8_6.is_none() {
        return Ok(());
    }

    let include_dir = php_include_dir(prefix).ok_or_else(|| {
        "RIPHT_STATIC_PHP_HEADERS_MISSING: required PHP headers are missing".to_string()
    })?;
    let config_path = include_dir.join(PHP_CONFIG_HEADER);
    let config = match fs::read_to_string(&config_path) {
        Ok(config) => config,
        Err(_) if !require_swoole_runtime => return Ok(()),
        Err(error) => {
            return Err(format!(
                "RIPHT_STATIC_PHP_JIT_HEADER_MISSING: {}: {error}",
                config_path.display()
            ));
        }
    };

    if let Some(version_id) = php_8_6 {
        let stdext = config
            .lines()
            .any(|line| line.split_whitespace().take(2).eq(["#define", "SW_STDEXT"]));

        if stdext {
            return Err(format!(
                "RIPHT_STATIC_PHP_STDEXT_ENABLED: {} defines SW_STDEXT; PHP_VERSION_ID {version_id} \
                 (8.6 or later) requires Swoole built without stdext",
                config_path.display(),
            ));
        }
    }

    if !require_swoole_runtime {
        return Ok(());
    }

    let have_jit = config
        .lines()
        .any(|line| line.split_whitespace().eq(["#define", "HAVE_JIT", "1"]));

    if !have_jit {
        return Err(format!(
            "RIPHT_STATIC_PHP_JIT_HEADER_MISMATCH: {} must declare #define HAVE_JIT 1",
            config_path.display()
        ));
    }

    let archive_path = prefix.join("lib/libphp.a");
    if !archive_members(&archive_path)?.contains(JIT_ARCHIVE_MEMBER) {
        return Err(format!(
            "RIPHT_STATIC_PHP_ARCHIVE_MEMBER_MISSING: {} must contain {JIT_ARCHIVE_MEMBER}",
            archive_path.display()
        ));
    }

    Ok(())
}

fn archive_members(path: &Path) -> Result<BTreeSet<String>, String> {
    let mut archive = fs::File::open(path).map_err(|error| invalid_archive(path, error))?;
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
            .and_then(|value| value.trim().parse::<u64>().ok())
            .ok_or_else(|| invalid_archive(path, "has a malformed member size"))?;
        let data_start = header_start + ARCHIVE_HEADER_LEN;
        let next_header = data_start
            .checked_add(size)
            .and_then(|end| end.checked_add(size % 2))
            .filter(|end| *end <= archive_len)
            .ok_or_else(|| invalid_archive(path, "has a truncated member body"))?;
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
            let name = String::from_utf8(name).map_err(|error| invalid_archive(path, error))?;
            members.insert(name.trim_end_matches('\0').to_string());
        } else if let Some(offset) = raw_name.strip_prefix('/') {
            if !offset.is_empty() && offset.bytes().all(|byte| byte.is_ascii_digit()) {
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
            let name = raw_name.strip_suffix('/').unwrap_or(raw_name);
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
        .ok_or_else(|| invalid_archive(path, "has an unavailable GNU name offset"))?;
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
                return Err(invalid_archive(path, "has an invalid GNU member name"));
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
    archives: &BTreeSet<String>,
    target_os: &str,
    _target_arch: &str,
) -> Result<String, String> {
    if !directive.starts_with("rustc-link-") || directive.contains(['\n', '\r']) {
        return Err("link plan contains an invalid Cargo directive".to_string());
    }
    let windows = target_os == "windows";
    let linux_toolchain_library = target_os == "linux" && directive == "rustc-link-arg=-lstdc++";
    let values = directive.split([',', '=']).collect::<Vec<_>>();
    if windows && !windows_directive_shape(directive) {
        return Err("link plan contains a directive the Windows target refuses".to_string());
    }
    if directive.starts_with("rustc-link-lib=")
        && !directive.starts_with("rustc-link-lib=dylib=")
        && !directive.starts_with("rustc-link-lib=framework=")
        || directive.starts_with("rustc-link-lib=static=")
        || !linux_toolchain_library && values.iter().any(|value| value.starts_with("-l"))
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
        let suffix = if windows { ".lib" } else { ".a" };
        if !archive.starts_with("lib/")
            || !archive.ends_with(suffix)
            || !safe_relative(Path::new(&archive))
            || !archives.iter().any(|declared| declared.as_str() == archive)
        {
            return Err("link plan references an undeclared static archive".to_string());
        }
    }
    let resolved = directive.replace("{prefix}", prefix);
    if resolved.contains("{prefix}") {
        return Err("link plan contains an unresolved or machine-specific path".to_string());
    }
    Ok(resolved)
}

/// The directive forms a Windows plan may carry, before path checks.
///
/// Only a `{prefix}/lib/*.lib` library argument, an import library by name,
/// and the prefix search path. `rustc-link-arg` does not reach a downstream
/// binary, so a linker flag there would apply to this crate's own targets
/// alone; flags `ripht.exe` needs are emitted from the shim instead.
fn windows_directive_shape(directive: &str) -> bool {
    if directive.contains('\\') {
        return false;
    }
    if let Some(argument) = directive.strip_prefix("rustc-link-arg=") {
        return argument
            .strip_prefix("{prefix}/lib/")
            .and_then(|name| name.strip_suffix(".lib"))
            .is_some_and(|stem| !stem.is_empty() && !stem.contains(['/', ',', '=', ':']));
    }
    if let Some(name) = directive.strip_prefix("rustc-link-lib=dylib=") {
        return !name.is_empty() && !name.contains(['/', ',', '=', ':', '.']);
    }
    directive == "rustc-link-search=native={prefix}/lib"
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
fn propagating_directives(target_os: &str, resolved: Vec<String>) -> Result<Vec<String>, String> {
    let mut propagated = Vec::with_capacity(resolved.len());
    let mut index = 0;

    while index < resolved.len() {
        if resolved[index] == "rustc-link-arg=-Wl,--whole-archive" {
            let archive = resolved
                .get(index + 1)
                .ok_or_else(|| "whole-archive marker is missing its archive".to_string())?;
            let close = resolved
                .get(index + 2)
                .ok_or_else(|| "whole-archive marker is missing --no-whole-archive".to_string())?;
            if close != "rustc-link-arg=-Wl,--no-whole-archive" {
                return Err(
                    "whole-archive sequence must close immediately after its archive".to_string(),
                );
            }
            let path = archive
                .strip_prefix("rustc-link-arg=")
                .and_then(static_archive_name)
                .ok_or_else(|| {
                    "whole-archive sequence must contain one static archive".to_string()
                })?;
            propagated.push(format!(
                "rustc-link-lib=static:+whole-archive,-bundle={path}"
            ));
            index += 3;
            continue;
        }

        propagated.push(propagating_directive_for_target(
            target_os,
            resolved[index].clone(),
        )?);
        index += 1;
    }

    Ok(propagated)
}

/// Converts an archive linker argument into a propagating Cargo directive,
/// with the archive naming of macOS and Linux.
pub fn propagating_directive(resolved: String) -> Result<String, String> {
    propagating_directive_for_target("macos", resolved)
}

/// Converts an archive linker argument into a propagating Cargo directive for
/// `target_os`.
///
/// Unix archives are `lib<name>.a` and link as `<name>`. An MSVC library is
/// `<name>.lib` with no `lib` prefix to strip — `php8embed.lib` links as
/// `php8embed`, `libssl.lib` as `libssl` — and has no whole-archive form here.
/// On Linux `-l<name>` and `-pthread` become dylib links, and an archive
/// group marker is refused.
///
/// # Errors
///
/// Returns the reason when an archive-bearing argument has no propagating
/// form.
pub fn propagating_directive_for_target(
    target_os: &str,
    resolved: String,
) -> Result<String, String> {
    let Some(argument) = resolved.strip_prefix("rustc-link-arg=") else {
        return Ok(resolved);
    };
    if target_os == "linux" {
        if argument == "-pthread" {
            return Ok("rustc-link-lib=dylib=pthread".to_string());
        }
        if let Some(name) = argument.strip_prefix("-l")
            && !name.is_empty()
            && !name.contains(['/', ',', '='])
        {
            return Ok(format!("rustc-link-lib=dylib={name}"));
        }
        if argument == "-Wl,--start-group" || argument == "-Wl,--end-group" {
            return Err(format!(
                "a dependent link never sees the archive group marker {argument}; \
                 stage the prefix again"
            ));
        }
    }
    if target_os == "windows" {
        if let Some(name) = msvc_library_name(argument) {
            return Ok(format!("rustc-link-lib=static:-bundle={name}"));
        }
        if carries_archive(argument) {
            return Err(format!(
                "unsupported archive-bearing linker argument: {argument}"
            ));
        }
        return Ok(resolved);
    }
    let archive = if let Some(path) = argument.strip_prefix("-Wl,-force_load,") {
        Some(("+whole-archive,-bundle", path))
    } else {
        argument
            .strip_prefix("-Wl,--whole-archive,")
            .and_then(|path| path.strip_suffix(",--no-whole-archive"))
            .map(|path| ("+whole-archive,-bundle", path))
    };

    if let Some((modifiers, archive)) = archive
        && let Some(name) = static_archive_name(archive)
    {
        return Ok(format!("rustc-link-lib=static:{modifiers}={name}"));
    }

    if !argument.starts_with("-Wl,")
        && let Some(name) = static_archive_name(argument)
    {
        return Ok(format!("rustc-link-lib=static:-bundle={name}"));
    }

    if carries_archive(argument) {
        return Err(format!(
            "unsupported archive-bearing linker argument: {argument}"
        ));
    }
    Ok(resolved)
}

fn carries_archive(argument: &str) -> bool {
    argument.split(',').any(|token| {
        token.ends_with(".a")
            || token.ends_with(".lib")
            || token.contains("force_load")
            || token.contains("whole-archive")
    })
}

fn msvc_library_name(path: &str) -> Option<&str> {
    Path::new(path)
        .file_name()?
        .to_str()?
        .strip_suffix(".lib")
        .filter(|name| !name.is_empty())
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

/// Returns the PHP include directory for either supported prefix layout.
pub fn php_include_dir(php_prefix: &Path) -> Option<PathBuf> {
    let include_candidates = [
        php_prefix.join("include").join("php"),
        php_prefix.join("php"),
    ];

    include_candidates.into_iter().find(|include_dir| {
        REQUIRED_PHP_HEADERS.iter().all(|header| {
            fs::metadata(include_dir.join(header))
                .map(|metadata| metadata.is_file())
                .unwrap_or(false)
        })
    })
}

/// Returns the canonical staged plan for a prefix, if one exists.
pub fn staged_link_plan(prefix: &Path) -> Option<PathBuf> {
    staged_link_plan_entry(prefix).map(|plan| plan.path)
}

/// Returns the canonical staged plan entry for a prefix, if one exists.
pub fn staged_link_plan_entry(prefix: &Path) -> Option<StagedLinkPlan> {
    let current = prefix.join("lib").join(LINK_PLAN);
    if regular_file(&current) {
        return Some(StagedLinkPlan { path: current });
    }

    None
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
