use std::error::Error;
use std::fs;
use std::io;
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Bytes,
    http::{Request, StatusCode},
};
use ripht::{Acceptor, App, ShutdownRequest};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        ClientConfig, RootCertStore, ServerConfig,
        pki_types::{PrivatePkcs8KeyDer, ServerName},
    },
};

/// Only a hang takes this long.
const LIMIT: Duration = Duration::from_secs(30);

struct Tls {
    acceptor: TlsAcceptor,
    started: Arc<tokio::sync::Semaphore>,
}

impl Acceptor for Tls {
    type Io = tokio_rustls::server::TlsStream<TcpStream>;

    async fn accept(&self, stream: TcpStream) -> io::Result<Self::Io> {
        self.started.add_permits(1);
        self.acceptor.accept(stream).await
    }

    fn terminates_tls(&self) -> bool {
        true
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::worker::dispatch()? {
        return Ok(());
    }
    let fixture = tempfile::tempdir()?;
    let root = fixture.path();
    fs::create_dir(root.join("public"))?;
    fs::write(root.join("composer.json"), "{}")?;
    fs::write(
        root.join("public/index.php"),
        r#"<?php
        declare(strict_types=1);

        function recordAbort(): void {
            if (file_put_contents(dirname(__DIR__) . '/aborted', (string) connection_aborted()) === false) {
                throw new RuntimeException('Could not record stream shutdown');
            }
        }

        if (isset($_GET['stream'])) {
            header('Content-Type: text/event-stream');
            ignore_user_abort(false);
            register_shutdown_function(recordAbort(...));
            while (ob_get_level() > 0) {
                ob_end_flush();
            }
            echo "data: started\n\n";
            flush();
            $release = dirname(__DIR__) . '/release';
            $until = hrtime(true) + 60_000_000_000;
            while (hrtime(true) < $until) {
                clearstatcache(true, $release);
                if (is_file($release)) {
                    echo "data: tick\n\n";
                    flush();
                }
                usleep(10_000);
            }
            return;
        }

        if (isset($_GET['flood'])) {
            header('Content-Type: text/event-stream');
            ignore_user_abort(false);
            register_shutdown_function(touch(...), dirname(__DIR__) . '/flooded');
            while (ob_get_level() > 0) {
                ob_end_flush();
            }
            $chunk = str_repeat('x', 65536);
            $until = hrtime(true) + 60_000_000_000;
            while (hrtime(true) < $until) {
                echo $chunk;
                flush();
            }
            return;
        }

        if (isset($_GET['facts'])) {
            echo implode(':', [$_SERVER['HTTPS'] ?? '-', $_SERVER['SERVER_PORT'], $_SERVER['REMOTE_ADDR'], $_SERVER['REMOTE_PORT']]);
            return;
        }

        $expected = dirname(__DIR__) . '/listener-fd';
        if (is_file($expected)) {
            $target = file_get_contents($expected);
            if ($target === false) {
                throw new RuntimeException('Could not read socket identity');
            }
            foreach (glob('/proc/self/fd/*') ?: [] as $descriptor) {
                if (is_link($descriptor) && readlink($descriptor) === $target) {
                    http_response_code(500);
                    echo 'worker inherited the listening socket';
                    return;
                }
            }
        }
        echo implode(':', [$_SERVER['SERVER_PROTOCOL'], $_SERVER['HTTPS'] ?? '-', $_SERVER['SERVER_PORT']]);"#,
    )?;
    tokio::runtime::Runtime::new()?
        .block_on(async { tokio::time::timeout(LIMIT * 3, verify(root)).await? })
}

async fn verify(root: &Path) -> Result<(), Box<dyn Error>> {
    let provided = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = provided.local_addr()?;
    // A Windows worker inherits only the handles its spawn lists, so there the
    // listener's inheritance cannot reach a worker.
    #[cfg(unix)]
    let fd = provided.as_raw_fd();
    // SAFETY: the listener owns this descriptor for the duration of both fcntl calls.
    #[cfg(unix)]
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, 0) }, 0);
    #[cfg(target_os = "linux")]
    fs::write(
        root.join("listener-fd"),
        fs::read_link(format!("/proc/self/fd/{fd}"))?
            .as_os_str()
            .as_encoded_bytes(),
    )?;
    let server = App::discover(root)?
        .serve(provided)
        .workers(2)
        .start()
        .await?;
    assert_eq!(server.local_address(), address);
    #[cfg(unix)]
    assert_ne!(
        unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
        0
    );
    let mut client = TcpStream::connect(address).await?;
    client
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = String::new();
    client.read_to_string(&mut response).await?;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        response.ends_with(&format!("HTTP/1.1:-:{}", address.port())),
        "{response}"
    );
    reset_one_stream(root, TcpStream::connect(address).await?, address, false).await?;
    server.shutdown(ShutdownRequest::forced(None)).await?;

    let (transport, connector, _) = test_tls()?;
    let started = Arc::clone(&transport.started);
    let provided = TcpListener::bind("127.0.0.1:0").await?;
    let address = provided.local_addr()?;
    let server = App::discover(root)?
        .serve(provided)
        .acceptor(transport)
        .connection_idle_timeout(Duration::from_secs(2))
        .workers(2)
        .start()
        .await?;
    let mut silent = TcpStream::connect(address).await?;
    let stream = tokio::time::timeout(
        LIMIT,
        connector.connect(
            ServerName::try_from("localhost")?,
            TcpStream::connect(address).await?,
        ),
    )
    .await??;
    assert_eq!(stream.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
    reset_one_stream(root, stream, address, true).await?;
    assert_eq!(
        tokio::time::timeout(LIMIT, silent.read(&mut [0])).await??,
        0,
        "a TCP peer that does not send a ClientHello is closed at the idle limit",
    );

    let mut pending = TcpStream::connect(address).await?;
    let handshakes = started.acquire_many(3).await?;
    let shutdown = ShutdownRequest::graceful()
        .drain(Duration::from_secs(2))
        .build()?;
    tokio::time::timeout(LIMIT, server.shutdown(shutdown)).await??;
    handshakes.forget();
    let count = pending.read(&mut [0]).await?;
    assert_eq!(
        count, 0,
        "pending handshakes close during graceful shutdown"
    );
    a_tls_stalled_reader_is_closed(root).await
}

/// With `[serve] write_timeout` set, a TLS client that stops reading is closed
/// once the stream's writes stall past it, while a client that reads is served
/// with its connection's addresses and TLS intact.
async fn a_tls_stalled_reader_is_closed(root: &Path) -> Result<(), Box<dyn Error>> {
    let (transport, _, connector) = test_tls()?;
    let provided = TcpListener::bind("127.0.0.1:0").await?;
    let address = provided.local_addr()?;
    let config = root.join("ripht.toml");
    fs::write(&config, "[serve]\nwrite_timeout = \"1s\"\n")?;
    let server = App::discover(root)?
        .load_config()?
        .serve(provided)
        .acceptor(transport)
        .workers(2)
        .start()
        .await?;
    fs::remove_file(config)?;
    let localhost = ServerName::try_from("localhost")?;

    let reading = TcpStream::connect(address).await?;
    let peer = reading.local_addr()?;
    let mut reading = connector.connect(localhost.clone(), reading).await?;
    reading
        .write_all(b"GET /?facts HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await?;
    let mut response = Vec::new();
    let _ = reading.read_to_end(&mut response).await;
    let response = String::from_utf8(response)?;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(
        response.ends_with(&format!(
            "on:{}:{}:{}",
            address.port(),
            peer.ip(),
            peer.port()
        )),
        "{response}"
    );

    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.set_recv_buffer_size(64 * 1024)?;
    let mut stalled = connector
        .connect(localhost, socket.connect(address).await?)
        .await?;
    stalled
        .write_all(b"GET /?flood HTTP/1.1\r\nHost: localhost\r\n\r\n")
        .await?;
    // A client that reads before PHP has ended is not stalled.
    let ended = tokio::time::timeout(LIMIT, async {
        while !root.join("flooded").is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(ended.is_ok(), "PHP still writes to the stalled client");
    let drained = tokio::time::timeout(LIMIT, async {
        let mut chunk = vec![0_u8; 64 * 1024];
        while let Ok(read) = stalled.read(&mut chunk).await
            && read > 0
        {}
    })
    .await;
    assert!(drained.is_ok(), "the stalled TLS connection stayed open");

    server.shutdown(ShutdownRequest::forced(None)).await?;
    Ok(())
}

async fn reset_one_stream(
    root: &Path,
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    address: SocketAddr,
    tls: bool,
) -> Result<(), Box<dyn Error>> {
    let aborted = root.join("aborted");
    let release = root.join("release");
    for file in [aborted.as_path(), release.as_path()] {
        if file.is_file() {
            fs::remove_file(file)?;
        }
    }
    let (mut client, connection) = h2::client::handshake(stream).await?;
    let task = tokio::spawn(connection);
    let scheme = if tls { "https" } else { "http" };
    let origin = format!("{scheme}://localhost:{}", address.port());
    let (response, mut stream) =
        client.send_request(Request::get(format!("{origin}/?stream")).body(())?, true)?;
    let response = response.await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let mut event = Vec::new();
    while !event.ends_with(b"\n\n") {
        event.extend_from_slice(&body.data().await.expect("event stream stays open")?);
    }
    assert_eq!(event, b"data: started\n\n");
    stream.send_reset(h2::Reason::CANCEL);
    fs::write(release, "")?;
    // PHP creates the file before it writes to it.
    let recorded = tokio::time::timeout(LIMIT, async {
        loop {
            match fs::read_to_string(&aborted) {
                Ok(recorded) if !recorded.is_empty() => return recorded,
                _ => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    })
    .await?;
    assert_eq!(recorded, "1");

    let (response, _) = client.send_request(Request::get(format!("{origin}/")).body(())?, true)?;
    let response = response.await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let mut response = Vec::new();
    while let Some(chunk) = body.data().await {
        let chunk: Bytes = chunk?;
        response.extend_from_slice(&chunk);
    }
    let https = if tls { "on" } else { "-" };
    assert_eq!(
        String::from_utf8(response)?,
        format!("HTTP/2.0:{https}:{}", address.port())
    );
    drop(client);
    task.abort();
    Ok(())
}

/// The acceptor, an HTTP/2 client and an HTTP/1.1 client.
fn test_tls() -> Result<(Tls, TlsConnector, TlsConnector), Box<dyn Error>> {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(["localhost".into()])?;
    let certificate = cert.der().clone();
    let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
    let provider = Arc::new(tokio_rustls::rustls::crypto::aws_lc_rs::default_provider());
    let mut server = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![certificate.clone()], key.into())?;
    server.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let mut roots = RootCertStore::empty();
    roots.add(certificate)?;
    let mut client = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut http1 = client.clone();
    client.alpn_protocols = vec![b"h2".to_vec()];
    http1.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok((
        Tls {
            acceptor: TlsAcceptor::from(Arc::new(server)),
            started: Arc::new(tokio::sync::Semaphore::new(0)),
        },
        TlsConnector::from(Arc::new(client)),
        TlsConnector::from(Arc::new(http1)),
    ))
}
