use super::*;

/// Serves an axum `Router` on `listener` (with `TCP_NODELAY` and [`Connection`](crate::Connection)
/// metadata enabled for PHP) until `shutdown` resolves, then until every
/// request that began has its response. It does not wait for WebSockets or event
/// streams.
///
/// A client connection without an open request is closed after 75 seconds, and
/// one whose client stops reading its responses after 60 seconds. Up to 1,024 are
/// open at once; the one idle longest makes room for the next. On Unix, this
/// raises the process's soft limit of open files to what they need, and programs
/// it starts from then on get the limit from before.
pub async fn serve_router(
    listener: TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) {
    serve_connections(
        listener,
        router,
        None,
        ConnectionLimits::default().fit_open_files(),
        shutdown,
    )
    .await;
}
