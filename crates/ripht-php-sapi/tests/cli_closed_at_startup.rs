//! A CLI request whose reader is gone before the script starts.
//!
//! Its own test binary: the output handler no request can start is a startup
//! setting, so PHP prints a warning during every request's startup.

use ripht_php_sapi::{CliRequest, Engine, SapiConfig, SinkResult};

#[test]
fn a_closed_reader_during_request_startup_leaves_the_engine_serving() {
    Engine::configure(
        SapiConfig::new()
            .ignore_php_ini(true)
            .ini_entry("output_handler", "missing"),
    )
    .unwrap();
    let mut writes = 0;

    let closed = Engine::execute_cli_streaming_fallible(
        CliRequest::new().build_inline("flush(); echo 'ran on';"),
        move |_| {
            writes += 1;
            assert_eq!(writes, 1, "PHP writes nothing after the refusal");
            SinkResult::Closed
        },
    )
    .expect("request startup completes");
    let next =
        Engine::execute_cli(CliRequest::new().build_inline("echo 'next';"))
            .expect("the engine serves the next request");

    assert_eq!(closed.exit_status(), 255);
    assert_eq!(closed.callback_panics(), [""; 0]);
    assert_eq!(next.exit_status(), 0);
    assert!(next.text().ends_with("next"), "{}", next.text());
}
