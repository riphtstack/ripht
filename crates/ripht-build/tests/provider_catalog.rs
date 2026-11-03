use ripht_build::{ReviewedProviderError, reviewed_static_php_cli_provider};
use ripht_runtime_manifest::RuntimeTargetTriple;

#[test]
fn catalog_refuses_a_provider_whose_micro_php_is_unpatched() {
    for target in [
        "aarch64-apple-darwin",
        "x86_64-apple-darwin",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
    ] {
        let target = RuntimeTargetTriple::new(target).unwrap();
        let error = reviewed_static_php_cli_provider(&target).unwrap_err();
        assert!(
            matches!(error, ReviewedProviderError::UnpatchedMicro(_)),
            "{target:?}: {error}"
        );
        assert!(
            error.to_string().contains("RIPHT_PHP_SECURITY_FLOOR"),
            "{error}"
        );
    }
}

#[test]
fn catalog_refuses_unreviewed_targets() {
    let target = RuntimeTargetTriple::new("riscv64gc-unknown-linux-gnu").unwrap();
    assert!(reviewed_static_php_cli_provider(&target).is_err());
}
