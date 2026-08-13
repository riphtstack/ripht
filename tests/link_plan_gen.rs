//! The generated link plan must match the one an external tool produced.
//!
//! This is the whole proof of the generator. Every rule in `link_plan_gen.rs`
//! was derived by diffing against the plan shipped in the configured prefix; if
//! any rule is wrong, the two diverge and this fails. No PHP boot is involved —
//! it reads `bin/php-config` and `lib/`, which is all the generator does.
//!
//! Only the comparison needs a staged plan; the other two need a prefix. All
//! three skip when no prefix is configured, and the comparison additionally
//! skips against a hand-built prefix that stages no plan — the case a staged
//! plan became optional to support.
//!
//! A plan present under an *unrecognized* name is the one thing that fails
//! loudly: that is a rename, and a rename would leave this file testing nothing
//! while still reporting success.

use std::path::{Path, PathBuf};

use ripht_php_sapi::{cargo_plan_from_bytes, generate_link_plan};

/// The prefix the crate was built against.
fn prefix() -> Option<PathBuf> {
    std::env::var_os("RIPHT_PHP_SAPI_PREFIX").map(PathBuf::from)
}

/// The plan staged in `prefix`, if it stages one under a name we accept.
///
/// Two different situations look alike here and must not be conflated:
///
/// - **Nothing plan-shaped in `lib/`** — a hand-built prefix. Legitimate since
///   a staged plan became optional, so the comparison has nothing to do and
///   says so.
/// - **Something plan-shaped under a name we do not accept** — a rename, and
///   the exact accident that would silently disable the only check that the
///   derivation is correct. That panics.
///
/// An earlier version panicked on both, which made a plan-less prefix fail the
/// suite; the version before that skipped on both, which is the hazard.
fn staged_plan(prefix: &Path) -> Option<PathBuf> {
    let lib = prefix.join("lib");
    let accepted = ["ripht-link-plan.json", "consumer-link-plan.json"];

    if let Some(plan) = accepted
        .into_iter()
        .map(|name| lib.join(name))
        .find(|path| path.is_file())
    {
        return Some(plan);
    }

    let unrecognized: Vec<String> = std::fs::read_dir(&lib)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .into_string()
                .ok()
        })
        .filter(|name| name.contains("link-plan") && name.ends_with(".json"))
        .collect();

    assert!(
        unrecognized.is_empty(),
        "{} stages {} but not under a name Ripht reads ({}). A renamed plan \
         would leave this proof testing nothing.",
        prefix.display(),
        unrecognized.join(", "),
        accepted.join(" or ")
    );

    None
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
    let Some(prefix) = prefix() else {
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
    let Some(prefix) = prefix() else {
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
