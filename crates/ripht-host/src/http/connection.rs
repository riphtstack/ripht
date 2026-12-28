use super::*;

/// Peer address, local address, and TLS flag for one accepted HTTP connection.
///
/// Pass this as the axum `ConnectInfo` type
/// (`router.into_make_service_with_connect_info::<Connection>()`) when serving
/// [`PhpService`](crate::PhpService) or [`host_router`] inside your own axum
/// server so PHP receives `$_SERVER['REMOTE_ADDR']`, `$_SERVER['SERVER_PORT']`,
/// and `$_SERVER['HTTPS']`. Without it, every PHP request fails with a server
/// error, because the worker refuses a request that has no connection metadata.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub struct Connection {
    remote_addr: SocketAddr,
    local_addr: Option<SocketAddr>,
    tls: bool,
}

impl Connection {
    /// Creates connection metadata for an accepted socket.
    #[must_use]
    pub fn new(remote_addr: SocketAddr, local_addr: SocketAddr, tls: bool) -> Self {
        Self::from_socket(remote_addr, Some(local_addr), tls)
    }

    pub(crate) fn from_socket(
        remote_addr: SocketAddr,
        local_addr: Option<SocketAddr>,
        tls: bool,
    ) -> Self {
        Self {
            remote_addr,
            local_addr,
            tls,
        }
    }

    /// Returns the client's TCP socket address (`REMOTE_ADDR` / `REMOTE_PORT`).
    #[must_use]
    pub fn remote_addr(self) -> SocketAddr {
        self.remote_addr
    }

    /// Returns the server's local socket address (`SERVER_PORT`), when available.
    #[must_use]
    pub fn local_addr(self) -> Option<SocketAddr> {
        self.local_addr
    }

    /// Returns `true` when the connection arrived over TLS (`HTTPS=on`).
    #[must_use]
    pub fn is_tls(self) -> bool {
        self.tls
    }

    pub(super) fn metadata(self) -> Option<crate::ConnectionMetadata> {
        self.local_addr.map(|local_addr| {
            crate::ConnectionMetadata::new(self.remote_addr, local_addr, self.tls)
        })
    }
}

impl Connected<IncomingStream<'_, tokio::net::TcpListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, tokio::net::TcpListener>) -> Self {
        Self::from_socket(*stream.remote_addr(), stream.io().local_addr().ok(), false)
    }
}

impl Connected<IncomingStream<'_, NoDelayTcpListener>> for Connection {
    fn connect_info(stream: IncomingStream<'_, NoDelayTcpListener>) -> Self {
        Self::from_socket(*stream.remote_addr(), stream.io().local_addr().ok(), false)
    }
}

impl Connected<IncomingStream<'_, WriteDeadlineListener<NoDelayTcpListener>>> for Connection {
    fn connect_info(stream: IncomingStream<'_, WriteDeadlineListener<NoDelayTcpListener>>) -> Self {
        Self::from_socket(
            *stream.remote_addr(),
            stream.io().get_ref().local_addr().ok(),
            false,
        )
    }
}

pub(super) fn finalize_response(
    is_head: bool,
    mut response: Response,
    observer: AccessObserver,
) -> Response {
    insert_date_header(&mut response);
    let status = response.status().as_u16();
    let mut response = suppress_head_body(is_head, response);
    observer.set_status(status);
    observer.mark_response_finalized();
    let body = std::mem::replace(response.body_mut(), Body::empty());
    *response.body_mut() = Body::new(ObservedBody::new(body, observer));
    response
}

fn suppress_head_body(is_head: bool, mut response: Response) -> Response {
    if is_head {
        *response.body_mut() = Body::empty();
    }

    response
}
