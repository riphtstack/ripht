//! Closes a connection whose pending writes stop completing.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

use crate::lifecycle::tokio_deadline_after;
use crate::{Connection, ServeError};

/// Refuses a write timeout of zero or one past the monotonic clock range.
pub(crate) fn validate_write_timeout(timeout: Duration) -> Result<(), ServeError> {
    if timeout.is_zero() || tokio_deadline_after(Instant::now(), timeout).is_err() {
        return Err(ServeError::WriteTimeout(timeout));
    }
    Ok(())
}

/// The peer a listener's accepted address names.
pub(crate) trait PeerAddr {
    fn peer_addr(&self) -> SocketAddr;
}

impl PeerAddr for SocketAddr {
    fn peer_addr(&self) -> SocketAddr {
        *self
    }
}

impl PeerAddr for Connection {
    fn peer_addr(&self) -> SocketAddr {
        self.remote_addr()
    }
}

/// Wraps every connection `inner` accepts in a [`WriteDeadline`].
pub(crate) struct WriteDeadlineListener<L> {
    inner: L,
    timeout: Duration,
}

impl<L> WriteDeadlineListener<L> {
    pub(crate) fn new(inner: L, timeout: Duration) -> Self {
        Self { inner, timeout }
    }
}

impl<L> Listener for WriteDeadlineListener<L>
where
    L: Listener,
    L::Addr: PeerAddr,
{
    type Io = WriteDeadline<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (io, address) = self.inner.accept().await;
        (
            WriteDeadline::new(io, self.timeout, address.peer_addr()),
            address,
        )
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A transport whose write, flush or shutdown fails with
/// [`io::ErrorKind::TimedOut`] once one stays pending for `timeout` with none
/// completing.
///
/// Once timed out it stays timed out, so the close is logged once.
pub(crate) struct WriteDeadline<S> {
    inner: S,
    timeout: Duration,
    peer: SocketAddr,
    deadline: Deadline,
    sleep: Option<Pin<Box<Sleep>>>,
}

enum Deadline {
    Clear,
    Armed,
    TimedOut,
}

impl<S> WriteDeadline<S> {
    pub(crate) fn new(inner: S, timeout: Duration, peer: SocketAddr) -> Self {
        Self {
            inner,
            timeout,
            peer,
            deadline: Deadline::Clear,
            sleep: None,
        }
    }

    pub(crate) fn get_ref(&self) -> &S {
        &self.inner
    }
}

impl<S: Unpin> WriteDeadline<S> {
    fn guard<T>(
        &mut self,
        cx: &mut Context<'_>,
        operation: impl FnOnce(Pin<&mut S>, &mut Context<'_>) -> Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if let Deadline::TimedOut = self.deadline {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        match operation(Pin::new(&mut self.inner), cx) {
            Poll::Ready(result) => {
                self.deadline = Deadline::Clear;
                Poll::Ready(result)
            }
            Poll::Pending => self.poll_deadline(cx).map(Err),
        }
    }

    fn poll_deadline(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        if let Deadline::Clear = self.deadline {
            let at = match tokio_deadline_after(Instant::now(), self.timeout) {
                Ok(at) => at,
                Err(error) => return Poll::Ready(io::Error::other(error)),
            };
            match &mut self.sleep {
                Some(sleep) => sleep.as_mut().reset(at),
                None => self.sleep = Some(Box::pin(tokio::time::sleep_until(at))),
            }
            self.deadline = Deadline::Armed;
        }
        let sleep = self.sleep.as_mut().expect("an armed deadline has a timer");
        ready!(sleep.as_mut().poll(cx));
        self.deadline = Deadline::TimedOut;
        tracing::info!(
            target: "ripht::server",
            event = "connection.write_timeout",
            peer = %self.peer,
            "connection write timed out"
        );
        Poll::Ready(io::ErrorKind::TimedOut.into())
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for WriteDeadline<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for WriteDeadline<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.get_mut()
            .guard(cx, |inner, cx| inner.poll_write(cx, buf))
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.get_mut()
            .guard(cx, |inner, cx| inner.poll_write_vectored(cx, bufs))
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut().guard(cx, |inner, cx| inner.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.get_mut()
            .guard(cx, |inner, cx| inner.poll_shutdown(cx))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::task::Waker;

    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context as LayerContext, Layer};
    use tracing_subscriber::prelude::*;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(1);
    const MILLISECOND: Duration = Duration::from_millis(1);

    /// A transport that completes every operation while open and leaves every
    /// one pending while closed.
    #[derive(Default)]
    struct Wire {
        open: bool,
    }

    impl Wire {
        fn poll<T>(&self, value: T) -> Poll<io::Result<T>> {
            if self.open {
                Poll::Ready(Ok(value))
            } else {
                Poll::Pending
            }
        }
    }

    impl AsyncWrite for Wire {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.poll(buf.len())
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll(())
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.poll(())
        }
    }

    fn connection(open: bool) -> WriteDeadline<Wire> {
        WriteDeadline::new(
            Wire { open },
            TIMEOUT,
            SocketAddr::from(([127, 0, 0, 1], 4100)),
        )
    }

    fn write(connection: &mut WriteDeadline<Wire>) -> Poll<io::Result<usize>> {
        Pin::new(connection).poll_write(&mut Context::from_waker(Waker::noop()), b"event")
    }

    fn flush(connection: &mut WriteDeadline<Wire>) -> Poll<io::Result<()>> {
        Pin::new(connection).poll_flush(&mut Context::from_waker(Waker::noop()))
    }

    fn shutdown(connection: &mut WriteDeadline<Wire>) -> Poll<io::Result<()>> {
        Pin::new(connection).poll_shutdown(&mut Context::from_waker(Waker::noop()))
    }

    fn timed_out<T>(poll: Poll<io::Result<T>>) -> bool {
        matches!(poll, Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::TimedOut)
    }

    /// An event's target and its fields, by name.
    type Event = (String, Vec<(String, String)>);

    #[derive(Clone, Default)]
    struct Events(Arc<Mutex<Vec<Event>>>);

    impl<S: tracing::Subscriber> Layer<S> for Events {
        fn on_event(&self, event: &tracing::Event<'_>, _: LayerContext<'_, S>) {
            let mut fields = Fields(Vec::new());
            event.record(&mut fields);
            self.0
                .lock()
                .expect("event lock")
                .push((event.metadata().target().to_owned(), fields.0));
        }
    }

    struct Fields(Vec<(String, String)>);

    impl Visit for Fields {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            self.0.push((field.name().to_owned(), format!("{value:?}")));
        }

        fn record_str(&mut self, field: &Field, value: &str) {
            self.0.push((field.name().to_owned(), value.to_owned()));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_write_times_out_at_the_deadline_and_not_before() {
        let mut connection = connection(false);

        assert!(write(&mut connection).is_pending());
        tokio::time::advance(TIMEOUT - MILLISECOND).await;
        assert!(write(&mut connection).is_pending());
        tokio::time::advance(MILLISECOND).await;
        assert!(timed_out(write(&mut connection)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_completed_write_restarts_the_deadline() {
        let mut connection = connection(false);

        assert!(write(&mut connection).is_pending());
        tokio::time::advance(TIMEOUT - MILLISECOND).await;
        connection.inner.open = true;
        assert!(matches!(write(&mut connection), Poll::Ready(Ok(5))));
        connection.inner.open = false;
        assert!(write(&mut connection).is_pending());
        tokio::time::advance(TIMEOUT - MILLISECOND).await;
        assert!(write(&mut connection).is_pending());
        tokio::time::advance(MILLISECOND).await;
        assert!(timed_out(write(&mut connection)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_pending_flush_or_shutdown_times_out() {
        let mut flushing = connection(false);
        let mut closing = connection(false);

        assert!(flush(&mut flushing).is_pending());
        assert!(shutdown(&mut closing).is_pending());
        tokio::time::advance(TIMEOUT).await;
        assert!(timed_out(flush(&mut flushing)));
        assert!(timed_out(shutdown(&mut closing)));
    }

    #[tokio::test(start_paused = true)]
    async fn no_deadline_runs_while_nothing_is_pending() {
        let mut connection = connection(true);

        assert!(matches!(write(&mut connection), Poll::Ready(Ok(5))));
        assert!(matches!(connection.deadline, Deadline::Clear));
        tokio::time::advance(TIMEOUT * 10).await;
        connection.inner.open = false;
        assert!(write(&mut connection).is_pending());
        tokio::time::advance(TIMEOUT - MILLISECOND).await;
        assert!(write(&mut connection).is_pending());
    }

    #[tokio::test(start_paused = true)]
    async fn a_timed_out_connection_logs_once_and_stays_timed_out() {
        let events = Events::default();
        let _subscriber =
            tracing::subscriber::set_default(tracing_subscriber::registry().with(events.clone()));
        let mut connection = connection(false);

        assert!(write(&mut connection).is_pending());
        tokio::time::advance(TIMEOUT).await;
        assert!(timed_out(write(&mut connection)));
        connection.inner.open = true;
        assert!(timed_out(write(&mut connection)));
        assert!(timed_out(flush(&mut connection)));
        assert!(timed_out(shutdown(&mut connection)));
        tokio::time::advance(TIMEOUT * 10).await;
        assert!(timed_out(write(&mut connection)));
        assert!(matches!(connection.deadline, Deadline::TimedOut));

        let events = events.0.lock().expect("event lock");
        assert_eq!(events.len(), 1, "{events:?}");
        let (target, fields) = &events[0];
        assert_eq!(target, "ripht::server");
        assert!(fields.contains(&("event".to_owned(), "connection.write_timeout".to_owned())));
        assert!(fields.contains(&("peer".to_owned(), "127.0.0.1:4100".to_owned())));
        assert!(fields.contains(&(
            "message".to_owned(),
            "connection write timed out".to_owned()
        )));
    }

    #[tokio::test]
    async fn zero_and_unrepresentable_timeouts_are_refused() {
        for timeout in [Duration::ZERO, Duration::MAX] {
            assert!(
                matches!(
                    validate_write_timeout(timeout),
                    Err(ServeError::WriteTimeout(refused)) if refused == timeout
                ),
                "{timeout:?}"
            );
        }
        assert!(validate_write_timeout(Duration::from_secs(30)).is_ok());
    }
}
