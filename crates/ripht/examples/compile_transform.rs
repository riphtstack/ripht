//! Turn on strict types in an app's own PHP files and refuse `eval` as PHP
//! compiles them, without changing a file on disk. Exits non-zero when a claim
//! fails.
//!
//! Run from the workspace root with `RIPHT_PHP_SAPI_PREFIX` set:
//! `cargo run -p ripht --features transform --example compile_transform`

use std::error::Error;
use std::ffi::OsStr;
use std::path::Path;

use ripht::{App, Edit, Rejection, SourceFile, Transform};

struct StrictTypes;

impl Transform for StrictTypes {
    fn name(&self) -> &str {
        "strict-types"
    }

    fn cache_key(&self) -> String {
        "1".into()
    }

    fn transform(&self, file: &SourceFile<'_>) -> Result<Vec<Edit>, Rejection> {
        // Packages keep the typing they were written for.
        let package = file.path().iter().any(|part| part == OsStr::new("vendor"));
        let declared = file
            .source()
            .windows(12)
            .any(|bytes| bytes == b"strict_types");

        if package || declared || !file.source().starts_with(b"<?php") {
            return Ok(Vec::new());
        }

        // On the opening line, so that every line keeps its number.
        Ok(vec![Edit::replace(5..5, " declare(strict_types=1);")])
    }
}

struct NoEval;

impl Transform for NoEval {
    fn name(&self) -> &str {
        "no-eval"
    }

    fn cache_key(&self) -> String {
        "1".into()
    }

    fn transform(&self, file: &SourceFile<'_>) -> Result<Vec<Edit>, Rejection> {
        // A byte search also finds `eval(` in comments and strings; a PHP parser does not.
        let found = file.source().windows(5).position(|bytes| bytes == b"eval(");

        match found {
            Some(offset) => Err(Rejection::at(file.line_of(offset), "eval() is not allowed")),
            None => Ok(Vec::new()),
        }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/php/compile_transform");
    let app = App::discover(root)?
        .transform(StrictTypes)
        .transform(NoEval);

    let result = app.get("/").send()?;
    print!("{}", result.text());
    assert_eq!(result.status(), 200, "{}", result.text());
    // Without the transforms, `plankWeight('12')` returns `48 kg` and the
    // plugin runs whatever formula the request sends.
    assert_eq!(
        result.text(),
        "1,250.50\nTypeError on line 13\ndiscount.php:3 no-eval: eval() is not allowed\n"
    );

    Ok(())
}
