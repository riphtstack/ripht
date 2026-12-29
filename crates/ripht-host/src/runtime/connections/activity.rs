//! What one client connection is doing, and when the server ends it.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::Version;
use http_body::{Body as HttpBody, Frame, SizeHint};
use tokio::sync::Notify;
use tokio::time::Instant;

use super::ConnectionLimits;
use crate::access::ClosedByServer;

/// The most a response hands to HTTP/2 at once, so that a large frame shows
/// whether its client takes it.
const PIECE: usize = 16 * 1024;

/// How long a connection stays open after it was accepted or last used. Its next
/// request may have arrived without having been read.
const RECENT: Duration = Duration::from_millis(100);

/// How long a new connection has for its first request before it can be closed
/// to make room.
const FIRST_REQUEST: Duration = Duration::from_secs(1);

/// How long a closing connection waits for the rest of a first request, for an
/// event stream to end by itself, and for an HTTP/2 client to confirm that it
/// sends no more requests.
const GOODBYE: Duration = Duration::from_secs(1);

/// How long the end of a response may take to reach an HTTP/2 client that opens
/// its window no further, once the connection is closing.
pub(super) const LAST_BYTES: Duration = Duration::from_secs(5);

/// Shared by a connection's task, its transport and its requests.
pub(super) struct Activity {
    state: Mutex<State>,
    closing: Notify,
    closed_by_server: ClosedByServer,
}

struct State {
    /// The protocol of its requests, once one has arrived.
    version: Option<Version>,
    /// Requests whose response has not ended.
    open: usize,
    /// Those of them that return an event stream.
    event_streams: usize,
    /// Those of them whose client has not made room for all they have. Only
    /// HTTP/2 counts them: over HTTP/1.1 the transport holds the bytes back.
    unread: usize,
    /// Whether the transport holds bytes back.
    writing: bool,
    /// HTTP/2 requests that became the connection of another protocol, such as a
    /// WebSocket. Only HTTP/2 knows when one ends.
    tunnels: usize,
    /// When a request last began, moved on or ended.
    active_at: Instant,
    closing_at: Option<Instant>,
}

/// What a connection's task does next.
#[derive(Debug, PartialEq)]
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

impl State {
    fn is_busy(&self) -> bool {
        self.open > 0 || self.writing
    }

    /// When its client has taken no bytes for the write limit, if every response
    /// waits for it. A tunnel may still be in use.
    fn stalls_at(&self, limits: &ConnectionLimits) -> Option<Instant> {
        (self.open > 0 && self.unread == self.open && self.tunnels == 0)
            .then(|| self.active_at + limits.write_timeout)
    }

    /// When a connection that closes since `closing_at` is dropped, unless it
    /// ends by itself. One with a response under way is not.
    fn ends_at(&self, closing_at: Instant) -> Option<Instant> {
        let endless = self.event_streams + self.tunnels > 0;

        if self.open > self.event_streams || self.writing && !endless {
            return None;
        }

        let goodbye = closing_at + GOODBYE;

        Some(match self.version {
            Some(_) if endless => goodbye.max(self.active_at + GOODBYE),
            Some(Version::HTTP_2) => goodbye.max(self.active_at + LAST_BYTES),
            _ => goodbye,
        })
    }
}

impl Activity {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(State {
                version: None,
                open: 0,
                event_streams: 0,
                unread: 0,
                writing: false,
                tunnels: 0,
                active_at: Instant::now(),
                closing_at: None,
            }),
            closing: Notify::new(),
            closed_by_server: ClosedByServer::default(),
        }
    }

    /// Asks the connection to end once its open requests have their responses.
    pub(super) fn close(&self) {
        self.lock().closing_at.get_or_insert_with(Instant::now);
        self.closing.notify_one();
    }

    /// The server ends the connection whether or not requests are open on it.
    pub(super) fn cut_off(&self) {
        self.closed_by_server.set();
    }

    /// When the last request of an HTTP/2 connection moved on or ended.
    pub(super) fn http2_responded_at(&self) -> Option<Instant> {
        let state = self.lock();

        (state.version == Some(Version::HTTP_2)).then_some(state.active_at)
    }

    /// Completes when another task calls [`Self::close`].
    pub(super) async fn closing(&self) {
        self.closing.notified().await;
    }

    /// What the connection's task does now. The first rule that applies counts:
    ///
    /// 1. Every response has waited for its client for the write limit: the client
    ///    takes nothing, and the connection is dropped. An open tunnel keeps it.
    /// 2. It is not closing and something is open: it stays.
    /// 3. It is not closing and nothing has been open for the idle limit: it
    ///    closes. With tunnels it only takes no more requests, and HTTP/2 ends it
    ///    with the last of them.
    /// 4. It is closing:
    ///    - A new connection waits [`RECENT`] for its first request to be read.
    ///    - Responses under way are finished, however long they take.
    ///    - Event streams and tunnels, which may never end, have [`GOODBYE`] to
    ///      do so.
    ///    - With nothing open it ends by itself, or is dropped after [`GOODBYE`],
    ///      and over HTTP/2 no sooner than [`LAST_BYTES`] after its last response.
    ///
    /// Requests begin and end without waking the task. It looks again after the
    /// shorter of both limits, so a limit that begins to run after one look is
    /// over after the next.
    pub(super) fn next(&self, limits: &ConnectionLimits) -> Next {
        let now = Instant::now();
        let next_look = now + limits.idle_timeout.min(limits.write_timeout);
        let mut state = self.lock();
        let stalls_at = state.stalls_at(limits);

        if stalls_at.is_some_and(|stalls_at| stalls_at <= now) {
            self.cut_off();

            return Next::Stalled;
        }
        if state.closing_at.is_none() {
            let idle_at = state.active_at + limits.idle_timeout;

            if state.is_busy() {
                return Next::Wait(stalls_at.unwrap_or(next_look).min(next_look));
            }
            if now < idle_at {
                return Next::Wait(idle_at.min(next_look));
            }
            if state.tunnels > 0 {
                return Next::Finish(next_look);
            }
        }

        let closing_at = *state.closing_at.get_or_insert(now);
        let read_at = state.active_at + RECENT;

        if state.version.is_none() && now < read_at {
            return Next::Wait(read_at);
        }

        match state.ends_at(closing_at) {
            None => Next::Finish(now + GOODBYE),
            Some(ends_at) if now < ends_at => Next::Finish(ends_at),
            Some(_) => {
                self.cut_off();

                Next::End
            }
        }
    }

    /// Since when the connection does nothing, if it can make room for another.
    pub(super) fn idle_since(&self) -> Option<Instant> {
        let state = self.lock();
        let spared = match state.version {
            Some(_) => RECENT,
            None => FIRST_REQUEST,
        };
        let idle = !state.is_busy()
            && state.tunnels == 0
            && state.closing_at.is_none()
            && state.active_at.elapsed() >= spared;

        idle.then_some(state.active_at)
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

/// One request, from its head to the end of its response.
pub(super) struct OpenRequest {
    activity: Arc<Activity>,
    http2: bool,
    event_stream: bool,
    unread: bool,
}

impl OpenRequest {
    pub(super) fn begin(activity: &Arc<Activity>, version: Version) -> Self {
        let mut state = activity.lock();

        state.version = Some(version);
        state.open += 1;
        state.active_at = Instant::now();
        drop(state);

        Self {
            activity: Arc::clone(activity),
            http2: version == Version::HTTP_2,
            event_stream: false,
            unread: false,
        }
    }

    pub(super) fn closed_by_server(&self) -> ClosedByServer {
        self.activity.closed_by_server.clone()
    }

    pub(super) fn becomes_event_stream(&mut self) {
        let mut state = self.activity.lock();

        state.event_streams += 1;
        state.active_at = Instant::now();
        drop(state);
        self.event_stream = true;
    }

    pub(super) fn becomes_tunnel(&self) {
        self.activity.lock().tunnels += 1;
    }

    /// HTTP/2 asked for more of the response, which it does once the client has
    /// room for it, and `unread` says whether it got some.
    fn polled(&mut self, unread: bool) {
        if !self.unread && !unread {
            return;
        }

        let mut state = self.activity.lock();

        state.unread = state.unread - usize::from(self.unread) + usize::from(unread);
        // A close does not wait for an event stream, whatever it still sends.
        if !self.event_stream || state.closing_at.is_none() {
            state.active_at = Instant::now();
        }
        drop(state);
        self.unread = unread;
    }
}

impl Drop for OpenRequest {
    fn drop(&mut self) {
        let mut state = self.activity.lock();

        state.open -= 1;
        state.event_streams -= usize::from(self.event_stream);
        state.unread -= usize::from(self.unread);
        state.active_at = Instant::now();
    }
}

/// A response's body, whose end is the end of its request.
pub(super) struct ResponseBody {
    body: Body,
    /// What is left of a frame larger than [`PIECE`].
    rest: Bytes,
    request: OpenRequest,
}

impl ResponseBody {
    pub(super) fn new(body: Body, request: OpenRequest) -> Self {
        Self {
            body,
            rest: Bytes::new(),
            request,
        }
    }
}

impl HttpBody for ResponseBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if !self.request.http2 {
            return Pin::new(&mut self.body).poll_frame(context);
        }

        let mut polled = if self.rest.is_empty() {
            Pin::new(&mut self.body).poll_frame(context)
        } else {
            Poll::Ready(Some(Ok(Frame::data(std::mem::take(&mut self.rest)))))
        };

        if let Poll::Ready(Some(Ok(frame))) = &mut polled
            && let Some(data) = frame.data_mut()
            && data.len() > PIECE
        {
            self.rest = data.split_off(PIECE);
        }

        self.request
            .polled(matches!(polled, Poll::Ready(Some(Ok(_)))));

        polled
    }

    fn is_end_stream(&self) -> bool {
        self.rest.is_empty() && self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        let rest = self.rest.len() as u64;
        let mut hint = self.body.size_hint();

        if let Some(upper) = hint.upper() {
            hint.set_upper(upper.saturating_add(rest));
        }
        hint.set_lower(hint.lower().saturating_add(rest));

        hint
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use http_body_util::BodyExt;

    use Open::{EventStream, PendingResponse, Responded, Tunnel, Unread};

    const HTTP1: Version = Version::HTTP_11;
    const HTTP2: Version = Version::HTTP_2;

    /// A request, and how far it is.
    #[derive(Clone, Copy, Debug)]
    enum Open {
        /// It waits for PHP.
        PendingResponse,
        /// Its client has not made room for the response.
        Unread,
        EventStream,
        Tunnel,
        /// Its response has ended.
        Responded,
    }

    impl Open {
        fn begin(self, activity: &Arc<Activity>, version: Version) -> Option<OpenRequest> {
            let mut request = OpenRequest::begin(activity, version);

            match self {
                Self::PendingResponse => {}
                Self::Unread => request.polled(true),
                Self::EventStream => request.becomes_event_stream(),
                Self::Tunnel => {
                    request.becomes_tunnel();
                    return None;
                }
                Self::Responded => return None,
            }

            Some(request)
        }
    }

    fn seconds(seconds: f64) -> Duration {
        Duration::from_secs_f64(seconds)
    }

    /// A connection whose requests began at 0, and that closes since `closed`.
    #[derive(Clone, Copy, Debug)]
    struct Case {
        version: Version,
        requests: &'static [Open],
        /// Whether its transport holds bytes back.
        writing: bool,
        closed: Option<f64>,
    }

    impl Case {
        /// Runs `look` on it at `at` seconds.
        async fn look<T>(self, at: f64, look: impl FnOnce(&Activity) -> T) -> T {
            let activity = Arc::new(Activity::new());
            let started = Instant::now();
            let _open: Vec<_> = self
                .requests
                .iter()
                .map(|request| request.begin(&activity, self.version))
                .collect();

            activity.set_writing(self.writing);
            if let Some(closed) = self.closed {
                tokio::time::sleep_until(started + seconds(closed)).await;
                activity.close();
            }
            tokio::time::sleep_until(started + seconds(at)).await;

            look(&activity)
        }
    }

    fn connection(version: Version, requests: &'static [Open]) -> Case {
        Case {
            version,
            requests,
            writing: false,
            closed: None,
        }
    }

    fn writing(case: Case) -> Case {
        Case {
            writing: true,
            ..case
        }
    }

    fn closed(at: f64, case: Case) -> Case {
        Case {
            closed: Some(at),
            ..case
        }
    }

    /// [`Next`] in seconds since the connection was accepted.
    #[derive(Debug, PartialEq)]
    enum Then {
        Wait(f64),
        Finish(f64),
        End,
        Stalled,
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_stays_as_long_as_its_requests_need_it() {
        use Then::{End, Finish, Stalled, Wait};

        // Closed after 75 s without a request, or 60 s after its client took a byte.
        let limits = ConnectionLimits::default();
        let new = connection(HTTP1, &[]);

        for (case, at, expected) in [
            (new, 0.0, Wait(60.0)),
            (new, 60.0, Wait(75.0)),
            (new, 75.0, Finish(76.0)),
            (connection(HTTP1, &[Responded]), 60.0, Wait(75.0)),
            (connection(HTTP1, &[Responded]), 75.0, Finish(76.0)),
            (connection(HTTP2, &[Responded]), 75.0, Finish(76.0)),
            // Something is open.
            (connection(HTTP1, &[PendingResponse]), 1000.0, Wait(1060.0)),
            (connection(HTTP2, &[EventStream]), 1000.0, Wait(1060.0)),
            (
                writing(connection(HTTP1, &[Responded])),
                1000.0,
                Wait(1060.0),
            ),
            // Its client takes no bytes.
            (connection(HTTP2, &[Unread]), 10.0, Wait(60.0)),
            (connection(HTTP2, &[Unread, Unread]), 60.0, Stalled),
            (
                connection(HTTP2, &[Unread, PendingResponse]),
                60.0,
                Wait(120.0),
            ),
            (connection(HTTP2, &[Unread, Tunnel]), 60.0, Wait(120.0)),
            (closed(10.0, connection(HTTP2, &[Unread])), 60.0, Stalled),
            // HTTP/2 ends it with its last tunnel.
            (connection(HTTP2, &[Tunnel]), 60.0, Wait(75.0)),
            (connection(HTTP2, &[Tunnel]), 1000.0, Finish(1060.0)),
            // Its first request may be on its way.
            (closed(0.05, new), 0.05, Wait(0.1)),
            (closed(0.05, new), 0.1, Finish(1.05)),
            (closed(10.0, new), 10.0, Finish(11.0)),
            (closed(10.0, new), 11.0, End),
            // Nothing is open.
            (
                closed(10.0, connection(HTTP1, &[Responded])),
                10.0,
                Finish(11.0),
            ),
            (
                closed(10.0, connection(HTTP2, &[Responded])),
                10.0,
                Finish(11.0),
            ),
            (closed(10.0, connection(HTTP2, &[Responded])), 11.0, End),
            // The end of its last response may be on its way.
            (
                closed(1.0, connection(HTTP2, &[Responded])),
                1.0,
                Finish(5.0),
            ),
            (closed(1.0, connection(HTTP2, &[Responded])), 5.0, End),
            // A response is under way.
            (
                closed(10.0, connection(HTTP1, &[PendingResponse])),
                20.0,
                Finish(21.0),
            ),
            (
                closed(
                    10.0,
                    connection(HTTP2, &[PendingResponse, EventStream, Tunnel]),
                ),
                20.0,
                Finish(21.0),
            ),
            (
                closed(10.0, writing(connection(HTTP1, &[Responded]))),
                20.0,
                Finish(21.0),
            ),
            // Only what may never end is open.
            (
                closed(10.0, connection(HTTP1, &[EventStream])),
                10.0,
                Finish(11.0),
            ),
            (closed(10.0, connection(HTTP1, &[EventStream])), 11.0, End),
            (
                closed(10.0, writing(connection(HTTP1, &[EventStream]))),
                11.0,
                End,
            ),
            (
                closed(10.0, connection(HTTP2, &[EventStream, Tunnel])),
                10.0,
                Finish(11.0),
            ),
            (closed(10.0, connection(HTTP2, &[EventStream])), 11.0, End),
            (closed(10.0, connection(HTTP2, &[Tunnel])), 11.0, End),
        ] {
            let accepted = Instant::now();
            let next = case.look(at, |activity| activity.next(&limits)).await;
            let since = |at: Instant| (at - accepted).as_secs_f64();
            let next = match next {
                Next::Wait(until) => Wait(since(until)),
                Next::Finish(until) => Finish(since(until)),
                Next::End => End,
                Next::Stalled => Stalled,
            };

            assert_eq!(next, expected, "{case:?} at {at} s");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_makes_room_only_if_it_does_nothing() {
        let new = connection(HTTP1, &[]);

        for (case, at, expected) in [
            // Its next request may be on its way.
            (new, 0.9, false),
            (new, 1.0, true),
            (connection(HTTP1, &[Responded]), 0.05, false),
            (connection(HTTP1, &[Responded]), 0.1, true),
            (connection(HTTP1, &[PendingResponse]), 100.0, false),
            (connection(HTTP2, &[Unread]), 100.0, false),
            (connection(HTTP2, &[EventStream]), 100.0, false),
            (connection(HTTP2, &[Tunnel]), 100.0, false),
            (writing(connection(HTTP1, &[Responded])), 100.0, false),
            // It makes room already.
            (closed(10.0, connection(HTTP2, &[Responded])), 10.5, false),
        ] {
            let idle = case.look(at, |activity| activity.idle_since().is_some());

            assert_eq!(idle.await, expected, "{case:?} at {at} s");
        }
    }

    /// Looks at the connection as its task does until it ends, and returns how
    /// many seconds that takes.
    async fn until_end(activity: &Activity, limits: &ConnectionLimits) -> f64 {
        let started = Instant::now();

        loop {
            match activity.next(limits) {
                Next::Wait(until) | Next::Finish(until) => tokio::time::sleep_until(until).await,
                Next::End | Next::Stalled => return started.elapsed().as_secs_f64(),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_limit_that_begins_between_two_looks_ends_on_time() {
        let limits = ConnectionLimits::default();
        let activity = Arc::new(Activity::new());
        let (ends, _open) = tokio::join!(until_end(&activity, &limits), async {
            tokio::time::sleep(seconds(5.0)).await;
            Unread.begin(&activity, HTTP2)
        });

        assert_eq!(ends, 5.0 + 60.0, "the write limit");

        let limits = ConnectionLimits {
            idle_timeout: seconds(10.0),
            ..limits
        };
        let activity = Arc::new(Activity::new());
        let open = Unread.begin(&activity, HTTP2);
        let (ends, ()) = tokio::join!(until_end(&activity, &limits), async {
            tokio::time::sleep(seconds(5.0)).await;
            drop(open);
        });

        assert_eq!(ends, 5.0 + 10.0 + 1.0, "the idle limit and the goodbye");
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_stream_that_goes_on_does_not_delay_a_close() {
        let limits = ConnectionLimits::default();
        let activity = Arc::new(Activity::new());
        let pending = PendingResponse.begin(&activity, HTTP2);
        let mut events = EventStream.begin(&activity, HTTP2).expect("open");

        activity.close();

        let ends = tokio::select! {
            ends = until_end(&activity, &limits) => ends,
            () = async {
                tokio::time::sleep(seconds(20.0)).await;
                drop(pending);
                for _ in 0..100 {
                    events.polled(true);
                    tokio::time::sleep(seconds(0.3)).await;
                }
            } => panic!("the close waited for the events"),
        };

        assert_eq!(ends, 20.0 + 1.0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_event_stream_that_begins_during_a_close_has_time_to_end() {
        for version in [HTTP1, HTTP2] {
            let limits = ConnectionLimits::default();
            let activity = Arc::new(Activity::new());
            let mut response = PendingResponse.begin(&activity, version).expect("open");

            activity.close();
            let (ends, _open) = tokio::join!(until_end(&activity, &limits), async {
                tokio::time::sleep(seconds(20.5)).await;
                response.becomes_event_stream();
                response
            });

            assert_eq!(ends, 20.5 + 1.0, "{version:?}");
        }
    }

    /// In one piece, its request would end before the client has taken any of it.
    #[tokio::test]
    async fn http2_gets_a_large_frame_in_pieces() {
        for (version, sizes) in [(HTTP2, vec![PIECE, PIECE, 1]), (HTTP1, vec![2 * PIECE + 1])] {
            let activity = Arc::new(Activity::new());
            let open = OpenRequest::begin(&activity, version);
            let mut response = ResponseBody::new(Body::from(vec![0; 2 * PIECE + 1]), open);
            let mut left = 2 * PIECE + 1;
            let mut taken = Vec::new();

            while !response.is_end_stream() {
                assert_eq!(response.size_hint().exact(), Some(left as u64));

                let frame = response.frame().await.expect("a frame").expect("data");
                let size = frame.into_data().expect("data").len();

                left -= size;
                taken.push(size);
            }

            assert_eq!(taken, sizes, "{version:?}");
        }
    }
}
