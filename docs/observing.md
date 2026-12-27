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

Patterns select PHP's built-in functions as well as yours, which is how `PDO::query` or `curl_exec` shows up in a tree. Each node has the function's `name`, its `depth` in the tree, and `elapsed_ns`, the wall time including the calls under it.

PHP has to start with the tracer in place, so trace before anything else runs PHP in the process. An engine started without it answers `Error::Trace(TraceError::NotRegistered)`.

## Trace a served app

On a served app, `App::trace` applies in every worker, and each traced request arrives as a `HostFact::RequestTrace` on the server's event stream. The same patterns can come from `ripht.toml`, read by `App::load_config()`; `App::trace` wins when both are set:

```toml
[serve.trace]
include = ["greet", "json_*"]
```

`ServerControl::set_trace_selection` changes the patterns for future requests, with no restart, on workers that started with tracing. To start a server with tracing on and nothing selected yet, use `App::trace(TracePatterns::new())`.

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

Each position lists the kinds of value seen there and up to four object classes. The first eight argument positions are kept, and later arguments count toward the eighth. A function whose every call threw has empty returns. A served app with these patterns gets the same in each trace's `types`, naming each function by its index in `names`. Recording adds about 1 ns to each call, 2 ns when it passes an object.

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
                    Ok(HostFact::RequestTrace(request)) => {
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

`control().snapshot()` returns the workers and the queue at one moment, for a status page.

## Access logs

The `ripht serve` command writes one line per request; `--log-format json` makes it machine-readable.

## Related

- [Serving](serving.md) for the server this stream describes.
