use super::*;

/// Serves an axum `Router` on `listener` (with `TCP_NODELAY` and [`Connection`]
/// metadata enabled for PHP) until `shutdown` resolves.
///
/// # Errors
///
/// Returns [`RuntimeError::Serve`] if the underlying axum HTTP server fails.
pub async fn serve_router(
    listener: TcpListener,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError> {
    serve_tcp(listener, router, None, shutdown).await
}

pub(crate) async fn serve_tcp(
    listener: TcpListener,
    router: Router,
    write_timeout: Option<Duration>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError> {
    let listener = NoDelayTcpListener(listener);
    match write_timeout {
        Some(timeout) => {
            serve_on(
                WriteDeadlineListener::new(listener, timeout),
                router,
                shutdown,
            )
            .await
        }
        None => serve_on(listener, router, shutdown).await,
    }
}

pub(crate) async fn serve_with_acceptor(
    listener: TcpListener,
    router: Router,
    acceptor: crate::TransportAcceptor,
    write_timeout: Option<Duration>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError> {
    let listener = crate::listener::AcceptingListener::new(NoDelayTcpListener(listener), acceptor);
    match write_timeout {
        Some(timeout) => {
            serve_on(
                WriteDeadlineListener::new(listener, timeout),
                router,
                shutdown,
            )
            .await
        }
        None => serve_on(listener, router, shutdown).await,
    }
}

async fn serve_on<L>(
    listener: L,
    router: Router,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), RuntimeError>
where
    L: Listener,
    L::Addr: std::fmt::Debug,
    for<'a> Connection: axum::extract::connect_info::Connected<axum::serve::IncomingStream<'a, L>>,
{
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<Connection>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .map_err(RuntimeError::Serve)
}

pub(crate) struct NoDelayTcpListener(pub(super) TcpListener);

impl Listener for NoDelayTcpListener {
    type Io = TcpStream;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        loop {
            let (stream, address) = Listener::accept(&mut self.0).await;
            if stream.set_nodelay(true).is_ok() {
                return (stream, address);
            }
        }
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}
