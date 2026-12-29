//! Closes a connection whose pending writes stop completing.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, oneshot};
use tokio::time::{Instant, Sleep};

use super::Activity;

pub(super) fn log_write_timeout(peer: SocketAddr) {
    tracing::info!(
        target: "ripht::server",
        event = "connection.write_timeout",
        %peer,
        "connection write timed out"
    );
}

/// A transport whose write, flush or shutdown fails with
/// [`io::ErrorKind::TimedOut`] once one stays pending for `timeout` with none
/// completing.
///
/// Once timed out it stays timed out, so the close is logged once. Dropped before
/// that, it hands `inner` back.
pub(super) struct WriteDeadline<S> {
    /// `None` only while it is dropped.
    inner: Option<S>,
    /// When the client last sent something.
    heard_at: Instant,
    returned: Option<oneshot::Sender<Returned<S>>>,
    /// Its place among the server's connections, given back once HTTP is done
    /// with `inner`.
    _place: OwnedSemaphorePermit,
    timeout: Duration,
    peer: SocketAddr,
    activity: Arc<Activity>,
    deadline: Deadline,
    sleep: Option<Pin<Box<Sleep>>>,
}

/// A transport that HTTP is done with.
pub(super) struct Returned<S> {
    pub(super) stream: S,
    /// When its client last sent something.
    pub(super) heard_at: Instant,
}

enum Deadline {
    Clear,
    Armed,
    TimedOut,
}

impl<S> WriteDeadline<S> {
    pub(super) fn new(
        inner: S,
        timeout: Duration,
        peer: SocketAddr,
        place: OwnedSemaphorePermit,
        activity: Arc<Activity>,
    ) -> (Self, oneshot::Receiver<Returned<S>>) {
        let (returned, receiver) = oneshot::channel();
        let stream = Self {
            inner: Some(inner),
            heard_at: Instant::now(),
            returned: Some(returned),
            _place: place,
            timeout,
            peer,
            activity,
            deadline: Deadline::Clear,
            sleep: None,
        };

        (stream, receiver)
    }

    fn inner(&mut self) -> &mut S {
        self.inner.as_mut().expect("the transport is not dropped")
    }
}

impl<S> Drop for WriteDeadline<S> {
    fn drop(&mut self) {
        if let Deadline::TimedOut = self.deadline {
            return;
        }
        if let (Some(stream), Some(returned)) = (self.inner.take(), self.returned.take()) {
            // After an upgrade nobody waits for it.
            let _ = returned.send(Returned {
                stream,
                heard_at: self.heard_at,
            });
        }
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
        match operation(Pin::new(self.inner()), cx) {
            Poll::Ready(result) => {
                if let Deadline::Armed = self.deadline {
                    self.deadline = Deadline::Clear;
                    self.activity.set_writing(false);
                }
                Poll::Ready(result)
            }
            Poll::Pending => self.poll_deadline(cx).map(Err),
        }
    }

    fn poll_deadline(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        if let Deadline::Clear = self.deadline {
            let at = Instant::now() + self.timeout;

            match &mut self.sleep {
                Some(sleep) => sleep.as_mut().reset(at),
                None => self.sleep = Some(Box::pin(tokio::time::sleep_until(at))),
            }
            self.deadline = Deadline::Armed;
            self.activity.set_writing(true);
        }
        let sleep = self.sleep.as_mut().expect("an armed deadline has a timer");
        ready!(sleep.as_mut().poll(cx));
        self.deadline = Deadline::TimedOut;
        self.activity.cut_off();
        log_write_timeout(self.peer);
        Poll::Ready(io::ErrorKind::TimedOut.into())
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for WriteDeadline<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let polled = Pin::new(this.inner()).poll_read(cx, buf);

        if buf.filled().len() > before {
            this.heard_at = Instant::now();
        }

        polled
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
        self.inner.as_ref().is_some_and(S::is_write_vectored)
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
    use std::sync::Mutex;
    use std::task::Waker;

    use tokio::sync::Semaphore;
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
            Arc::new(Semaphore::new(1))
                .try_acquire_owned()
                .expect("a place"),
            Arc::new(Activity::new()),
        )
        .0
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
        connection.inner().open = true;
        assert!(matches!(write(&mut connection), Poll::Ready(Ok(5))));
        connection.inner().open = false;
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
        connection.inner().open = false;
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
        connection.inner().open = true;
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
}
