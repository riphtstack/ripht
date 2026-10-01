use ripht_php_sapi::{
    CliRequest, ExecutionError, RiphtSapi, SapiConfig, SapiError,
};

#[test]
fn lazy_start_preserves_the_initialization_error() {
    RiphtSapi::configure(SapiConfig::new().sapi_name("em\0bed"))
        .expect("configuration should be accepted before startup validation");

    let error = RiphtSapi::execute_cli(
        CliRequest::new().build_inline(b"echo 'never reached';".to_vec()),
    )
    .expect_err("invalid startup configuration should refuse execution");

    match error {
        ExecutionError::Initialization(SapiError::InvalidSapiName(name)) => {
            assert_eq!(name, "em\0bed");
        }
        other => {
            panic!("expected the exact invalid SAPI name error, got {other:?}")
        }
    }
}
