# Limits

Ripht is new. These are the things it doesn't do yet, and what to use meanwhile.

| Not yet | Use meanwhile |
|---|---|
| WebSockets: the server doesn't pass a PHP response's connection upgrade through | [server-sent events](serving.md#server-sent-events) for server-to-browser updates; a duplex channel for PHP-to-Rust traffic inside a worker ([Extending the server](extending.md)) |
| TLS and HTTP/2 on the built-in listener | a TLS-terminating proxy in front ([Migrating from nginx and PHP-FPM](migrating-from-nginx-fpm.md#on-a-public-server)) |
| A worker pool that grows and shrinks with load | a fixed `.workers(n)` sized for your peak; `max_requests` recycles workers |
| Reloading Rust code, `php.ini` or `ripht.toml` into running workers | restart the server; `SIGTERM` drains requests in flight first. PHP file edits follow OPcache's timestamp settings ([`opcache.validate_timestamps`](https://www.php.net/manual/en/opcache.configuration.php#ini.opcache.validate-timestamps)); a restart applies them for certain |
| App source inside the executable | ship the executable plus the app directory or an app bundle ([Shipping](shipping.md#app-bundles)) |
| Deadlines that interrupt PHP mid-computation in your process | a server's request timeout stops and replaces the worker; in-process deadlines are checked when PHP writes output |
| Windows | release builds target macOS and Linux; Windows awaits native release verification |
| The client's address and scheme behind a proxy | `REMOTE_ADDR` is the proxy's address and `HTTPS` is off; use your framework's trusted-proxy setting ([On a public server](migrating-from-nginx-fpm.md#on-a-public-server)) |
| Type checking or lint output from the source index | run PHPStan or Mago; the index reports parse errors only |

Ripht's PHP builds don't include Swoole. A [custom build](shipping.md#php-with-your-own-extensions) that adds it still compiles, but it isn't supported: every request leaks its STDOUT and STDERR handles, and Ripht refuses PHP calls made from Swoole's coroutines.
