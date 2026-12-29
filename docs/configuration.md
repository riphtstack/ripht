# Configuration

Two kinds of settings meet in a Ripht app. `ripht.toml` is Ripht's own: where the app's public files are, which PHP build to link, how to serve. Environment variables are what your PHP reads with `getenv()`. Both can say where each value came from.

## `ripht.toml`

| Key | Default | What it sets |
|---|---|---|
| `[app] public` | first of `public`, `web`, `htdocs`, `www` containing `index.php` (otherwise `public`) | the directory requests are served from |
| `[app] front_controller` | `<public>/index.php` | the script that handles requests for paths that are not files |
| `[php] build` | none | the PHP build `ripht use` selected (`"builtin"` is reserved for the PHP built into the executable and cannot be set in `[php] build`) |
| `[build] store` | `$RIPHT_HOME/builds` | where the project keeps PHP builds. On Windows, it holds the builds `ripht use` installs for Cargo; `ripht setup --from`, `ripht serve`, `ripht doctor` and `ripht ext` keep theirs in `<RIPHT_HOME>\runtimes`, which only `RIPHT_HOME` moves |
| `[serve] address` | `127.0.0.1:8747` | the address `ripht serve` listens on (accepts an IP address or `localhost` with a port; other hostnames are refused) |
| `[serve] workers` | 1 | the worker count when the program doesn't set one |
| `[serve] request_timeout` | `30s` | how long a PHP request may take, including time waiting for a worker. One that takes longer is ended and its worker replaced; the client gets `504` if PHP has not sent a response yet |
| `[serve] connection_idle_timeout` | `75s` | how long a client connection may stay open without an active request |
| `[serve] write_timeout` | `60s` | how long a client may read no response bytes before its connection is closed |
| `[serve] max_connections` | 1024, plus one for each held stream the server allows | the client connections open at once. A number set here is exact |
| `[serve] request_body_limit` | `128M` | the largest request body, `128M` at most. A larger body gets `413` |
| `[serve] request_body_budget` | four times the limit | the bytes all request bodies share; one that needs more gets `503`. A budget below the limit counts as the limit |
| `[serve] request_body_timeout` | `60s` | how long a request body may send nothing before it gets `408` |
| `[serve] response_buffer_limit` | `128M` | the largest buffered response, `128M` at most. The client of a larger one gets `502` |
| `[serve] response_buffer_budget` | four times the limit | the bytes all buffered responses share; the client of one that needs more gets `503`. A budget below the limit counts as the limit |
| `[serve.trusted_proxies] networks`, `headers` | none | the reverse proxies in front of the server and the headers they set. PHP sees the client those headers name. Set both |
| `[serve.trace] include`, `exclude` | none | trace patterns for a served app |
| `[php.ini]` | none | INI directives PHP starts with, such as `memory_limit = "512M"` |

A duration is a string with `ms`, `s`, `m` or `h`. A size is a number of bytes, or a string with `K`, `M` or `G`. For a server behind a proxy on the network `10.0.0.0/8`:

```toml
[serve]
workers = 4
write_timeout = "30s"
request_body_limit = "64M"

[serve.trusted_proxies]
networks = ["10.0.0.0/8"]
headers = ["X-Forwarded-For", "X-Forwarded-Proto"]
```

`headers` takes `X-Forwarded-For`, `X-Forwarded-Host`, `X-Forwarded-Proto` and `X-Forwarded-Port`. Name only the proxy's own addresses and only headers it sets itself ([On a public server](migrating-from-nginx-fpm.md#on-a-public-server)). [Serving](serving.md#what-each-setting-does) says what each limit does.

Every key but `[php.ini]` has a `RIPHT_*` variable named after its section and key: `RIPHT_SERVE_MAX_CONNECTIONS` sets `[serve] max_connections`. A variable for a list takes a JSON array: `RIPHT_SERVE_TRUSTED_PROXIES_NETWORKS='["10.0.0.0/8"]'`. `RIPHT_PHP_BUILD` overrides `[php] build` when the `ripht` command picks a PHP build. The flags of `ripht serve` have the names of the `[serve]` keys, such as `--max-connections`; `--trusted-proxy` and `--trusted-proxy-header` take one network or header each, so repeat them for more. A flag wins over a variable, and a variable over `ripht.toml`. An unknown key in `ripht.toml` is an error.

`[php.ini]` values are strings, so write `memory_limit = "512M"`, not a bare number; a dotted directive works unquoted, as in `opcache.enable = "1"`. The entries apply before PHP starts, so `opcache.*`, `disable_functions` and other startup-only directives take effect, and they win over any `php.ini`, `PHPRC` or `PHP_INI_SCAN_DIR`. `ripht serve -d NAME=VALUE` sets one over `[php.ini]`, and in a Rust program `App::php_ini(name, value)` does the same. A directive PHP does not know, or a value it cannot read, stops startup with an error that names the directive and where it was set. The error for an invalid name, such as one with `=`, or for a value with a line break names only the directive. An unreadable setting stops startup before `opcache.preload` runs. An `extension` or `zend_extension` that PHP can't load doesn't stop the server; PHP prints the reason on stderr. PHP reads each value as it reads a line of `php.ini`, so put a path that holds `~`, `(` or `&` in single quotes of its own: `error_log = "'C:/Logs~1/php.log'"`. `ripht serve -d` adds the quotes as `php -d` does, unless the value starts with a letter, a digit or a quote. `ripht run` and `php` never read `[php.ini]`, so they keep behaving exactly like PHP's own command.

The `ripht serve` command reads all of this. A Rust program reads it only when it calls `App::load_config()`; the app server then uses the public directory and the front controller, and each `[serve]` setting whose method the program doesn't call: `.workers()`, `.write_timeout()`, `.trusted_proxies()` and so on, and `App::trace` for `[serve.trace]`. The address stays whatever the program passes to `serve()`.

## Where a value came from

When a setting has the wrong value, Ripht can tell you which layer set it:

```rust,no_run
use ripht::config::ConfigKey;
use ripht::{App, EnvVars};

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?.load_config()?;
    let config = app.config().expect("loaded above");
    let origin = config.origin(ConfigKey::PublicRoot).winner();
    println!("public dir {} from {origin}", config.public_root().display());

    let env_vars = EnvVars::builder()
        .values("defaults", [("APP_ENV", "local")])
        .values("deploy", [("APP_ENV", "production")])
        .build()?;
    println!("APP_ENV from {}", env_vars.get("APP_ENV").expect("set above").source().name());

    let app = app.env_vars(env_vars);
    let deployed = app.get("/hello").send()?;
    let preview = app.get("/hello").env("APP_ENV", "preview").send()?;
    println!("X-App-Env: {}", deployed.header("X-App-Env").unwrap_or("none"));
    println!("X-App-Env: {}", preview.header("X-App-Env").unwrap_or("none"));
    Ok(())
}
```

```text
public dir public from default
APP_ENV from deploy
X-App-Env: production
X-App-Env: preview
```

`origin(key).winner()` names the layer that set a value: default, the file, the environment, the command line, or your code. `EnvVars` stacks named sources, and later ones win; each value keeps its source. `.dotenv()` reads `.env` files as PHP does—supporting `export`, comments, single and double quotes, escape sequences, multi-line values, `${NAME}` expansion, and UTF-8 byte-order marks—and reports errors with file and line. `.env(name, value)` on a request overrides one variable for that request only. The `hello` app reports `APP_ENV` in its `X-App-Env` header, which is how the output shows the difference.

Give a served app its variables with `App::env_vars` before `serve()`, and every worker starts with them.
