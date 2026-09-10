use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use ripht_php_sapi::RiphtSapi;

pub type Case = (&'static str, fn());

pub fn run_on_carrier(
    suite: &'static str,
    cases: &'static [Case],
    expected: usize,
    setup: fn(),
) {
    assert_eq!(
        cases.len(),
        expected,
        "{suite} carrier case table is incomplete"
    );

    let carrier_name = format!("ripht-php-{suite}");
    let expected_name = carrier_name.clone();
    let carrier = std::thread::Builder::new()
        .name(carrier_name)
        .spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                assert_eq!(
                    std::thread::current().name(),
                    Some(expected_name.as_str())
                );
                setup();

                for &(name, case) in cases {
                    eprintln!("[{suite}] {name}");
                    case();
                }
            }));

            RiphtSapi::shutdown();

            if let Err(payload) = outcome {
                resume_unwind(payload);
            }
        })
        .expect("failed to spawn the PHP carrier thread")
        .join();

    if let Err(payload) = carrier {
        resume_unwind(payload);
    }
}
