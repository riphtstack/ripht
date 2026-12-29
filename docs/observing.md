# Seeing what PHP did

Ripht can tell you which PHP functions a request called and how long each took, and a running server publishes its request completions, worker changes and shutdown steps as they happen. Neither needs a PHP extension like Xdebug.

## Trace a request in your process

To see where a request spends its time, name the functions you care about. `App::trace` takes patterns for the functions to record:

```rust,no_run
use ripht::App;
use ripht::execution::TracePatterns;

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?
        .trace(TracePatterns::new().include("greet").include("json_*"));
    let response = app.get("/hello?name=Rust").send()?;
    for call in response.trace().into_iter().flat_map(|trace| trace.nodes()) {
        println!("{}{} {} µs", "  ".repeat(call.depth as usize), call.name, call.elapsed_ns / 1_000);
    }
    Ok(())
}
```

A pattern is a function name, a `Class::method`, or either with a trailing `*`; excludes win over includes, and an empty set records nothing:

```rust
use ripht::execution::TracePatterns;

let patterns = TracePatterns::new()
    .include("App\\*")
    .include("PDO::*")
    .include("curl_*")
    .exclude("App\\Internal\\*");
```

Patterns select PHP's built-in functions as well as yours, which is how `PDO::query` or `curl_exec` shows up in a tree. Matching is case-sensitive prefix matching ending in `*`:

| Pattern | Matches |
|---|---|
| `PDO*` | Both `PDO` and `PDOStatement` (prepared queries run in `PDOStatement::execute`) |
| `PDO::*` | `PDO` methods only, not `PDOStatement` |
| `PDO\*` | Nothing (`PDO` is a class, not a namespace) |
| `Pdo\*` | Driver classes such as `Pdo\Sqlite` |

Each node has the function's `name`, its `depth` in the tree, and `elapsed_ns`, the wall time including the calls under it. Each resume of a generator counts as one entry, and closures PHP gives the same name share one entry.

PHP has to start with the tracer in place, so trace before anything else runs PHP in the process. An engine started without it returns `Error::Trace(TraceError::NotRegistered)`.

## Trace a served app

On a served app, `App::trace` applies in every worker, and each traced request arrives as a `HostFact::RequestTraced` on the server's event stream. The same patterns can come from `ripht.toml`, read by `App::load_config()`; `App::trace` wins when both are set:

```toml
[serve.trace]
include = ["greet", "json_*"]
```

`HostControl::set_trace_patterns` changes the patterns for future requests, with no restart, on workers that started with tracing. To start a server with tracing on and nothing selected yet, use `App::trace(TracePatterns::new())`. Without `App::trace` and `[serve.trace]`, workers start without the tracer, also those of a separate PHP build.

## Trace part of the pool

A worker that starts with the tracer runs every PHP call about 2 ns slower, selected or not, because PHP decides at startup whether calls are observed. To keep most workers free of that, start only some of them with it and choose which requests they record:

```rust,no_run
use std::num::NonZeroU32;

use ripht::execution::TracePatterns;
use ripht::{App, TraceSample};

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?.trace(TracePatterns::new().include("greet").include("json_*"));
    let one_in_ten = NonZeroU32::new(10).expect("ten is not zero");
    app.serve("127.0.0.1:8747")
        .workers(4)
        .traced_workers(1)
        .trace_sample(TraceSample::one_in(one_in_ten))
        .run()
}
```

One of the four workers starts with the tracer, and one request in ten is sampled. A sampled request goes to the traced worker when it's free and every other request to an untraced one; neither waits for its kind. A sampled request that finds the traced worker busy runs untraced and records nothing, and the server's snapshot counts it: when `control().snapshot()?.trace_demoted()` keeps rising, start more traced workers. Without `trace_sample`, every request a traced worker runs is recorded.

`TraceSample::from_request` lets the request decide, for example a W3C `traceparent` header whose sampled flag is set:

```rust,no_run
use ripht::TraceSample;

fn upstream_sampled(request: &axum::http::request::Parts) -> bool {
    request
        .headers
        .get("traceparent")
        .and_then(|value| value.to_str().ok()?.split('-').nth(3))
        .and_then(|flags| u8::from_str_radix(flags, 16).ok())
        .is_some_and(|flags| flags & 1 == 1)
}

let sample = TraceSample::from_request(upstream_sampled);
```

## When each call ran

Each node of a served trace carries `started_ns`, its start as an offset from the trace's start, and the trace's `started_unix_ns` is the Unix time that start was read at. A call began at their sum, and the time between two sibling calls shows up as the gap between one's end and the next one's start, which is what a span exporter needs. In your process, `FunctionTrace::started_ns(index)` and `started_unix_ns()` give the same.

## Argument and return types

`capture_types(true)` on the patterns also records what each selected function was called with and returned, once per function rather than per call:

```rust,no_run
use ripht::App;
use ripht::execution::TracePatterns;

fn main() -> ripht::Result<()> {
    let app = App::discover("hello")?.trace(TracePatterns::new().include("greet").capture_types(true));
    let response = app.get("/hello?name=Rust").send()?;
    for function in response.trace().into_iter().flat_map(|trace| trace.types()) {
        let arguments: Vec<_> = function.arguments.iter().map(|set| set.kinds()).collect();
        println!("{} {arguments:?} -> {:?}", function.name, function.returns.kinds());
    }
    Ok(())
}
```

```text
greet [[String]] -> [String]
```

Each position lists the kinds of value seen there and up to four object classes. The first eight argument positions are kept, and later arguments count toward the eighth. A function whose every call threw has empty returns, and a generator records no types. A served app with these patterns gets the same in each trace's `types`, naming each function by its index in `names`. Recording adds about 1 ns to each call, 2 ns when it passes an object.

## The server's event stream

A running server can tell your Rust code what it's doing. `subscribe_facts()` on a running server's control handle subscribes to what the server does from then on: request completions, worker changes and shutdown steps. Ripht calls each of these a fact. This program, which needs the Tokio setup from [Inside a Tokio program](serving.md#inside-a-tokio-program), logs the completions and traces it receives:

```rust,no_run
use std::error::Error;

use ripht::execution::TracePatterns;
use ripht::host::{FactReceiveError, HostFact};
use ripht::{App, ShutdownRequest};

fn main() -> Result<(), Box<dyn Error>> {
    let app = App::discover("hello")?.trace(TracePatterns::new().include("greet").include("json_*"));
    if ripht::worker::dispatch_with(&app)? {
        return Ok(());
    }
    tokio::runtime::Runtime::new()?.block_on(async {
        let server = app.serve("127.0.0.1:8747").workers(2).start().await?;
        let mut facts = server.control().subscribe_facts();
        tokio::spawn(async move {
            loop {
                match facts.receive().await {
                    Ok(HostFact::RequestCompleted(request)) => {
                        println!("{} {} {} {} µs", request.method, request.path, request.status_code, request.duration_ns / 1_000);
                    }
                    Ok(HostFact::RequestTraced(request)) => {
                        let names = request.trace.nodes.iter().map(|node| request.trace.names[node.name as usize].as_str());
                        println!("  calls: {}", names.collect::<Vec<_>>().join(", "));
                    }
                    Ok(_) => {}
                    Err(FactReceiveError::Lagged { dropped }) => eprintln!("missed {dropped} facts"),
                    Err(_) => break,
                }
            }
        });
        tokio::signal::ctrl_c().await?;
        server.shutdown(ShutdownRequest::graceful().build()?).await?;
        Ok(())
    })
}
```

Sample output, after two requests:

```text
  calls: greet, json_encode
GET /hello 200 1247 µs
  calls: greet, json_encode
GET /hello 200 532 µs
```

A served trace stores each function name once, in `trace.names`, and its nodes point at them by index; an in-process trace's nodes carry the name directly. The stream starts at the moment you subscribe and holds a bounded number of facts: a subscriber that falls behind gets `Lagged` with how many it missed, and the loop keeps going.

`control().snapshot()` returns the workers and the queue at one moment, for a status page. A worker in the state `retrying` failed to start and is started again after a pause; `children_ready_at_start` is the number of PHP children a worker had ready when its pool first filled.

## Trace from the terminal (`ripht run`)

Put repeatable `--trace` and `--trace-exclude` flags before the script path. Traces print to **stderr** (up to 200 displayed calls), so script **stdout** and exit status stay unchanged:

```sh
ripht run --trace='Acme\TraceDemo\*' --trace='PDO*' --trace='json_encode' --trace-exclude='Acme\TraceDemo\Internal\*' crates/ripht/examples/php/trace/bin/report.php
```

Stdout (clean JSON from the script):

```text
{"sku":"pump-400","label":"pump-400    ","quantity":2,"totalCents":25000}
{"sku":"valve-20","label":"valve-20    ","quantity":3,"totalCents":12600}
```

Stderr (nested call tree across both PHP fibers, with `Acme\TraceDemo\Internal\Format::pad` excluded):

```text
--- Function trace (20 selected calls) ---
#0 [fiber 1, root] PDO::__construct (177625 ns)
#1 [fiber 1, root] PDO::setAttribute (125 ns)
#2 [fiber 1, root] PDO::exec (165542 ns)
#3 [fiber 1, root] PDO::exec (10709 ns)
#4 [fiber 1, root] Acme\TraceDemo\Pricing::__construct (3458 ns)
#5 [fiber 1, root] Acme\TraceDemo\Checkout::__construct (125 ns)
#6 [fiber 1, root] Acme\TraceDemo\LineItem::__construct (208 ns)
#7 [fiber 1, root] Acme\TraceDemo\Checkout::submit (32542 ns)
  #8 [fiber 1, parent #7] Acme\TraceDemo\Pricing::quote (22041 ns)
    #9 [fiber 1, parent #8] PDO::prepare (6292 ns)
    #10 [fiber 1, parent #8] PDOStatement::execute (4875 ns)
    #11 [fiber 1, parent #8] PDOStatement::fetch (2209 ns)
  #12 [fiber 1, parent #7] json_encode (2625 ns)
#13 [fiber 2, root] Acme\TraceDemo\LineItem::__construct (250 ns)
#14 [fiber 2, root] Acme\TraceDemo\Checkout::submit (8209 ns)
  #15 [fiber 2, parent #14] Acme\TraceDemo\Pricing::quote (6500 ns)
    #16 [fiber 2, parent #15] PDO::prepare (3750 ns)
    #17 [fiber 2, parent #15] PDOStatement::execute (1250 ns)
    #18 [fiber 2, parent #15] PDOStatement::fetch (375 ns)
  #19 [fiber 2, parent #14] json_encode (500 ns)
```

For `ripht serve`, `--trace` replaces any resolved `[serve.trace] include` list, and `--trace-exclude` replaces the resolved `exclude` list; omitting either flag keeps the lower-precedence list from `RIPHT_SERVE_TRACE_INCLUDE`/`RIPHT_SERVE_TRACE_EXCLUDE` or `ripht.toml`.

## Access logs

`ripht serve` logs one `ripht::access` event (`event="request.completed"`) per finished request on stderr at `INFO`, with the query string removed from `path`. Requests that finish while the server stops are logged too. A client that disconnects before receiving a response is logged with status 499 and outcome `client_closed`, once its PHP script has ended. When a client closes its connection right after sending the request, PHP usually never gets the request and nothing is logged. A request ended by the server (when shutdown grace time expires or because the client stopped reading) has outcome `canceled` and the status that was sent, or `503` if headers were not sent yet. When a PHP response can't be sent, the warning `response.refused` names the request with `request_id`. With `--trace` or `[serve.trace]`, it emits one `ripht::trace` event (`event="request.traced"`) immediately before with the same `request_id`, indenting nested calls two spaces per level and showing up to 200 calls.

Each PHP error and `error_log()` line is a `ripht::php` event (`event="php.message"`) before its request's line, with the same `request_id`. Errors are logged at `ERROR`, warnings at `WARN`, and notices, deprecations and `error_log()` lines at `INFO`. The text is PHP's own and can quote request data; control characters other than line breaks and tabs are replaced. One request logs its first 500 and last 500 messages, up to 16 KiB of each, and `php.messages_left_out` says how many are missing. Messages of a request whose worker crashes, is killed or reaches the request timeout are lost; set `error_log` to a file to keep them.

`--log-format auto` (the default) uses compact output on a terminal and JSON otherwise. PHP's own startup warnings, such as one about an extension it can't load, are plain text lines between the JSON ones. Pass `--log-level info,ripht::access=off` to hide per-request lines, and `ripht::php=off` to hide PHP's messages. When whatever reads stderr falls behind, up to 4 MiB of lines wait. Lines beyond that are dropped, and a `server.log_lines_lost` warning says how many.

Compact output from `crates/ripht/examples/php/trace` with `--trace 'PDO*'`:

```text
2026-12-27T21:44:42.488278Z  INFO ripht::trace: traced 7 call(s) event="request.traced" request_id=1 calls=7 dropped=0 tree=
PDO::__construct 307 µs
PDO::setAttribute 0 µs
PDO::exec 375 µs
PDO::exec 6 µs
PDO::prepare 6 µs
PDOStatement::execute 9 µs
PDOStatement::fetch 0 µs
2026-12-27T21:44:42.488291Z  INFO ripht::access: GET / 200 8969 µs event="request.completed" request_id=1 method="GET" path="/" route="script_file" status=200 duration_us=8969 response_bytes=74 outcome="completed"
```

The same request line with `--log-format json`:

```json
{"timestamp":"2026-12-27T21:44:43.160697Z","level":"INFO","message":"GET / 200 2209 µs","event":"request.completed","request_id":1,"method":"GET","path":"/","route":"script_file","status":200,"duration_us":2209,"response_bytes":74,"outcome":"completed","target":"ripht::access"}
```

## Runnable examples

| What it shows | Run from the workspace root |
|---|---|
| CLI multi-fiber call tree + `--trace-exclude` (no Rust) | `ripht run --trace='Acme\TraceDemo\*' --trace='PDO*' --trace='json_encode' --trace-exclude='Acme\TraceDemo\Internal\*' crates/ripht/examples/php/trace/bin/report.php` |
| In-process `App::trace`, span offsets, and `capture_types(true)` | `cargo run -p ripht --features app,run --example trace_in_process` |
| Served pool (`traced_workers`), W3C `traceparent` sampling, `HostFact::RequestTraced` correlation, and live `set_trace_patterns` | `cargo run -p ripht --features serve --example observe_served_traces` |
| SAPI-level manual `begin_trace_session` / `finish_trace_session` | `cargo run -p ripht-php-sapi --example function_tracing` |

## Related

- [Serving](serving.md) for the server this stream describes.
