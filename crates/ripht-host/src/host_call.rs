//! Named async handlers a PHP worker calls through the host.
//!
//! A native function blocked inside a request writes a
//! [`WorkerResponseFrame::HostCall`](ripht_php_protocol::WorkerResponseFrame)
//! naming a handler. The host runs the handler on its own runtime, keeps reading
//! the worker while it runs, and answers with one
//! [`HostCallResult`](ripht_php_protocol::HostCallResult). See
//! [`HostCalls`] for what a handler is promised.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;

type HandlerFuture = Pin<Box<dyn Future<Output = Result<Bytes, String>> + Send + 'static>>;

pub(crate) type Handler = Arc<dyn Fn(HostCall) -> HandlerFuture + Send + Sync + 'static>;

/// One call a worker's PHP made, as its handler receives it.
#[derive(Clone, Debug)]
pub struct HostCall {
    request_id: u64,
    payload: Bytes,
}

impl HostCall {
    pub(crate) fn new(request_id: u64, payload: Bytes) -> Self {
        Self {
            request_id,
            payload,
        }
    }

    /// The calling request's id: the integer `RequestId::get` returns in that
    /// request's facts.
    #[must_use]
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// The bytes PHP passed.
    #[must_use]
    pub fn payload(&self) -> &Bytes {
        &self.payload
    }
}

/// Handlers by name, for [`ServerBuilder::host_calls`](crate::ServerBuilder::host_calls).
///
/// A worker's PHP calls a handler by its name. The host spawns it on its own
/// runtime and waits until the call's own wait or the request's deadline,
/// whichever is first; then, or as soon as PHP stops waiting (its client
/// closed, its time ran out), the handler's future is dropped. That drop is
/// Tokio's cooperative cancellation: a handler that blocks its thread, or hands
/// work to a detached `spawn_blocking`, keeps that work running after PHP has
/// moved on, and no cleanup inside it is promised to complete.
///
/// - An `Err` reaches PHP as `handler_failed` with the message, cut to
///   [`HOST_CALL_MESSAGE_LIMIT`](ripht_php_protocol::HOST_CALL_MESSAGE_LIMIT)
///   bytes, and a panic as `handler_panicked`.
/// - A reply longer than
///   [`HOST_CALL_PAYLOAD_LIMIT`](ripht_php_protocol::HOST_CALL_PAYLOAD_LIMIT)
///   reaches PHP as `payload_too_large`.
/// - A name with no handler is `unknown_call`. A name outside the extension-name
///   rule (1 to 64 bytes of lowercase ASCII letters, digits, `-` and `_`,
///   starting with a letter) is never called: the worker refuses it first.
/// - While the host is cancelling, forced, or stopped, every call is
///   `shutting_down`; a draining host still runs calls, so admitted requests
///   finish.
///
/// One request has at most one call outstanding and a worker serves one
/// request, so running handlers never outnumber workers and the host queues
/// nothing. A handler that guards a scarce resource takes its own semaphore.
/// Any PHP the worker runs may call any registered name.
///
/// The reasons PHP sees and their numbers are listed in
/// [Host calls](https://github.com/riphtstack/ripht/blob/main/docs/extending.md#host-calls).
#[derive(Clone, Default)]
pub struct HostCalls {
    handlers: BTreeMap<String, Handler>,
}

impl HostCalls {
    /// Serves `name` with `handler`, replacing any handler already under it.
    pub fn handler<F, Fut>(&mut self, name: impl Into<String>, handler: F)
    where
        F: Fn(HostCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Bytes, String>> + Send + 'static,
    {
        self.handlers.insert(
            name.into(),
            Arc::new(move |call| Box::pin(handler(call)) as HandlerFuture),
        );
    }

    /// Adds every handler in `other`; a name already here takes `other`'s.
    pub fn extend(&mut self, other: HostCalls) {
        self.handlers.extend(other.handlers);
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Handler> {
        self.handlers.get(name)
    }
}

impl fmt::Debug for HostCalls {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_set().entries(self.handlers.keys()).finish()
    }
}
