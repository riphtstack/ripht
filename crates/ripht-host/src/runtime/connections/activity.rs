//! What one client connection is doing, and when the server ends it.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use http_body::{Body as HttpBody, Frame, SizeHint};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::ConnectionLimits;
use crate::access::ClosedByServer;

/// HTTP/2 control frames, such as the answer to a ping, fit in a write of this
/// size. They go out whether or not the client takes its answers.
const CONTROL_WRITE: usize = 64;

/// How long the end of an answer may take to reach an HTTP/2 client that opens
/// its window no further, once the connection is closing.
const LAST_BYTES: Duration = Duration::from_secs(5);

/// How long an HTTP/2 client may take to confirm that it sends no more
/// requests.
const GOODBYE: Duration = Duration::from_secs(1);

/// How long a connection stays open after it was accepted or last used. Its next
/// request may have arrived without having been read.
const RECENT: Duration = Duration::from_millis(100);

/// Shared by a connection's task, its transport and its requests.
pub(super) struct Activity {
    state: Mutex<State>,
    closing: Notify,
    closed_by_server: ClosedByServer,
}

struct State {
    /// Requests whose answer has not ended.
    open: usize,
    /// Open requests with bytes the client has not made room for.
    unread: usize,
    /// Whether the transport holds bytes back.
    writing: bool,
    /// Whether a request ever arrived.
    used: bool,
    /// When a request last began, moved on or ended, or an answer's bytes went
    /// out.
    active_at: Instant,
    closing_at: Option<Instant>,
}

/// What a connection's task does next.
pub(super) enum Next {
    /// Asks again at this instant.
    Wait(Instant),
    /// Takes no more requests, and asks again at this instant.
    Finish(Instant),
    /// Drops the connection.
    End,
    /// Drops the connection, whose client takes no more bytes.
    Stalled,
}

impl Activity {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                open: 0,
                unread: 0,
                writing: false,
                used: false,
                active_at: Instant::now(),
                closing_at: None,
            }),
            closing: Notify::new(),
            closed_by_server: ClosedByServer::default(),
        }
    }

    /// Asks the connection to end once its open requests have their answers.
    pub(super) fn close(&self) {
        self.lock().closing_at.get_or_insert_with(Instant::now);
        self.closing.notify_one();
    }

    /// The server ends the connection whether or not requests are open on it.
    pub(super) fn cut_off(&self) {
        self.closed_by_server.set();
    }

    /// Completes when another task calls [`Self::close`].
    pub(super) async fn closing(&self) {
        self.closing.notified().await;
    }

    pub(super) fn next(&self, limits: &ConnectionLimits) -> Next {
        let now = Instant::now();
        let mut state = self.lock();

        if state.open > 0 || state.writing {
            let stalls_at = (state.open > 0 && state.unread == state.open)
                .then(|| state.active_at + limits.write_timeout);

            return match (stalls_at, state.closing_at) {
                (Some(at), _) if at <= now => {
                    self.cut_off();

                    Next::Stalled
                }
                (_, Some(_)) => Next::Finish(now + GOODBYE),
                (Some(at), None) => Next::Wait(at),
                (None, None) => Next::Wait(now + limits.idle_timeout.min(limits.write_timeout)),
            };
        }

        let idle_at = state.active_at + limits.idle_timeout;

        if state.closing_at.is_none() && now < idle_at {
            return Next::Wait(idle_at);
        }

        let closing_at = *state.closing_at.get_or_insert(now);
        let ends_at = if state.used {
            (state.active_at + LAST_BYTES).max(closing_at + GOODBYE)
        } else {
            state.active_at + RECENT
        };

        match state.used {
            _ if now >= ends_at => Next::End,
            true => Next::Finish(ends_at),
            false => Next::Wait(ends_at),
        }
    }

    /// Since when the connection does nothing, if it can make room for another.
    pub(super) fn idle_since(&self) -> Option<Instant> {
        let state = self.lock();
        let idle = state.open == 0
            && !state.writing
            && state.closing_at.is_none()
            && state.active_at.elapsed() >= RECENT;

        idle.then_some(state.active_at)
    }

    pub(super) fn wrote(&self, bytes: usize) {
        if bytes > CONTROL_WRITE {
            self.lock().active_at = Instant::now();
        }
    }

    pub(super) fn set_writing(&self, writing: bool) {
        self.lock().writing = writing;
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// One request, from its head to the end of its answer.
pub(super) struct OpenRequest {
    activity: Arc<Activity>,
    unread: bool,
    /// Whether an HTTP/2 stream carries the connection of a protocol it was
    /// upgraded to. Nothing tells when that ends, so it counts as open.
    tunnel: bool,
}

impl OpenRequest {
    pub(super) fn begin(activity: &Arc<Activity>) -> Self {
        let mut state = activity.lock();

        state.open += 1;
        state.used = true;
        state.active_at = Instant::now();
        drop(state);

        Self {
            activity: Arc::clone(activity),
            unread: false,
            tunnel: false,
        }
    }

    pub(super) fn closed_by_server(&self) -> ClosedByServer {
        self.activity.closed_by_server.clone()
    }

    pub(super) fn becomes_tunnel(&mut self) {
        self.tunnel = true;
    }

    /// The connection asked for more of the answer, which it does once it has
    /// room for it, and `unread` says whether it got some.
    fn polled(&mut self, unread: bool) {
        if !self.unread && !unread {
            return;
        }

        let mut state = self.activity.lock();

        state.unread = state.unread - usize::from(self.unread) + usize::from(unread);
        state.active_at = Instant::now();
        drop(state);
        self.unread = unread;
    }
}

impl Drop for OpenRequest {
    fn drop(&mut self) {
        let mut state = self.activity.lock();

        state.unread -= usize::from(self.unread);
        state.open -= usize::from(!self.tunnel);
        state.active_at = Instant::now();
    }
}

/// An answer's body, whose end is the end of its request.
pub(super) struct AnswerBody {
    body: Body,
    request: OpenRequest,
}

impl AnswerBody {
    pub(super) fn new(body: Body, request: OpenRequest) -> Self {
        Self { body, request }
    }
}

impl HttpBody for AnswerBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let polled = Pin::new(&mut self.body).poll_frame(context);

        self.request
            .polled(matches!(polled, Poll::Ready(Some(Ok(_)))));

        polled
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn a_connection_is_idle_only_without_an_open_request() {
        let limits = ConnectionLimits::default();
        let activity = Arc::new(Activity::new());
        let request = OpenRequest::begin(&activity);

        tokio::time::advance(limits.idle_timeout * 10).await;
        assert!(matches!(activity.next(&limits), Next::Wait(_)));
        assert_eq!(activity.idle_since(), None);

        let ended = Instant::now();

        drop(request);
        tokio::time::advance(limits.idle_timeout).await;
        assert_eq!(activity.idle_since(), Some(ended));
        assert!(matches!(activity.next(&limits), Next::Finish(_)));
    }
}
