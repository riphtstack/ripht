# Tutorial

This walk builds a small `hello` app under `hello-host/hello/`, runs it from Rust, tests it, serves it, and deploys it. Install Ripht first from the [Install section](../README.md#install).

## 0. Create the `hello` app and `hello-host` project

Save these four files under `hello-host/hello/`:

`hello/composer.json`:

```json
{
    "name": "acme/hello"
}
```

`hello/public/index.php`:

```php
<?php

declare(strict_types=1);

header('Content-Type: application/json');

$environment = getenv('APP_ENV');
if ($environment !== false) {
    header("X-App-Env: {$environment}");
}

function greet(string $name): string
{
    return json_encode(['hello' => $name], flags: JSON_THROW_ON_ERROR);
}

$name = $_GET['name'] ?? 'world';
if (isset($_GET['title']) && function_exists('slugify')) {
    $name = slugify($_GET['title']);
}

echo greet($name), "\n";
```

`hello/public/clock.php`:

```php
<?php

declare(strict_types=1);

header('Content-Type: text/event-stream');

for ($tick = 1; $tick <= 3; $tick++) {
    echo 'data: ', date('H:i:s'), "\n\n";
    flush();
    sleep(1);
}
```

`hello/bin/console`:

```php
<?php

declare(strict_types=1);

$input = file_get_contents('php://input');
if ($input === '') {
    $input = stream_get_contents(STDIN);
}
if ($input === false) {
    exit(1);
}

$greeting = 'Hello, ' . trim($input);
echo in_array('--loud', $argv, strict: true) ? strtoupper($greeting) : $greeting, "\n";
```

Now initialize the Rust project in `hello-host/`:

```sh
cd hello-host
cargo init --name hello-host
cargo add ripht --features serve,native-functions
ripht use 8.5
```

Put this in `src/main.rs` and run `cargo run` — it prints `200 {"hello":"Rust"}`:

```rust,no_run
fn main() -> ripht::Result<()> {
    let response = ripht::App::discover("hello")?.get("/hello?name=Rust").send()?;
    print!("{} {}", response.status(), response.text());
    Ok(())
}
```

Each stop below changes one thing and shows what you should see.

## 1. Test the app from Rust

PHP that runs in-process can be tested like any Rust code. Add `tests/hello.rs`:

```rust,no_run
#[test]
fn greets_by_name() -> ripht::Result<()> {
    let response = ripht::App::discover("hello")?.get("/hello?name=Rust").send()?;
    assert_eq!(response.status(), 200);
    assert_eq!(response.text(), "{\"hello\":\"Rust\"}\n");
    Ok(())
}
```

```sh
cargo test --test hello
```

```text
test result: ok. 1 passed; 0 failed
```

`App::discover("hello")` resolves against the directory `cargo test` runs in, the package root. PHP's engine allows one request at a time per process, so if several tests send requests, run them with `-- --test-threads=1`.

## 2. Run the console script

`App::discover` also found `hello/bin/console`. Replace `src/main.rs` with:

```rust,no_run
fn main() -> ripht::Result<()> {
    let output = ripht::App::discover("hello")?.command(["--loud"]).input("Rust\n").output()?;
    print!("{}", output.text());
    println!("exit status {}", output.exit_status());
    Ok(())
}
```

Run `cargo run`:

```text
HELLO, RUST
exit status 0
```

`input` fills `php://input`, which the script reads first. The same script also reads STDIN, which is how it works under a real `php` in [Ripht as your php](php-command.md).

## 3. Serve it

Replace `src/main.rs` with:

```rust,no_run
fn main() -> ripht::Result<()> {
    ripht::App::discover("hello")?
        .serve("127.0.0.1:8747")
        .workers(4)
        .run()
}
```

Run `cargo run`, and from a second terminal:

```sh
curl 'http://127.0.0.1:8747/hello?name=Rust'
curl -N http://127.0.0.1:8747/clock.php
```

```text
{"hello":"Rust"}
data: 13:10:48
data: 13:10:49
data: 13:10:50
```

Run `ps` in another terminal and you'll see six `hello-host` processes on macOS and Linux: the one you started, which listens, one it runs from the same executable to start PHP, and the four PHP workers forked from that one. Ctrl-C in the first terminal stops them all.

## 4. Deploy it

Build the same server for release with PHP 8.4, and stage what the server needs:

```sh
ripht use 8.4
cargo build --release
mkdir deploy && cp target/release/hello-host deploy/ && cp -R hello deploy/
cd deploy && ./hello-host
```

Then `curl 'http://127.0.0.1:8747/hello?name=Rust'` answers `{"hello":"Rust"}` again. The `deploy/` directory runs on another machine of the same platform with no PHP installed there. [Shipping](shipping.md) covers what changes for a real server and how to build PHP with your own extensions.

## Where next

- [Migrating from nginx and PHP-FPM](migrating-from-nginx-fpm.md) if you're moving an existing app.
- [Serving](serving.md) to tune workers, the queue and timeouts.
- [Extending the server](extending.md) to put Rust routes and jobs beside your PHP.
