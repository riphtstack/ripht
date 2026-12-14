# Seeing what PHP did

Ripht can tell you which PHP functions a request called and how long each took, and a running server publishes its request completions, worker changes and shutdown steps as they happen. Neither needs a PHP extension like Xdebug.

## Trace a request in your process

To see where a request spends its time, name the functions you care about. `App::trace` takes patterns for the functions to record. The README's [See what PHP did](../README.md#see-what-php-did) prints the tree for the `hello` app. A pattern is a function name, a `Class::method`, or either with a trailing `*`; excludes win over includes, and an empty set records nothing:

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
GET /hello 200 6111 µs
  calls: greet, json_encode
GET /hello 200 6279 µs
```

A served trace stores each function name once, in `trace.names`, and its nodes point at them by index; an in-process trace's nodes carry the name directly. The stream starts at the moment you subscribe and holds a bounded number of facts: a subscriber that falls behind gets `Lagged` with how many it missed, and the loop keeps going.

`control().snapshot()` returns the workers and the queue at one moment, for a status page.

## Access logs

The `ripht serve` command writes one line per request; `--log-format json` makes it machine-readable.

## Related

- [Serving](serving.md) for the server this stream describes.
