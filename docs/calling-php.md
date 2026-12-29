# Calling PHP from Rust

Your Rust code can send the PHP app a request and read its response in the same process. Use it to test the app from `cargo test`, run its console commands from a Rust tool, or call PHP from a Rust service.

## Send a request

Point Ripht at your app and send it a request, the way a browser would. `App::discover` finds the Composer project at or above a path. Its `get`, `post` and `request(method, uri)` build a request to the app's front controller, `public/index.php` (to use another from `ripht.toml`, call `.load_config()?` first):

```rust,no_run
fn main() -> ripht::Result<()> {
    let app = ripht::App::discover("hello")?;
    let response = app
        .get("/hello?name=Rust")
        .header("Accept", "application/json")
        .cookie("session", "abc123")
        .env("APP_ENV", "preview")
        .send()?;
    println!("{} {:?}", response.status(), response.header("X-App-Env"));
    print!("{}", response.text());
    Ok(())
}
```

```text
200 Some("preview")
{"hello":"Rust"}
```

A request also takes `.body()`, `.content_type()`, `.ini(name, value)` for one PHP setting, `.server_name()` and `.https(true)`. On the response, `status()`, `text()`, `body()`, `headers()` and `header(name)` read what PHP sent, and `into_http_response()` turns it into an `http::Response<Vec<u8>>`. `into_http_response()` leaves out any header that HTTP does not allow, while `headers()` lists every header PHP sent. An in-process web request changes the process's working directory to the script's while the script runs, and changes it back before shutdown functions and destructors run; after an in-process console command, any `chdir()` the script made stays in effect, as with `php`.

## PHP errors come back as values

A PHP error doesn't end your program. It's part of the response:

```rust,no_run
fn main() -> ripht::Result<()> {
    let response = ripht::App::discover("hello")?.get("/hello?name[]=Rust").send()?;
    println!("status {}, errors {}", response.status(), response.has_errors());
    for error in response.errors() {
        println!("{}", error.message.lines().next().unwrap_or_default());
    }
    Ok(())
}
```

```text
status 500, errors true
PHP Fatal error:  Uncaught TypeError: greet(): Argument #1 ($name) must be of type string, array given, called in …
```

`name[]=Rust` makes `$_GET['name']` an array, and `greet()` declares a string. The status is `500`, and the fatal error is in `errors()`. An uncaught fatal changes an unsent `200` to `500` with `display_errors` on or off. If PHP has already sent headers, or the script set another status, that status stays. In a test, `response.has_errors()` catches errors, and `response.messages().any(|message| message.is_warning_or_worse())` catches warnings too.

## Run a console script

Your app's console commands run the same way, with arguments and input you pass from Rust. `App::discover` records the app's console script: `artisan`, `bin/console`, `console` or `bin/app`, the first one it finds. `command` runs it with arguments:

```rust,no_run
fn main() -> ripht::Result<()> {
    let output = ripht::App::discover("hello")?.command(["--loud"]).input("Rust\n").output()?;
    print!("{}", output.text());
    println!("exit status {}", output.exit_status());
    Ok(())
}
```

```text
HELLO, RUST
exit status 0
```

`input` fills `php://input`. It doesn't feed the script's `STDIN`, which is why `hello/bin/console` reads `php://input` first. `exit_status()` is what the script passed to `exit()`, or 255 after a fatal error.

## One request at a time

A process runs one PHP request at a time ([why](how-it-works.md#one-request-per-process-by-design)). If a second thread calls in while PHP is busy, it gets `ripht::Error::ConcurrentEntry`. For requests in parallel, [serve the app](serving.md): each worker is its own process.

## Streaming output and deadlines

For long-running PHP you can read output as it arrives and stop a request that runs too long. `send()` buffers the whole response. To receive output as PHP writes it, drop to `ripht::Engine::execute_streaming`, or implement `ResponseSink` to stream headers and body into your own transport. `ExecutionOptions` sets a deadline and a cancel handle for one request; PHP checks them when it writes output, so a loop that never writes runs past the deadline. The [`response_sink` example](https://github.com/riphtstack/ripht/blob/main/crates/ripht/examples/response_sink.rs) shows both.

## Related

- [Composer in your own program](php-command.md#composer-in-your-own-program) to install packages and run Composer scripts on the PHP your program carries.
- [Rust functions in PHP](rust-functions.md) to call back from PHP into your Rust code.
- [Seeing what PHP did](observing.md) for the call tree of a request.
