use std::error::Error;
use std::fs;
use std::path::Path;
use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    routing::get,
};
use ripht::{App, ShutdownRequest, tower::Connection};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tower::{ServiceBuilder, ServiceExt};

const LIMIT: Duration = Duration::from_secs(10);

fn main() -> Result<(), Box<dyn Error>> {
    if ripht::worker::dispatch()? {
        return Ok(());
    }
    let project = tempfile::tempdir()?;
    let root = project.path();
    fs::create_dir(root.join("public"))?;
    fs::write(root.join("composer.json"), "{}")?;
    fs::write(
        root.join("public/index.php"),
        r#"<?php
        $root = dirname(__DIR__);
        if (isset($_GET['drain'])) {
            touch($root . '/request-started');
            $until = microtime(true) + 10;
            while (microtime(true) < $until) {
                clearstatcache(true, $root . '/request-release');
                if (is_file($root . '/request-release')) {
                    break;
                }
                usleep(10000);
            }
        }
        echo implode(':', ['php', $_SERVER['REQUEST_METHOD'], $_SERVER['REMOTE_ADDR'] ?? '-', $_SERVER['SERVER_PORT'] ?? '-']);"#,
    )?;
    tokio::runtime::Runtime::new()?
        .block_on(async { tokio::time::timeout(LIMIT * 3, verify(root)).await? })
}

async fn verify(root: &Path) -> Result<(), Box<dyn Error>> {
    let app = App::discover(root)?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let pool = app.pool().workers(2).start().await?;
    let service = pool.service();
    let rust = Router::new().route("/rust", get(|| async { "rust route" }));
    let default = rust.clone().fallback_service(service.clone());
    let rejected = default
        .oneshot(Request::post("/rust").body(Body::empty())?)
        .await?;
    assert_eq!(rejected.status(), StatusCode::METHOD_NOT_ALLOWED);
    let routed = service.clone().fallback_for(rust);
    let control = pool.control();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let (draining, drain_started) = tokio::sync::oneshot::channel();
    let server_control = control.clone();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            routed.into_make_service_with_connect_info::<Connection>(),
        )
        .with_graceful_shutdown(async move {
            let _ = stopped.await;
            let shutdown = ShutdownRequest::graceful()
                .drain(Duration::from_secs(5))
                .deadline(LIMIT)
                .build()
                .expect("shutdown deadlines");
            let _ = draining.send(server_control.request_shutdown(shutdown).await);
        })
        .await
    });
    let rust_response = exchange(address, "GET", "/rust").await?;
    assert!(
        rust_response.starts_with("HTTP/1.1 200") && rust_response.ends_with("rust route"),
        "{rust_response}"
    );
    let expected = |method: &str| format!("php:{method}:127.0.0.1:{}", address.port());
    let post = exchange(address, "POST", "/rust").await?;
    assert!(
        post.starts_with("HTTP/1.1 200") && post.ends_with(&expected("POST")),
        "{post}"
    );
    let fallback = exchange(address, "GET", "/unknown").await?;
    assert!(fallback.ends_with(&expected("GET")), "{fallback}");

    let pending = tokio::spawn(exchange(address, "GET", "/?drain=1"));
    tokio::time::timeout(LIMIT, async {
        while !root.join("request-started").is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await?;
    stop.send(()).expect("server shutdown receiver");
    drain_started.await??;
    fs::write(root.join("request-release"), "")?;
    assert!(pending.await??.ends_with(&expected("GET")));
    server.await??;
    pool.wait().await?;
    let response = ServiceBuilder::new()
        .service(service)
        .oneshot(Request::get("/").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let pool = App::discover(root)?.pool().start().await?;
    let service = pool.service();
    let control = pool.control();
    drop(pool);
    let response = service
        .oneshot(Request::get("/").body(Body::empty())?)
        .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    control.wait_stopped().await?;

    let server = App::discover(root)?
        .serve("127.0.0.1:0")
        .router_transform(|router| router.route("/rust", get(|| async { "rust route" })))
        .start()
        .await?;
    let address = server.local_address();
    assert!(
        exchange(address, "GET", "/rust")
            .await?
            .ends_with("rust route")
    );
    assert!(
        exchange(address, "GET", "/")
            .await?
            .ends_with(&format!("php:GET:127.0.0.1:{}", address.port()))
    );
    server.shutdown(ShutdownRequest::forced(None)).await?;

    for _ in 0..20 {
        let pool = App::discover(root)?.pool().workers(1).start().await?;
        let response = pool
            .service()
            .oneshot(Request::get("/").body(Body::empty())?)
            .await?;
        axum::body::to_bytes(response.into_body(), usize::MAX).await?;
        tokio::time::timeout(
            Duration::from_secs(5),
            pool.shutdown(ShutdownRequest::forced(None)),
        )
        .await??;
    }
    Ok(())
}

async fn exchange(
    address: std::net::SocketAddr,
    method: &str,
    path: &str,
) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(address).await?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    Ok(response)
}
