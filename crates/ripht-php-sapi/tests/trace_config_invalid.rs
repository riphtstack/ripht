use std::num::NonZeroU32;

use ripht_php_sapi::{RiphtSapi, SapiConfig, SapiError, MAX_TRACE_NODES};

#[test]
fn excessive_automatic_trace_limit_fails_before_php_startup() {
    let requested = NonZeroU32::new(MAX_TRACE_NODES + 1)
        .expect("the native ceiling has test headroom");
    RiphtSapi::configure(
        SapiConfig::new()
            .function_tracing(true)
            .automatic_trace_node_limit(requested),
    )
    .expect("configuration should remain deferred until startup validation");

    assert!(matches!(
        RiphtSapi::try_instance(),
        Err(SapiError::AutomaticTraceNodeLimitExceedsMaximum {
            requested: value,
            maximum: MAX_TRACE_NODES,
        }) if value == requested.get()
    ));
}
