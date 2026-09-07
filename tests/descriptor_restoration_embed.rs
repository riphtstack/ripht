//! **The same question, under the SAPI name that actually serves.**
//!
//! `descriptor_restoration.rs` runs under the crate default, `"ripht"`, and
//! finds the table flat. That is a true result about a configuration Ripht does
//! not serve with. `SapiConfig::sapi_name` must be one of `embed`, `cli`,
//! `phpdbg` or `micro` for Swoole to enable anything, and `embed` is what the
//! serving path uses — so the number that matters is the one measured there.
//!
//! It is different:
//!
//! ```text
//!   sapi_name "ripht"  (Swoole inert)   +0 per request
//!   sapi_name "embed"  (Swoole active)  +2 per request
//! ```
//!
//! Removing `PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE` under `roadmap item` released all
//! three duplicated standard streams under `"ripht"`. Under `"embed"` only
//! stdin's is released — `zend_close_rsrc_list` closes it and leaves stdout's
//! and stderr's, which means something still holds a reference to those two
//! resources when the request's list is destroyed. Traced by interposing `dup`
//! and `close`: three `dup`s from `ripht_sapi_register_cli_file_handles`, one
//! matching `close` from `zend_close_rsrc_list`.
//!
//! **This test asserts the hazard, not its absence.** The leak is real and
//! unfixed; pretending otherwise is what a passing `"ripht"`-only guard already
//! did once. It is tracked as `roadmap item`, and when that lands this file becomes
//! the assertion that the table is flat — rewritten, not relaxed.
//!
//! Its own binary because configuration is once per process, and one
//! Swoole-touching test per binary because Swoole does not survive the engine
//! changing carrier threads.

use std::collections::BTreeSet;
use std::path::PathBuf;

use ripht_php_sapi::prelude::*;

fn census() -> BTreeSet<i32> {
    let listed: Vec<i32> = std::fs::read_dir("/dev/fd")
        .expect("the fd directory is listable")
        .filter_map(|entry| {
            entry
                .ok()?
                .file_name()
                .to_str()?
                .parse()
                .ok()
        })
        .collect();

    // The directory handle is gone by here, so the census cannot count itself.
    listed
        .into_iter()
        // SAFETY: F_GETFD reads one flag and fails with EBADF on a closed fd.
        .filter(|fd| unsafe { libc::fcntl(*fd, libc::F_GETFD) } != -1)
        .collect()
}

const REQUESTS: usize = 50;

#[test]
fn the_serving_sapi_name_still_leaks_two_per_request() {
    RiphtSapi::configure(SapiConfig::new().sapi_name("embed"))
        .expect("configure must precede the first instance() in this binary");

    let php = RiphtSapi::try_instance().expect("engine failed to start");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/descriptor_empty.php");
    let booted = census();

    for _ in 0..REQUESTS {
        let request = CliRequest::new()
            .build(&script)
            .expect("build failed");
        let _ = php.execute(request);
    }

    let leaked = census().len() as i64 - booted.len() as i64;

    println!("\n  sapi_name embed: {leaked} descriptors leaked over {REQUESTS} requests\n");

    assert_eq!(
        leaked,
        2 * REQUESTS as i64,
        "the per-request leak under `embed` changed from two. If it is now zero the \
         roadmap item fix has landed and this test should be rewritten to assert a flat \
         table; if it is larger, something new is holding a descriptor."
    );
}
