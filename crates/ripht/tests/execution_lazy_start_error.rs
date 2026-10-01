#![cfg(feature = "run")]

use std::path::PathBuf;

use ripht::advanced::execution::{SapiConfig, SapiError};
use ripht::execution::WebRequest;
use ripht::{Engine, ExecutionError, run};

#[test]
fn run_preserves_the_lazy_initialization_error() {
    Engine::configure(SapiConfig::new().sapi_name("em\0bed"))
        .expect("configuration should be accepted before startup validation");

    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("examples/php/request.php");
    let request = WebRequest::get()
        .build(script)
        .expect("request should be valid independently of engine startup");
    let error = run(request).expect_err("invalid startup configuration should refuse execution");

    match error {
        ExecutionError::Initialization(SapiError::InvalidSapiName(name)) => {
            assert_eq!(name, "em\0bed");
        }
        other => panic!("expected the exact invalid SAPI name error, got {other:?}"),
    }
}
