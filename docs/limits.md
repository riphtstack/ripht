# Limits

Ripht is new. These are the things it doesn't do yet, and what to use meanwhile.

| Not yet | Use meanwhile |
|---|---|
| WebSockets: the server doesn't pass a PHP response's connection upgrade through | [server-sent events](serving.md#server-sent-events) for server-to-browser updates, [held](serving.md#held-streams) so many open connections cost no workers; a duplex channel for PHP-to-Rust traffic inside a worker ([Extending the server](extending.md)) |
| Certificates managed for you: loading, ACME renewal and reload | your own TLS `Acceptor` over a TLS library ([Your own listener](serving.md#your-own-listener)), or a TLS-terminating proxy in front ([Migrating from nginx and PHP-FPM](migrating-from-nginx-fpm.md#on-a-public-server)) |
| A worker pool that grows and shrinks with load | a fixed `.workers(n)` sized for your peak; `max_requests` recycles workers |
| Reloading Rust code, `App::php_ini` or `ripht.toml`'s `[php.ini]` into running workers | restart the server; `SIGTERM` drains requests in flight first. A worker roll on `SIGHUP` re-reads what PHP reads when it starts ([Reloading workers](serving.md#reloading-workers)) |
| On Windows, the app inside the executable: the `embed` and `build` features that pack and unpack it don't compile there | ship the executable next to the app directory ([Shipping](shipping.md#build-and-stage)) |
| Deadlines that interrupt PHP mid-computation in your process | a server's request timeout stops and replaces the worker; in-process deadlines are checked when PHP writes output |
| On Windows: `ripht app`, `build`, `builds`, `add`, `remove`, `clean` and `spc` | run them on macOS or Linux |
| On Windows, choosing the PHP version `ripht run`, `php`, `ripht composer` and `ripht serve` use: each `ripht.exe` runs only the PHP version it was built with. `ripht use` chooses the PHP that Cargo links, and `ripht serve` stops with an error in a project pinned to another version | the release's Windows zip for that PHP version, `ripht-<v>-php<version>-windows-x86_64.zip`: unpack it, run its `bin\ripht.exe setup --from <directory>` once, and use that `ripht.exe` in the project |
| On Windows, removing the PHP builds `ripht use` downloaded or `ripht setup` installed | none yet: leave them in place, since a project or your global default may still select them |
| The `zip` extension in the Windows PHP 8.6 build: pecl/zip's Windows build refuses 8.6 | the Windows PHP 8.4 or 8.5 build. For `ripht composer`, 7-Zip is enough to unpack packages |
| `composer self-update` | a newer Ripht: each release carries the newest Composer 2 of its day |
| On Windows, removing the old `php.exe` (about 100 MB) that each Ripht update leaves for Composer in `%USERPROFILE%\.ripht\composer` | delete that directory while no Composer runs; `ripht composer` writes what it needs again |
| The `readline`, `pcntl` and `posix` extensions in the Windows PHP builds | the macOS or Linux build |
| On Windows, replacing workers with `SIGHUP`: Windows has no such signal | `roll_workers` on the server's control ([Reloading workers](serving.md#reloading-workers)), or restart the server |
| On Windows, `opcache.preload`: PHP's OPcache refuses it there | load the classes from the app's bootstrap |
| Shared extensions (`extension=`, `zend_extension=`, `dl()`) in a server you compile yourself: the linker drops the PHP functions they call | `ripht run` and `ripht serve` load them on macOS and Linux when they're built for the same non-thread-safe PHP version. In your own server, export PHP's functions from its `build.rs` with `println!("cargo:rustc-link-arg-bins=-Wl,-export_dynamic");` (`--export-dynamic` on Linux), or compile the extension [into PHP](shipping.md#php-with-your-own-extensions) |
| Shared extensions on Windows: their DLLs need `php8.dll`, which a static PHP doesn't have | the extensions already in the Windows PHP builds |
| Request bodies and buffered responses over 128 MiB (`413` and `502`) | upload large files directly to object storage, and send large downloads as static files |
| Request bodies in a transfer coding other than `chunked`, such as `Transfer-Encoding: gzip, chunked` (`501`) | `Content-Encoding: gzip`; PHP gets the body as sent, and `gzdecode()` unpacks it |
| Request headers over the server's limits: 100 headers and about 408 KiB over HTTP/1.1, 16 KiB over HTTP/2 (`431`); a URL over 65,534 bytes (`414`) | keep large values in the request body |
| Type checking or lint output from the source index | run PHPStan or Mago; the index reports parse errors only |

Ripht's PHP builds don't include Swoole. A [custom build](shipping.md#php-with-your-own-extensions) that adds it still compiles, but it isn't supported: every request leaks its STDOUT and STDERR handles, and Ripht refuses PHP calls made from Swoole's coroutines.
