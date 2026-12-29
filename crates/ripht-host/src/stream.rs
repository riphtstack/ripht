//! Long-lived Server-Sent Events (SSE) streams held by the server after PHP exits.
//!
//! An ordinary SSE response (`Content-Type: text/event-stream`) ties up one PHP
//! worker process for as long as the client stays connected and is subject to
//! the request timeout. A **held stream** avoids both: PHP authenticates the
//! client, emits `Content-Type: text/event-stream` and `Ripht-Stream: <channel>`,
//! echoes any initial events, and returns immediately. The host frees the PHP
//! worker, keeps the HTTP connection open, and pushes every message published
//! on `<channel>` from Rust ([`StreamHub::publish`]) or PHP
//! (`Ripht\Stream\Native\publish`).
//!
//! Enable held streams with
//! [`HostRouterConfig::held_streams`](crate::HostRouterConfig::held_streams)
//! and [`HeldStreams`]. Without it, `Ripht-Stream` headers are stripped and
//! nothing is held.
//!
//! # Key behaviors
//!
//! - **No replay or history**: messages published when nobody holds a channel
//!   are dropped and `publish` returns `0`. Clients reconnecting with
//!   `Last-Event-ID` do not receive past events automatically.
//! - **15-second keepalive**: idle held streams receive an SSE comment (`:\n\n`)
//!   every 15 seconds so reverse proxies do not time out the connection.
//! - **Slow clients**: a stream that falls more than `queue` messages behind is
//!   closed so it cannot slow down other subscribers. A client that stops
//!   reading altogether is closed after
//!   [`ServerBuilder::write_timeout`](crate::ServerBuilder::write_timeout).
//! - **Graceful shutdown**: every held stream closes automatically when the
//!   host starts draining.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::num::{NonZeroU32, NonZeroUsize};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use axum::body::Bytes;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast, mpsc, watch};

use crate::host::MaintenanceWake;
use crate::host_call::{HostCall, HostCalls};

/// How often an idle held stream writes an SSE comment line, so proxies keep
/// the connection open.
const HEARTBEAT: Duration = Duration::from_secs(15);

const HEARTBEAT_LINE: &[u8] = b":\n\n";

/// The longest `queue` a held stream may have, in messages.
const MAX_QUEUE: u32 = 65_536;

/// The longest channel name, in bytes.
const MAX_CHANNEL_BYTES: usize = 164;

/// The host call `Ripht\Stream\Native\publish` makes.
#[doc(hidden)]
pub const PUBLISH_CALL: &str = "ripht-stream-publish";

/// Marks an absent `event` or `id` in a publish payload.
const ABSENT: u32 = u32::MAX;

/// Capacity and memory limits for held Server-Sent Events streams, passed to
/// [`HostRouterConfig::held_streams`](crate::HostRouterConfig::held_streams).
///
/// | Setting | Default | When exceeded |
/// |---|---|---|
/// | `max_streams` | `10,000` | New grant is answered `503` with `Retry-After: 5` and counted in [`HostSnapshot::held_stream_refused`](crate::HostSnapshot::held_stream_refused) |
/// | `queue` | `64` messages (`1..=65,536`, rounded up to a power of two per channel) | Slow stream is closed so the browser reconnects |
/// | `max_message_bytes` | `64 KiB` (data only, excluding `event`/`id`) | Publish fails with [`StreamError::InvalidMessage`] |
/// | `max_buffered_bytes` | `256 MiB` total queued message bytes across the server | Publish fails with [`StreamError::Full`] and writes nothing |
///
/// Each active channel reserves its full `queue` slot ring up front (outside
/// `max_buffered_bytes`), so keep `queue` modest. Each held stream uses a
/// socket and a lightweight Tokio task, so the OS open-file descriptor limit is
/// the practical upper bound on `max_streams`.
///
/// # Examples
///
/// ```
/// use std::num::{NonZeroU32, NonZeroUsize};
/// use ripht_host::HeldStreams;
///
/// let limits = HeldStreams::default()
///     .max_streams(NonZeroUsize::new(2_000).expect("nonzero"))
///     .queue(NonZeroU32::new(128).expect("nonzero"))?
///     .max_message_bytes(NonZeroUsize::new(16 * 1024).expect("16 KiB"));
/// # let _ = limits;
/// # Ok::<(), ripht_host::HeldStreamsError>(())
/// ```
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeldStreams {
    max_streams: usize,
    queue: usize,
    max_message_bytes: usize,
    max_buffered_bytes: usize,
}

impl Default for HeldStreams {
    fn default() -> Self {
        Self {
            max_streams: 10_000,
            queue: 64,
            max_message_bytes: 64 * 1024,
            max_buffered_bytes: 256 * 1024 * 1024,
        }
    }
}

impl HeldStreams {
    /// Sets how many streams the host holds at once.
    #[must_use]
    pub fn max_streams(mut self, streams: NonZeroUsize) -> Self {
        self.max_streams = streams.get().min(Semaphore::MAX_PERMITS);
        self
    }

    pub(crate) fn limit(self) -> usize {
        self.max_streams
    }

    /// Sets how many published messages one stream may fall behind: a stream
    /// is cut off once it falls more than `queue` messages behind its channel.
    /// A burst published faster than the host reads it may run up to the next
    /// power of two first.
    ///
    /// # Errors
    ///
    /// Returns [`HeldStreamsError::QueueTooLarge`] when `messages` is over 65 536.
    pub fn queue(mut self, messages: NonZeroU32) -> Result<Self, HeldStreamsError> {
        if messages.get() > MAX_QUEUE {
            return Err(HeldStreamsError::QueueTooLarge);
        }

        self.queue = messages.get() as usize;

        Ok(self)
    }

    /// Sets the largest message data, in bytes, a publish accepts.
    #[must_use]
    pub fn max_message_bytes(mut self, bytes: NonZeroUsize) -> Self {
        self.max_message_bytes = bytes.get();
        self
    }

    /// Sets how many formatted message bytes the hub holds at once.
    #[must_use]
    pub fn max_buffered_bytes(mut self, bytes: NonZeroUsize) -> Self {
        self.max_buffered_bytes = bytes.get();
        self
    }
}

/// A [`HeldStreams`] limit outside its range.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HeldStreamsError {
    /// `queue` is over 65 536 messages.
    QueueTooLarge,
}

impl fmt::Display for HeldStreamsError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a held stream's queue is 1 to 65536 messages")
    }
}

impl std::error::Error for HeldStreamsError {}

/// One Server-Sent Event published through [`StreamHub::publish`].
///
/// Supply plain data (no `data:` prefix needed); the host formats the SSE wire
/// syntax once per publish, splitting CRLF, CR, and LF into separate `data:`
/// lines.
///
/// # Examples
///
/// ```
/// use ripht_host::StreamMessage;
///
/// let message = StreamMessage::new("paid")
///     .event("invoice.updated")
///     .id("42");
///
/// assert_eq!(message.event.as_deref(), Some("invoice.updated"));
/// assert_eq!(message.id.as_deref(), Some("42"));
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub struct StreamMessage {
    /// The message body. Each CRLF, CR or LF starts a new `data:` line.
    pub data: Bytes,
    /// The SSE event name.
    pub event: Option<String>,
    /// The SSE event id.
    pub id: Option<String>,
}

impl StreamMessage {
    /// A message with `data` and no event name or id.
    pub fn new(data: impl Into<Bytes>) -> Self {
        Self {
            data: data.into(),
            event: None,
            id: None,
        }
    }

    /// Names the event; a browser dispatches it to listeners of that name.
    #[must_use]
    pub fn event(mut self, event: impl Into<String>) -> Self {
        self.event = Some(event.into());
        self
    }

    /// Sets the event id a browser sends back as `Last-Event-ID`.
    #[must_use]
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }
}

/// A publish the hub refused; nothing was written to any stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum StreamError {
    /// The channel name is not 1 to 164 bytes of `A-Z a-z 0-9 _ - = @ , . ;`.
    InvalidChannel,
    /// The message can't be written as one SSE event.
    InvalidMessage(&'static str),
    /// The message would take the hub past `max_buffered_bytes`.
    Full,
}

impl fmt::Display for StreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidChannel => formatter
                .write_str("a channel is 1 to 164 bytes of letters, digits and _ - = @ , . ;"),
            Self::InvalidMessage(reason) => formatter.write_str(reason),
            Self::Full => formatter.write_str("the stream hub is holding max_buffered_bytes"),
        }
    }
}

impl std::error::Error for StreamError {}

/// Central publish/close handle for a host's held Server-Sent Events channels.
///
/// Obtain one from [`RunningServer::streams`](crate::RunningServer::streams),
/// [`PhpPool::streams`](crate::PhpPool::streams), or
/// [`HostRuntime::streams`](crate::HostRuntime::streams). Clones share the same
/// hub and can publish from any task in the process.
///
/// Channels hold no history: publishing to a channel with no listeners drops
/// the message and returns `Ok(0)`. Slow listeners that fall more than `queue`
/// messages behind are disconnected instead of slowing other clients.
///
/// # Examples
///
/// ```rust
/// use ripht_host::{RunningServer, StreamError, StreamMessage};
///
/// fn notify_paid(server: &RunningServer) -> Result<usize, StreamError> {
///     server
///         .streams()
///         .publish("updates", StreamMessage::new("paid").event("note"))
/// }
/// ```
#[derive(Clone)]
pub struct StreamHub {
    inner: Arc<Hub>,
}

struct Hub {
    state: Mutex<HubState>,
    limits: OnceLock<Limits>,
    buffered: Arc<AtomicUsize>,
    refused: AtomicU64,
    wake: MaintenanceWake,
}

struct HubState {
    admitting: bool,
    next_channel: u64,
    channels: HashMap<String, Channel>,
}

/// One channel's broadcast. Dropping it ends every stream on the channel:
/// `ended` closes, so a stream waiting on a client that stopped reading ends
/// as well.
struct Channel {
    id: u64,
    sender: broadcast::Sender<Bytes>,
    ended: watch::Sender<()>,
}

struct Limits {
    settings: HeldStreams,
    permits: Arc<Semaphore>,
}

impl fmt::Debug for StreamHub {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamHub")
            .field("held", &self.held())
            .finish_non_exhaustive()
    }
}

impl StreamHub {
    pub(crate) fn new(wake: MaintenanceWake) -> Self {
        Self {
            inner: Arc::new(Hub {
                state: Mutex::new(HubState {
                    admitting: true,
                    next_channel: 0,
                    channels: HashMap::new(),
                }),
                limits: OnceLock::new(),
                buffered: Arc::new(AtomicUsize::new(0)),
                refused: AtomicU64::new(0),
                wake,
            }),
        }
    }

    /// Writes `message` to every stream held on `channel` and returns how many
    /// there were.
    ///
    /// `0` means nobody holds the channel and the message is gone: the hub
    /// keeps no history. A stream more than `queue` messages behind ends
    /// instead of slowing the others, and its client loses what was published
    /// in between.
    ///
    /// # Errors
    ///
    /// Nothing is written when the hub refuses the message:
    /// [`StreamError::InvalidChannel`] for a channel name outside the rule,
    /// [`StreamError::InvalidMessage`] for CR or LF in `event` or `id`, NUL in
    /// `id`, or data over `max_message_bytes`, and [`StreamError::Full`] when
    /// the formatted message would take the hub past `max_buffered_bytes`.
    pub fn publish(&self, channel: &str, message: StreamMessage) -> Result<usize, StreamError> {
        if !is_channel(channel) {
            return Err(StreamError::InvalidChannel);
        }

        let settings = self.settings();
        let event = sse_event(&message, settings.max_message_bytes)?;
        let state = self.lock();
        let Some(channel) = state.channels.get(channel) else {
            return Ok(0);
        };
        let charge = Charge::take(
            &self.inner.buffered,
            event.len(),
            settings.max_buffered_bytes,
        )
        .ok_or(StreamError::Full)?;

        Ok(channel
            .sender
            .send(Bytes::from_owner(Charged {
                bytes: event,
                _charge: charge,
            }))
            .unwrap_or(0))
    }

    /// Ends every stream held on `channel` now; messages not yet written to a
    /// client are dropped.
    pub fn close(&self, channel: &str) {
        self.lock().channels.remove(channel);
    }

    /// Sets the hub's limits; the first call wins.
    pub(crate) fn enable(&self, settings: HeldStreams) {
        let _ = self.inner.limits.get_or_init(|| Limits {
            settings,
            permits: Arc::new(Semaphore::new(settings.max_streams)),
        });
    }

    /// Admits a hold on `channel`: none once the hub is shut, a refusal when
    /// `max_streams` are held, otherwise a permit and a subscription, all
    /// under the lock `shut` takes.
    pub(crate) fn hold(&self, channel: &str) -> HoldAttempt {
        let Some(limits) = self.inner.limits.get() else {
            return HoldAttempt::Closed;
        };
        let mut state = self.lock();

        if !state.admitting {
            return HoldAttempt::Closed;
        }

        let Ok(permit) = Arc::clone(&limits.permits).try_acquire_owned() else {
            self.inner.refused.fetch_add(1, Ordering::Relaxed);
            self.inner.wake.notify();
            return HoldAttempt::Refused;
        };
        let permit = HoldPermit::new(permit, self.inner.wake.clone());

        let next = state.next_channel;
        let channel_state = state
            .channels
            .entry(channel.to_owned())
            .or_insert_with(|| Channel {
                id: next,
                sender: broadcast::channel(limits.settings.queue).0,
                ended: watch::Sender::new(()),
            });
        let id = channel_state.id;
        let receiver = channel_state.sender.subscribe();
        let ended = channel_state.ended.subscribe();

        if id == next {
            state.next_channel += 1;
        }

        HoldAttempt::Held(
            Hold {
                receiver,
                ended,
                queue: limits.settings.queue,
                _subscription: Subscription {
                    hub: Arc::clone(&self.inner),
                    channel: channel.to_owned(),
                    id,
                },
            },
            permit,
        )
    }

    /// Admits no more holds and ends every held stream.
    pub(crate) fn shut(&self) {
        let mut state = self.lock();

        state.admitting = false;
        state.channels.clear();
    }

    pub(crate) fn held(&self) -> usize {
        self.inner.limits.get().map_or(0, |limits| {
            limits.settings.max_streams - limits.permits.available_permits()
        })
    }

    pub(crate) fn refused(&self) -> u64 {
        self.inner.refused.load(Ordering::Relaxed)
    }

    /// Adds the handler `Ripht\Stream\Native\publish` calls to `calls`.
    pub(crate) fn serve_publish_call(&self, calls: &mut HostCalls) {
        let hub = self.clone();

        let publish = move |call: HostCall| {
            let published = decode_publish(call.payload())
                .and_then(|(channel, message)| hub.publish(&channel, message));

            async move {
                published
                    .map(|count| Bytes::copy_from_slice(&(count as u64).to_le_bytes()))
                    .map_err(|error| error.to_string())
            }
        };

        calls
            .register(PUBLISH_CALL, publish)
            .expect("PHP can call the publish name");
    }

    fn settings(&self) -> HeldStreams {
        self.inner
            .limits
            .get()
            .map_or_else(HeldStreams::default, |limits| limits.settings)
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.inner.lock()
    }
}

impl Hub {
    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a grant got from the hub.
pub(crate) enum HoldAttempt {
    /// The permit belongs with the response body, so the stream counts as held
    /// until the body is dropped.
    Held(Hold, HoldPermit),
    /// `max_streams` streams are already held.
    Refused,
    /// Holds are disabled, or the host is shutting down.
    Closed,
}

/// One held stream's place in its channel.
///
/// Fields drop in order, so the receiver leaves the channel before the
/// subscription checks whether it was the last one.
pub(crate) struct Hold {
    receiver: broadcast::Receiver<Bytes>,
    ended: watch::Receiver<()>,
    queue: usize,
    _subscription: Subscription,
}

impl Hold {
    /// Writes the channel's messages to `body` until the client leaves, the
    /// stream falls more than `queue` messages behind, or the channel ends.
    ///
    /// Messages wait in a backlog while the client is slow, so a client that
    /// stops reading is cut off after `queue` more, not left holding its
    /// stream.
    pub(crate) async fn serve(mut self, body: mpsc::Sender<Result<Bytes, io::Error>>) {
        let start = tokio::time::Instant::now() + HEARTBEAT;
        let mut heartbeat = tokio::time::interval_at(start, HEARTBEAT);
        let mut backlog = VecDeque::new();

        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                () = channel_ended(&mut self.ended) => return,
                reserved = body.reserve(), if !backlog.is_empty() => match reserved {
                    Ok(slot) => slot.send(Ok(backlog.pop_front().expect("a waiting message"))),
                    Err(_) => return,
                },
                () = body.closed(), if backlog.is_empty() => return,
                received = self.receiver.recv() => match received {
                    Ok(bytes) if backlog.len() < self.queue => backlog.push_back(bytes),
                    _ => return,
                },
                _ = heartbeat.tick(), if backlog.is_empty() => {
                    backlog.push_back(Bytes::from_static(HEARTBEAT_LINE));
                }
            }
        }
    }
}

/// Waits until the channel is closed, or the hub shut.
async fn channel_ended(ended: &mut watch::Receiver<()>) {
    while ended.changed().await.is_ok() {}
}

struct Subscription {
    hub: Arc<Hub>,
    channel: String,
    id: u64,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        let mut state = self.hub.lock();

        if state
            .channels
            .get(&self.channel)
            .is_some_and(|channel| channel.id == self.id && channel.sender.receiver_count() == 0)
        {
            state.channels.remove(&self.channel);
        }
    }
}

/// A held stream's share of `max_streams`.
pub(crate) struct HoldPermit {
    permit: Option<OwnedSemaphorePermit>,
    wake: MaintenanceWake,
}

impl HoldPermit {
    fn new(permit: OwnedSemaphorePermit, wake: MaintenanceWake) -> Self {
        wake.notify();

        Self {
            permit: Some(permit),
            wake,
        }
    }
}

impl Drop for HoldPermit {
    fn drop(&mut self) {
        drop(self.permit.take());
        self.wake.notify();
    }
}

/// Bytes counted against `max_buffered_bytes` until the last holder drops them.
struct Charge {
    buffered: Arc<AtomicUsize>,
    bytes: usize,
}

impl Charge {
    fn take(buffered: &Arc<AtomicUsize>, bytes: usize, limit: usize) -> Option<Self> {
        buffered
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|total| *total <= limit)
            })
            .ok()?;

        Some(Self {
            buffered: Arc::clone(buffered),
            bytes,
        })
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        self.buffered.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

struct Charged {
    bytes: Vec<u8>,
    _charge: Charge,
}

impl AsRef<[u8]> for Charged {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Whether `channel` is 1 to 164 bytes of `A-Z a-z 0-9 _ - = @ , . ;`.
pub(crate) fn is_channel(channel: &str) -> bool {
    (1..=MAX_CHANNEL_BYTES).contains(&channel.len())
        && channel
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-=@,.;".contains(&byte))
}

/// Formats `message` as one SSE event, one `data:` line per logical line.
fn sse_event(message: &StreamMessage, max_data: usize) -> Result<Vec<u8>, StreamError> {
    if message.data.len() > max_data {
        return Err(StreamError::InvalidMessage(
            "the message data is larger than max_message_bytes",
        ));
    }
    if message
        .event
        .as_ref()
        .is_some_and(|event| event.contains(['\r', '\n']))
    {
        return Err(StreamError::InvalidMessage(
            "an event name cannot contain CR or LF",
        ));
    }
    if message
        .id
        .as_ref()
        .is_some_and(|id| id.contains(['\r', '\n', '\0']))
    {
        return Err(StreamError::InvalidMessage(
            "an event id cannot contain CR, LF or NUL",
        ));
    }

    let mut event = Vec::with_capacity(message.data.len() + 32);

    for (field, value) in [("event: ", &message.event), ("id: ", &message.id)] {
        if let Some(value) = value {
            event.extend_from_slice(field.as_bytes());
            event.extend_from_slice(value.as_bytes());
            event.push(b'\n');
        }
    }

    let mut rest = &message.data[..];

    loop {
        let end = rest.iter().position(|byte| matches!(byte, b'\r' | b'\n'));

        event.extend_from_slice(b"data: ");
        event.extend_from_slice(&rest[..end.unwrap_or(rest.len())]);
        event.push(b'\n');

        let Some(end) = end else {
            break;
        };

        rest = match &rest[end..] {
            [b'\r', b'\n', ..] => &rest[end + 2..],
            _ => &rest[end + 1..],
        };
    }

    event.push(b'\n');

    Ok(event)
}

/// Encodes a publish for the `ripht-stream-publish` host call.
///
/// Each field is a little-endian `u32` length and its bytes; an absent `event`
/// or `id` is the length `u32::MAX`. Only `Ripht\Stream\Native\publish` sends
/// it.
#[doc(hidden)]
pub fn encode_publish(
    channel: &[u8],
    data: &[u8],
    event: Option<&[u8]>,
    id: Option<&[u8]>,
) -> Vec<u8> {
    let mut payload = Vec::with_capacity(16 + channel.len() + data.len());

    for field in [Some(channel), Some(data), event, id] {
        match field {
            Some(bytes) => {
                payload.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
                payload.extend_from_slice(bytes);
            }
            None => payload.extend_from_slice(&ABSENT.to_le_bytes()),
        }
    }

    payload
}

fn decode_publish(payload: &[u8]) -> Result<(String, StreamMessage), StreamError> {
    const MALFORMED: StreamError = StreamError::InvalidMessage("the publish payload is malformed");

    let mut rest = payload;
    let mut fields = [None, None, None, None];

    for field in &mut fields {
        let (length, tail) = rest.split_first_chunk::<4>().ok_or(MALFORMED)?;
        let length = u32::from_le_bytes(*length);

        rest = tail;

        if length == ABSENT {
            continue;
        }

        let (bytes, tail) = rest.split_at_checked(length as usize).ok_or(MALFORMED)?;

        *field = Some(bytes);
        rest = tail;
    }

    let [Some(channel), Some(data), event, id] = fields else {
        return Err(MALFORMED);
    };
    if !rest.is_empty() {
        return Err(MALFORMED);
    }

    let channel = std::str::from_utf8(channel).map_err(|_| StreamError::InvalidChannel)?;
    let text = |bytes: &[u8], reason| {
        String::from_utf8(bytes.to_vec()).map_err(|_| StreamError::InvalidMessage(reason))
    };
    let mut message = StreamMessage::new(Bytes::copy_from_slice(data));

    message.event = event
        .map(|event| text(event, "an event name must be UTF-8"))
        .transpose()?;
    message.id = id
        .map(|id| text(id, "an event id must be UTF-8"))
        .transpose()?;

    Ok((channel.to_owned(), message))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub(settings: HeldStreams) -> StreamHub {
        let hub = StreamHub::new(MaintenanceWake::channel().0);

        hub.enable(settings);
        hub
    }

    fn held(hub: &StreamHub, channel: &str) -> (Hold, HoldPermit) {
        match hub.hold(channel) {
            HoldAttempt::Held(hold, permit) => (hold, permit),
            HoldAttempt::Refused => panic!("{channel} refused"),
            HoldAttempt::Closed => panic!("{channel} closed"),
        }
    }

    fn buffered(hub: &StreamHub) -> usize {
        hub.inner.buffered.load(Ordering::Acquire)
    }

    fn formatted(message: StreamMessage) -> String {
        String::from_utf8(sse_event(&message, 1024).expect("a valid message")).expect("text")
    }

    #[test]
    fn data_splits_on_every_line_ending_into_data_lines() {
        assert_eq!(
            formatted(StreamMessage::new("a\r\nb\rc\nd").event("paid").id("7")),
            "event: paid\nid: 7\ndata: a\ndata: b\ndata: c\ndata: d\n\n"
        );
        assert_eq!(formatted(StreamMessage::new("")), "data: \n\n");
        assert_eq!(
            formatted(StreamMessage::new("end\n")),
            "data: end\ndata: \n\n"
        );
    }

    #[test]
    fn line_breaks_in_fields_and_oversized_data_are_refused_and_write_nothing() {
        let hub = hub(HeldStreams::default().max_message_bytes(NonZeroUsize::new(4).unwrap()));
        let (mut hold, _permit) = held(&hub, "orders");

        for message in [
            StreamMessage::new("x").event("a\nb"),
            StreamMessage::new("x").event("a\rb"),
            StreamMessage::new("x").id("a\nb"),
            StreamMessage::new("x").id("a\0b"),
            StreamMessage::new("12345"),
        ] {
            assert!(matches!(
                hub.publish("orders", message),
                Err(StreamError::InvalidMessage(_))
            ));
        }

        assert_eq!(hub.publish("orders", StreamMessage::new("1234")), Ok(1));
        assert_eq!(
            hold.receiver.try_recv().expect("one message"),
            "data: 1234\n\n"
        );
        assert!(hold.receiver.try_recv().is_err());
    }

    #[test]
    fn a_channel_is_one_to_164_bytes_of_the_pusher_set() {
        for valid in ["a", "private-orders.4821", "A-z_0=9@,.;", &"c".repeat(164)] {
            assert!(is_channel(valid), "{valid}");
        }
        for invalid in ["", "has space", "slash/name", "é", &"c".repeat(165)] {
            assert!(!is_channel(invalid), "{invalid}");
        }

        assert_eq!(
            hub(HeldStreams::default()).publish("no space", StreamMessage::new("x")),
            Err(StreamError::InvalidChannel)
        );
    }

    #[test]
    fn a_channel_nobody_holds_takes_nothing_and_counts_zero() {
        let hub = hub(HeldStreams::default());

        assert_eq!(hub.publish("orders", StreamMessage::new("x")), Ok(0));
        assert_eq!(buffered(&hub), 0);

        let hold = held(&hub, "orders");

        assert_eq!(hub.publish("orders", StreamMessage::new("x")), Ok(1));
        drop(hold);
        assert_eq!(hub.publish("orders", StreamMessage::new("x")), Ok(0));
        assert!(hub.lock().channels.is_empty());
    }

    #[test]
    fn a_publish_past_the_byte_bound_is_full_and_delivers_nothing() {
        let event = "data: 0123456789\n\n".len();
        let hub =
            hub(HeldStreams::default().max_buffered_bytes(NonZeroUsize::new(event * 2).unwrap()));
        let (mut hold, _permit) = held(&hub, "orders");

        assert_eq!(
            hub.publish("orders", StreamMessage::new("0123456789")),
            Ok(1)
        );
        assert_eq!(
            hub.publish("orders", StreamMessage::new("0123456789")),
            Ok(1)
        );
        assert_eq!(
            hub.publish("orders", StreamMessage::new("0123456789")),
            Err(StreamError::Full)
        );
        assert_eq!(buffered(&hub), event * 2);

        drop(hold.receiver.try_recv().expect("first"));
        drop(hold.receiver.try_recv().expect("second"));

        assert!(hold.receiver.try_recv().is_err());
        assert_eq!(buffered(&hub), 0);
    }

    /// The charge belongs to the bytes, so a message the ring evicted while a
    /// body still writes it stays counted.
    #[test]
    fn the_charge_stays_until_the_last_holder_drops_the_message() {
        let hub = hub(HeldStreams::default().queue(NonZeroU32::MIN).unwrap());
        let (mut hold, _permit) = held(&hub, "orders");

        hub.publish("orders", StreamMessage::new("first"))
            .expect("first");

        let writing = hold.receiver.try_recv().expect("the first message");
        let first = writing.len();

        hub.publish("orders", StreamMessage::new("second"))
            .expect("second");
        hub.publish("orders", StreamMessage::new("third"))
            .expect("third");

        assert_eq!(buffered(&hub), first + "data: third\n\n".len());

        drop(writing);

        assert_eq!(buffered(&hub), "data: third\n\n".len());
    }

    #[tokio::test]
    async fn a_lagging_stream_ends_alone() {
        let hub = hub(HeldStreams::default()
            .queue(NonZeroU32::new(2).unwrap())
            .unwrap());
        let (slow, _slow_permit) = held(&hub, "orders");
        let (fast, _fast_permit) = held(&hub, "orders");
        let (slow_body, mut slow_client) = mpsc::channel(1);
        let (fast_body, mut fast_client) = mpsc::channel(1);
        let slow_task = tokio::spawn(slow.serve(slow_body));
        let fast_task = tokio::spawn(fast.serve(fast_body));

        for message in 0..5 {
            hub.publish("orders", StreamMessage::new(message.to_string()))
                .expect("publish");

            let bytes = fast_client.recv().await.expect("fast").expect("bytes");

            assert_eq!(bytes, format!("data: {message}\n\n"));
        }

        let mut slow_received = 0;

        while slow_client.recv().await.is_some() {
            slow_received += 1;
        }

        slow_task.await.expect("slow stream task");
        assert!(slow_received < 5, "{slow_received}");
        assert!(!fast_task.is_finished());
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_stream_writes_a_comment_every_fifteen_seconds() {
        let hub = hub(HeldStreams::default());
        let (hold, _permit) = held(&hub, "orders");
        let (body, mut client) = mpsc::channel(1);
        let task = tokio::spawn(hold.serve(body));

        tokio::time::advance(HEARTBEAT - Duration::from_millis(1)).await;
        assert!(client.try_recv().is_err());

        assert_eq!(
            client.recv().await.expect("heartbeat").expect("bytes"),
            HEARTBEAT_LINE
        );

        drop(client);
        task.await.expect("the stream ends with its client");
    }

    /// A client that stopped reading leaves its stream waiting to write; the
    /// end of its channel still ends it, and its body with it.
    #[tokio::test(start_paused = true)]
    async fn shut_and_close_end_a_stream_whose_client_stopped_reading() {
        for end in [StreamHub::shut as fn(&StreamHub), |hub| hub.close("orders")] {
            let hub = hub(HeldStreams::default());
            let (hold, permit) = held(&hub, "orders");
            let (body, mut client) = mpsc::channel(1);
            let task = tokio::spawn(hold.serve(body));

            hub.publish("orders", StreamMessage::new("read"))
                .expect("first");
            hub.publish("orders", StreamMessage::new("unread"))
                .expect("second");
            tokio::time::sleep(Duration::from_millis(10)).await;
            assert!(!task.is_finished(), "the stream waits on its client");

            end(&hub);

            tokio::time::timeout(Duration::from_secs(20), task)
                .await
                .expect("the stream ends without its client")
                .expect("stream task");
            assert_eq!(hub.held(), 1, "the body still holds the permit");

            assert!(client.recv().await.is_some());
            assert!(client.recv().await.is_none(), "the body ends");
            drop((client, permit));
            assert_eq!(hub.held(), 0);
        }
    }

    #[test]
    fn past_max_streams_a_grant_is_refused_and_counted() {
        let hub = hub(HeldStreams::default().max_streams(NonZeroUsize::MIN));
        let hold = held(&hub, "a");

        assert!(matches!(hub.hold("b"), HoldAttempt::Refused));
        assert_eq!((hub.held(), hub.refused()), (1, 1));

        drop(hold);

        assert!(matches!(hub.hold("b"), HoldAttempt::Held(..)));
    }

    /// A full hub that shuts refuses nothing: a late head ends after PHP's
    /// body instead of a 503.
    #[test]
    fn a_shut_hub_admits_nothing_even_when_full() {
        let hub = hub(HeldStreams::default().max_streams(NonZeroUsize::MIN));
        let (_hold, _permit) = held(&hub, "orders");

        hub.shut();

        assert!(matches!(hub.hold("orders"), HoldAttempt::Closed));
        assert_eq!((hub.held(), hub.refused()), (1, 0));
    }

    #[test]
    fn a_queue_over_65536_messages_is_refused() {
        let queue = |messages| HeldStreams::default().queue(NonZeroU32::new(messages).unwrap());

        assert_eq!(queue(65_536).map(|limits| limits.queue), Ok(65_536));
        assert_eq!(queue(65_537), Err(HeldStreamsError::QueueTooLarge));
    }

    #[test]
    fn a_publish_payload_round_trips() {
        let payload = encode_publish(b"orders", b"a\nb", Some(b"paid"), None);
        let (channel, message) = decode_publish(&payload).expect("decodes");

        assert_eq!(channel, "orders");
        assert_eq!(message, StreamMessage::new("a\nb").event("paid"));
        assert!(decode_publish(&payload[..payload.len() - 1]).is_err());
        assert!(decode_publish(&encode_publish(b"o", b"", None, Some(b"\xff"))).is_err());
    }
}
