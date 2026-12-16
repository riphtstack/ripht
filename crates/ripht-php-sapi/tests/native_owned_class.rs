//! Owned classes: instantiable classes whose objects hold a Rust value.
//!
//! Its own test binary: classes are configured before the first `start()`, and
//! PHP boots once per process.

use ripht_php_sapi::native::{
    self, ArgInfo, NativeType, OwnedClass, OwnedFunction, PhpValue,
};
use ripht_php_sapi::{CliRequest, Engine, SapiConfig};

static OPEN: [ArgInfo; 2] = [
    ArgInfo::constructor(1),
    ArgInfo::required(c"balance".as_ptr(), NativeType::Int),
];
static EMPTY: [ArgInfo; 1] = [ArgInfo::constructor(0)];
static BALANCE: [ArgInfo; 1] = [ArgInfo::return_type(NativeType::Int, 0)];

fn classes() -> Vec<OwnedClass> {
    // SAFETY: every table is a static built by `ArgInfo` constructors with
    // nul-terminated literal names.
    let (open, empty, balance, hollow_balance) = unsafe {
        (
            OwnedFunction::throwing_parsed(c"__construct", &OPEN, 1, |call| {
                let balance = call.typed_arg(1, |value| value.int())?;
                call.construct_this(|| Ok(balance))?;
                Ok(PhpValue::Null)
            }),
            OwnedFunction::throwing_parsed(c"__construct", &EMPTY, 0, |_| {
                Ok(PhpValue::Null)
            }),
            OwnedFunction::throwing_parsed(c"balance", &BALANCE, 0, |call| {
                Ok(PhpValue::Int(*call.this_state::<i64>()?))
            }),
            OwnedFunction::throwing_parsed(c"balance", &BALANCE, 0, |call| {
                Ok(PhpValue::Int(*call.this_state::<i64>()?))
            }),
        )
    };
    let ledger = OwnedClass::new(c"Host\\Ledger")
        .and_then(|class| class.method(open.expect("constructor")))
        .and_then(|class| class.method(balance.expect("method")))
        .expect("the ledger class");
    let hollow = OwnedClass::new(c"Host\\Hollow")
        .and_then(|class| class.method(empty.expect("constructor")))
        .and_then(|class| class.method(hollow_balance.expect("method")))
        .expect("the hollow class");

    vec![ledger, hollow]
}

#[test]
fn an_object_reads_only_the_value_its_constructor_stored() {
    native::configure_owned_classes(
        SapiConfig::new(),
        &[],
        Vec::new(),
        classes(),
    )
    .expect("configure precedes the first start in this binary");
    Engine::start().expect("the engine starts with owned classes");

    let result = Engine::execute_cli(CliRequest::new().build_inline(
        r#"
        $fail = function (callable $call): string {
            try { $call(); return 'no error'; }
            catch (Throwable $e) { return $e::class . ': ' . $e->getMessage(); }
        };
        echo json_encode([
            (new Host\Ledger(40))->balance(),
            $fail(fn() => (new Host\Hollow())->balance()),
        ]);
        "#,
    ))
    .expect("the script runs");

    assert_eq!(
        serde_json::from_str::<serde_json::Value>(result.text().trim())
            .unwrap_or_else(|error| panic!(
                "no JSON ({error}): {}",
                result.text()
            )),
        serde_json::json!([
            40,
            "Error: The Host\\Hollow object has not been correctly initialized by its constructor",
        ])
    );
}
