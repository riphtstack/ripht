//! The generated link plan must match the one an external tool produced.
//!
//! This is the whole proof of the generator. Every rule in `link_plan_gen.rs`
//! was derived by diffing against the plan shipped in the configured prefix; if
//! any rule is wrong, the two diverge and this fails. No PHP boot is involved —
//! it reads `bin/php-config` and `lib/`, which is all the generator does.
//!
//! Skipped only when no prefix is configured at all. A prefix that *is*
//! configured but stages no plan is a failure, not a skip: the derivation would
//! have nothing to be checked against, and a proof that quietly tests nothing is
//! worse than no proof.

use std::path::{Path, PathBuf};

use ripht_php_sapi::{cargo_plan_from_bytes, generate_link_plan};

/// The prefix the crate was built against, and the plan staged in it.
///
/// **Panics rather than skipping when a prefix is configured but stages no
/// plan.** An earlier version returned `Option` and let both proof tests
/// degrade to no-ops that printed a skip and passed — which is how a rename of
/// the plan file would have silently disabled the only check that the
/// derivation is correct. A configured prefix with nothing to compare against
/// is a broken test environment, and it should say so.
fn prefix_and_plan() -> Option<(PathBuf, PathBuf)> {
    let prefix = PathBuf::from(std::env::var_os("RIPHT_PHP_SAPI_PREFIX")?);

    // Both accepted names, resolved the same way the build resolves them.
    let staged = ["ripht-link-plan.json", "consumer-link-plan.json"]
        .into_iter()
        .map(|name| prefix.join("lib").join(name))
        .find(|path| path.is_file());

    match staged {
        Some(plan) => Some((prefix, plan)),
        None => panic!(
            "RIPHT_PHP_SAPI_PREFIX is set to {} but stages no link plan under either \
             accepted name, so the derivation has nothing to be checked against. \
             Unset the variable to skip these proofs deliberately, rather than \
             having them pass while testing nothing.",
            prefix.display()
        ),
    }
}

fn directives_of(plan: &Path) -> Vec<String> {
    let raw = std::fs::read(plan).expect("read the shipped plan");
    let parsed: serde_json::Value =
        serde_json::from_slice(&raw).expect("the shipped plan is JSON");

    parsed["directives"]
        .as_array()
        .expect("directives is an array")
        .iter()
        .map(|value| {
            value
                .as_str()
                .expect("a directive is a string")
                .to_string()
        })
        .collect()
}

/// Directive for directive, in order.
///
/// Order matters and is asserted, not sorted away: linkers resolve archives
/// left to right, so a plan with the right set in the wrong sequence can fail
/// to link while looking correct in a diff.
#[test]
fn the_generated_plan_matches_the_shipped_one() {
    let Some((prefix, plan)) = prefix_and_plan() else {
        eprintln!("SKIP: RIPHT_PHP_SAPI_PREFIX is unset");
        return;
    };

    let generated = generate_link_plan(
        std::env::consts::OS,
        std::env::consts::ARCH,
        &prefix,
    )
    .expect("generation failed against the configured prefix");

    let parsed: serde_json::Value =
        serde_json::from_slice(&generated).expect("generated plan is JSON");
    let mine: Vec<String> = parsed["directives"]
        .as_array()
        .expect("directives is an array")
        .iter()
        .map(|value| {
            value
                .as_str()
                .expect("a directive is a string")
                .to_string()
        })
        .collect();

    let theirs = directives_of(&plan);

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
fn the_generated_plan_passes_the_contract() {
    let Some((prefix, _plan)) = prefix_and_plan() else {
        eprintln!("SKIP: RIPHT_PHP_SAPI_PREFIX is unset");
        return;
    };

    let generated = generate_link_plan(
        std::env::consts::OS,
        std::env::consts::ARCH,
        &prefix,
    )
    .expect("generation failed");

    let resolved = cargo_plan_from_bytes(
        std::env::consts::OS,
        std::env::consts::ARCH,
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
#[test]
fn an_unverified_target_is_refused() {
    let Some((prefix, _plan)) = prefix_and_plan() else {
        eprintln!("SKIP: RIPHT_PHP_SAPI_PREFIX is unset");
        return;
    };

    let error = generate_link_plan("linux", "x86_64", &prefix)
        .expect_err("a non-macOS target must be refused");
    let message = error.to_string();

    assert!(
        message.contains("macOS only") && message.contains("linux"),
        "the refusal should name the limit and the target: {message}"
    );
}
