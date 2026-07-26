use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use sha2::{Digest, Sha256};

pub const PHP_PREFIX_ENV: &str = "RIPHT_PHP_SAPI_PREFIX";
pub const LINK_PLAN: &str = "consumer-link-plan.json";
const LINK_PLAN_SCHEMA: u32 = 4;

#[derive(Deserialize)]
struct LinkPlan {
    schema_version: u32,
    target: LinkTarget,
    archives: Vec<LinkArchive>,
    directives: Vec<String>,
    directives_sha256: String,
    platform_inputs: PlatformInputs,
}

#[derive(Deserialize)]
struct LinkTarget {
    os: String,
    arch: String,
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

pub struct LinkPlanOutput {
    pub directives: Vec<String>,
    pub archives: Vec<PathBuf>,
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

pub fn validate_php_prefix(prefix: &Path) -> bool {
    regular_file(&prefix.join("lib/libphp.a"))
}

pub fn missing_prefix_message() -> String {
    format!(
        "Could not locate a PHP build with a schema-4 Consumer link plan.\n\
         \n\
         Set {PHP_PREFIX_ENV} to a Consumer static runtime prefix containing:\n\
         - lib/libphp.a\n\
         - lib/{LINK_PLAN}\n\
         - include/php/"
    )
}

pub fn invalid_prefix_message(prefix: &Path) -> String {
    format!(
        "{PHP_PREFIX_ENV} points to an invalid PHP prefix: {}\n\
         ripht-php-sapi requires a non-symlink lib/libphp.a and schema-4 lib/{LINK_PLAN}.",
        prefix.display()
    )
}

pub fn cargo_plan(
    target_os: &str,
    target_arch: &str,
    prefix: &Path,
    plan_path: &Path,
) -> Result<LinkPlanOutput, String> {
    let bytes = fs::read(plan_path)
        .map_err(|error| format!("read {}: {error}", plan_path.display()))?;
    let plan: LinkPlan = serde_json::from_slice(&bytes)
        .map_err(|error| format!("parse {}: {error}", plan_path.display()))?;
    if plan.schema_version != LINK_PLAN_SCHEMA {
        return Err(format!(
            "link plan schema {} is unsupported",
            plan.schema_version
        ));
    }
    if plan.target.os != target_os || plan.target.arch != target_arch {
        return Err(format!(
            "link plan targets {}/{} but Cargo targets {target_os}/{target_arch}",
            plan.target.os, plan.target.arch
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
    let directives = plan
        .directives
        .iter()
        .map(|directive| resolve_directive(directive, prefix, &paths))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(LinkPlanOutput {
        directives,
        archives: paths
            .into_iter()
            .map(PathBuf::from)
            .collect(),
    })
}

fn resolve_directive(
    directive: &str,
    prefix: &Path,
    archives: &BTreeSet<&String>,
) -> Result<String, String> {
    if !directive.starts_with("rustc-link-") || directive.contains(['\n', '\r'])
    {
        return Err("link plan contains an invalid Cargo directive".to_string());
    }
    let values = directive
        .split([',', '='])
        .collect::<Vec<_>>();
    if directive.starts_with("rustc-link-lib=")
        && !directive.starts_with("rustc-link-lib=dylib=")
        && !directive.starts_with("rustc-link-lib=framework=")
        || directive.starts_with("rustc-link-lib=static=")
        || values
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
    let resolved = directive.replace("{prefix}", &prefix.display().to_string());
    if resolved.contains("{prefix}") || resolved.contains("/Users/") {
        return Err(
            "link plan contains an unresolved or machine-specific path"
                .to_string(),
        );
    }
    Ok(resolved)
}

fn safe_relative(path: &Path) -> bool {
    !path.is_absolute()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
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
