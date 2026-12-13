use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

use ripht_php_sapi::{Engine, SapiConfig};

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
fn php_cases_run_in_order() {
    assert_eq!(CASES.len(), 4, "the PHP gauntlet-case table is incomplete");

    let outcome = catch_unwind(AssertUnwindSafe(|| {
        Engine::configure(SapiConfig::new().sapi_name("embed"))
            .expect("configuration must precede engine initialization");

        for &(name, case) in CASES {
            eprintln!("[php-gauntlet] {name}");
            case();
        }
    }));

    Engine::shutdown();

    if let Err(payload) = outcome {
        resume_unwind(payload);
    }
}
