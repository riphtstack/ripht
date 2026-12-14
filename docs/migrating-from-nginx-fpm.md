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
| `request_terminate_timeout = 30s` | `.request_timeout(Duration::from_secs(30))`, the default ([what the client gets](serving.md#what-each-setting-does)) |
| `listen.backlog` | `.queue(n)`, default 64; a full queue answers `503` |
| `php.ini` | a `php.ini` that `PHPRC` points at, set through the app's environment variables ([Your php.ini](serving.md#your-phpini)) |
| `php_admin_value` | `[php.ini]` in `ripht.toml`, or `App::php_ini`; both win over the `php.ini` file ([Configuration](configuration.md)) |
| `env[APP_ENV] = production` | `App::env_vars` with layered `EnvVars` ([Configuration](configuration.md)) |
| `systemctl reload php-fpm` | restart the executable; `SIGTERM` drains requests in flight |
| `pm.status_path`, slowlog | the server's event stream and call traces ([Seeing what PHP did](observing.md)) |

## What stays the same

Each request starts with fresh PHP state, as under FPM: statics, globals and constants don't carry over, and OPcache keeps compiled scripts cached in each worker. Session cookies, multipart uploads in `$_FILES`, `header()` and `fastcgi_finish_request()` work through PHP's own handling. Your `php.ini` decides whether errors show in responses and where they're logged ([Your php.ini](serving.md#your-phpini)).

## What changes

- **The workers are copies of your binary.** The server starts them by running your executable again, so code before `run()` runs in every worker, and stdout belongs to the server. Log to stderr.
- **Your Rust is in the request path when you want it.** Rust functions PHP calls and Rust routes beside PHP live in the same binary ([Rust functions in PHP](rust-functions.md), [Extending the server](extending.md)).
- **PHP comes with the executable.** The server machine doesn't need PHP installed; the build you selected with `ripht use` is linked in ([Shipping](shipping.md)).

## On a public server

Ripht's listener speaks HTTP/1.1 without TLS. In production, keep a TLS-terminating proxy in front of it, such as Caddy, nginx or your load balancer, for HTTPS and HTTP/2. PHP then sees the proxy as the client: `REMOTE_ADDR` is the proxy's address and `HTTPS` is off, so take the original client and scheme from `X-Forwarded-For` and `X-Forwarded-Proto` through your framework's trusted-proxy setting. Have the proxy set those headers itself, replacing any the client sent, and let only the proxy reach Ripht's port:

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

Copy the executable and the app directory together: `public/` with `index.php`, your source, and `vendor/` after `composer install --no-dev`. [Shipping](shipping.md) has the steps.
