//! The request log of `ripht serve`: one `ripht::access` event per finished
//! request, after the `ripht::trace` call tree of a traced one.

use std::fmt::Write;

use ripht::host::{
    FactReceiveError, FactSubscriber, HostFact, PhpTrace, RequestCompletion, RequestTrace,
};
use tokio::sync::oneshot;

const MAX_TREE_CALLS: usize = 200;

/// Logs requests until `stopped` resolves, then the ones already published.
pub(super) async fn log_requests(mut facts: FactSubscriber, mut stopped: oneshot::Receiver<()>) {
    loop {
        tokio::select! {
            biased;
            fact = facts.receive() => {
                if !log_fact(fact) {
                    return;
                }
            }
            _ = &mut stopped => break,
        }
    }

    while log_fact(facts.try_receive()) {}
}

/// Returns `false` once there is no fact left to read.
fn log_fact(fact: Result<HostFact, FactReceiveError>) -> bool {
    match fact {
        Ok(HostFact::RequestTraced(request)) => log_call_tree(&request),
        Ok(HostFact::RequestCompleted(request)) => log_completion(&request),
        Ok(_) => {}
        Err(FactReceiveError::Lagged { dropped }) => tracing::warn!(
            target: "ripht::access",
            event = "request.log_lagged",
            dropped = dropped.get(),
            "ripht skipped {dropped} server events while writing the request log"
        ),
        Err(_) => return false,
    }
    true
}

fn log_completion(request: &RequestCompletion) {
    let duration_us = request.duration_ns / 1_000;

    tracing::info!(
        target: "ripht::access",
        event = "request.completed",
        request_id = request.request_id.get(),
        method = request.method,
        path = request.path,
        route = request.route.as_str(),
        status = request.status_code,
        duration_us,
        response_bytes = request.response_bytes,
        outcome = request.outcome.as_str(),
        "{} {} {} {duration_us} µs",
        request.method,
        request.path,
        request.status_code
    );
}

fn log_call_tree(request: &RequestTrace) {
    let trace = &request.trace;

    tracing::info!(
        target: "ripht::trace",
        event = "request.traced",
        request_id = request.request_id.get(),
        calls = trace.nodes.len(),
        dropped = trace.dropped,
        tree = %call_tree(trace),
        "traced {} call(s)",
        trace.nodes.len()
    );
}

/// One line per call, indented by depth. It opens with a line break so the
/// compact log format starts the tree under its event.
fn call_tree(trace: &PhpTrace) -> String {
    let mut tree = String::new();

    for node in trace.nodes.iter().take(MAX_TREE_CALLS) {
        let indent = 2 * node.depth as usize;
        let name = trace.name_of(node);
        let _ = write!(
            tree,
            "\n{:indent$}{name} {} µs",
            "",
            node.elapsed_ns / 1_000
        );
    }

    let omitted = trace.nodes.len().saturating_sub(MAX_TREE_CALLS);
    if omitted > 0 {
        let _ = write!(tree, "\n{omitted} more calls");
    }

    tree
}
