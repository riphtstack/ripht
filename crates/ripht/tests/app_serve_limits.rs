//! The limits and trusted proxies of `[serve]` in `ripht.toml` and of the
//! `AppServer` methods, with workers linked into this program and with those of
//! a separate PHP build. This program is the worker of both.

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;
use std::time::{Duration, Instant};

use ripht::advanced::serve::{PhpBuildServer, PoolConfig, WorkerCount};
use ripht::{
    App, AppServer, Config, ForwardedHeader, HeldStreams, PhpBuild, ProxyNetwork, RunningServer,
    ServeErrorKind, TrustedProxies,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

mod support;

use support::serve_fixture::{stop, write_php_build};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const SETTINGS: &str = r#"
[serve]
request_timeout = "5s"
connection_idle_timeout = "1s"
max_connections = 2
request_body_limit = "1K"
response_buffer_limit = "64K"

[serve.trusted_proxies]
networks = ["127.0.0.0/8"]
headers = ["X-Forwarded-For", "X-Forwarded-Proto"]
"#;

const FRONT_CONTROLLER: &str = r"<?php
if (isset($_GET['bytes'])) {
    echo str_repeat('x', (int) $_GET['bytes']);
    return;
}
if (isset($_GET['seconds'])) {
    sleep((int) $_GET['seconds']);
    echo 'done';
    return;
}
echo implode(' ', [$_SERVER['REMOTE_ADDR'], $_SERVER['HTTPS'] ?? 'off', strlen(file_get_contents('php://input'))]);
";

/// How long a client waits to see that it receives no response.
const NO_RESPONSE: Duration = Duration::from_millis(500);

fn main() -> TestResult {
    if ripht::worker::dispatch()? {
        return Ok(());
    }
    if ripht::advanced::serve::php_worker::is_worker_process() {
        return Ok(ripht::advanced::serve::run_application_worker()?);
    }

    let project = tempfile::tempdir()?;
    let root = project.path();

    fs::create_dir(root.join("public"))?;
    fs::write(root.join("composer.json"), "{}")?;
    fs::write(root.join("public/index.php"), FRONT_CONTROLLER)?;
    fs::write(root.join("ripht.toml"), SETTINGS)?;
    write_php_build(&root.join("build"), &std::env::current_exe()?)?;

    tokio::runtime::Runtime::new()?.block_on(async {
        let build = PhpBuild::open(root.join("build"))?;
        // Boxed, since the main thread of a Windows program has 1 MB of stack.
        let with_workers_of = async |build: Option<&PhpBuild>| {
            tokio::try_join!(
                Box::pin(async { these_settings_apply(server(root, build)?.start().await?).await }),
                Box::pin(async {
                    a_method_overrides_the_configuration(server(root, build)?).await
                }),
                Box::pin(an_unusable_setting_is_refused(|| server(root, build))),
            )
        };

        tokio::try_join!(
            with_workers_of(None),
            with_workers_of(Some(&build)),
            a_setting_the_configuration_lacks_stays(root, &build),
        )?;

        Ok(())
    })
}

/// It allows held streams, for which a default connection limit has room.
fn server(root: &Path, build: Option<&PhpBuild>) -> TestResult<AppServer> {
    let server = App::discover(root)?
        .load_config()?
        .serve("127.0.0.1:0")
        .workers(1)
        .held_streams(HeldStreams::default());

    Ok(match build {
        Some(build) => server.worker_source(build.clone()),
        None => server,
    })
}

/// The settings of [`SETTINGS`].
async fn these_settings_apply(server: RunningServer) -> TestResult {
    let address = server.local_address();

    let response = post(address, 1024).await?;
    assert!(response.ends_with("203.0.113.9 on 1024"), "{response}");
    let response = post(address, 1025).await?;
    assert!(response.starts_with("HTTP/1.1 413"), "{response}");
    for (bytes, status) in [(65_536, "200"), (65_537, "502")] {
        let response = exchange(address, &format!("GET /?bytes={bytes}"), "").await?;
        assert!(
            response.starts_with(&format!("HTTP/1.1 {status}")),
            "{bytes} bytes: {:?}",
            response.lines().next()
        );
    }

    let mut idle = TcpStream::connect(address).await?;
    let connected_at = Instant::now();
    tokio::time::timeout(Duration::from_secs(20), idle.read(&mut [0])).await??;
    assert!(connected_at.elapsed() >= Duration::from_millis(900));

    let uploads = [upload(address).await?, upload(address).await?];
    the_next_client_waits_for(uploads, address).await?;

    // Last, since the server replaces its only worker.
    let page = exchange(address, "GET /?seconds=60", "");
    let response = tokio::time::timeout(Duration::from_secs(20), page).await??;
    assert!(response.starts_with("HTTP/1.1 504"), "{response}");

    let control = server.control();
    stop(server, control).await
}

async fn a_setting_the_configuration_lacks_stays(root: &Path, build: &PhpBuild) -> TestResult {
    let bytes = |count| NonZeroUsize::new(count).ok_or("zero");
    let proxies = TrustedProxies::new(
        [ProxyNetwork::new([127, 0, 0, 0].into(), 8)?],
        [ForwardedHeader::For, ForwardedHeader::Proto],
    );
    let pool = PoolConfig::builder(WorkerCount::Fixed(NonZeroU32::MIN))
        .request_timeout(Duration::from_secs(5))
        .build()?;
    let server = PhpBuildServer::directory(root, build.clone())
        .bind(([127, 0, 0, 1], 0).into())
        .pool(pool)
        .connection_idle_timeout(Duration::from_secs(1))
        .max_connections(bytes(2)?)
        .request_body_limit(bytes(1024)?)
        .response_buffer_limit(bytes(65_536)?)
        .trusted_proxies(proxies)
        .http_settings(&Config::builder(root.join("public")).build()?)
        .start()
        .await?;

    these_settings_apply(server).await
}

async fn a_method_overrides_the_configuration(server: AppServer) -> TestResult {
    let server = server
        .request_timeout(Duration::from_secs(60))
        .request_body_limit(NonZeroUsize::new(2048).ok_or("zero")?)
        .trusted_proxies(TrustedProxies::default())
        .max_connections(NonZeroUsize::MIN)
        .start()
        .await?;
    let address = server.local_address();

    let response = post(address, 1025).await?;
    assert!(response.ends_with("127.0.0.1 off 1025"), "{response}");
    the_next_client_waits_for([upload(address).await?], address).await?;
    let response = exchange(address, "GET /?seconds=6", "").await?;
    assert!(response.ends_with("done"), "{response}");

    let control = server.control();
    stop(server, control).await
}

async fn an_unusable_setting_is_refused(server: impl Fn() -> TestResult<AppServer>) -> TestResult {
    let too_large = NonZeroUsize::new(129 << 20).ok_or("zero")?;

    for (refused, reason) in [
        (server()?.request_timeout(Duration::ZERO), "zero"),
        (server()?.connection_idle_timeout(Duration::ZERO), "zero"),
        (server()?.write_timeout(Duration::ZERO), "zero"),
        (server()?.request_body_timeout(Duration::ZERO), "zero"),
        (
            server()?.request_body_limit(too_large),
            "request body limit must be 128M or less, not 135266304",
        ),
        (
            server()?.response_buffer_limit(too_large),
            "response buffer limit must be 128M or less, not 135266304",
        ),
    ] {
        let error = refused.start().await.err().ok_or(reason)?;

        assert!(
            error.to_string().contains(reason)
                && matches!(error, ripht::Error::Serve(ref error) if error.kind() == ServeErrorKind::Pool),
            "{error:?}"
        );
    }

    Ok(())
}

/// The open `uploads` take every connection the server allows.
async fn the_next_client_waits_for<const COUNT: usize>(
    uploads: [TcpStream; COUNT],
    address: SocketAddr,
) -> TestResult {
    let mut next = std::pin::pin!(post(address, 1));

    assert!(
        tokio::time::timeout(NO_RESPONSE, &mut next).await.is_err(),
        "{COUNT} open connections left room for another"
    );
    drop(uploads);

    let response = tokio::time::timeout(Duration::from_secs(20), next).await??;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    Ok(())
}

/// A request whose body does not arrive whole.
async fn upload(address: SocketAddr) -> TestResult<TcpStream> {
    let mut client = TcpStream::connect(address).await?;

    client
        .write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\nhalf")
        .await?;

    Ok(client)
}

/// Posts `length` bytes as a proxy does for a client that uses HTTPS.
async fn post(address: SocketAddr, length: usize) -> TestResult<String> {
    exchange(address, "POST /", &"x".repeat(length)).await
}

async fn exchange(address: SocketAddr, request: &str, body: &str) -> TestResult<String> {
    let mut client = TcpStream::connect(address).await?;
    let mut response = String::new();

    client
        .write_all(
            format!(
                "{request} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 X-Forwarded-For: 203.0.113.9\r\nX-Forwarded-Proto: https\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await?;
    client.read_to_string(&mut response).await?;

    Ok(response)
}
