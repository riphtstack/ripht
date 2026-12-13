# Rust functions in PHP

Giving PHP a function written in Rust usually means building a PHP extension. With Ripht you register a closure on the `App`, and PHP calls it like any function, with PHP's own type checks. This needs the `native-functions` feature.

## Register a closure

Here PHP gets a `slugify` function written in Rust:

```rust,no_run
use ripht::{App, NativeFunction, PhpException};

fn main() -> ripht::Result<()> {
    let slugify = NativeFunction::new("slugify", ["text"], |text: &str| {
        if text.trim().is_empty() {
            return Err(PhpException::argument_value(1, "must not be empty"));
        }
        Ok(text.split_whitespace().collect::<Vec<_>>().join("-").to_lowercase())
    })?;
    let app = App::discover("hello")?.function(slugify)?;
    let response = app.get("/hello?title=").send()?;
    for error in response.errors() {
        println!("{}", error.message.lines().next().unwrap_or_default());
    }
    Ok(())
}
```

```text
PHP Fatal error:  Uncaught ValueError: slugify(): Argument #1 ($text) must not be empty in …
```

`NativeFunction::new` takes the PHP name, the parameter names, and the closure. The closure's parameter and return types become the PHP signature: here `slugify(string $text): string`.

## Types

| Rust parameter | PHP parameter |
|---|---|
| `bool`, `i64`, `f64` | `bool`, `int`, `float` |
| `&str`, `String` | `string`, read as UTF-8, borrowed or copied |
| `Option<T>` | a nullable `T` |
| `PhpValue` | `mixed` |

A closure returns `bool`, `i64`, `f64`, `String`, `PhpValue` or `()`, or a `Result` of one of them with `PhpException`. `PhpValue::assoc` builds an associative array and `PhpValue::List` a list. `NativeFunction::default_null` gives a nullable parameter a `null` default.

PHP checks arguments under the calling file's `strict_types`: in the `hello` app, which declares it, passing an array to `slugify` is a `TypeError` before your closure runs.

## Throwing PHP exceptions

Return `Err(PhpException::…)` to throw. `argument_value(n, message)` throws a `ValueError` about argument `n`, as above. `argument_type`, `type_error`, `value_error` and `error` throw the PHP classes their names say, and `of_class` throws any exception class by name. `with_code` sets the code.

If your closure panics, PHP sees an `Error` with the message `native function panicked`, and the next request runs normally.

## Registration and workers

Register every function before PHP first runs in the process: before the first `send()`, `output()` or `run()`. On a served app, `run()` registers them in every worker, because each worker runs the same `main` and builds the same `App`. With Tokio and `start()`, call `ripht::worker::dispatch_with(&app)` in synchronous `main` first, as [Serving](serving.md#inside-a-tokio-program) shows.

## Lower level

For static PHP classes, or functions declared in tables, `ripht::advanced::execution::native` registers functions from static tables and final classes whose public static methods are Rust (`configure_classes`), for code that needs PHP's own registration structures. The [`native_bridge` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/native_bridge.rs) shows that layer.

## Related

- [Extending the server](extending.md) for Rust jobs PHP calls on a thread pool, and byte channels between PHP and Rust.
