#![cfg(unix)]

use std::fs;
use std::time::Duration;

use ripht_build::{
    StaticPhpCliBootstrapCancellation, StaticPhpCliBootstrapExecution, StaticPhpCliBootstrapInputs,
    StaticPhpCliBootstrapTools,
};
use tempfile::tempdir;

#[test]
fn execution_policy_exposes_bounded_facade_owned_controls() {
    let cancellation = StaticPhpCliBootstrapCancellation::default();
    let execution = StaticPhpCliBootstrapExecution::new(
        Duration::from_secs(30),
        Duration::from_secs(300),
        Duration::from_secs(2),
        64 * 1024,
    )
    .unwrap()
    .cancel_on(cancellation.clone());

    assert_eq!(execution.command_timeout(), Duration::from_secs(30));
    assert_eq!(execution.overall_timeout(), Duration::from_secs(300));
    assert_eq!(execution.shutdown_grace(), Duration::from_secs(2));
    assert_eq!(execution.output_limit_bytes(), 64 * 1024);
    assert!(!cancellation.is_cancelled());
    cancellation.cancel();
    assert!(cancellation.is_cancelled());
}

#[test]
fn inputs_capture_local_acquisition_without_guessing_urls() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir(&source).unwrap();
    let archive = root.path().join("micro.tar.gz");
    fs::write(&archive, b"fixture").unwrap();
    let output = root.path().join("output/provider");

    let inputs = StaticPhpCliBootstrapInputs::new(&source, &archive, &output).unwrap();

    assert_eq!(inputs.source_repository(), source.canonicalize().unwrap());
    assert_eq!(inputs.micro_archive(), archive.canonicalize().unwrap());
    assert_eq!(inputs.output(), output);
}

#[test]
fn tools_refuse_lookup_names() {
    let error = StaticPhpCliBootstrapTools::new("git", "patch", "composer", "php").unwrap_err();

    assert!(error.to_string().contains("path must be absolute"));
}
