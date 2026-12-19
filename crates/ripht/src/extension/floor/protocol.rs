//! The Rust half of the boundary value protocol.
//!
//! Everything that crosses PHP↔Rust here is an inert, versioned projection: a
//! `WaitIntent` in (arguments to the natives) and an `EventBatch` out (an
//! associative array). A refusal is a *value* on the same channel — never an
//! exception, never a panic. No live fd, pid, or pointer ever crosses; the only
//! process-owned reference PHP holds is the capability layer's opaque,
//! generation-stamped `String` token, which it round-trips verbatim.
//!
//! Ripht's other boundaries follow the same reified-value discipline: the worker
//! protocol handshake and the host facts.

use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use ripht_host::process::capabilities::Event;
#[cfg(unix)]
use ripht_host::process::events::ObservedSignal;
use ripht_php_sapi::native::PhpValue;

/// The crossing's schema version. PHP stamps every projection with it and
/// refuses a batch that does not match, exactly as the worker handshake refuses
/// a mismatched `PROTOCOL_VERSION`.
pub const PROTOCOL_VERSION: i64 = 1;

#[derive(Debug)]
#[cfg_attr(not(unix), derive(Default))]
pub(crate) struct ProtocolClock {
    #[cfg(unix)]
    base: Instant,
}

#[cfg(unix)]
impl Default for ProtocolClock {
    fn default() -> Self {
        Self {
            base: Instant::now(),
        }
    }
}

/// A monotonic nanosecond reading, comparable within this process only.
///
/// The reified-value spec requires cross-process deadlines to be minted from a
/// source that cannot move backward; `Instant` is that source. This
/// is a display/ordering field, not a wall-clock timestamp.
#[cfg(unix)]
pub fn now_ns(clock: &ProtocolClock) -> i64 {
    i64::try_from(clock.base.elapsed().as_nanos()).unwrap_or(i64::MAX)
}

/// Clamps a PHP-requested relative-ns timeout to the request's remaining
/// execution budget. With `max_execution_time=0` the budget is `None` and the
/// wait may block indefinitely; the clamp is kept so the same native stays safe
/// if a budget is ever set (a wait outlasting the limit `_exit(124)`s the
/// worker).
pub fn clamp_timeout(requested: Option<i64>, remaining: Option<Duration>) -> Option<i64> {
    let budget_ns = remaining.map(|d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX));
    match (requested, budget_ns) {
        (Some(r), Some(b)) => Some(r.min(b)),
        (Some(r), None) => Some(r),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// The protocol's name for `signal`: `interrupt` or `terminate`.
#[cfg(unix)]
pub(crate) fn signal_name(signal: ObservedSignal) -> &'static str {
    match signal {
        ObservedSignal::Interrupt => "interrupt",
        ObservedSignal::Terminate => "terminate",
    }
}

/// Projects one capability event to an inert PHP value.
#[cfg(unix)]
fn event_value(event: &Event) -> PhpValue {
    match event {
        Event::WorkReady { token } => PhpValue::assoc([
            ("kind", PhpValue::from("work_ready")),
            ("token", PhpValue::from(token.as_str())),
        ]),
        Event::SignalObserved(signal) => PhpValue::assoc([
            ("kind", PhpValue::from("signal")),
            ("signal", PhpValue::from(signal_name(*signal))),
        ]),
        Event::ProcessExited { watch, process } => PhpValue::assoc([
            ("kind", PhpValue::from("process_exited")),
            ("watch", PhpValue::from(watch.as_str())),
            ("pid", PhpValue::from(process.pid().get())),
            // start_token is a u64 reuse-guard; carry it as a string so it never
            // loses precision crossing into PHP's i64 zval, and stays opaque.
            (
                "start_token",
                PhpValue::from(process.start_token().to_string()),
            ),
        ]),
        Event::WorkSourceClosed => PhpValue::assoc([("kind", PhpValue::from("source_closed"))]),
        Event::DeadlineReached => PhpValue::assoc([("kind", PhpValue::from("deadline"))]),
    }
}

/// Projects the batch of events that woke the waiter into a versioned
/// `EventBatch` value.
#[cfg(unix)]
pub fn batch_value(clock: &ProtocolClock, events: &[Event]) -> PhpValue {
    PhpValue::assoc([
        ("protocol", PhpValue::from(PROTOCOL_VERSION)),
        ("woke_at", PhpValue::from(now_ns(clock))),
        (
            "events",
            PhpValue::List(events.iter().map(event_value).collect()),
        ),
    ])
}

/// Projects a refusal into a value on the same channel as a batch. `reason` is
/// the capability layer's stable machine code (`CapabilityError::reason`).
pub fn refused_value(reason: &str) -> PhpValue {
    PhpValue::assoc([
        ("protocol", PhpValue::from(PROTOCOL_VERSION)),
        ("kind", PhpValue::from("refused")),
        ("reason", PhpValue::from(reason)),
    ])
}

/// The refusal reason of a native whose mechanism this platform does not provide.
#[cfg(any(windows, test))]
pub(crate) const UNSUPPORTED_PLATFORM: &str = "unsupported_platform";

/// The refusal reason `Native\Duplex::tryOpen` reads as an absent endpoint.
pub(crate) const UNKNOWN_ENDPOINT: &str = "unknown_endpoint";

/// The answer of a native whose mechanism this platform does not provide.
#[cfg(any(windows, test))]
pub(crate) fn unsupported_platform() -> PhpValue {
    refused_value(UNSUPPORTED_PLATFORM)
}

/// A `{ok, ...}` value for the non-wait natives (`watch`/`notify`/…).
pub fn ok_value(pairs: impl IntoIterator<Item = (&'static str, PhpValue)>) -> PhpValue {
    let mut fields = vec![("ok", PhpValue::from(true))];
    fields.extend(pairs);
    PhpValue::assoc(fields)
}

#[cfg(test)]
mod tests {
    use ripht_php_sapi::native::PhpValue;

    use super::{UNKNOWN_ENDPOINT, refused_value, unsupported_platform};

    fn refusal(reason: &str) -> PhpValue {
        PhpValue::assoc([
            ("protocol", PhpValue::from(1_i64)),
            ("kind", PhpValue::from("refused")),
            ("reason", PhpValue::from(reason)),
        ])
    }

    /// A native whose mechanism the platform lacks answers with a refusal value,
    /// never a throw: the same shape every other refusal has.
    #[test]
    fn an_unsupported_platform_answers_with_the_refusal_value() {
        assert_eq!(unsupported_platform(), refusal("unsupported_platform"));
        assert_eq!(
            unsupported_platform(),
            refused_value("unsupported_platform")
        );
    }

    /// `Native\Duplex::tryOpen` reads exactly this reason as an absent endpoint.
    #[test]
    fn an_absent_endpoint_is_refused_unknown_endpoint() {
        assert_eq!(UNKNOWN_ENDPOINT, "unknown_endpoint");
        assert_eq!(refused_value(UNKNOWN_ENDPOINT), refusal("unknown_endpoint"));
    }
}
