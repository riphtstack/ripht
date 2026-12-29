# Migrating from nginx and PHP-FPM

A typical PHP deployment is two programs, their configs and a socket: nginx for HTTP and static files, PHP-FPM for a pool of PHP processes, and the FastCGI socket between them. With Ripht it's one executable you build, plus your app's files. This page maps each piece you run today to what replaces it, and names what stays.

## What each piece becomes

| nginx / PHP-FPM | Ripht |
|---|---|
| `listen 8747;` | `app.serve("127.0.0.1:8747")` |
| `root /srv/app/public;` with `try_files $uri /index.php?$query_string;` | the app's `public/` directory and `public/index.php`, discovered from `composer.json`; `[app] public` and `front_controller` in `ripht.toml` change them, read by `ripht serve` or by `App::load_config()` |
| `location ~ \.php$ { fastcgi_pass … }` | any `.php` file under `public/` runs as PHP; keep uploads outside `public/` |
| `gzip_static on;` and friends | `.br`, `.gz` and `.zst` siblings of static files are sent when the client accepts them |
| `pm = static`, `pm.max_children = 4` | `.workers(4)`: a fixed pool of worker processes |
| `pm.max_requests = 500` | `.max_requests(500)`, the default |
| `request_terminate_timeout = 30s` | `.request_timeout(Duration::from_secs(30))`, the default, or `[serve] request_timeout` in `ripht.toml` ([what the client gets](serving.md#what-each-setting-does)) |
| `listen.backlog` | `.queue(n)`, default 64; a request that finds it full gets `503` |
| `client_max_body_size` | `.request_body_limit(n)`, 128 MiB by default and at most; `.request_body_budget(n)` limits what all uploads take together |
| `client_body_timeout` | `.request_body_timeout(d)`, 60 s by default |
| `keepalive_timeout 75s`, `client_header_timeout` | `.connection_idle_timeout(d)`, 75 s by default |
| `send_timeout 60s` | `.write_timeout(d)`, 60 s by default |
| `worker_connections` | `.max_connections(n)`, by default 1,024 plus one for each held stream the server allows |
| `worker_rlimit_nofile` | raised for you up to the hard limit; PHP workers keep the original |
| `worker_shutdown_timeout` | 10 s after `SIGTERM` |
| `set_real_ip_from` / `real_ip_recursive on` | `.trusted_proxies(p)`, or `[serve.trusted_proxies]` in `ripht.toml` ([Configuration](configuration.md#riphttoml)) |
| `php.ini` | a `php.ini` that `PHPRC` points at, set through the app's environment variables ([Your php.ini](serving.md#your-phpini)) |
| `php_admin_value` | `[php.ini]` in `ripht.toml`, or `App::php_ini`; both win over the `php.ini` file ([Configuration](configuration.md)) |
| `env[APP_ENV] = production` | `App::env_vars` with layered `EnvVars` ([Configuration](configuration.md)) |
| `systemctl reload php-fpm` | `kill -HUP` the executable: workers are replaced one at a time with fresh PHP ([Reloading workers](serving.md#reloading-workers)) |
| `pm.status_path`, slowlog | the server's event stream and call traces ([Seeing what PHP did](observing.md)) |

## What stays the same

Each request starts with fresh PHP state, as under FPM: statics, globals and constants don't carry over, and OPcache keeps compiled scripts cached in one cache the workers share (one per worker under `ProcessModel::Exec` on macOS and Linux). Session cookies, multipart uploads in `$_FILES`, `header()` and `fastcgi_finish_request()` work through PHP's own handling. A script runs in its own directory; its shutdown functions and destructors run in the worker's. Header bytes reach PHP and the client unchanged, and repeated request headers are joined, `Cookie` with `"; "` and others with `", "`. `PHP_AUTH_USER`, `PHP_AUTH_PW` and `PHP_AUTH_DIGEST` come from `Authorization`. Your `php.ini` decides whether errors show in responses and where they're logged ([Your php.ini](serving.md#your-phpini)).

When the client of a streamed response (`Content-Type: text/event-stream`) disconnects, the script stops at its next output that leaves PHP's output buffer or its next `flush()`, as under FPM: `connection_aborted()` reports 1, shutdown functions and destructors run, and with `ignore_user_abort(true)` the script runs to its end with its output discarded. Any other response is sent whole when the script ends or calls `fastcgi_finish_request()`, so the script runs to its end. It keeps its worker until it ends or reaches the request timeout, so one client that opens and closes many slow requests can hold every worker. Four cases differ from FPM:

- A page that is not an event stream runs to its end after its client left, even when it prints more than 8 KiB or calls `flush()`; FPM stops it there.
- In an event stream, FPM notices a gone client only when it writes out its 8 KiB FastCGI buffer or on `flush()`, so a `fastcgi_finish_request()` that drains a few buffered bytes stops the script under Ripht and not under FPM.
- In an event stream, with the client gone before `fastcgi_finish_request()`, a call that doesn't stop the script (nothing left to send, or `ignore_user_abort(true)`) returns false; FPM's returns true.
- Once `fastcgi_finish_request()` has returned true, later output is discarded and never stops the script. Under FPM, output after it stops the script once it fills the 8 KiB buffer or calls `flush()`, whether or not the client is still there, because FPM has closed its connection to nginx; `ignore_user_abort(true)` prevents that.

## What changes

- **The workers are copies of your binary.** The server runs your executable again and forks the workers from it, so code before `run()` runs there too, and stdout belongs to the server. Log to stderr.
- **Your Rust is in the request path when you want it.** Rust functions PHP calls and Rust routes beside PHP live in the same binary ([Rust functions in PHP](rust-functions.md), [Extending the server](extending.md)).
- **The server belongs to its terminal.** Closing the terminal drains and stops it, so run it from a service manager.
- **PHP comes with the executable.** The server machine doesn't need PHP installed; the build you selected with `ripht use` is linked in ([Shipping](shipping.md)).

## On a public server

Ripht's listener speaks HTTP/1.1, and HTTP/2 to a client that opens with it, without TLS. In production, keep a TLS-terminating proxy in front of it, such as Caddy, nginx or your load balancer, or give the server an `Acceptor` that terminates TLS itself ([Your own listener](serving.md#your-own-listener)). Behind a proxy, PHP sees the proxy as the client until you name it in `[serve.trusted_proxies]` or `.trusted_proxies(p)`; then `REMOTE_ADDR`, `HTTPS`, `HTTP_HOST` and `SERVER_PORT` describe the original client. If you name `X-Forwarded-Port`, name `X-Forwarded-Proto` too: `HTTP_HOST` leaves out port 443 only when PHP sees HTTPS. Name only the proxy's own addresses and only headers it sets itself, and let only the proxy reach Ripht's port:

```text
browser -> HTTPS -> proxy (TLS, HTTP/2) -> HTTP -> hello-host :8747 -> 4 PHP workers
```

On your own machine, the executable alone is the whole stack:

```text
curl -> HTTP -> hello-host :8747 -> 4 PHP workers
```

## After migrating, you no longer run

- PHP-FPM and its pool config
- the FastCGI socket and `fastcgi_params`
- an nginx `location` block per PHP entry point
- a PHP install on the server

## Deploying the app

Copy the executable and the app directory together: `public/` with `index.php`, your source, and `vendor/` after `ripht composer install --no-dev`. [Shipping](shipping.md) has the steps.
