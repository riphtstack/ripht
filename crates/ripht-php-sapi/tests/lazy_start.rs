use ripht_php_sapi::{CliRequest, RiphtSapi};

#[test]
fn execution_starts_a_cold_engine() {
    assert!(!RiphtSapi::is_initialized());

    let result = RiphtSapi::execute_cli(
        CliRequest::new().build_inline(b"echo 'started';".to_vec()),
    )
    .expect("cold execution should start PHP");

    assert!(RiphtSapi::is_initialized());
    assert_eq!(result.exit_status(), 0);
    assert_eq!(result.body(), b"started");
}
