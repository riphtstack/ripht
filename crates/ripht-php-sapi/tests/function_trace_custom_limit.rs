use std::num::NonZeroU32;
use std::path::PathBuf;

use ripht_php_sapi::{CliRequest, RiphtSapi, SapiConfig, TracePatterns};

#[test]
fn custom_automatic_trace_limit_reaches_the_execute_boundary() {
    RiphtSapi::configure(
        SapiConfig::new()
            .function_tracing(true)
            .automatic_trace_node_limit(
                NonZeroU32::new(3).expect("test limit is non-zero"),
            ),
    )
    .expect("configuration must precede engine startup");
    // Start before touching patterns: `set_trace_patterns` requires a running
    // engine, and starting here applies the configured node limit at boot.
    RiphtSapi::start().expect("engine failed to start");
    RiphtSapi::set_trace_patterns(
        &TracePatterns::new().include("AutomaticLimit\\*"),
    )
    .expect("patterns");

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/php_scripts/trace_automatic_limit.php");
    let mut result = RiphtSapi::execute(
        CliRequest::new()
            .build(script)
            .expect("automatic-limit fixture must build"),
    )
    .expect("automatic-limit fixture failed");
    let trace = result
        .take_trace()
        .expect("automatic tracing must attach a trace");

    assert_eq!(trace.calls(), 4_100);
    assert_eq!(trace.nodes().len(), 3);
    assert_eq!(trace.dropped(), 4_097);
}
