//! Static PHP installation prefix and schema-6 link-plan validation.
//!
//! When Cargo builds a Ripht binary, it statically links PHP's `embed` SAPI
//! (`lib/libphp.a` on macOS and Linux, or `lib/php8embed.lib` on Windows MSVC)
//! along with PHP's static dependency archives and required C headers. This
//! module defines and validates that layout:
//!
//! - Prefix discovery and selection ([`prefix_candidates`],
//!   [`select_php_prefix`], [`ensure_php_prefix`])
//! - Schema-6 `lib/ripht-link-plan.json` parsing, SHA-256 verification, and
//!   Cargo directive expansion ([`inspect_link_plan`], [`cargo_plan`],
//!   [`link_plan_schema`], [`derive_link_plan`])
//! - Platform-specific compiler defines and linker directive translation
//!   ([`sapi_shim_defines`], [`propagating_directive_for_target`],
//!   [`ensure_windows_crt_static`])

use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::php_config::{PHP_CONFIG, PhpConfigQueryError};
use crate::php_release::{
    PHP_SECURITY_FLOOR, PhpRelease, PrefixReleaseError, ensure_prefix_release, php_version,
};
use sha2::{Digest, Sha256};

/// Environment variable pointing directly at a static PHP installation prefix
/// (`RIPHT_PHP_SAPI_PREFIX`). Takes precedence over managed builds and version
/// selectors.
pub const PHP_PREFIX_ENV: &str = "RIPHT_PHP_SAPI_PREFIX";
/// Environment variable selecting a PHP branch prefix (`"8.4"`, `"8.5"`, or
/// `"8.6"`) when [`PHP_PREFIX_ENV`] is unset (`RIPHT_PHP_VERSION`).
pub const PHP_VERSION_ENV: &str = "RIPHT_PHP_VERSION";
/// Accepted branch values for [`PHP_VERSION_ENV`].
pub const PHP_VERSION_SELECTORS: [&str; 3] = ["8.4", "8.5", "8.6"];
/// Environment variable controlling which crate emits Cargo linker directives
/// for static PHP: `"ripht"` (default when unset) or `"consumer"`
/// (`RIPHT_PHP_SAPI_LINK_OWNER`).
pub const LINK_OWNER_ENV: &str = "RIPHT_PHP_SAPI_LINK_OWNER";

/// Returns the C preprocessor macros (`NAME` or `NAME=value`) needed to
/// compile Ripht's PHP SAPI C shim on `target_os`.
///
/// The same macro list is passed to both the C compiler and `bindgen` (`-D`
/// flags) so compiled C code and generated Rust FFI layouts read PHP headers
/// identically.
///
/// On Windows, PHP's build system passes these flags on the compiler command
/// line rather than in a header: `ZEND_WIN32` / `PHP_WIN32`, release flags
/// (`NDEBUG`, `ZEND_DEBUG=0`), `ENABLE_INTSAFE_SIGNED_FUNCTIONS` (for
/// `<intsafe.h>` helpers used by `zend_operators.h`), and the `*_EXPORTS`
/// macros so `PHPAPI` / `ZEND_API` / `SAPI_API` / `TSRM_API` resolve against
/// static `php8embed.lib` instead of `dllimport`.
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

/// Returns the prefix-relative path to the static PHP library required on
/// `target_os` (`"lib/php8embed.lib"` on Windows, `"lib/libphp.a"` on Unix).
pub fn php_static_library(target_os: &str) -> &'static str {
    match target_os {
        "windows" => WINDOWS_EMBED_LIBRARY,
        _ => UNIX_STATIC_LIBRARY,
    }
}

const UNIX_STATIC_LIBRARY: &str = "lib/libphp.a";

/// Checks that the Windows MSVC target enables the static C runtime
/// (`+crt-static`).
///
/// `target_features` is Cargo's comma-separated `CARGO_CFG_TARGET_FEATURE`
/// value. Ripht's Windows PHP prefix is compiled with `/MT`; linking it into a
/// dynamic-CRT Rust binary creates two separate C runtimes whose file
/// descriptors cannot be shared across PHP and Rust.
///
/// # Errors
///
/// Returns an explanatory error message if `crt-static` is missing from
/// `target_features`.
pub fn ensure_windows_crt_static(target_features: &str) -> Result<(), String> {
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
/// File name of the staged link plan inside `<prefix>/lib/`
/// (`"ripht-link-plan.json"`).
pub const LINK_PLAN: &str = "ripht-link-plan.json";
/// Link-plan JSON schema version written and accepted by this crate (`6`).
pub const LINK_PLAN_SCHEMA_VERSION: u32 = 6;
/// Minimum macOS Cargo link directives every validated macOS link plan must
/// declare exactly once.
pub const MACOS_REQUIRED_LINK_DIRECTIVES: [&str; 4] = [
    "rustc-link-lib=dylib=c++",
    "rustc-link-lib=framework=CoreFoundation",
    "rustc-link-lib=framework=CoreServices",
    "rustc-link-lib=framework=SystemConfiguration",
];

/// Minimum Linux Cargo link directives (including whole-archive PHP markers)
/// every validated Linux link plan must declare exactly once.
pub const LINUX_REQUIRED_LINK_DIRECTIVES: [&str; 5] = [
    "rustc-link-arg=-Wl,--whole-archive",
    "rustc-link-arg=-Wl,--no-whole-archive",
    "rustc-link-arg=-lstdc++",
    "rustc-link-lib=dylib=c",
    "rustc-link-lib=dylib=resolv",
];

/// Minimum Windows MSVC system import libraries referenced by `php8embed.lib`
/// that every validated Windows link plan must declare exactly once.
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

/// Prefix-relative path to the static Windows embed SAPI library
/// (`"lib/php8embed.lib"`).
pub const WINDOWS_EMBED_LIBRARY: &str = "lib/php8embed.lib";

/// Additional PHP C headers a Windows prefix must ship beyond
/// [`REQUIRED_PHP_HEADERS`], relative to `include/php/`.
///
/// Checked up front during prefix validation so a partial Windows header tree
/// fails with a clear diagnostic instead of a raw C compiler error.
pub const WINDOWS_REQUIRED_PHP_HEADERS: [&str; 5] = [
    "main/php_version.h",
    "win32/ioutil.h",
    "main/streams/php_stream_context.h",
    "ext/standard/info.h",
    "sapi/cli/cli.h",
];

/// Configuration headers a Windows prefix may carry, checked in order.
///
/// `php-src`'s Windows build generates `main/config.w32.h`, and
/// `static-php-cli` copies it to `main/php_config.h`, so `main/php_config.h`
/// is checked first with `main/config.w32.h` as fallback.
const WINDOWS_CONFIG_HEADERS: [&str; 2] = [PHP_CONFIG_HEADER, "main/config.w32.h"];
/// Core PHP C headers every static prefix must ship under `include/php/` (or
/// `php/`).
///
/// Shared between `ripht-php-sapi`'s build script and host prefix validation
/// so both enforce the exact same header set.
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
/// Header declaring `PHP_VERSION` and `PHP_VERSION_ID`, relative to the PHP
/// include directory (`"main/php_version.h"`).
pub const PHP_VERSION_HEADER: &str = "main/php_version.h";
/// Minimum `PHP_VERSION_ID` (`80500`) that selects PHP 8.5 SAPI struct layouts.
pub const PHP_8_5_VERSION_ID: u32 = 80_500;
/// Minimum `PHP_VERSION_ID` (`80600`) that selects PHP 8.6 SAPI struct layouts.
pub const PHP_8_6_VERSION_ID: u32 = 80_600;
const PHP_ARCHIVE_MAGIC: &[u8; 8] = b"!<arch>\n";
const ARCHIVE_HEADER_LEN: u64 = 60;
const MAX_ARCHIVE_MEMBER_NAME_LEN: usize = 4_096;

/// `php-cli`'s own SAPI object. Some static builds archive it into `libphp.a`,
/// so the embed shim avoids redefining its symbols when present.
const CLI_SAPI_ARCHIVE_MEMBER: &str = "php_cli.o";

/// Checks whether `<prefix>/lib/libphp.a` already contains `php_cli.o`.
///
/// Build scripts use this to avoid duplicate-symbol linker errors when
/// compiling the CLI SAPI bridge alongside `libphp.a`.
///
/// # Errors
///
/// Returns an error description if `lib/libphp.a` cannot be opened or is not a
/// valid `ar` archive.
pub fn libphp_contains_cli_sapi(prefix: &Path) -> Result<bool, String> {
    Ok(archive_members(&prefix.join("lib/libphp.a"))?.contains(CLI_SAPI_ARCHIVE_MEMBER))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkPlan {
    #[expect(dead_code, reason = "link_plan_schema checks it before this parse")]
    schema_version: u32,
    target: LinkPlanTarget,
    archives: Vec<LinkPlanArchive>,
    directives: Vec<String>,
    directives_sha256: String,
    platform_inputs: LinkPlanPlatformInputs,
    #[serde(default)]
    source_inputs: Option<LinkPlanSourceInputs>,
}

/// Optional PHP source provenance recorded inside a link plan.
///
/// Captures the exact PHP release tarball, upstream tarball digest, and
/// post-patch SHA-256 so a prefix built from a different `php-src` tree or
/// mismatched patches can be distinguished from the expected build.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct LinkPlanSourceInputs {
    /// Resolved PHP release version (for example, `"8.5.14"`, not `"8.5"`).
    php_version: String,
    /// Upstream release tarball filename.
    php_tarball: String,
    /// Upstream published digest of `php_tarball`.
    php_tarball_hash: String,
    /// Lowercase SHA-256 digest over the patched PHP source files after
    /// patching.
    patched_files_sha256: String,
    /// Optional lowercase SHA-256 digest of the runtime build lock.
    #[serde(default)]
    build_lock_sha256: Option<String>,
    /// Optional lowercase SHA-256 digest of the builder's source archive.
    #[serde(default)]
    staticphp_builder_sha256: Option<String>,
}

/// Cargo target triple components (`os`, `arch`, `env`) recorded in a
/// [`ValidatedLinkPlan`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct LinkPlanTarget {
    os: String,
    arch: String,
    env: String,
}

/// One static library archive (`lib/*.a` or `lib/*.lib`) and its SHA-256
/// digest recorded in a [`ValidatedLinkPlan`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct LinkPlanArchive {
    path: String,
    sha256: String,
}

/// Optional compiler and SDK SHA-256 digests recorded in a
/// [`ValidatedLinkPlan`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
pub struct LinkPlanPlatformInputs {
    compiler_sha256: String,
    sdk_sha256: String,
}

/// Verified metadata and provenance extracted from a schema-6
/// `ripht-link-plan.json` file.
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

    /// Returns the optional `static-php-cli` executable digest.
    pub fn staticphp_builder_sha256(&self) -> Option<&str> {
        self.staticphp_builder_sha256.as_deref()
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

/// Expanded Cargo linker directives and verified archive paths produced from a
/// validated link plan.
#[derive(Debug, Eq, PartialEq)]
pub struct LinkPlanOutput {
    /// Cargo `rustc-link-*` directives with `{prefix}` expanded to the
    /// validated prefix path and archive args converted to propagating form.
    pub directives: Vec<String>,
    /// Prefix-relative paths to every verified static archive in `lib/`.
    pub archives: Vec<PathBuf>,
}

/// Selects which crate emits static-PHP Cargo linker directives.
///
/// Configured via [`LINK_OWNER_ENV`] (`RIPHT_PHP_SAPI_LINK_OWNER`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StaticPhpLinkOwner {
    /// `ripht-php-sapi` emits the Cargo linker directives (default).
    Ripht,
    /// The downstream binary crate emits the Cargo linker directives itself.
    Consumer,
}

impl StaticPhpLinkOwner {
    /// Parses [`LINK_OWNER_ENV`] (`None` or `Some("ripht")` ->
    /// [`Self::Ripht`]; `Some("consumer")` -> [`Self::Consumer`]).
    ///
    /// # Errors
    ///
    /// Returns an error message when `value` is neither `"ripht"` nor
    /// `"consumer"`.
    pub fn from_env_value(value: Option<&str>) -> Result<Self, String> {
        match value {
            None | Some("ripht") => Ok(Self::Ripht),
            Some("consumer") => Ok(Self::Consumer),
            Some(other) => Err(format!(
                "{LINK_OWNER_ENV} must be `ripht` or `consumer`, not {other:?}"
            )),
        }
    }

    /// Returns `"ripht"` or `"consumer"` for Cargo build-script metadata.
    pub const fn metadata_value(self) -> &'static str {
        match self {
            Self::Ripht => "ripht",
            Self::Consumer => "consumer",
        }
    }

    /// Returns the directives `ripht-php-sapi` should emit for this owner
    /// (all directives for [`Self::Ripht`], empty slice for [`Self::Consumer`]).
    pub fn directives(self, plan: &LinkPlanOutput) -> &[String] {
        match self {
            Self::Ripht => &plan.directives,
            Self::Consumer => &[],
        }
    }
}

/// Error returned by [`select_php_prefix`] when no valid static PHP prefix can
/// be selected.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PrefixSelectionError {
    /// The prefix named explicitly (for example, by [`PHP_PREFIX_ENV`]) failed
    /// validation.
    ExplicitInvalid {
        /// Explicit prefix path.
        prefix: PathBuf,
        /// Why validation failed.
        cause: PrefixValidationError,
    },
    /// The prefix chosen by a [`PHP_VERSION_ENV`] branch selector failed
    /// validation.
    SelectedInvalid {
        /// Accepted branch value (`"8.4"` or `"8.6"`).
        version: &'static str,
        /// Prefix path implied by the selector.
        prefix: PathBuf,
        /// Why validation failed.
        cause: PrefixValidationError,
    },
    /// Running `bin/php-config` on a fallback prefix failed to complete, so
    /// selection stopped rather than silently skipping to another PHP install.
    FallbackUnverified {
        /// Fallback prefix whose `php-config` check could not complete.
        prefix: PathBuf,
        /// Underlying validation error.
        cause: PrefixValidationError,
    },
    /// Every fallback prefix failed validation.
    NoUsableFallback {
        /// Each checked fallback prefix paired with why it was rejected.
        rejected: Vec<(PathBuf, PrefixValidationError)>,
    },
    /// Static PHP linking is not supported on this Cargo target OS/environment.
    UnsupportedTarget(String),
}

/// Specific reason a single static PHP installation prefix failed validation.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PrefixValidationError {
    /// `lib/libphp.a` is missing, is a symlink, or is not a regular file.
    MissingStaticLibrary,
    /// `lib/php8embed.lib` is missing, is a symlink, or is not a regular file.
    MissingWindowsEmbedLibrary,
    /// One or more [`REQUIRED_PHP_HEADERS`] are missing under `include/php/`
    /// (or `php/`).
    MissingHeaders,
    /// One or more [`WINDOWS_REQUIRED_PHP_HEADERS`] are missing under
    /// `include/php/`.
    MissingWindowsHeaders(Vec<&'static str>),
    /// Neither `main/php_config.h` nor `main/config.w32.h` is present, so
    /// non-thread-safe status cannot be verified.
    MissingWindowsConfigHeader,
    /// The prefix's PHP version is unreadable, unsupported, below
    /// [`PHP_SECURITY_FLOOR`], inconsistent with `PHP_VERSION_ID`, or built
    /// with `ZTS`.
    PhpRelease(PrefixReleaseError),
    /// A [`PHP_VERSION_ENV`] branch selector pointed at a prefix holding a
    /// different PHP branch.
    BranchMismatch {
        /// Requested PHP branch (`"8.4"` or `"8.6"`).
        selected: &'static str,
        /// Actual PHP release found in the prefix.
        found: PhpRelease,
    },
    /// No valid link-plan source (`lib/ripht-link-plan.json` or macOS
    /// `bin/php-config`) is available for the target OS.
    LinkPlanSource(String),
    /// `bin/php-config --libs` failed to start, could not be read, or timed
    /// out.
    PhpConfigUnavailable(String),
    /// A macOS link plan derived from `bin/php-config --libs` failed
    /// validation.
    InvalidDerivedLinkPlan(String),
    /// A staged `lib/ripht-link-plan.json` has a `schema_version` other than
    /// [`LINK_PLAN_SCHEMA_VERSION`].
    UnsupportedLinkPlanSchema {
        /// Path to the staged link-plan file.
        path: PathBuf,
        /// Schema version found in the file.
        found: u32,
    },
    /// A staged `lib/ripht-link-plan.json` failed target, digest, archive, or
    /// directive validation.
    InvalidLinkPlan {
        /// Path to the invalid link-plan file.
        path: PathBuf,
        /// Validation error detail.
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
            Self::MissingWindowsConfigHeader => write!(
                formatter,
                "RIPHT_STATIC_PHP_HEADERS_MISSING: the Windows prefix has neither include/php/{}",
                WINDOWS_CONFIG_HEADERS.join(" nor include/php/")
            ),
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
            Self::UnsupportedLinkPlanSchema { path, found } => {
                formatter.write_str(&schema_message(&path.display().to_string(), *found))
            }
            Self::InvalidLinkPlan { path, detail } => write!(
                formatter,
                "RIPHT_LINK_PLAN_INVALID: {}: {detail}",
                path.display()
            ),
        }
    }
}

impl std::fmt::Display for PrefixSelectionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ExplicitInvalid { prefix, cause } => {
                write!(formatter, "prefix {} is invalid: {cause}", prefix.display())
            }
            Self::SelectedInvalid {
                version,
                prefix,
                cause,
            } => write!(
                formatter,
                "{PHP_VERSION_ENV}={version} prefix {} is invalid: {cause}",
                prefix.display()
            ),
            Self::FallbackUnverified { prefix, cause } => write!(
                formatter,
                "fallback prefix {} could not be verified: {cause}",
                prefix.display()
            ),
            Self::NoUsableFallback { rejected } => write!(
                formatter,
                "no usable fallback PHP prefix found ({} checked)",
                rejected.len()
            ),
            Self::UnsupportedTarget(detail) => formatter.write_str(detail),
        }
    }
}

impl std::error::Error for PrefixSelectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::ExplicitInvalid { cause, .. }
            | Self::SelectedInvalid { cause, .. }
            | Self::FallbackUnverified { cause, .. } => Some(cause),
            Self::NoUsableFallback { .. } | Self::UnsupportedTarget(_) => None,
        }
    }
}

impl std::error::Error for PrefixValidationError {}

/// Path to a staged `lib/ripht-link-plan.json` file discovered inside a PHP
/// prefix.
#[derive(Debug, Eq, PartialEq)]
pub struct StagedLinkPlan {
    path: PathBuf,
}

impl StagedLinkPlan {
    /// Returns the path to the staged `lib/ripht-link-plan.json` file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// How linker directives are obtained for a PHP prefix on the active target OS.
#[derive(Debug, Eq, PartialEq)]
pub enum LinkPlanInput {
    /// Derived on macOS by querying the prefix's `bin/php-config --libs`.
    Derived,
    /// Loaded from a staged `lib/ripht-link-plan.json` file (required on Linux
    /// and Windows; preferred on macOS when present).
    Staged(StagedLinkPlan),
}

/// Validated PHP installation prefix paired with the exact Cargo linker
/// directives ready to emit.
#[derive(Debug, Eq, PartialEq)]
pub struct PhpPrefix {
    path: PathBuf,
    input: LinkPlanInput,
    plan: LinkPlanOutput,
}

impl PhpPrefix {
    /// Returns the validated PHP installation prefix path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns whether the link plan was staged on disk or derived on macOS.
    pub const fn input(&self) -> &LinkPlanInput {
        &self.input
    }

    /// Returns the validated Cargo linker directives and archive paths.
    pub const fn plan(&self) -> &LinkPlanOutput {
        &self.plan
    }
}

/// Returns `true` when `DOCS_RS` is set, allowing docs.rs builds to skip
/// native PHP discovery.
pub fn is_docs_rs(value: Option<&str>) -> bool {
    value.is_some()
}

/// Returns the default static PHP prefix search paths in priority order:
/// `~/.ripht/php`, `~/.local/php`, and `/usr/local`.
pub fn fallback_prefixes(home: &str) -> [PathBuf; 3] {
    [
        PathBuf::from(home).join(".ripht").join("php"),
        PathBuf::from(home).join(".local").join("php"),
        PathBuf::from("/usr/local"),
    ]
}

/// Candidate PHP prefix paths resolved for one Cargo build, along with whether
/// validation failures may fall through to later paths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PrefixCandidates {
    /// Exact prefix named by [`PHP_PREFIX_ENV`]. Must validate or the build
    /// fails.
    Explicit(PathBuf),
    /// Exact prefix named by [`PHP_VERSION_ENV`] (`8.4` -> `~/.ripht/php84`,
    /// `8.6` -> `~/.ripht/php86`). Must validate and match that branch.
    Selected {
        /// Accepted branch selector (`"8.4"` or `"8.6"`).
        version: &'static str,
        /// Prefix path implied by the selector.
        prefix: PathBuf,
    },
    /// Fallback prefixes searched in order; unusable prefixes are skipped,
    /// while an unreadable `php-config` error stops the search.
    Fallbacks(Vec<PathBuf>),
}

impl PrefixCandidates {
    /// Returns all candidate prefix paths in lookup order.
    pub fn paths(&self) -> &[PathBuf] {
        match self {
            Self::Explicit(prefix) | Self::Selected { prefix, .. } => std::slice::from_ref(prefix),
            Self::Fallbacks(prefixes) => prefixes,
        }
    }
}

/// Error returned by [`prefix_candidates`] when [`PHP_VERSION_ENV`] cannot be
/// resolved.
#[derive(Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PhpVersionSelectionError {
    /// The value of [`PHP_VERSION_ENV`] is not in [`PHP_VERSION_SELECTORS`].
    Unsupported(String),
    /// The selector maps to `~/.ripht/php84` or `~/.ripht/php86`, but `HOME`
    /// is not set.
    HomeUnset {
        /// The requested PHP branch (`"8.4"` or `"8.6"`).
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

/// Resolves which static PHP prefix paths a build should consider.
///
/// An explicit `explicit` path (`RIPHT_PHP_SAPI_PREFIX`) always wins.
/// Otherwise `version = Some("8.4")` selects `~/.ripht/php84`,
/// `Some("8.6")` selects `~/.ripht/php86`, and `None` or `Some("8.5")`
/// searches [`fallback_prefixes`] (or `/usr/local` alone when `home` is
/// `None`).
///
/// # Errors
///
/// Returns [`PhpVersionSelectionError::Unsupported`] for an unknown branch
/// selector, or [`PhpVersionSelectionError::HomeUnset`] when `8.4` or `8.6` is
/// requested with `home == None`.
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
        ensure_prefix_release(prefix, &WINDOWS_CONFIG_HEADERS)
            .map_err(PrefixValidationError::PhpRelease)?;
    } else {
        if !regular_file(&prefix.join(UNIX_STATIC_LIBRARY)) {
            return Err(PrefixValidationError::MissingStaticLibrary);
        }
        if php_include_dir(prefix).is_none() {
            return Err(PrefixValidationError::MissingHeaders);
        }
        ensure_prefix_release(prefix, &[PHP_CONFIG_HEADER])
            .map_err(PrefixValidationError::PhpRelease)?;
    }

    let input =
        link_plan_input(prefix, target_os).map_err(PrefixValidationError::LinkPlanSource)?;
    let plan = match &input {
        LinkPlanInput::Derived => {
            derive_link_plan(prefix, target_os, target_arch, target_env, &mut *query_libs)?
        }
        LinkPlanInput::Staged(plan) => {
            let invalid = |detail| PrefixValidationError::InvalidLinkPlan {
                path: plan.path().to_path_buf(),
                detail,
            };
            let bytes = fs::read(plan.path())
                .map_err(|error| invalid(format!("read {}: {error}", plan.path().display())))?;
            if let Ok(LinkPlanSchema::Older(found) | LinkPlanSchema::Newer(found)) =
                link_plan_schema(&bytes)
            {
                return Err(PrefixValidationError::UnsupportedLinkPlanSchema {
                    path: plan.path().to_path_buf(),
                    found,
                });
            }
            cargo_plan_from_bytes(
                target_os,
                target_arch,
                target_env,
                prefix,
                &bytes,
                &plan.path().display().to_string(),
            )
            .map_err(invalid)?
        }
    };

    Ok(PhpPrefix {
        path: prefix.to_path_buf(),
        input,
        plan,
    })
}

/// Derives a macOS link plan for `prefix` by running `query_libs` (normally
/// [`query_libs`](crate::query_libs)) on `bin/php-config --libs`, then runs
/// the result through the same schema-6 validation as a staged plan.
///
/// # Errors
///
/// - [`PrefixValidationError::PhpConfigUnavailable`] — `php-config` failed to
///   start, could not be read, or timed out.
/// - [`PrefixValidationError::LinkPlanSource`] — `php-config` returned empty,
///   non-UTF-8, failed, or unmappable output.
/// - [`PrefixValidationError::InvalidDerivedLinkPlan`] — the derived plan
///   failed schema-6 validation.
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
/// a configuration header, which is where thread safety is read.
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
    if !WINDOWS_CONFIG_HEADERS
        .into_iter()
        .any(|header| regular_file(&include_dir.join(header)))
    {
        return Err(PrefixValidationError::MissingWindowsConfigHeader);
    }

    Ok(())
}

/// Determines whether `prefix` supplies a staged `lib/ripht-link-plan.json` or
/// (on macOS only) derives directives from `bin/php-config`.
///
/// # Errors
///
/// Returns an explanatory error string if `target_os` is unsupported or no
/// link-plan source exists for `target_os`.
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
            "RIPHT_LINK_PLAN_REQUIRED: Linux requires a staged schema-{LINK_PLAN_SCHEMA_VERSION} \
             lib/{LINK_PLAN}; {PHP_CONFIG} derivation is unavailable"
        ));
    }
    if target_os == "windows" {
        return Err(format!(
            "RIPHT_LINK_PLAN_REQUIRED: Windows requires a staged schema-{LINK_PLAN_SCHEMA_VERSION} lib/{LINK_PLAN}"
        ));
    }

    if prefix.join(PHP_CONFIG).is_file() {
        return Ok(LinkPlanInput::Derived);
    }

    Err(format!(
        "RIPHT_LINK_PLAN_REQUIRED: macOS requires {PHP_CONFIG} when no \
         schema-{LINK_PLAN_SCHEMA_VERSION} lib/{LINK_PLAN} is staged"
    ))
}

/// Validates an explicit or branch-selected prefix, or picks the first valid
/// prefix from [`PrefixCandidates::Fallbacks`].
///
/// `query_libs` runs `bin/php-config --libs` (typically
/// [`query_libs`](crate::query_libs)) and is invoked only for macOS candidates
/// without a staged `lib/ripht-link-plan.json`. In fallback mode, prefixes
/// that fail validation are skipped, while an incomplete `php-config` query
/// stops the search immediately so a different PHP installation is not silently
/// substituted.
///
/// # Errors
///
/// Returns [`PrefixSelectionError`] when the target is unsupported or no
/// candidate passes validation.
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
- a staged lib/ripht-link-plan.json written by this Ripht (no derivation on Windows)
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
            format!("- {PHP_CONFIG}, or a staged schema-{LINK_PLAN_SCHEMA_VERSION} lib/{LINK_PLAN}")
        }
        "linux" => format!("- staged schema-{LINK_PLAN_SCHEMA_VERSION} lib/{LINK_PLAN}"),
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
         the staged current-name schema-{LINK_PLAN_SCHEMA_VERSION} plan.\n\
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
            format!("{PHP_CONFIG} or a valid schema-{LINK_PLAN_SCHEMA_VERSION} lib/{LINK_PLAN}")
        }
        "linux" => format!("a valid schema-{LINK_PLAN_SCHEMA_VERSION} lib/{LINK_PLAN}"),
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
            format!("{PHP_CONFIG} or a valid schema-{LINK_PLAN_SCHEMA_VERSION} lib/{LINK_PLAN}")
        }
        "linux" => format!("a valid schema-{LINK_PLAN_SCHEMA_VERSION} lib/{LINK_PLAN}"),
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

/// Validates a staged `lib/ripht-link-plan.json` file on disk and returns its
/// expanded Cargo linker directives and archive paths.
///
/// # Errors
///
/// Returns an error description if reading, parsing, schema checking, archive
/// SHA-256 verification, or directive resolution fails.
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

/// Validates a schema-6 link plan already in memory and returns its expanded
/// Cargo linker directives and archive paths.
///
/// Both staged `lib/ripht-link-plan.json` files and macOS plans derived from
/// `php-config` pass through this validator. `label` names the source in error
/// messages.
///
/// # Errors
///
/// Returns an error description if parsing, schema checking, archive SHA-256
/// verification, or directive resolution fails.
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

/// Reads and validates a schema-6 `lib/ripht-link-plan.json` file from disk,
/// returning its verified [`ValidatedLinkPlan`] metadata and digests.
///
/// # Errors
///
/// Returns an error description if reading, parsing, schema checking, archive
/// SHA-256 verification, or directive resolution fails.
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

/// Validates a schema-6 link plan already in memory and returns its
/// [`ValidatedLinkPlan`] metadata, digests, and optional PHP source inputs.
///
/// Verifies `schema_version`, target triple, directive digest, required
/// platform directives, every archive's SHA-256 on disk under `prefix`, and
/// directive propagation. Machine-specific expanded prefix paths stay inside
/// the private linker output rather than the inspected metadata. `label` names
/// the source in error messages.
///
/// # Errors
///
/// Returns an error description if any check fails.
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

    match link_plan_schema(bytes).map_err(|error| format!("parse {label}: {error}"))? {
        LinkPlanSchema::Current => {}
        LinkPlanSchema::Older(found) | LinkPlanSchema::Newer(found) => {
            return Err(schema_message(label, found));
        }
    }
    let plan: LinkPlan =
        serde_json::from_slice(bytes).map_err(|error| format!("parse {label}: {error}"))?;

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

    validate_platform_directives(target_os, &plan.directives)?;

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
                .is_some_and(|digest| !is_sha256(digest)))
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
        .map(|directive| resolve_directive(directive, &expanded, &paths, target_os))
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

/// How a link plan's `schema_version` compares to [`LINK_PLAN_SCHEMA_VERSION`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkPlanSchema {
    /// Matches [`LINK_PLAN_SCHEMA_VERSION`].
    Current,
    /// Written by an older Ripht release under the given schema version.
    Older(u32),
    /// Written by a newer Ripht release under the given schema version.
    Newer(u32),
}

/// Inspects only the `schema_version` field of a link-plan JSON payload so an
/// incompatible schema is diagnosed before validating any other fields.
///
/// # Errors
///
/// Returns the JSON parse error if `bytes` is not an object containing an
/// integer `schema_version`.
pub fn link_plan_schema(bytes: &[u8]) -> Result<LinkPlanSchema, String> {
    #[derive(Deserialize)]
    struct Envelope {
        schema_version: u32,
    }

    let found = serde_json::from_slice::<Envelope>(bytes)
        .map_err(|error| error.to_string())?
        .schema_version;
    Ok(match found.cmp(&LINK_PLAN_SCHEMA_VERSION) {
        std::cmp::Ordering::Equal => LinkPlanSchema::Current,
        std::cmp::Ordering::Less => LinkPlanSchema::Older(found),
        std::cmp::Ordering::Greater => LinkPlanSchema::Newer(found),
    })
}

fn schema_message(label: &str, found: u32) -> String {
    if found < LINK_PLAN_SCHEMA_VERSION {
        format!(
            "RIPHT_LINK_PLAN_OUTDATED: {label} was staged by an older Ripht (link plan schema \
             {found}; this Ripht reads schema {LINK_PLAN_SCHEMA_VERSION}); rebuild or download the \
             prefix with this Ripht"
        )
    } else {
        format!(
            "RIPHT_LINK_PLAN_NEWER: {label} was staged by a newer Ripht (link plan schema \
             {found}; this Ripht reads schema {LINK_PLAN_SCHEMA_VERSION}); use that Ripht or \
             stage the prefix again with this one"
        )
    }
}

fn validate_platform_directives(target_os: &str, directives: &[String]) -> Result<(), String> {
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

/// Ensures required platform system-library directives appear exactly once
/// while generating a new link plan (before hashing its directives).
///
/// On macOS this ensures [`MACOS_REQUIRED_LINK_DIRECTIVES`] are present once
/// each. On Windows this ensures [`WINDOWS_REQUIRED_LINK_DIRECTIVES`] plus
/// additional system libraries (`secur32`, `crypt32`, `gdi32`, `userenv`)
/// omitted by `spc spc-config --libs` are present once each. Callers
/// validating an existing plan must never mutate directives after
/// reading them.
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

/// Validates that `prefix` satisfies every static-PHP requirement for
/// `target_os`/`target_arch`/`target_env`: static library, required headers,
/// non-thread-safe PHP at or above [`PHP_SECURITY_FLOOR`], and a valid link
/// plan.
///
/// `query_libs` runs `bin/php-config --libs` for a macOS prefix without a
/// staged `lib/ripht-link-plan.json` (as in [`select_php_prefix`]).
///
/// # Errors
///
/// Returns a human-readable diagnostic explaining why `prefix` cannot be used.
pub fn ensure_php_prefix(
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

/// Reads `#define PHP_VERSION_ID <n>` from `prefix`'s `main/php_version.h`.
///
/// Returns `None` if the include directory or version header is missing or
/// contains no valid `#define PHP_VERSION_ID` line.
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

/// Converts an archive-bearing `rustc-link-arg=` directive into a propagating
/// `rustc-link-lib=` directive for `target_os` so downstream crates receive it.
///
/// Cargo's `rustc-link-arg=` applies only to the package that prints it,
/// whereas `rustc-link-lib=static:-bundle=` (or `static:+whole-archive,-bundle=`)
/// propagates to every binary linking that library.
///
/// - On macOS and Linux, `lib<name>.a` links as `<name>`, and `-Wl,-force_load`
///   / `-Wl,--whole-archive` maps to `+whole-archive,-bundle`. On Linux,
///   `-l<name>` and `-pthread` become `dylib=` links, while `--start-group` /
///   `--end-group` are rejected.
/// - On Windows MSVC, `<name>.lib` links as `<name>` without stripping any
///   `lib` prefix (`php8embed.lib` -> `php8embed`, `libssl.lib` -> `libssl`).
///
/// # Errors
///
/// Returns an error description if an archive-bearing linker argument has no
/// valid propagating form for `target_os`.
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

/// Finds the PHP C header directory inside `php_prefix` (`include/php` or
/// `php`), returning `Some` only when every header in [`REQUIRED_PHP_HEADERS`]
/// is present as a file.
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

/// Returns `<prefix>/lib/ripht-link-plan.json` if it exists as a regular,
/// non-symlink file.
pub fn staged_link_plan(prefix: &Path) -> Option<PathBuf> {
    staged_link_plan_entry(prefix).map(|plan| plan.path)
}

/// Returns a [`StagedLinkPlan`] for `<prefix>/lib/ripht-link-plan.json` if it
/// exists as a regular, non-symlink file.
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
