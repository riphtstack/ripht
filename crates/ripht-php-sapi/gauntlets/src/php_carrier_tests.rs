use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use ripht_php_sapi::{RiphtSapi, SapiConfig};

type Case = (&'static str, fn());

static CASES: &[Case] = &[
    (
        "ripht_mode_adapters_cover_all_modes",
        crate::ripht::tests::ripht_mode_adapters_cover_all_modes,
    ),
    (
        "ripht_smoke_requires_exact_success_fields",
        crate::smoke::tests::ripht_smoke_requires_exact_success_fields,
    ),
    (
        "ripht_modes_report_requires_all_modes_to_pass",
        crate::modes::tests::ripht_modes_report_requires_all_modes_to_pass,
    ),
    (
        "resiliency_report_requires_all_cases_to_pass",
        crate::resiliency::tests::resiliency_report_requires_all_cases_to_pass,
    ),
];

#[test]
fn php_cases_run_on_one_carrier() {
    assert_eq!(CASES.len(), 4, "the PHP gauntlet-case table is incomplete");

    let carrier = std::thread::Builder::new()
        .name("ripht-php-gauntlet-cases".to_owned())
        .spawn(|| {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                RiphtSapi::configure(
                    SapiConfig::new().sapi_name("embed"),
                )
                .expect(
                    "carrier configuration must precede engine initialization",
                );

                for &(name, case) in CASES {
                    eprintln!("[php-gauntlet] {name}");
                    case();
                }
            }));

            RiphtSapi::shutdown();

            if let Err(payload) = outcome {
                resume_unwind(payload);
            }
        })
        .expect("failed to spawn the PHP gauntlet carrier")
        .join();

    if let Err(payload) = carrier {
        resume_unwind(payload);
    }
}
