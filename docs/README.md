# Ripht guides

Every guide uses the `hello` app from the [Tutorial](tutorial.md). Pick the page for what you're doing.

## Start here

- [Tutorial](tutorial.md): test the app from Rust, run its console script, serve it and deploy it, one checked step at a time.
- [Migrating from nginx and PHP-FPM](migrating-from-nginx-fpm.md): what each piece of an nginx and PHP-FPM setup becomes, and what you can delete.

## Run PHP from Rust

- [Calling PHP from Rust](calling-php.md): requests, responses, PHP errors as values, console scripts, streaming output.
- [Rust functions in PHP](rust-functions.md): the argument and return types, throwing PHP exceptions, panics.
- [Composer in your own program](php-command.md#composer-in-your-own-program): install packages and run Composer scripts on the PHP your program carries.
- [Seeing what PHP did](observing.md): call trees with timings, tracing a sample on part of the pool, argument and return types, server events, access logs.

## Run a server

- [Serving](serving.md): workers, the queue, timeouts, recycling, static files, server-sent events, your own listener and TLS, reloading workers, shutdown.
- [Extending the server](extending.md): Rust routes beside and in front of PHP, PHP inside another server, Rust jobs PHP calls, byte channels, host calls.
- [Configuration](configuration.md): `ripht.toml`, `RIPHT_*` variables and the environment PHP sees.
- [Shipping](shipping.md): the release binary, what to deploy, PHP versions and custom PHP builds.

## Tools and internals

- [Ripht as your `php`](php-command.md): the `php` command, the development server, Composer, tracing a script.
- [Reading PHP source](reading-source.md): declarations and references from Rust, with no PHP build.
- [How Ripht works](how-it-works.md): the embedded engine, worker processes, safety, and the full crate map.
- [Limits](limits.md): what Ripht doesn't do yet, and what to use meanwhile.

Process events and raw terminal input have their own crate documentation: [`ripht-host`'s process events](https://github.com/riphtstack/ripht/blob/main/crates/ripht-host/src/process/events.rs) and [`ripht-terminal`](https://github.com/riphtstack/ripht/tree/main/crates/ripht-terminal).
