//! Register a PHP class whose objects each hold a Rust value, use two objects
//! from a request, and count the values Rust dropped when PHP freed them.
//! Exits non-zero when a claim fails.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht --features native --example php_classes`

use std::error::Error;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

use ripht::{App, PhpNamespace};

static DROPPED: AtomicUsize = AtomicUsize::new(0);

struct Quote {
    customer: String,
    lines: Vec<(String, i64)>,
}

impl Drop for Quote {
    fn drop(&mut self) {
        DROPPED.fetch_add(1, Ordering::SeqCst);
    }
}

fn price_cents(part: &str) -> i64 {
    match part {
        "sump-pro" => 38_900,
        "deep-well-400" => 107_100,
        _ => 0,
    }
}

fn format_total(quote: &Quote) -> String {
    let cents = quote
        .lines
        .iter()
        .map(|(part, count)| price_cents(part) * count)
        .sum::<i64>();
    format!("{}: {}.{:02}", quote.customer, cents / 100, cents % 100)
}

fn main() -> Result<(), Box<dyn Error>> {
    let php = PhpNamespace::new("Pine\\Pumps\\Native")?;
    let quote = php
        .class::<Quote>("Quote")?
        .constructor(["customer"], |customer: &str| Quote {
            customer: customer.to_owned(),
            lines: Vec::new(),
        })?
        .method(
            "add",
            ["part", "count"],
            |quote: &mut Quote, part: &str, count: i64| quote.lines.push((part.to_owned(), count)),
        )?
        .method("total", [], format_total)?
        .static_method("currency", [], || "USD")?;
    println!("{}", quote.php_declaration());

    let app = App::discover(Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/php/classes"))?
        .classes([quote])?;

    let result = app.get("/").send()?;
    print!("{}", result.text());
    assert_eq!(result.status(), 200, "{}", result.text());
    assert_eq!(
        result.text(),
        "Cedar Cable: 1849.00 USD\nMaple Metal: 389.00 USD\n"
    );
    // PHP freed both objects when the request ended, and Rust dropped each value once.
    let dropped = DROPPED.load(Ordering::SeqCst);
    println!("{dropped} quotes dropped");
    assert_eq!(dropped, 2);

    Ok(())
}
