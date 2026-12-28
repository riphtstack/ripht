//! Versioned PHP array builders shared by the runtime floor's `ripht_*` native
//! functions.
//!
//! Every call across the PHP/Rust boundary exchanges plain values (associative
//! arrays with `'ok' => true` or `'kind' => 'refused'`), never raw file
//! descriptors, pointers, exceptions, or panics. Process-event waiters and
//! senders cross only as opaque, generation-stamped strings.

use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

#[cfg(unix)]
use ripht_host::process::capabilities::Event;
#[cfg(unix)]
use ripht_host::process::events::ObservedSignal;
use ripht_php_sapi::native::PhpValue;

/// Schema version stamped onto event batches and refusal arrays returned to PHP.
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

/// Monotonic nanosecond offset since `clock` was created (comparable only
/// within this process, not a wall-clock timestamp).
#[cfg(unix)]
pub fn now_ns(clock: &ProtocolClock) -> i64 {
    i64::try_from(clock.base.elapsed().as_nanos()).unwrap_or(i64::MAX)
}

/// Clamps a PHP-requested nanosecond wait timeout to the time this run may still
/// take, so a blocking wait cannot outlive PHP.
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

/// Converts a slice of process-event facts into a versioned PHP event batch array.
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

/// Builds a versioned PHP refusal array (`['protocol' => 1, 'kind' => 'refused', 'reason' => reason]`).
pub fn refused_value(reason: &str) -> PhpValue {
    refused_with(reason, None)
}

/// [`refused_value`], with a `message` for the program's author when there is one.
pub(crate) fn refused_with(reason: &str, message: Option<&str>) -> PhpValue {
    let mut fields = vec![
        ("protocol", PhpValue::from(PROTOCOL_VERSION)),
        ("kind", PhpValue::from("refused")),
        ("reason", PhpValue::from(reason)),
    ];
    fields.extend(message.map(|message| ("message", PhpValue::from(message))));

    PhpValue::assoc(fields)
}

/// Refusal reason returned on platforms that do not support a native's OS mechanism.
#[cfg(any(windows, test))]
pub(crate) const UNSUPPORTED_PLATFORM: &str = "unsupported_platform";

/// Refusal reason returned when `ripht_duplex_open` names an unregistered endpoint.
pub(crate) const UNKNOWN_ENDPOINT: &str = "unknown_endpoint";

/// Builds the `unsupported_platform` refusal array.
#[cfg(any(windows, test))]
pub(crate) fn unsupported_platform() -> PhpValue {
    refused_value(UNSUPPORTED_PLATFORM)
}

/// Builds a PHP success array (`['ok' => true, ...]`) with additional fields.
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
