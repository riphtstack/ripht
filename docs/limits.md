# Limits

Ripht is new. These are the things it doesn't do yet, and what to use meanwhile.

| Not yet | Use meanwhile |
|---|---|
| WebSockets: the server doesn't pass a PHP response's connection upgrade through | [server-sent events](serving.md#server-sent-events) for server-to-browser updates, [held](serving.md#held-streams) so many open connections cost no workers; a duplex channel for PHP-to-Rust traffic inside a worker ([Extending the server](extending.md)) |
| Certificates managed for you: loading, ACME renewal and reload | your own TLS `Acceptor` over a TLS library ([Your own listener](serving.md#your-own-listener)), or a TLS-terminating proxy in front ([Migrating from nginx and PHP-FPM](migrating-from-nginx-fpm.md#on-a-public-server)) |
| A worker pool that grows and shrinks with load | a fixed `.workers(n)` sized for your peak; `max_requests` recycles workers |
| Reloading Rust code, `App::php_ini` or `ripht.toml`'s `[php.ini]` into running workers | restart the server; `SIGTERM` drains requests in flight first. a worker roll on `SIGHUP` re-reads what PHP reads when it starts ([Reloading workers](serving.md#reloading-workers)) |
| App source inside the executable | ship the executable plus the app directory or an app bundle ([Shipping](shipping.md#app-bundles)) |
| Deadlines that interrupt PHP mid-computation in your process | a server's request timeout stops and replaces the worker; in-process deadlines are checked when PHP writes output |
| On Windows: serving and the commands other than `ripht run` and `ripht use` | serve from macOS or Linux |
| On Windows, a `ripht use` pin choosing what `ripht run` runs: it chooses only the PHP Cargo links, and `ripht run` and `php` run the PHP built into `ripht.exe` | the release's Windows zip for that PHP version, `ripht-<v>-php<version>-windows-x86_64.zip` |
| On Windows, removing the PHP builds `ripht use` downloaded | delete their folders under `%USERPROFILE%\.ripht\builds\generations` once no project's `ripht.toml` pins them |
| The `zip` extension in the Windows PHP 8.6 build: pecl/zip's Windows build refuses 8.6 | the Windows PHP 8.4 or 8.5 build |
| The `session`, `intl`, `pdo_pgsql`, `msgpack` and `mbregex` extensions in the Windows PHP builds | the macOS or Linux build |
| On Windows, reading the time left under `max_execution_time` from a native: PHP keeps no timer there it can read back, so `Call::execution_time_remaining` reads an armed limit as zero | bound the wait by your own deadline, or run the request with no limit |
| On Windows, `opcache.preload`: PHP's OPcache refuses it there | load the classes from the app's bootstrap |
| The client's address and scheme behind a proxy | `REMOTE_ADDR` is the proxy's address and `HTTPS` is off; use your framework's trusted-proxy setting ([On a public server](migrating-from-nginx-fpm.md#on-a-public-server)) |
| Type checking or lint output from the source index | run PHPStan or Mago; the index reports parse errors only |

Ripht's PHP builds don't include Swoole. A [custom build](shipping.md#php-with-your-own-extensions) that adds it still compiles, but it isn't supported: every request leaks its STDOUT and STDERR handles, and Ripht refuses PHP calls made from Swoole's coroutines.
