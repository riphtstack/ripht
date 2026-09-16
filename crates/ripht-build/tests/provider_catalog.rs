use ripht_build::reviewed_static_php_cli_provider;
use ripht_runtime_manifest::RuntimeTargetTriple;

#[test]
fn catalog_pins_every_supported_execution_target() {
    let expected = [
        (
            "aarch64-apple-darwin",
            "6bac7b63092dc49e645b79098adfdb3a58f76e06da643e2a5a0417da776196d0",
        ),
        (
            "x86_64-apple-darwin",
            "91fe9c2e75e2efaac65338b2db2b4bda0abb7d2dacff317821a2215ae0ea8edd",
        ),
        (
            "aarch64-unknown-linux-gnu",
            "bdd2e47cc2b005d8a87a5cd5e89b70aebfeea7cad2f48f13de7d40e9837d02f8",
        ),
        (
            "aarch64-unknown-linux-musl",
            "bdd2e47cc2b005d8a87a5cd5e89b70aebfeea7cad2f48f13de7d40e9837d02f8",
        ),
        (
            "x86_64-unknown-linux-gnu",
            "289f41fc0d70a4769f28420bef14a87a37c556a6e8a48c2dae471e093c476ba7",
        ),
        (
            "x86_64-unknown-linux-musl",
            "289f41fc0d70a4769f28420bef14a87a37c556a6e8a48c2dae471e093c476ba7",
        ),
    ];

    for (target, digest) in expected {
        let target = RuntimeTargetTriple::new(target).unwrap();
        let provider = reviewed_static_php_cli_provider(&target).unwrap();
        assert_eq!(provider.pin().execution_target(), &target);
        assert_eq!(provider.pin().executable_sha256(), digest);
        assert_eq!(provider.pin().version(), "3.0.0-alpha1+ripht.1");
        assert_eq!(provider.source_commit().len(), 40);
        assert!(
            provider
                .micro_url()
                .starts_with("https://dl.static-php.dev/")
        );
    }
}

#[test]
fn catalog_refuses_unreviewed_targets() {
    let target = RuntimeTargetTriple::new("riscv64gc-unknown-linux-gnu").unwrap();
    assert!(reviewed_static_php_cli_provider(&target).is_err());
}
