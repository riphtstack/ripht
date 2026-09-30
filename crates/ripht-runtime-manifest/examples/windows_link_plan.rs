//! Writes the staged schema-5 link plan for a Windows static PHP prefix.
//!
//! ```text
//! cargo run -p ripht-runtime-manifest --example windows_link_plan -- <prefix> <spc-libs-file>
//! ```
//!
//! `<spc-libs-file>` holds the output of `spc spc-config <extensions> --libs`
//! for the build that produced `<prefix>`. The plan is validated by the same
//! contract the SAPI build applies before `<prefix>/lib/ripht-link-plan.json`
//! is written, so a plan this writes is one the build accepts.

use std::path::PathBuf;
use std::process::ExitCode;

use ripht_runtime_manifest::{LINK_PLAN, cargo_plan_from_bytes, generate_windows_link_plan};

const TARGET_ENV: &str = "msvc";

fn main() -> ExitCode {
    match run() {
        Ok(path) => {
            println!("wrote {}", path.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("windows_link_plan: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<PathBuf, String> {
    let mut args = std::env::args_os().skip(1);
    let (Some(prefix), Some(libs_file), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: windows_link_plan <prefix> <spc-libs-file>".to_string());
    };
    let prefix = PathBuf::from(prefix);
    let libs_file = PathBuf::from(libs_file);

    let libs = std::fs::read_to_string(&libs_file)
        .map_err(|error| format!("read {}: {error}", libs_file.display()))?;
    let arch = std::env::consts::ARCH;
    let plan = generate_windows_link_plan(arch, TARGET_ENV, &prefix, &libs)
        .map_err(|error| error.to_string())?;
    cargo_plan_from_bytes(
        "windows",
        arch,
        TARGET_ENV,
        &prefix,
        &plan,
        "generated plan",
    )?;

    let path = prefix.join("lib").join(LINK_PLAN);
    std::fs::write(&path, &plan).map_err(|error| format!("write {}: {error}", path.display()))?;
    Ok(path)
}
