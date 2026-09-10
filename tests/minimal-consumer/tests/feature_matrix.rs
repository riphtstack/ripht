use std::path::{Path, PathBuf};
use std::process::Command;

#[test]
fn external_consumer_builds_each_landed_feature_shape() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let target_dir = workspace_target(manifest_dir).join("facade-consumer");

    for arguments in [
        &["--no-default-features"][..],
        &["--no-default-features", "--features", "run"],
        &["--no-default-features", "--features", "runtime"],
        &["--no-default-features", "--features", "serve"],
        &["--no-default-features", "--features", "bundle"],
        &["--features", "full"],
    ] {
        let status = Command::new(env!("CARGO"))
            .args(["check", "--offline", "--manifest-path"])
            .arg(manifest_dir.join("Cargo.toml"))
            .args(arguments)
            .env("CARGO_TARGET_DIR", &target_dir)
            .status()
            .expect("run external consumer check");

        assert!(status.success(), "external consumer failed: {arguments:?}");
    }
}

fn workspace_target(manifest_dir: &Path) -> PathBuf {
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("facade crate belongs to the workspace")
        .join("target")
}
