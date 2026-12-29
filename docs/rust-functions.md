# Rust functions in PHP

Giving PHP a function written in Rust usually means building a PHP extension. With Ripht you register a closure on the `App`, and PHP calls it like any function, with PHP's own type checks. This needs the `native` feature.

## Register a closure

Here PHP gets a `slugify` function written in Rust:

```rust,no_run
use ripht::{App, PhpFunction, PhpException};

fn main() -> ripht::Result<()> {
    let slugify = PhpFunction::new("slugify", ["text"], |text: &str| {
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

`PhpFunction::new` takes the PHP name, the parameter names, and the closure. The closure's parameter and return types become the PHP signature: here `slugify(string $text): string`.

## Types

| Rust parameter | PHP parameter |
|---|---|
| `bool`, `i64`, `f64` | `bool`, `int`, `float` |
| `&str`, `String` | `string`, read as UTF-8, borrowed or copied |
| `Option<T>` | a nullable `T` |
| `PhpValue` | `mixed` |

A closure returns `bool`, `i64`, `f64`, `String`, `&'static str`, `PhpValue` or `()`, or a `Result` of one of them with `PhpException`. `PhpValue::assoc` builds an associative array and `PhpValue::List` a list. `PhpFunction::default_null` gives a nullable parameter a `null` default.

PHP checks arguments under the calling file's `strict_types`: in the `hello` app, which declares it, passing an array to `slugify` is a `TypeError` before your closure runs.

## Throwing PHP exceptions

Return `Err(PhpException::…)` to throw. `argument_value(n, message)` throws a `ValueError` about argument `n`, as above. `argument_type`, `type_error`, `value_error` and `error` throw the PHP classes their names say, and `of_class` throws any exception class by name. `with_code` sets the code.

If your closure panics, PHP sees an `Error` with the message `native function panicked`, and the next request runs normally.

## Classes

A class works the same way, and each of its objects holds one Rust value. The constructor creates the value; a method gets it as `&T` to read it or `&mut T` to change it:

```rust,no_run
use ripht::{App, PhpNamespace};

struct Quote {
    customer: String,
    parts: i64,
}

fn main() -> ripht::Result<()> {
    let php = PhpNamespace::new("Pine\\Pumps\\Native")?;
    let quote = php
        .class::<Quote>("Quote")?
        .constructor(["customer"], |customer: &str| Quote {
            customer: customer.to_owned(),
            parts: 0,
        })?
        .method("add", ["count"], |quote: &mut Quote, count: i64| quote.parts += count)?
        .method("total", [], |quote: &Quote| format!("{}: {} parts", quote.customer, quote.parts))?
        .static_method("currency", [], || "USD")?;
    App::discover("hello")?.class(quote)?.serve("127.0.0.1:8747").run()
}
```

PHP uses it like any class. Save this as `hello/public/quote.php`:

```php
<?php

use Pine\Pumps\Native\Quote;

$quote = new Quote('Cedar Cable');
$quote->add(2);
echo $quote->total(), ' ', Quote::currency(), "\n";
```

```sh
curl http://127.0.0.1:8747/quote.php
```

```text
Cedar Cable: 2 parts USD
```

Rust drops the value when PHP frees the object, at the end of the request at the latest. Arguments, return values, exceptions and panics work as they do for functions.

- The class is final, and PHP refuses to clone or serialize its objects or give them properties.
- An object equals only itself: `==` is false for two different objects, even when their Rust values are equal.
- A constructor that returns `Err` throws, and no object is made. Calling `__construct` again on an object throws `Error`.
- A class with only static methods needs no constructor, and PHP refuses `new` for it.
- `default_null` takes the method name first, `__construct` for the constructor.
- `php_declaration` prints the class's PHP stub.

## Registration and workers

Register every function and class before PHP first runs in the process: before the first `send()`, `output()` or `run()`. On a served app, `run()` registers them in every worker, because the workers start from another run of the same `main`, which builds the same `App`. With Tokio and `start()`, call `ripht::worker::dispatch_with(&app)` in synchronous `main` first, as [Serving](serving.md#inside-a-tokio-program) shows.

## Lower level

Code that needs PHP's own registration structures can use `ripht::advanced::execution::native`. It registers functions from static tables, final classes whose public static methods are Rust (`Registrations::classes` and `Registrations::configure`), and classes of owned closures (`OwnedClass`). The [`native_function` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht-php-sapi/examples/native_function.rs) shows that layer.

## Related

- [Extending the server](extending.md) for Rust jobs PHP calls on a thread pool, and byte channels between PHP and Rust.
