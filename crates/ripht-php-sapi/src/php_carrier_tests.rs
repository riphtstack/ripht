use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use crate::{RiphtSapi, SapiConfig};

type Case = (&'static str, fn());

static CASES: &[Case] = &[
    (
        "test_cli_execution_captures_messages",
        crate::adapters::cli::tests::test_cli_execution_captures_messages,
    ),
    (
        "test_web_execution_captures_messages",
        crate::adapters::web::tests::test_web_execution_captures_messages,
    ),
    (
        "test_read_post_bounds",
        crate::sapi::callback_tests::test_read_post_bounds,
    ),
    (
        "test_send_headers_invalid_status",
        crate::sapi::callback_tests::test_send_headers_invalid_status,
    ),
    (
        "test_header_parsing_whitespace",
        crate::sapi::callback_tests::test_header_parsing_whitespace,
    ),
    (
        "test_header_parsing_no_colon",
        crate::sapi::callback_tests::test_header_parsing_no_colon,
    ),
    (
        "test_header_parsing_colon_at_start",
        crate::sapi::callback_tests::test_header_parsing_colon_at_start,
    ),
    (
        "test_header_parsing_empty_value",
        crate::sapi::callback_tests::test_header_parsing_empty_value,
    ),
    (
        "test_header_parsing_colon_at_end",
        crate::sapi::callback_tests::test_header_parsing_colon_at_end,
    ),
];

#[test]
fn php_cases_run_on_one_carrier() {
    assert_eq!(CASES.len(), 9, "the PHP unit-case table is incomplete");

    let carrier = std::thread::Builder::new()
        .name("ripht-php-unit-cases".to_owned())
        .spawn(|| {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                RiphtSapi::configure(
                    SapiConfig::new().sapi_name("embed"),
                )
                .expect(
                    "carrier configuration must precede engine initialization",
                );

                for &(name, case) in CASES {
                    eprintln!("[php-unit] {name}");
                    case();
                }
            }));

            RiphtSapi::shutdown();

            if let Err(payload) = outcome {
                resume_unwind(payload);
            }
        })
        .expect("failed to spawn the PHP unit-test carrier")
        .join();

    if let Err(payload) = carrier {
        resume_unwind(payload);
    }
}
