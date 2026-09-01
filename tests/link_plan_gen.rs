//! Generated and staged plans must resolve to the same linker inputs.
//!
//! Each producer must supply the complete platform inputs before hashing its
//! plan, then this compares directive for directive. No PHP boot is involved —
//! it reads `bin/php-config`, the staged plan, and `lib/`.
//!
//! The two real generation checks run only on macOS, the sole target allowed
//! to derive plans from `php-config`. The target-refusal check runs everywhere
//! because it answers before reading a prefix.

use std::path::Path;

#[cfg(target_os = "macos")]
use std::path::PathBuf;

use ripht_php_sapi::generate_link_plan;

#[cfg(target_os = "macos")]
use ripht_php_sapi::{cargo_plan_from_bytes, LEGACY_LINK_PLAN, LINK_PLAN};

/// The prefix the crate was built against.
#[cfg(target_os = "macos")]
fn prefix() -> Option<PathBuf> {
    std::env::var_os("RIPHT_PHP_SAPI_PREFIX").map(PathBuf::from)
}

/// The plan staged in `prefix`, under either name the build resolves.
///
/// Returns `None` for a prefix that stages nothing. That is valid only for the
/// macOS derivation path; the comparison simply has nothing to do. The names
/// come from the contract rather than being restated here, so renaming one
/// moves this with it.
#[cfg(target_os = "macos")]
fn staged_plan(prefix: &Path) -> Option<PathBuf> {
    [LINK_PLAN, LEGACY_LINK_PLAN]
        .into_iter()
        .map(|name| prefix.join("lib").join(name))
        .find(|path| path.is_file())
}

#[cfg(target_os = "macos")]
fn directives_of(prefix: &Path, bytes: &[u8], label: &str) -> Vec<String> {
    cargo_plan_from_bytes(
        std::env::consts::OS,
        std::env::consts::ARCH,
        "",
        prefix,
        bytes,
        label,
    )
    .unwrap_or_else(|error| {
        panic!(
            "{label} failed the contract: {error}; plan: {}",
            String::from_utf8_lossy(bytes)
        )
    })
    .directives
}

/// Effective directive for effective directive, in order.
///
/// Order matters and is asserted, not sorted away: linkers resolve archives
/// left to right, so a plan with the right set in the wrong sequence can fail
/// to link while looking correct in a diff.
#[test]
#[cfg(target_os = "macos")]
fn the_generated_plan_matches_the_shipped_one() {
    let Some(prefix) = prefix() else {
        eprintln!("SKIP: RIPHT_PHP_SAPI_PREFIX is unset");
        return;
    };
    let Some(plan) = staged_plan(&prefix) else {
        eprintln!("SKIP: the configured prefix stages no link plan to compare against");
        return;
    };

    let generated = generate_link_plan(
        std::env::consts::OS,
        std::env::consts::ARCH,
        "",
        &prefix,
    )
    .expect("generation failed against the configured prefix");

    let mine = directives_of(&prefix, &generated, "generated plan");
    let staged = std::fs::read(&plan).expect("read the staged plan");
    let theirs = directives_of(&prefix, &staged, "staged plan");

    assert_eq!(
        mine.len(),
        theirs.len(),
        "generated {} directives against the shipped plan's {}",
        mine.len(),
        theirs.len()
    );
    for (index, (a, b)) in mine
        .iter()
        .zip(&theirs)
        .enumerate()
    {
        assert_eq!(a, b, "directive {index} diverges");
    }
}

/// And it survives the contract it will actually be validated by.
///
/// Matching the shipped plan is necessary but not sufficient: the generated
/// bytes still have to pass schema, target, archive-digest and path-safety
/// checks, which is what the build script puts them through.
#[test]
#[cfg(target_os = "macos")]
fn the_generated_plan_passes_the_contract() {
    let Some(prefix) = prefix() else {
        eprintln!("SKIP: RIPHT_PHP_SAPI_PREFIX is unset");
        return;
    };

    let generated = generate_link_plan(
        std::env::consts::OS,
        std::env::consts::ARCH,
        "",
        &prefix,
    )
    .expect("generation failed");

    let resolved = cargo_plan_from_bytes(
        std::env::consts::OS,
        std::env::consts::ARCH,
        "",
        &prefix,
        &generated,
        "generated plan",
    )
    .expect("the generated plan failed the contract it must satisfy");

    assert!(
        !resolved.directives.is_empty(),
        "the contract resolved no directives"
    );
    assert!(
        resolved
            .archives
            .iter()
            .any(|archive| archive == "lib/libphp.a"),
        "libphp.a is missing from the archive set"
    );
}

/// A target whose rules were never verified is refused, not guessed at.
///
/// Runs everywhere: the target is checked before the prefix is read, so this
/// needs no PHP build to answer.
#[test]
fn an_unverified_target_is_refused() {
    let error = generate_link_plan(
        "linux",
        "x86_64",
        "musl",
        Path::new("/nonexistent"),
    )
    .expect_err("a non-macOS target must be refused");
    let message = error.to_string();

    assert!(
        message.contains("macOS only") && message.contains("linux"),
        "the refusal should name the limit and the target: {message}"
    );
}
