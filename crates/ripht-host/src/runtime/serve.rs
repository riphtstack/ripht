use super::*;

/// Serves an axum `Router` on `listener` (with `TCP_NODELAY` and [`Connection`](crate::Connection)
/// metadata enabled for PHP) until `shutdown` resolves, then until every
/// request that began has its answer.
///
/// A client connection without an open request is closed after 75 seconds, and
/// one whose client stops reading its answers after 60 seconds. Up to 1,024 are
/// open at once; the one idle longest makes room for the next.
///
/// # Errors
///
/// Returns [`RuntimeError::Serve`] if the underlying axum HTTP server fails.
pub async fn serve_router(
    listener: TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError> {
    serve_connections(
        listener,
        router,
        None,
        ConnectionLimits::default().fit_open_files(),
        shutdown,
    )
    .await;

    Ok(())
}
