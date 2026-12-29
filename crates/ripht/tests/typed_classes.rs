#![cfg(all(feature = "native", feature = "app"))]

use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht::{App, PhpClass, PhpException, PhpNamespace, PhpNativeError};

struct Quote {
    customer: String,
    lines: Vec<(String, i64)>,
    drops: Arc<AtomicUsize>,
}

impl Drop for Quote {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::SeqCst);
    }
}

fn quote(drops: &Arc<AtomicUsize>) -> Result<PhpClass<Quote>, PhpNativeError> {
    let php = PhpNamespace::new("Pine\\Pumps\\Native")?;
    let created = Arc::clone(drops);
    let counted = Arc::clone(drops);
    php.class::<Quote>("Quote")?
        .constructor(
            ["customer"],
            move |customer: &str| -> Result<Quote, PhpException> {
                if customer.is_empty() {
                    return Err(PhpException::argument_value(1, "must not be empty"));
                }
                Ok(Quote {
                    customer: customer.to_owned(),
                    lines: Vec::new(),
                    drops: Arc::clone(&created),
                })
            },
        )?
        .method(
            "add",
            ["part", "count"],
            |quote: &mut Quote, part: &str, count: i64| quote.lines.push((part.to_owned(), count)),
        )?
        .method("total", [], |quote: &Quote| {
            let parts = quote.lines.iter().map(|(_, count)| count).sum::<i64>();
            format!("{}: {parts} parts", quote.customer)
        })?
        .method(
            "count",
            ["part", "fallback"],
            |quote: &Quote, part: &str, fallback: Option<i64>| {
                quote
                    .lines
                    .iter()
                    .find(|(line, _)| line == part)
                    .map_or(fallback.unwrap_or_default(), |(_, count)| *count)
            },
        )?
        .default_null("count", ["fallback"])?
        .method("inspect", [], |_: &Quote| -> i64 {
            panic!("inspect panicked")
        })?
        .static_method("currency", [], || "USD")?
        .static_method("drops", [], move || counted.load(Ordering::SeqCst) as i64)
}

#[test]
fn objects_keep_their_rust_value_until_php_frees_them() -> Result<(), Box<dyn std::error::Error>> {
    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    fs::create_dir(project.path().join("public"))?;
    fs::write(
        project.path().join("public/index.php"),
        r#"<?php declare(strict_types=1);
        use Pine\Pumps\Native\{Quote, Units};

        if (isset($_GET['extends'])) {
            eval('class PumpQuote extends \Pine\Pumps\Native\Quote {}');
            echo 'unreachable';
            return;
        }
        if (isset($_GET['compare'])) {
            require 'compare.php';
            return;
        }
        $fail = function (callable $call): string {
            try { $call(); return 'no error'; }
            catch (Throwable $e) { return $e::class . ': ' . $e->getMessage(); }
        };
        $cedar = new Quote('Cedar Cable');
        $cedar->add('sump-pro', 2);
        $cedar->add('deep-well-400', 1);
        $maple = new Quote('Maple Metal');
        $maple->add('sump-pro', 5);

        $drops = [Quote::drops()];
        $spare = new Quote('Pine Pumps');
        unset($spare);
        $drops[] = Quote::drops();
        $spare = new Quote('Pine Pumps');
        $spare = null;
        $drops[] = Quote::drops();
        (function () { $scoped = new Quote('Pine Pumps'); })();
        $drops[] = Quote::drops();
        $GLOBALS['kept'] = new Quote('Ash Anchors');

        echo json_encode([
            'totals' => [$cedar->total(), $maple->total()],
            'counts' => [$cedar->count('sump-pro'), $cedar->count('gasket'), $cedar->count('gasket', 7)],
            'static' => [Quote::currency(), Units::label(3), Units::list(), Units::class()],
            'drops' => array_map(fn($count) => $count - $drops[0], $drops),
            'failures' => [
                $fail(fn() => new Quote('')),
                $fail(fn() => $cedar->__construct('Ash Anchors')),
                $fail(fn() => clone $cedar),
                $fail(fn() => serialize($cedar)),
                $fail(fn() => unserialize('O:23:"Pine\Pumps\Native\Quote":0:{}')),
                $fail(fn() => (new ReflectionClass(Quote::class))->newInstanceWithoutConstructor()),
                $fail(fn() => $cedar->label = 'rush'),
                $fail(fn() => $cedar->add('sump-pro')),
                $fail(fn() => $cedar->add('sump-pro', 'two')),
                $fail(fn() => $cedar->inspect()),
                $fail(fn() => new Units()),
            ],
            'after' => $cedar->total(),
            'failed_drops' => Quote::drops() - $drops[0],
        ]);"#,
    )?;
    let drops = Arc::new(AtomicUsize::new(0));
    let units = PhpNamespace::new("Pine\\Pumps\\Native")?
        .class::<()>("Units")?
        .static_method("label", ["count"], |count: i64| format!("{count} units"))?
        .static_method("list", [], || "listed")?
        .static_method("class", [], || "classed")?;
    let app = App::discover(project.path())?
        .class(quote(&drops)?)?
        .class(units)?;

    let response = app.get("/").send()?;
    let facts: serde_json::Value = serde_json::from_slice(response.body())
        .unwrap_or_else(|error| panic!("no JSON ({error}): {}", response.text()));
    let quote = "Pine\\Pumps\\Native\\Quote";
    assert_eq!(
        facts,
        serde_json::json!({
            "totals": ["Cedar Cable: 3 parts", "Maple Metal: 5 parts"],
            "counts": [2, 0, 7],
            "static": ["USD", "3 units", "listed", "classed"],
            "drops": [0, 1, 2, 3],
            "failures": [
                format!("ValueError: {quote}::__construct(): Argument #1 ($customer) must not be empty"),
                "Error: Cannot call constructor twice",
                format!("Error: Trying to clone an uncloneable object of class {quote}"),
                format!("Exception: Serialization of '{quote}' is not allowed"),
                format!("Exception: Unserialization of '{quote}' is not allowed"),
                format!("ReflectionException: Class {quote} is an internal class marked as final that cannot be instantiated without invoking its constructor"),
                format!("Error: Cannot create dynamic property {quote}::$label"),
                format!("ArgumentCountError: {quote}::add() expects exactly 2 arguments, 1 given"),
                format!("TypeError: {quote}::add(): Argument #2 ($count) must be of type int, string given"),
                "Error: native function panicked",
                "Error: Cannot instantiate abstract class Pine\\Pumps\\Native\\Units",
            ],
            "after": "Cedar Cable: 3 parts",
            "failed_drops": 3,
        })
    );
    // `$cedar`, `$maple` and `kept` are freed when the request ends.
    let after_first = drops.load(Ordering::SeqCst);
    assert_eq!(after_first, 6);

    assert_eq!(app.get("/").send()?.body(), response.body());
    assert_eq!(drops.load(Ordering::SeqCst), 2 * after_first);

    let extended = app.get("/?extends=1").send()?;
    assert!(
        !extended.text().contains("unreachable"),
        "{}",
        extended.text()
    );
    assert!(
        extended
            .errors()
            .any(|error| error.message.contains(&format!(
                "Class PumpQuote cannot extend final class {quote}"
            ))),
        "{:?}",
        extended.errors().collect::<Vec<_>>()
    );

    an_object_equals_only_itself(&app, &project.path().join("public"))
}

fn an_object_equals_only_itself(
    app: &App,
    public: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    fs::write(
        public.join("compare.php"),
        r#"<?php
        use Pine\Pumps\Native\Quote;

        $cedar = new Quote('Cedar Cable');
        $maple = new Quote('Cedar Cable');
        $kept = $cedar;
        $switched = 'no case';
        switch ($cedar) {
            case $maple: $switched = 'maple'; break;
            case $kept: $switched = 'cedar'; break;
        }
        $sorted = [$cedar, $maple];
        sort($sorted);

        echo json_encode([
            'itself' => [$cedar == $kept, $cedar <=> $kept, [$cedar] == [$kept]],
            'another' => [$cedar == $maple, $cedar <=> $maple, $maple <=> $cedar, [$cedar] == [$maple]],
            'another class' => [$cedar == new stdClass, new stdClass == $cedar],
            'array' => [in_array($maple, [$cedar]), array_search($maple, [$cedar, $maple]), count(array_unique([$cedar, $maple], SORT_REGULAR))],
            'switch' => $switched,
            'sort' => count($sorted),
            'no object' => [$cedar == true, $cedar == null, $cedar == 'Cedar Cable', 'Cedar Cable' == $cedar, @($cedar == 1), $cedar == []],
        ]);"#,
    )?;

    let response = app.get("/?compare=1").send()?;

    let facts: serde_json::Value = serde_json::from_slice(response.body())
        .unwrap_or_else(|error| panic!("no JSON ({error}): {}", response.text()));
    assert_eq!(
        facts,
        serde_json::json!({
            "itself": [true, 0, true],
            "another": [false, 1, 1, false],
            "another class": [false, false],
            "array": [false, 1, 2],
            "switch": "cedar",
            "sort": 2,
            "no object": [true, false, false, false, true, false],
        })
    );
    Ok(())
}

#[test]
fn classes_are_refused_when_built() -> Result<(), Box<dyn std::error::Error>> {
    let php = PhpNamespace::new("Pine\\Pumps\\Native")?;
    let drops = Arc::new(AtomicUsize::new(0));

    assert!(matches!(
        php.class::<()>("Int"),
        Err(PhpNativeError::InvalidClass(_))
    ));
    assert!(matches!(
        php.class::<()>("Pumps\\Quote"),
        Err(PhpNativeError::InvalidClass(_))
    ));
    for name in ["__get", "9lives", "Native\\total"] {
        assert!(
            matches!(
                php.class::<()>("Quote")?.static_method(name, [], || ()),
                Err(PhpNativeError::InvalidMethod(_))
            ),
            "{name}"
        );
    }
    assert!(matches!(
        quote(&drops)?.method("TOTAL", [], |_: &Quote| ()),
        Err(PhpNativeError::DuplicateMethod { method, .. }) if method == "TOTAL"
    ));
    assert!(matches!(
        quote(&drops)?.constructor([], || -> Result<Quote, PhpException> {
            Err(PhpException::error("unused"))
        }),
        Err(PhpNativeError::DuplicateMethod { method, .. }) if method == "__construct"
    ));
    assert!(matches!(
        php.class::<Quote>("Quote")?
            .method("add", ["part"], |_: &mut Quote, _: &str, _: i64| ()),
        Err(PhpNativeError::ParameterCountMismatch {
            names: 1,
            arguments: 2
        })
    ));
    assert!(matches!(
        php.class::<Quote>("Quote")?.default_null("total", ["part"]),
        Err(PhpNativeError::InvalidMethod(_))
    ));

    let project = tempfile::tempdir()?;
    fs::write(project.path().join("composer.json"), "{}")?;
    let app = App::discover(project.path())?;
    assert!(matches!(
        app.clone().class(
            php.class::<Quote>("Draft")?
                .method("total", [], |_: &Quote| ())?
        ),
        Err(PhpNativeError::MissingConstructor(_))
    ));
    assert!(matches!(
        app.class(quote(&drops)?)?.class(php.class::<()>("QUOTE")?),
        Err(PhpNativeError::DuplicateClass(_))
    ));
    Ok(())
}

#[test]
fn a_class_declares_its_php_stub() -> Result<(), Box<dyn std::error::Error>> {
    let drops = Arc::new(AtomicUsize::new(0));

    assert_eq!(
        quote(&drops)?.php_declaration(),
        "final class Quote
{
    public function __construct(string $customer) {}
    public function add(string $part, int $count): void {}
    public function total(): string {}
    public function count(string $part, ?int $fallback = null): int {}
    public function inspect(): int {}
    public static function currency(): string {}
    public static function drops(): int {}
}"
    );
    Ok(())
}
