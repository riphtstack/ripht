//! Named async Rust handlers called from PHP inside any worker.
//!
//! Unlike offload jobs or duplex channels (which run inside each worker
//! process), a host call runs once in the central server process on the host's
//! Tokio runtime. Use host calls for state shared across every PHP worker —
//! connection pools, in-memory caches, counters, or credentials that PHP code
//! should never read directly.
//!
//! From PHP, scripts invoke a registered handler with
//! `Ripht\Host\Native\call(string $name, string $payload = '', ?float $timeout = null): string`
//! (or a PHP wrapper around it). See [`HostCalls`] for timeout rules, size
//! limits, and the PHP error codes returned on failure.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;

type HandlerFuture = Pin<Box<dyn Future<Output = Result<Bytes, String>> + Send + 'static>>;

pub(crate) type HostCallFn = Arc<dyn Fn(HostCall) -> HandlerFuture + Send + Sync + 'static>;

/// Input received by a Rust handler when PHP invokes a host call.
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

    /// Returns the ID of the calling HTTP request, matching
    /// [`RequestId::get`](crate::RequestId::get) in that request's
    /// [`HostFact`](crate::HostFact) events.
    #[must_use]
    pub fn request_id(&self) -> u64 {
        self.request_id
    }

    /// Returns the raw payload bytes passed from PHP (up to 1 MiB).
    #[must_use]
    pub fn payload(&self) -> &Bytes {
        &self.payload
    }
}

/// Registry of named async Rust handlers exposed to PHP workers via
/// [`ServerBuilder::host_calls`](crate::ServerBuilder::host_calls).
///
/// When PHP calls `Ripht\Host\Native\call($name, $payload, $timeout)`, the
/// worker sends the call to the server process, which spawns the matching
/// handler future on Tokio and returns the reply bytes back to PHP.
///
/// # Timeouts and cancellation
///
/// PHP waits for the shortest of:
///
/// - `$timeout` (default 5 seconds when `null`),
/// - the request's own deadline,
/// - the remaining PHP `max_execution_time` minus 50 ms, and
/// - 60 seconds.
///
/// When the wait expires, or when the client disconnects, the host drops the
/// handler's future at its next `.await` point (Tokio cooperative
/// cancellation). Move blocking CPU or I/O work onto `tokio::task::spawn_blocking`
/// so it does not stall the server's async runtime threads; note that detached
/// blocking work finishes running even after PHP stops waiting.
///
/// # Concurrency and limits
///
/// - Payloads are capped at 1 MiB in each direction
///   ([`HOST_CALL_PAYLOAD_LIMIT`](ripht_php_protocol::HOST_CALL_PAYLOAD_LIMIT)).
/// - Error messages returned from `Err(String)` are truncated to 1 KiB
///   ([`HOST_CALL_MESSAGE_LIMIT`](ripht_php_protocol::HOST_CALL_MESSAGE_LIMIT)).
/// - Each PHP request may have at most one host call in flight, and each worker
///   runs one request at a time, so concurrent calls never exceed the worker
///   count. Guard scarce resources inside a handler with your own semaphore.
/// - Valid handler names are 1 to 64 bytes of lowercase ASCII letters, digits,
///   `-`, and `_`, starting with a letter.
/// - Calls still run while the host is draining so in-flight requests can
///   finish; once the host enters `Canceling`, `Forced`, or `Stopped`, calls
///   fail immediately with `shutting_down`.
///
/// # PHP exceptions and error codes
///
/// A failed call throws `\RuntimeException` in PHP. Its message starts with
/// the reason name, and `getCode()` returns the stable integer code below:
///
/// | Code | Reason | When |
/// |---|---|---|
/// | `1` | `unknown_call` | No handler is registered under that name |
/// | `2` | `handler_failed` | Handler returned `Err(msg)`; `msg` follows (up to 1 KiB) |
/// | `3` | `handler_panicked` | Handler panicked (the worker stays healthy) |
/// | `4` | `payload_too_large` | Request or reply payload exceeds 1 MiB |
/// | `5` | `invalid_name` | Name breaks the 1–64 lowercase ASCII identifier rule |
/// | `6` | `execution_time` | 50 ms or less of `max_execution_time` remained |
/// | `7` | `timeout` | The call's own wait timeout elapsed |
/// | `8` | `deadline_exceeded` | The overall request deadline elapsed |
/// | `9` | `client_closed` | The HTTP client disconnected |
/// | `10` | `host_abort` | The host aborted the request |
/// | `11` | `shutting_down` | The server is shutting down |
/// | `12` | `busy` | This request already has an active host call |
/// | `13` | `no_port` | PHP is not running inside a served worker |
///
/// # Examples
///
/// ```
/// use std::sync::atomic::{AtomicU64, Ordering};
/// use axum::body::Bytes;
/// use ripht_host::{HostCall, HostCalls};
///
/// static VISITS: AtomicU64 = AtomicU64::new(0);
///
/// let mut calls = HostCalls::default();
/// calls.register("visits", |_call: HostCall| async {
///     let count = VISITS.fetch_add(1, Ordering::Relaxed) + 1;
///     Ok(Bytes::from(count.to_string()))
/// })?;
/// # Ok::<(), ripht_host::HostCallNameError>(())
/// ```
#[derive(Clone, Default)]
pub struct HostCalls {
    handlers: BTreeMap<String, HostCallFn>,
}

impl HostCalls {
    /// Registers an async `handler` under `name`, replacing any existing handler
    /// with the same name.
    ///
    /// # Errors
    ///
    /// Returns [`HostCallNameError`] for a name PHP can't call.
    pub fn register<F, Fut>(
        &mut self,
        name: impl Into<String>,
        handler: F,
    ) -> Result<(), HostCallNameError>
    where
        F: Fn(HostCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Bytes, String>> + Send + 'static,
    {
        let name = name.into();
        if !is_callable(&name) {
            return Err(HostCallNameError { name });
        }

        self.handlers.insert(
            name,
            Arc::new(move |call| Box::pin(handler(call)) as HandlerFuture),
        );

        Ok(())
    }

    /// Merges all handlers from `other` into `self`; matching names are replaced
    /// by `other`'s handlers.
    pub fn extend(&mut self, other: HostCalls) {
        self.handlers.extend(other.handlers);
    }

    pub(crate) fn get(&self, name: &str) -> Option<&HostCallFn> {
        self.handlers.get(name)
    }
}

impl fmt::Debug for HostCalls {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_set().entries(self.handlers.keys()).finish()
    }
}

fn is_callable(name: &str) -> bool {
    let is_name_byte = |byte: u8| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_');

    name.len() <= 64
        && name.starts_with(|first: char| first.is_ascii_lowercase())
        && name.bytes().all(is_name_byte)
}

/// A host call name PHP can't call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCallNameError {
    name: String,
}

impl HostCallNameError {
    /// The rule the name breaks.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        "must be 1 to 64 lowercase ASCII letters, digits, '-', and '_', starting with a letter"
    }
}

impl fmt::Display for HostCallNameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "host call name {:?} {}",
            self.name,
            self.reason()
        )
    }
}

impl std::error::Error for HostCallNameError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_php_cannot_call_is_refused() {
        let longest = "a".repeat(64);
        let too_long = "a".repeat(65);
        let mut calls = HostCalls::default();
        let mut register = |name: &str| calls.register(name, |_| async { Ok(Bytes::new()) });

        for name in ["visits", "send-mail_2", longest.as_str()] {
            assert_eq!(register(name), Ok(()), "{name}");
        }
        for name in [
            "",
            "Send-Mail",
            "2fast",
            "-x",
            "a b",
            "caf\u{e9}",
            &too_long,
        ] {
            assert!(register(name).is_err(), "{name}");
        }
        assert_eq!(
            register("Send-Mail")
                .expect_err("capital letters")
                .to_string(),
            "host call name \"Send-Mail\" must be 1 to 64 lowercase ASCII letters, digits, '-', and '_', starting with a letter"
        );
    }
}
