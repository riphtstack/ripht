# Configuration

Two kinds of settings meet in a Ripht app. `ripht.toml` is Ripht's own: where the app's public files are, which PHP build to link, how to serve. Environment variables are what your PHP reads with `getenv()`. Both can say where each value came from.

## `ripht.toml`

| Key | Default | What it sets |
|---|---|---|
| `[app] public` | first of `public`, `web`, `htdocs`, `www` containing `index.php` (otherwise `public`) | the directory requests are served from |
| `[app] front_controller` | `<public>/index.php` | the script that answers requests for paths that are not files |
| `[php] build` | none | the PHP build `ripht use` selected (`"builtin"` is reserved for the PHP built into the executable and cannot be set in `[php] build`) |
| `[build] store` | `$RIPHT_HOME/builds` (unset in `ripht.toml`) | where the project keeps PHP builds. On Windows, it holds the builds `ripht use` installs for Cargo; `ripht setup --from`, `ripht serve`, `ripht doctor` and `ripht ext` keep theirs in `<RIPHT_HOME>\runtimes`, which only `RIPHT_HOME` moves |
| `[serve] address` | `127.0.0.1:8747` | the address `ripht serve` listens on (accepts an IP address or `localhost` with a port; other hostnames are refused) |
| `[serve] workers` | 1 | the worker count when the program doesn't set one |
| `[serve] write_timeout` | off | how long a connection's writes may stay stuck before it's closed, such as `"30s"` ([Serving](serving.md#what-each-setting-does)) |
| `[serve.trace] include`, `exclude` | none | trace patterns for a served app |
| `[php.ini]` | none | INI directives PHP starts with, such as `memory_limit = "512M"` |

These keys have `RIPHT_*` overrides: `RIPHT_APP_PUBLIC`, `RIPHT_APP_FRONT_CONTROLLER`, `RIPHT_BUILD_STORE`, `RIPHT_SERVE_ADDRESS`, `RIPHT_SERVE_WORKERS`, `RIPHT_SERVE_WRITE_TIMEOUT`, and `RIPHT_SERVE_TRACE_INCLUDE` and `RIPHT_SERVE_TRACE_EXCLUDE`, which take JSON arrays. `RIPHT_PHP_BUILD` overrides `[php] build` when the `ripht` command picks a PHP build. An unknown key in `ripht.toml` is an error.

`[php.ini]` values are strings, so write `memory_limit = "512M"`, not a bare number; a dotted directive works unquoted, as in `opcache.enable = "1"`. The entries apply before PHP starts, so `opcache.*`, `disable_functions` and other startup-only directives take effect, and they win over any `php.ini`, `PHPRC` or `PHP_INI_SCAN_DIR`. `ripht serve -d NAME=VALUE` sets one over `[php.ini]`, and in a Rust program `App::php_ini(name, value)` does the same. A directive PHP does not know, or a value it cannot read, stops startup with an error that names the directive and where it was set. An unreadable setting stops startup before `opcache.preload` runs. PHP reads each value as it reads a line of `php.ini`, so put a path that holds `~`, `(` or `&` in single quotes of its own: `error_log = "'C:/Logs~1/php.log'"`. `ripht serve -d` adds the quotes as `php -d` does, unless the value starts with a letter, a digit or a quote. `ripht run` and `php` never read `[php.ini]`, so they keep behaving exactly like PHP's own command.

The `ripht serve` command reads all of this. A Rust program reads it only when it calls `App::load_config()`; the app server then uses the public directory, the front controller, `[serve] workers` when `.workers()` isn't called, `[serve] write_timeout` when `.write_timeout()` isn't, and `[serve.trace]` when `App::trace` isn't. The address stays whatever the program passes to `serve()`.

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
