# ripht-php

A general, PHP-native runtime library: **transparent, Swoole-style scheduling of I/O and CPU work over
the Ripht (Rust) reactor — with no `async`/`await`** — plus a versioned value-projection carrier for
crossing process/wire boundaries and capability-carrying execution contexts.

It is its **own** library, framework-agnostic. A plain PHP app, Consumer, or any other framework are
equally consumers. You write straight-line code; the scheduler does the interleaving.

```php
use Ripht\Contract\Context;
use Ripht\Cpu;
use Ripht\Io;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$results = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static function (Context $x): string {
        Time::sleep(0.02);      // parks the fiber; other fibers keep running — no await
        Cpu::run(3_000_000);    // CPU work OFF the carrier thread
        return 'done';
    },
    static fn (Context $x): string => Io::read($someHandle), // parks until readable
]));
// $results is a list of raw Completion values (Completed | Cancelled | Threw | HostFault)
```

## What it gives you

| Surface | What |
|---|---|
| `Runtime` · `Runtime\Context` | the no-await scheduler + a structured-concurrency nursery (`spawn`, `parallel`) |
| `Io` · `Cpu` · `Time` · `Net` | transparent primitives — each parks the fiber internally, no await |
| `Contract\Completion` | the raw 4-case signal: `Completed` \| `Cancelled` \| `Threw` \| `HostFault` |
| capability carry | hierarchical `provide`/`get`/`need`/`bindVerb` on the context (DI by subtree) |
| `Wire` · `Registry` | project any `Projectable` to inert versioned data; rehydrate-or-`Refused` (gated) |
| `Context::runProcess` | run a `Runnable` in a real sibling process; `Completion` projected back |
| `SocketTransport` | a cancellable remote request over the reactor |
| `Runtime\Channel` · `select` | bounded, backpressuring, cancellation-aware fiber-to-fiber streaming + fan-in |
| `Interop\Revolt` | **opt-in** bridge to run existing Amp/React libraries (not the app surface) |

The mechanism **catches**; the consumer **classifies**. ripht-php contains no `Unit`, outcome model,
`Frame`, or finishes — those are a framework's.

## The two contracts

- **[`SURFACE.md`](SURFACE.md)** — the ratified PHP seam between ripht-php and its consumers. Consumers
  code to it; it is the boundary. Machine-checkable form: `src/Contract/*`.
- **[`CONTRACT.md`](CONTRACT.md)** — the frozen `ripht_*` native floor between ripht and ripht-php.

## Layout

```
php/ripht-php/
  CONTRACT.md · SURFACE.md · STATUS.md · VERDICT.txt   the contracts + proof record
  composer.json                                        PSR-4 Ripht\  -> src
  src/{Runtime,Native,Interop}/… · Io · Cpu · …        the library (mechanism only)
  examples/plain_app.php                               a plain, non-Consumer generality demo
  tests/c*.php · tests/run.php                         PHP stage scripts + the stage runner
  bin/ripht · tests/bin/test-host                      hosts built by `cargo xtask php-runtime` (not in VCS)
```

## Running it

PHP floor **8.4+**. The library statically links a Ripht PHP build; the `ripht` host registers the
`ripht_*` native contract (the floor lives in `crates/ripht`).

Point the build at your static PHP prefix (one containing `lib/libphp.a` + `include/php/`) — this is
dev-local, not in VCS. Either export `RIPHT_PHP_SAPI_PREFIX`, or create a git-ignored `.cargo/config.toml`:

```toml
[env]
RIPHT_PHP_SAPI_PREFIX = { value = "path/to/php/prefix", relative = true }
```

```
cargo xtask php-runtime                            # build bin/ripht + tests/bin/test-host (workspace root)
composer -d php/ripht-php test                     # every stage + example; nonzero on any failure
composer -d php/ripht-php run stan                 # PHPStan level max
composer -d php/ripht-php run example              # the plain, non-Consumer app
```

## Examples

Seven runnable, non-Consumer examples in `examples/` (`composer -d php/ripht-php run example:<name>`):
`plain_app` (concurrent I/O + CPU) · `streaming` (Channel backpressure + select) · `worker_pool`
(cross-process jobs + Registry gate + bootstrap) · `supervision` (the 4-case Completion + cancel) ·
`capabilities` (DI by context + bindVerb) · `remote_call` (cancellable Transport) · `interop` (the
opt-in Revolt bridge).

## Status

Contract-first build, C0–C8 green. See [`STATUS.md`](STATUS.md) for per-stage proof and
[`VERDICT.txt`](VERDICT.txt) for the honest boundary (sandbox-hosted natives, fixture-only Transport,
opt-in interop).
