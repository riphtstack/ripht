use std::ffi::OsString;
use std::io;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use axum::Router;
use ripht_host::{
    Acceptor, HeldStreams, ListenerSource, PhpBuild, PhpPool, ProcessModel, ServeResolver,
    TraceSample, TransportAcceptor, TrustedProxies, WorkerCommand,
};
use ripht_php_worker::{PhpWorker, WorkerEngine, WorkerRuntimeIdentity};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::app::RuntimeIdentity;
use crate::app::php_ini::{self, PhpIniEntry};
use crate::config::ServeLimits;
use crate::process_env::is_php_child;
use crate::{App, EnvVars, Result};
use crate::{RollRequest, ShutdownRequest};

use super::{
    APP_SERVER_WORKER_ENV, ApplicationWorkerBootstrapError, ApplicationWorkerError,
    HELD_STREAMS_WORKER_ENV, LINKED_WORKER_ENV, PoolConfig, RouterTransform, RunningServer,
    ServeError, ServeErrorKind, StandardPhpAdapter, TracePatterns, WorkerCount, configured_router,
    is_reserved_env, limit_bodies, limit_connections, observed_protocol_failure,
    project_resolver_config, take_worker_markers,
};

use super::server_signals::{ServerSignal, ServerSignals, StopSignal};

/// Where an HTTP server listens: a numeric IP/port string, a [`SocketAddr`],
/// or an already-bound standard or Tokio TCP listener.
///
/// Passing your own listener lets tests bind port `0` or lets a supervisor like
/// systemd hand in a pre-bound socket. Remember to bind the listener **after**
/// [`crate::worker::dispatch_with`] so worker processes do not also try to bind
/// the same port.
pub struct ListenAddress(std::result::Result<ListenerSource, ServeError>);

impl From<SocketAddr> for ListenAddress {
    fn from(address: SocketAddr) -> Self {
        Self(Ok(address.into()))
    }
}

impl From<&str> for ListenAddress {
    fn from(address: &str) -> Self {
        let parsed = address.parse::<SocketAddr>().map_err(|error| {
            ServeError::with_source(
                ServeErrorKind::Address,
                format!("cannot listen on {address:?}: use an IP address and port, such as 127.0.0.1:8747"),
                error,
            )
        });
        Self(parsed.map(ListenerSource::from))
    }
}

impl From<String> for ListenAddress {
    fn from(address: String) -> Self {
        Self::from(address.as_str())
    }
}

impl From<std::net::TcpListener> for ListenAddress {
    fn from(listener: std::net::TcpListener) -> Self {
        Self(Ok(listener.into()))
    }
}

impl From<tokio::net::TcpListener> for ListenAddress {
    fn from(listener: tokio::net::TcpListener) -> Self {
        Self(Ok(listener.into()))
    }
}

/// Which executable serves PHP requests in the worker pool.
///
/// Most applications use the default [`WorkerSource::Linked`], where your own
/// compiled binary re-executes itself as the worker pool. Use
/// [`WorkerSource::Build`] only when you ship a standalone PHP build
/// separately from the server binary.
#[derive(Default)]
pub enum WorkerSource {
    /// Re-execute the current binary and run its statically linked PHP engine.
    #[default]
    Linked,
    /// Launch the verified worker executable of a standalone [`PhpBuild`].
    Build(Box<PhpBuild>),
}

impl From<PhpBuild> for WorkerSource {
    fn from(build: PhpBuild) -> Self {
        Self::Build(Box::new(build))
    }
}

/// Configures and runs an HTTP server for a PHP [`App`], replacing nginx/Apache
/// and PHP-FPM with a single binary.
///
/// Created by [`App::serve`]. The server serves static files directly from
/// `public/` (with `.br`, `.gz`, and `.zst` precompressed siblings, byte
/// ranges, and conditional requests) and sends PHP requests to a pool of worker
/// processes.
///
/// ```rust,no_run
/// use std::time::Duration;
///
/// fn main() -> ripht::Result<()> {
///     ripht::App::discover("hello")?
///         .serve("127.0.0.1:8747")
///         .workers(4)
///         .queue(64)
///         .max_requests(500)
///         .request_timeout(Duration::from_secs(30))
///         .run()
/// }
/// ```
///
/// # Pool settings at a glance
///
/// | Setting | Default | What happens |
/// |---|---|---|
/// | [`workers(n)`](Self::workers) | `1` | Fixed pool of `n` PHP worker processes; each runs one request at a time |
/// | [`queue(n)`](Self::queue) | `64` | Requests wait here when all workers are busy; a full queue returns `503` |
/// | [`max_requests(n)`](Self::max_requests) | `500` | Replaces each worker with a fresh process after `n` requests |
/// | [`request_timeout(d)`](Self::request_timeout) | `30 s` | Stops a request that takes longer than `d`, including time waiting for a worker, and replaces its worker (`504` if headers were not sent; cuts an open stream) |
/// | [`process_model(m)`](Self::process_model) | `Fork` (`Exec` on Windows) | `Fork` forks workers from one template process with shared OPcache; `Exec` starts PHP separately per worker |
/// | [`traced_workers(n)`](Self::traced_workers) | all workers when tracing | Enables the PHP call tracer on only `n` workers |
/// | [`trace_sample(s)`](Self::trace_sample) | every request | Chooses which requests traced workers record |
///
/// # Limits at a glance
///
/// | Setting | Default | What happens |
/// |---|---|---|
/// | [`connection_idle_timeout(d)`](Self::connection_idle_timeout) | `75 s` | Closes a client connection that has no active request for `d` |
/// | [`write_timeout(d)`](Self::write_timeout) | `60 s` | Closes a client connection that reads no response bytes for `d` |
/// | [`max_connections(n)`](Self::max_connections) | `1024`, plus one for each held stream allowed | Closes the longest-idle connection to make room; new clients wait while none is idle |
/// | [`request_body_limit(n)`](Self::request_body_limit) | 128 MiB, which is the maximum | Returns `413` for a larger request body |
/// | [`request_body_budget(n)`](Self::request_body_budget) | four times the limit | Returns `503` when active request bodies together need more |
/// | [`request_body_timeout(d)`](Self::request_body_timeout) | `60 s` | Returns `408` when a request body sends nothing for `d` |
/// | [`response_buffer_limit(n)`](Self::response_buffer_limit) | 128 MiB, which is the maximum | Returns `502` when one buffered response is larger |
/// | [`response_buffer_budget(n)`](Self::response_buffer_budget) | four times the limit | Returns `503` when buffered responses together need more |
/// | [`trusted_proxies(p)`](Self::trusted_proxies) | none | Shows PHP the client that these reverse proxies name |
///
/// After [`App::load_config`], `[serve]` in `ripht.toml` and its `RIPHT_SERVE_*`
/// variables set each of these, `workers` and `request_timeout` too; a method
/// here overrides them.
///
/// Crashed workers (for example from a segfault in a C extension) are replaced
/// automatically while the remaining workers keep serving.
///
/// # Clean requests, OPcache, static files, and `php.ini`
///
/// - **Clean state:** Every request starts with fresh globals, statics, and
///   constants, just like PHP-FPM. With release PHP builds, OPcache stays warm
///   across requests (shared across all workers under [`ProcessModel::Fork`]).
/// - **Static files:** `GET` and `HEAD` requests for files under `public/` are
///   served without invoking PHP. Hidden path segments (such as `/.env`),
///   symlinks to a hidden file, and symlinks escaping `public/` are refused.
///   Any `.php` file under `public/`, in any letter case, runs as PHP, and so
///   does a symlink to one, so keep user uploads outside `public/`.
/// - **`php.ini`:** Without a `php.ini`, Ripht enables `display_errors` and
///   `log_errors` by default. For production, set `PHPRC=/path/to/php.ini`
///   with `display_errors = Off` and `error_log = ...` (if you pass custom
///   [`crate::EnvVars`], include `PHPRC` in it because custom env vars replace
///   the inherited environment). Uncaught fatals turn an unsent `200` into
///   `500` regardless of `display_errors`. Pin individual directives in code
///   with [`App::php_ini`] or `[php.ini]` in `ripht.toml` (those override
///   `php.ini`).
///
/// # Important: code before [`run`](Self::run) runs again in workers
///
/// Workers start by re-executing your binary from `main`. Anything before
/// [`run`](Self::run) (or [`crate::worker::dispatch_with`]) also runs in worker
/// startup so every worker builds the same [`App`], Rust functions, and
/// extensions:
///
/// - **Log to stderr, never stdout.** A worker's stdout carries framed
///   responses back to the server process.
/// - **Keep pre-`run()` work cheap.** If you need expensive server-only startup
///   (database pools, metrics servers, binding your own listener), use the
///   async [`start`](Self::start) pattern and put server-only code after
///   [`crate::worker::dispatch_with`].
///
/// # Logging
///
/// PHP errors, `error_log()` lines, and worker failures arrive as [`tracing`]
/// events. A program without a subscriber shows none of them:
///
/// ```no_run
/// tracing_subscriber::fmt()
///     .with_writer(std::io::stderr)
///     // By default, a failed write ends the program once its terminal closes.
///     .log_internal_errors(false)
///     .init();
/// ```
///
/// - **PHP's messages** have the target `ripht::php` and arrive when their
///   request ends. Those of a worker that crashes, is killed, or reaches
///   [`request_timeout`](Self::request_timeout) are lost. Of one request, the
///   first 500 and the last 500 are logged, up to 16 KiB of each. When
///   `error_log` names a file, PHP writes them there instead.
/// - **Your subscriber must not block.** Some events come from the thread that
///   manages the workers: while it waits, no page is served.
///
/// # Migrating from nginx / Apache and PHP-FPM
///
/// | nginx / PHP-FPM | Ripht |
/// |---|---|
/// | `listen 8747;` | `app.serve("127.0.0.1:8747")` |
/// | `root /srv/app/public;` + `try_files $uri /index.php?$query_string;` | Discovered from `composer.json` (`public/` and `public/index.php`), or overridden via `[app]` in `ripht.toml` + [`App::load_config`] |
/// | `gzip_static on;` | Precompressed `.br`, `.gz`, and `.zst` siblings sent automatically |
/// | `pm = static`, `pm.max_children = 4` | `.workers(4)` |
/// | `pm.max_requests = 500` | `.max_requests(500)` |
/// | `request_terminate_timeout = 30s` | `.request_timeout(Duration::from_secs(30))` |
/// | `listen.backlog` | `.queue(n)` (full queue returns `503`) |
/// | `client_max_body_size 128m;`, `client_body_timeout 60s;` | `.request_body_limit(bytes)`, `.request_body_timeout(Duration::from_secs(60))` |
/// | `keepalive_timeout 75s;`, `client_header_timeout 60s;` | `.connection_idle_timeout(Duration::from_secs(75))` |
/// | `send_timeout 60s;` | `.write_timeout(Duration::from_secs(60))` |
/// | `worker_connections 1024;` | `.max_connections(n)` |
/// | `set_real_ip_from 10.0.0.0/8;`, `real_ip_header X-Forwarded-For;` | [`.trusted_proxies(p)`](Self::trusted_proxies) |
/// | `php.ini` / `php_admin_value` | `PHPRC` env var / `[php.ini]` in `ripht.toml` or [`App::php_ini`] |
/// | `systemctl reload php-fpm` | `kill -HUP` (Unix) or [`crate::HostControl::roll_workers`] |
/// | TLS termination | Reverse proxy (Caddy/nginx/ALB) setting `X-Forwarded-For` and `X-Forwarded-Proto`, named in [`trusted_proxies`](Self::trusted_proxies), or terminate TLS directly with [`acceptor`](Self::acceptor) |
///
/// Session cookies, multipart uploads (`$_FILES`), `header()`, and
/// `fastcgi_finish_request()` work as expected, with four small differences
/// from PHP-FPM on client disconnects:
///
/// 1. A script whose response is not an event stream runs to its end (FPM
///    stops it once it prints more than 8 KiB or calls `flush()`).
/// 2. In an event stream, Ripht detects a disconnected client immediately when
///    `fastcgi_finish_request()` flushes buffered bytes (FPM only notices when
///    its 8 KiB buffer fills or on `flush()`).
/// 3. If the client of an event stream already disconnected before
///    `fastcgi_finish_request()` and the script is allowed to continue (nothing
///    left to send or `ignore_user_abort(true)`), Ripht returns `false` (FPM
///    returns `true`).
/// 4. After `fastcgi_finish_request()` returns `true`, later output is
///    discarded without aborting the script even without
///    `ignore_user_abort(true)`.
#[must_use = "`run` or `start` serves the application"]
pub struct AppServer {
    app: App,
    address: ListenAddress,
    source: WorkerSource,
    settings: PoolSettings,
    router_transform: Option<RouterTransform>,
    acceptor: Option<TransportAcceptor>,
    #[cfg(feature = "watch")]
    reload_paths: Vec<PathBuf>,
}

/// Configures a linked PHP worker pool to mount inside an existing Axum or
/// Tower HTTP server.
///
/// Created by [`App::pool`]. Unlike [`AppServer`], `AppPool` does not bind a
/// TCP socket; instead, [`start`](Self::start) returns a [`PhpPool`] whose
/// [`service()`](PhpPool::service) you attach as the fallback of your own
/// router.
///
/// ```rust,no_run
/// use std::error::Error;
///
/// use ripht::advanced::extension::{Router, routing};
/// use ripht::tower::Connection;
/// use ripht::{App, ShutdownRequest};
///
/// fn main() -> Result<(), Box<dyn Error>> {
///     let app = App::discover("hello")?;
///     if ripht::worker::dispatch_with(&app)? {
///         return Ok(());
///     }
///     tokio::runtime::Runtime::new()?.block_on(async {
///         let pool = app.pool().workers(2).start().await?;
///         let control = pool.control();
///         let rust = Router::new().route("/api/health", routing::get(|| async { "ok" }));
///         let routes = pool.service().fallback_for(rust);
///
///         let listener = tokio::net::TcpListener::bind("127.0.0.1:8747").await?;
///         axum::serve(
///             listener,
///             routes.into_make_service_with_connect_info::<Connection>(),
///         )
///         .with_graceful_shutdown(async move {
///             let _ = tokio::signal::ctrl_c().await;
///             if let Ok(graceful) = ShutdownRequest::graceful().build() {
///                 let _ = control.request_shutdown(graceful).await;
///             }
///         })
///         .await?;
///         pool.wait().await?;
///         Ok(())
///     })
/// }
/// ```
///
/// Key details when embedding PHP in your own Axum server:
///
/// - Call `pool.service().fallback_for(router)` **after** your last `.route(...)`.
///   Any unmatched path—or a method a Rust route does not handle—falls through
///   to PHP.
/// - Serve with `.into_make_service_with_connect_info::<Connection>()`, which
///   gives PHP `REMOTE_ADDR` and `SERVER_PORT`. Without it, every PHP request
///   fails.
/// - Shut down in two steps: call `control.request_shutdown(...)` inside Axum's
///   graceful-shutdown future so in-flight PHP requests drain while Axum stops
///   accepting, then call `pool.wait().await?` so every worker exits cleanly.
///   Dropping `PhpPool` without draining stops workers immediately and causes
///   the service to return `503`.
#[must_use]
pub struct AppPool {
    app: App,
    settings: PoolSettings,
}

#[derive(Default)]
struct PoolSettings {
    workers: Option<u32>,
    queue: Option<u32>,
    max_requests: Option<u32>,
    process_model: ProcessModel,
    traced_workers: Option<u32>,
    trace_sample: Option<TraceSample>,
    held_streams: Option<HeldStreams>,
    limits: ServeLimits,
    trusted_proxies: Option<TrustedProxies>,
}

impl App {
    /// Builds an HTTP server for this PHP application on `address`.
    ///
    /// `address` accepts a numeric `"ip:port"` string (such as
    /// `"127.0.0.1:8747"`), a [`SocketAddr`], or a bound standard or Tokio
    /// `TcpListener`. Call [`AppServer::run`] from a synchronous `main`, or
    /// [`AppServer::start`] inside an existing Tokio runtime after calling
    /// [`crate::worker::dispatch_with`].
    pub fn serve(self, address: impl Into<ListenAddress>) -> AppServer {
        AppServer {
            app: self,
            address: address.into(),
            source: WorkerSource::Linked,
            settings: PoolSettings::default(),
            router_transform: None,
            acceptor: None,
            #[cfg(feature = "watch")]
            reload_paths: Vec::new(),
        }
    }

    /// Builds a PHP worker pool without binding a socket, for embedding PHP
    /// inside an existing Axum or Tower server.
    ///
    /// In synchronous `main`, call [`crate::worker::dispatch_with`] before
    /// starting Tokio so re-executed worker processes enter worker mode instead
    /// of starting a second server.
    pub fn pool(self) -> AppPool {
        AppPool {
            app: self,
            settings: PoolSettings::default(),
        }
    }
}

impl AppServer {
    /// Selects which executable runs PHP workers (defaults to
    /// [`WorkerSource::Linked`], re-executing the current binary).
    pub fn worker_source(mut self, source: impl Into<WorkerSource>) -> Self {
        self.source = source.into();
        self
    }

    /// Sets the fixed number of PHP worker processes (default: `1`, or the
    /// value loaded from `ripht.toml`).
    ///
    /// Each worker handles one PHP request at a time. Must be at least `1`.
    pub fn workers(mut self, workers: u32) -> Self {
        self.settings.workers = Some(workers);
        self
    }

    /// Sets how many requests may wait when every worker is busy (default: `64`).
    ///
    /// When the queue is full, new PHP requests immediately receive `503 Service
    /// Unavailable`. Must be at least `1`.
    pub fn queue(mut self, queue: u32) -> Self {
        self.settings.queue = Some(queue);
        self
    }

    /// Sets how many requests each worker handles before it is gracefully
    /// replaced with a fresh process (default: `500`).
    ///
    /// Recycling bounds long-term memory growth in PHP code and C extensions.
    /// Must be at least `1`.
    pub fn max_requests(mut self, max_requests: u32) -> Self {
        self.settings.max_requests = Some(max_requests);
        self
    }

    /// Sets the maximum time a single PHP request may take, including time
    /// waiting for a worker (default: 30 seconds, or `[serve] request_timeout`).
    ///
    /// A request still running past this deadline is stopped and its worker is
    /// replaced. Clients receive `504 Gateway Timeout` if no response headers
    /// were sent yet, or an ended stream if streaming already began.
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.settings.limits.request_timeout = Some(timeout);
        self
    }

    /// Chooses how worker processes are started.
    ///
    /// - [`ProcessModel::Fork`] (default on macOS and Linux; unavailable on
    ///   Windows): boots PHP once in a template process and forks workers from
    ///   it so they share one OPcache.
    /// - [`ProcessModel::Exec`] (default on Windows): starts each worker
    ///   independently with its own PHP initialization.
    pub fn process_model(mut self, process_model: ProcessModel) -> Self {
        self.settings.process_model = process_model;
        self
    }

    /// Enables the PHP function call tracer on only `count` workers so the
    /// remaining workers pay zero per-call tracing overhead (~2 ns/call on
    /// traced workers).
    ///
    /// Sampled requests prefer a traced worker and unsampled requests prefer an
    /// untraced one, without either waiting for its preferred kind. Requires a
    /// trace selection ([`App::trace`] or `[serve.trace]` in `ripht.toml`) and
    /// `1 <= count <= workers`.
    pub fn traced_workers(mut self, count: u32) -> Self {
        self.settings.traced_workers = Some(count);
        self
    }

    /// Selects which requests traced workers record (default: every request a
    /// traced worker handles).
    ///
    /// Use [`TraceSample::one_in`] for fixed-rate sampling or
    /// [`TraceSample::from_request`] to inspect headers such as `traceparent`.
    /// If a sampled request arrives while all traced workers are busy, it runs
    /// untraced rather than waiting and increments `trace_demoted` on the
    /// server snapshot (`control.snapshot()?.trace_demoted()`).
    pub fn trace_sample(mut self, sample: TraceSample) -> Self {
        self.settings.trace_sample = Some(sample);
        self
    }

    /// Enables persistent, non-blocking Server-Sent Events (SSE) held by the
    /// Rust server after PHP exits, within `limits`.
    ///
    /// Ordinary `Content-Type: text/event-stream` responses tie up a PHP worker
    /// for as long as the client stays connected. With held streams enabled,
    /// PHP authorizes the connection, sends `Content-Type: text/event-stream`
    /// plus `Ripht-Stream: <channel>` (optionally echoing initial SSE lines),
    /// and returns immediately to free the worker. The server strips the
    /// `Ripht-Stream` header, keeps the HTTP connection open, sends SSE
    /// heartbeat comments every 15 seconds, and forwards messages published to
    /// that channel from:
    ///
    /// - **PHP** (in any request on linked workers with `native`):
    ///   `Ripht\Stream\Native\publish(string $channel, string $data, ?string $event = null, ?string $id = null): int`
    ///   (returns receiver count; throws `\RuntimeException` on error).
    /// - **Rust** (from any task): [`RunningServer::streams`] (or
    ///   [`PhpPool::streams`]).
    ///
    /// ```rust,no_run
    /// use ripht::{App, HeldStreams};
    ///
    /// fn main() -> ripht::Result<()> {
    ///     App::discover("hello")?
    ///         .serve("127.0.0.1:8747")
    ///         .workers(2)
    ///         .held_streams(HeldStreams::default())
    ///         .run()
    /// }
    /// ```
    ///
    /// Behavior and defaults:
    ///
    /// - Grants apply only to `200` `text/event-stream` non-`HEAD` responses
    ///   without compression, with a single `Ripht-Stream` header naming a
    ///   channel of 1–164 ASCII letters, digits, or `_ - = @ , . ;`.
    /// - No history is kept: messages published with no listeners are dropped,
    ///   and reconnecting clients with `Last-Event-ID` receive no replay.
    /// - Default [`HeldStreams`] limits: `max_streams` = `10,000` (excess
    ///   grants return `503` with `Retry-After: 5`), `queue` = `64` messages
    ///   per stream (slow clients past the queue are disconnected),
    ///   `max_message_bytes` = `64 KiB`, `max_buffered_bytes` = `256 MiB`.
    /// - A client that stops reading frees its slot after
    ///   [`write_timeout`](Self::write_timeout).
    /// - Draining the server closes every held stream.
    /// - Call [`crate::worker::dispatch_with`] before the app's first `send()`:
    ///   PHP that has served a request takes no more functions, and the workers
    ///   run the same `main`.
    /// - See [`HostRouterConfig::held_streams`] for the complete grant rules.
    ///
    /// [`HostRouterConfig::held_streams`]: crate::advanced::serve::HostRouterConfig::held_streams
    pub fn held_streams(mut self, limits: HeldStreams) -> Self {
        self.settings.held_streams = Some(limits);
        self
    }

    /// Adds Rust routes or Axum/Tower middleware layers in front of PHP before
    /// the server binds.
    ///
    /// Ripht passes you the [`Router`] it constructed—with PHP as the fallback
    /// and any [`Capability::Host`](crate::extension::Capability::Host)
    /// extension routes already mounted. Layers added here wrap PHP responses
    /// too. Calling this more than once replaces the previous transform.
    ///
    /// ```rust,no_run
    /// use ripht::App;
    /// use ripht::advanced::extension::routing;
    ///
    /// fn main() -> ripht::Result<()> {
    ///     App::discover("hello")?
    ///         .serve("127.0.0.1:8747")
    ///         .workers(4)
    ///         .router_transform(|php| php.route("/healthz", routing::get(|| async { "ok" })))
    ///         .run()
    /// }
    /// ```
    ///
    /// If `transform` panics (under `panic = "unwind"`), startup returns the
    /// panic message as an error before binding or spawning workers.
    pub fn router_transform(
        mut self,
        transform: impl FnOnce(Router) -> Router + Send + 'static,
    ) -> Self {
        self.router_transform = Some(Box::new(transform));
        self
    }

    /// Runs a transport handshake (such as TLS via `tokio-rustls`) on every
    /// accepted TCP connection before HTTP parsing.
    ///
    /// A handshake counts toward the connections that may be open at once, and
    /// one that has not finished after 10 seconds is dropped.
    /// When [`Acceptor::terminates_tls`] returns `true`, PHP receives
    /// `$_SERVER['HTTPS'] = 'on'`. Include `"h2"` and `"http/1.1"` in your TLS
    /// ALPN protocols to advertise HTTP/2 over HTTPS.
    pub fn acceptor(mut self, acceptor: impl Acceptor) -> Self {
        self.acceptor = Some(TransportAcceptor::new(acceptor));
        self
    }

    /// Closes a client connection that reads no response bytes for `timeout`
    /// (default: 60 seconds, or `[serve] write_timeout` in `ripht.toml` when
    /// loaded with [`App::load_config`]; this method overrides the config file).
    ///
    /// Every completed write starts the time anew, and a request that waits for
    /// PHP, such as a quiet held stream, is never closed. Behind an
    /// [`acceptor`](Self::acceptor), a write completes when the TLS wrapper
    /// accepts the bytes. An HTTP/2 connection closes with all of its streams,
    /// once every open one waits for the client to make room; a client that
    /// reads one stream keeps the others. Startup refuses a zero timeout before
    /// binding.
    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.settings.limits.write_timeout = Some(timeout);
        self
    }

    /// Closes a client connection that has no active request for `timeout`
    /// (default: 75 seconds, or `[serve] connection_idle_timeout`).
    ///
    /// Covers a client that sends nothing, one that never completes a request's
    /// headers, and a kept-alive connection between requests. An open request or
    /// event stream is never idle, however long it takes. Startup refuses a zero
    /// timeout before binding.
    pub fn connection_idle_timeout(mut self, timeout: Duration) -> Self {
        self.settings.limits.connection_idle_timeout = Some(timeout);
        self
    }

    /// Sets the maximum number of client connections open at once, including TLS
    /// handshakes, WebSockets and held streams (default: 1,024 plus one for each
    /// held stream [`held_streams`](Self::held_streams) allows, or `[serve]
    /// max_connections`).
    ///
    /// When all places are taken, the connection idle longest is closed for the
    /// next client; while none is idle, new clients wait in the operating
    /// system's queue. A number set here is exact, so leave room in it for the
    /// held streams.
    pub fn max_connections(mut self, connections: NonZeroUsize) -> Self {
        self.settings.limits.max_connections = Some(connections);
        self
    }

    /// Sets the largest request body in bytes, at most 128 MiB (default: 128 MiB,
    /// or `[serve] request_body_limit`). A larger body gets `413`; a larger limit
    /// makes [`start`](Self::start) fail.
    ///
    /// PHP's own `post_max_size` and `upload_max_filesize` still apply. Rust routes
    /// read their own bodies, which this limit does not cover.
    pub fn request_body_limit(mut self, limit: NonZeroUsize) -> Self {
        self.settings.limits.request_body_limit = Some(limit);
        self
    }

    /// Sets the bytes all request bodies share while they arrive (default: four
    /// times the limit, or `[serve] request_body_budget`). A budget below the limit
    /// counts as the limit. See [`HostRouterConfig::request_body_budget`].
    ///
    /// [`HostRouterConfig::request_body_budget`]: crate::advanced::serve::HostRouterConfig::request_body_budget
    pub fn request_body_budget(mut self, budget: NonZeroUsize) -> Self {
        self.settings.limits.request_body_budget = Some(budget);
        self
    }

    /// Sets how long the server waits for the next bytes of a request body
    /// before it returns `408` (default: 60 seconds, or `[serve]
    /// request_body_timeout`). See [`HostRouterConfig::request_body_timeout`].
    ///
    /// [`HostRouterConfig::request_body_timeout`]: crate::advanced::serve::HostRouterConfig::request_body_timeout
    pub fn request_body_timeout(mut self, timeout: Duration) -> Self {
        self.settings.limits.request_body_timeout = Some(timeout);
        self
    }

    /// Sets the largest buffered response in bytes, at most 128 MiB (default: 128
    /// MiB, or `[serve] response_buffer_limit`). A larger limit makes
    /// [`start`](Self::start) fail. Event streams are not buffered. See
    /// [`HostRouterConfig::response_buffer_limit`].
    ///
    /// [`HostRouterConfig::response_buffer_limit`]: crate::advanced::serve::HostRouterConfig::response_buffer_limit
    pub fn response_buffer_limit(mut self, limit: NonZeroUsize) -> Self {
        self.settings.limits.response_buffer_limit = Some(limit);
        self
    }

    /// Sets the bytes all buffered responses share (default: four times the
    /// limit, or `[serve] response_buffer_budget`). A budget below the limit counts
    /// as the limit. See [`HostRouterConfig::response_buffer_budget`].
    ///
    /// [`HostRouterConfig::response_buffer_budget`]: crate::advanced::serve::HostRouterConfig::response_buffer_budget
    pub fn response_buffer_budget(mut self, budget: NonZeroUsize) -> Self {
        self.settings.limits.response_buffer_budget = Some(budget);
        self
    }

    /// Sets the reverse proxies whose `X-Forwarded-*` headers are trusted
    /// (default: none, or `[serve.trusted_proxies]`).
    ///
    /// For a request from one of them, PHP sees the client the headers name in
    /// `REMOTE_ADDR`, `HTTPS`, `HTTP_HOST` and `SERVER_PORT`. The headers of any
    /// other client change nothing.
    ///
    /// Name only the proxy's own addresses, and only headers it overwrites or
    /// appends to. A client inside a named network, or one whose header the proxy
    /// passes on untouched, chooses the address PHP sees.
    ///
    /// ```rust,no_run
    /// use std::error::Error;
    ///
    /// use ripht::{App, ForwardedHeader, ProxyNetwork, TrustedProxies};
    ///
    /// fn main() -> Result<(), Box<dyn Error>> {
    ///     let proxy = ProxyNetwork::new([10, 0, 0, 7].into(), 32)?;
    ///     let headers = [ForwardedHeader::For, ForwardedHeader::Proto];
    ///     App::discover("hello")?
    ///         .serve("0.0.0.0:8747")
    ///         .trusted_proxies(TrustedProxies::new([proxy], headers))
    ///         .run()?;
    ///     Ok(())
    /// }
    /// ```
    pub fn trusted_proxies(mut self, proxies: TrustedProxies) -> Self {
        self.settings.trusted_proxies = Some(proxies);
        self
    }

    /// Watches `paths` (relative to the application root, or absolute) and
    /// automatically rolls all PHP workers when files change during development.
    ///
    /// ```rust,no_run
    /// use ripht::App;
    ///
    /// fn main() -> ripht::Result<()> {
    ///     App::discover("hello")?
    ///         .serve("127.0.0.1:8747")
    ///         .workers(2)
    ///         .reload_on_change(["public", "src"])
    ///         .run()
    /// }
    /// ```
    ///
    /// File modifications (including metadata changes like `touch`, excluding
    /// plain reads) are debounced for 150 ms of quiet time (up to 1 second
    /// max), then every worker is replaced while keeping at least one old
    /// worker serving until a replacement is ready. With one worker, requests
    /// wait while it restarts. Roll errors are logged via `tracing` and
    /// watching continues until shutdown.
    ///
    /// Watch source directories only. A file PHP writes there each time it
    /// starts, such as a cache, causes two more reloads, and then a warning that
    /// names it instead of another reload. The second waits until the file has
    /// not changed for a second, or for as long as PHP takes to start.
    #[cfg(feature = "watch")]
    pub fn reload_on_change<P: Into<PathBuf>>(
        mut self,
        paths: impl IntoIterator<Item = P>,
    ) -> Self {
        self.reload_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    /// Runs the HTTP server until a shutdown signal arrives, or runs in worker
    /// mode when spawned by the server process.
    ///
    /// Call this from a synchronous `main` (before starting any Tokio runtime):
    ///
    /// - **Graceful shutdown:** `SIGINT`/`SIGTERM` (Unix), `Ctrl-C`/`Ctrl-Break`
    ///   (Windows) or closing the server's terminal stops accepting new
    ///   connections, drains in-flight requests for up to 5 seconds, forces
    ///   remaining workers to stop, and exits within 10 seconds. A closed console
    ///   window on Windows drains for up to 3 seconds, since Windows ends the
    ///   process after 5.
    /// - **Stopping a start:** The same signals immediately stop a server whose
    ///   workers are still starting.
    /// - **Immediate shutdown:** A second `SIGINT`/`SIGTERM` or
    ///   `Ctrl-C`/`Ctrl-Break` stops at once. Closing the terminal during a
    ///   shutdown changes nothing.
    /// - **Zero-downtime reload:** On Unix, `SIGHUP` (`kill -HUP <pid>`) rolls
    ///   workers one at a time via
    ///   [`HostControl::roll_workers`](crate::HostControl::roll_workers) so PHP
    ///   reloads `PHPRC` / `php.ini`, OPcache (including preloading), and the
    ///   realpath cache without dropping connections. Rust code and
    ///   `App::php_ini` / `[php.ini]` entries still require a server restart.
    ///   `SIGINT` or `SIGTERM` during a roll still drains normally. A `SIGHUP`
    ///   that arrives while the workers start rolls them once they are ready.
    /// - **Outliving the terminal:** A closing terminal sends `SIGHUP` too. Start
    ///   the server with `nohup` or from a service manager to keep it running;
    ///   `SIGHUP` then always reloads. What the program writes to a closed
    ///   terminal goes to `/dev/null`.
    ///
    /// # Errors
    ///
    /// Returns an error if called inside an existing Tokio runtime (use
    /// [`start`](Self::start) instead), if binding or worker startup fails, or
    /// if requests were abandoned during a forced shutdown.
    pub fn run(self) -> Result<()> {
        if is_linked_worker() || is_php_child() {
            return dispatch_with(&self.app).map(|_| ());
        }
        ensure_parent()?;
        if tokio::runtime::Handle::try_current().is_ok() {
            return Err(ServeError::without_source(
                ServeErrorKind::NestedRuntime,
                "AppServer::run needs a synchronous main. Use AppServer::start inside Tokio.",
            )
            .into());
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(ServeError::io)?;
        runtime.block_on(async move {
            let mut signals = ServerSignals::listen().map_err(ServeError::io)?;
            let Some(started) = self.start_unless_stopped(&mut signals).await? else {
                return Ok(());
            };
            let control = started.server.control();
            if started.reload {
                roll_in_background(&control);
            }
            let finished = started.server.wait();
            tokio::pin!(finished);

            let first = loop {
                tokio::select! {
                    outcome = &mut finished => return ensure_clean_shutdown(outcome?),
                    signal = signals.next() => match signal {
                        ServerSignal::Stop(signal) => break signal,
                        ServerSignal::Reload => roll_in_background(&control),
                    },
                }
            };
            log_stopping(first);
            control.request_shutdown(first.shutdown_request()).await?;
            tokio::select! {
                outcome = &mut finished => return ensure_clean_shutdown(outcome?),
                () = signals.second_stop(first) => {}
            }
            let forced = ShutdownRequest::forced(Some("second server signal".to_owned()));
            control.request_shutdown(forced).await?;
            ensure_clean_shutdown(finished.await?)
        })
    }

    /// Starts the server, or stops the start at the first signal that stops a server and
    /// returns `None` once its processes have ended.
    async fn start_unless_stopped(self, signals: &mut ServerSignals) -> Result<Option<Started>> {
        let (cancel, canceled) = watch::channel(false);
        let start = self.start_with_cancellation(canceled);
        tokio::pin!(start);
        let mut reload = false;
        let stop = loop {
            tokio::select! {
                biased;
                signal = signals.next() => match signal {
                    ServerSignal::Stop(signal) => break signal,
                    ServerSignal::Reload => reload = true,
                },
                server = &mut start => return Ok(Some(Started { server: server?, reload })),
            }
        };
        log_stopping(stop);
        cancel.send_replace(true);

        match start.await {
            Ok(server) => {
                let forced = ShutdownRequest::forced(Some("server signal".to_owned()));
                server.shutdown(forced).await?;
            }
            Err(crate::Error::Serve(error)) if error.kind() == ServeErrorKind::WorkerCleanup => {
                return Err(error.into());
            }
            Err(_) => {}
        }

        Ok(None)
    }

    /// Starts the HTTP listener and PHP worker pool inside an existing Tokio
    /// runtime and returns a [`RunningServer`] handle.
    ///
    /// Because linked workers start by re-executing your binary, call
    /// [`crate::worker::dispatch_with`] in synchronous `main` **before**
    /// creating the Tokio runtime:
    ///
    /// ```rust,no_run
    /// use std::error::Error;
    ///
    /// use ripht::{App, ShutdownRequest};
    ///
    /// fn main() -> Result<(), Box<dyn Error>> {
    ///     let app = App::discover("hello")?;
    ///     if ripht::worker::dispatch_with(&app)? {
    ///         return Ok(());
    ///     }
    ///     tokio::runtime::Runtime::new()?.block_on(async {
    ///         let server = app.serve("127.0.0.1:8747").workers(2).start().await?;
    ///         tokio::signal::ctrl_c().await?;
    ///         server.shutdown(ShutdownRequest::graceful().build()?).await?;
    ///         Ok(())
    ///     })
    /// }
    /// ```
    ///
    /// Use [`crate::worker::dispatch`] instead only when your app registers no
    /// Rust functions, classes, transforms, or extensions.
    ///
    /// # Errors
    ///
    /// Returns an error if the listen address, pool settings, extensions, or
    /// worker startup fail, or if called from a worker process that was not
    /// dispatched first.
    pub async fn start(self) -> Result<RunningServer> {
        let (_, never_canceled) = watch::channel(false);
        self.start_with_cancellation(never_canceled).await
    }

    /// [`start`](Self::start) that ends its workers and fails once `canceled` holds `true`.
    /// A server that is ready by then can still be returned.
    async fn start_with_cancellation(
        mut self,
        canceled: watch::Receiver<bool>,
    ) -> Result<RunningServer> {
        ensure_linked_parent()?;
        let pool = self.settings.pool(&self.app)?;
        let startup_timeout = pool.startup_timeout();
        #[cfg(feature = "watch")]
        let reload = reload::Watch::start(
            std::mem::take(&mut self.reload_paths),
            self.app.root(),
            pool.workers(),
        )?;
        let listener = self.address.0?;
        let trace_patterns = trace_patterns(&self.app)?;

        match self.source {
            WorkerSource::Linked => {
                let mut server = linked_builder(&self.app, pool, trace_patterns, &self.settings)?
                    .listener(listener);
                if let Some(config) = &self.app.config {
                    server = limit_connections(server, config.limits());
                }
                server = limit_connections(server, &self.settings.limits);
                if let Some(transform) = self.router_transform {
                    server = server.router_transform(transform);
                }
                if let Some(acceptor) = self.acceptor {
                    server = server.acceptor(acceptor);
                }
                let server = server
                    .start_with_cancellation(canceled)
                    .await
                    .map_err(|error| linked_start_error(error, startup_timeout))?;
                let server = RunningServer::new(server);
                #[cfg(feature = "watch")]
                reload.roll_on_change(server.control());
                Ok(server)
            }
            WorkerSource::Build(build) => {
                if self.settings.traced_workers.is_some() || self.settings.trace_sample.is_some() {
                    return Err(ServeError::without_source(
                        ServeErrorKind::Pool,
                        "traced_workers and trace_sample apply to linked workers; the workers of a PHP build all start traced when the app has a trace selection.",
                    )
                    .into());
                }
                let runtime = RuntimeIdentity::new(
                    build.metadata().php_version(),
                    build.metadata().runtime_fingerprint(),
                )?;
                let env_vars = match self.app.env_vars.take() {
                    Some(env_vars) => env_vars,
                    None => process_env_vars()?,
                };
                let php_ini = php_ini::entries(self.app.config.as_ref(), &self.app.php_ini);
                self.app.php_ini.clear();
                let plan = self.app.into_plan(env_vars, runtime)?;
                let mut server = super::serve(plan, *build).pool(pool).listener(listener);
                server.acceptor = self.acceptor;
                server.router_transform = self.router_transform;
                server.app_server = true;
                server.php_ini = php_ini;
                server = server.function_tracing(trace_patterns.is_some());
                if let Some(selection) = trace_patterns {
                    server = server.trace_patterns(selection);
                }
                if let Some(limits) = self.settings.held_streams {
                    server = server.held_streams(limits);
                }
                if let Some(proxies) = self.settings.trusted_proxies {
                    server = server.trusted_proxies(proxies);
                }
                let server = server
                    .set_limits(&self.settings.limits)
                    .start_with_cancellation(canceled)
                    .await?;
                #[cfg(feature = "watch")]
                reload.roll_on_change(server.control());
                Ok(server)
            }
        }
    }
}

impl AppPool {
    /// Sets the fixed number of PHP worker processes (default: `1`, or the
    /// value loaded from `ripht.toml`).
    pub fn workers(mut self, workers: u32) -> Self {
        self.settings.workers = Some(workers);
        self
    }

    /// Sets how many requests may wait when every worker is busy (default: `64`).
    ///
    /// Requests arriving when the queue is full immediately receive `503`.
    pub fn queue(mut self, queue: u32) -> Self {
        self.settings.queue = Some(queue);
        self
    }

    /// Sets how many requests each worker handles before replacement (default: `500`).
    pub fn max_requests(mut self, max_requests: u32) -> Self {
        self.settings.max_requests = Some(max_requests);
        self
    }

    /// Sets the maximum time a single PHP request may take, including time
    /// waiting for a worker (default: 30 seconds, or `[serve] request_timeout`).
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.settings.limits.request_timeout = Some(timeout);
        self
    }

    /// Chooses how PHP worker processes are started ([`ProcessModel::Fork`] on
    /// macOS/Linux for shared OPcache, or [`ProcessModel::Exec`]).
    pub fn process_model(mut self, process_model: ProcessModel) -> Self {
        self.settings.process_model = process_model;
        self
    }

    /// Enables the PHP function call tracer on only `count` workers so the rest
    /// pay zero tracing overhead (~2 ns/call on traced workers).
    ///
    /// Requires a trace selection ([`App::trace`] or `[serve.trace]` in
    /// `ripht.toml`) and `1 <= count <= workers`.
    pub fn traced_workers(mut self, count: u32) -> Self {
        self.settings.traced_workers = Some(count);
        self
    }

    /// Selects which requests traced workers record (default: every request a
    /// traced worker handles).
    ///
    /// Sampled requests arriving while all traced workers are busy run untraced
    /// instead of waiting and increment `trace_demoted` on the pool snapshot.
    pub fn trace_sample(mut self, sample: TraceSample) -> Self {
        self.settings.trace_sample = Some(sample);
        self
    }

    /// Enables persistent, non-blocking Server-Sent Events (SSE) held by the
    /// server after PHP exits, within `limits`.
    ///
    /// Works identically to [`AppServer::held_streams`]; publish from Rust with
    /// [`PhpPool::streams`] or from PHP with `Ripht\Stream\Native\publish`.
    pub fn held_streams(mut self, limits: HeldStreams) -> Self {
        self.settings.held_streams = Some(limits);
        self
    }

    /// Starts the PHP worker pool without binding a TCP listener.
    ///
    /// Call [`crate::worker::dispatch_with`] in synchronous `main` before
    /// creating the Tokio runtime. Attach the returned pool to your router with
    /// `pool.service().fallback_for(router)` and drain via `pool.control()` +
    /// `pool.wait().await`.
    ///
    /// # Errors
    ///
    /// Returns an error if pool settings, extensions, or worker startup fail,
    /// or if called from an undispatched worker process.
    pub async fn start(self) -> Result<PhpPool> {
        ensure_linked_parent()?;
        let pool = self.settings.pool(&self.app)?;
        let startup_timeout = pool.startup_timeout();
        let trace_patterns = trace_patterns(&self.app)?;
        Ok(
            linked_builder(&self.app, pool, trace_patterns, &self.settings)?
                .start_pool()
                .await
                .map_err(|error| linked_start_error(error, startup_timeout))?,
        )
    }
}

/// A server whose workers are ready.
struct Started {
    server: RunningServer,
    /// Whether a signal asked for new workers meanwhile.
    reload: bool,
}

fn log_stopping(signal: StopSignal) {
    tracing::info!(
        target: "ripht::server",
        event = "server.stopping",
        signal = ?signal,
        "stopping on {signal:?}"
    );
}

/// Replaces every worker one at a time in a task of its own, so the caller
/// keeps handling signals, and logs how the roll ended.
fn roll_in_background(control: &super::HostControl) {
    let control = control.clone();
    tokio::spawn(async move {
        match control.roll_workers(RollRequest::default()).await {
            Ok(outcome) => tracing::info!(
                target: "ripht::server",
                event = "server.workers_rolled",
                replaced = outcome.replaced(),
                duration_ms = u64::try_from(outcome.elapsed().as_millis()).unwrap_or(u64::MAX),
                "replaced {} PHP workers",
                outcome.replaced()
            ),
            Err(error) => tracing::warn!(
                target: "ripht::server",
                event = "server.roll_failed",
                error = %error,
                "PHP workers were not replaced: {error}"
            ),
        }
    });
}

fn ensure_linked_parent() -> Result<()> {
    if is_linked_worker() || is_php_child() {
        let message = "Call ripht::worker::dispatch_with(&app) (or dispatch() for an app \
            without functions, classes, transforms or extensions) in main before starting Tokio.";
        return Err(ServeError::without_source(ServeErrorKind::WorkerNotReady, message).into());
    }
    ensure_parent()
}

fn trace_patterns(app: &App) -> Result<Option<TracePatterns>> {
    Ok(match &app.trace {
        Some(patterns) => {
            patterns.ensure_valid()?;
            Some(
                TracePatterns::from_lists(
                    patterns.includes().to_vec(),
                    patterns.excludes().to_vec(),
                )
                .capture_types(patterns.captures_types()),
            )
        }
        None => app
            .config
            .as_ref()
            .and_then(super::configured_trace_patterns),
    })
}

/// The server's own environment, for workers of an app without `App::env_vars`.
fn process_env_vars() -> Result<EnvVars> {
    // Windows keeps the directory of each drive in a variable named like `=C:`.
    let vars = std::env::vars_os().filter(|(key, _)| !key.as_encoded_bytes().contains(&b'='));

    Ok(EnvVars::builder().values("the server", vars).build()?)
}

type LinkedBuilder =
    ripht_host::ServerBuilder<LinkedWorkerInit, fn() -> StandardPhpAdapter, StandardPhpAdapter>;

fn linked_builder(
    app: &App,
    pool: PoolConfig,
    trace_patterns: Option<TracePatterns>,
    settings: &PoolSettings,
) -> Result<LinkedBuilder> {
    let config = project_resolver_config(app.config.as_ref(), app.web())?;
    let root = app.project().root().declared();
    let resolver = ServeResolver::new(root, &config).map_err(ServeError::resolver)?;
    let env_vars = app.env_vars.as_ref().map(|env_vars| {
        env_vars
            .entries()
            .map(|entry| {
                (
                    entry.key().as_os_str().to_owned(),
                    entry.value().as_os_str().to_owned(),
                )
            })
            .collect()
    });
    let init = LinkedWorkerInit {
        root: root.to_owned(),
        environment: env_vars,
        php_ini: php_ini::entries(app.config.as_ref(), &app.php_ini),
    };
    let registered = match &app.extensions {
        Some(extensions) => Some(extensions.build().map_err(ServeError::extension_build)?),
        None => None,
    };
    #[cfg(feature = "native")]
    let registered = match settings.held_streams {
        Some(_) => Some(with_held_streams(registered).map_err(ServeError::extension_build)?),
        None => registered,
    };
    #[cfg(feature = "native")]
    if let Some(registered) = &registered
        && let Some((function, extension)) = app.functions.iter().find_map(|function| {
            registered
                .php_function_owner(function.name())
                .map(|extension| (function, extension))
        })
    {
        return Err(crate::PhpNativeError::ExtensionDuplicate {
            function: function.name().to_owned(),
            extension: extension.to_string(),
        }
        .into());
    }
    let fingerprint = linked_registration(Some(app), registered.as_ref())?.fingerprint;
    let count = super::worker_count(pool.workers())?;
    let commands = match settings.traced_workers {
        None => vec![linked_command(trace_patterns.is_some(), &fingerprint)?; count],
        Some(traced) => {
            let traced = traced_worker_count(traced, count, trace_patterns.is_some())?;
            let mut commands = vec![linked_command(false, &fingerprint)?; count - traced];
            commands.extend(vec![linked_command(true, &fingerprint)?; traced]);
            commands
        }
    };
    #[cfg(windows)]
    let commands = super::one_server(commands);
    #[cfg(feature = "native")]
    let commands = match settings.held_streams {
        Some(_) => commands
            .into_iter()
            .map(|command| command.env(HELD_STREAMS_WORKER_ENV, "1"))
            .collect(),
        None => commands,
    };
    let mut router = limit_bodies(configured_router(app.config.as_ref()), &settings.limits);
    if let Some(limits) = settings.held_streams {
        router = router.held_streams(limits);
    }
    if let Some(proxies) = settings.trusted_proxies.clone() {
        router = router.trusted_proxies(proxies);
    }
    let mut server: LinkedBuilder = ripht_host::ServerBuilder::unbound(
        pool,
        commands,
        init,
        resolver,
        StandardPhpAdapter::default,
        router,
    );
    if let Some(sample) = settings.trace_sample.clone() {
        if trace_patterns.is_none() {
            return Err(missing_trace_patterns("trace_sample"));
        }
        server = server.trace_sample(sample);
    }
    if let Some(selection) = trace_patterns {
        server = server.trace_patterns(selection);
    }
    if let Some(registered) = &registered {
        for mount in registered.host_mounts() {
            server = server.mount(mount);
        }
        server = server.host_calls(crate::extension::host_call::host_calls(registered));
    }
    Ok(server)
}

impl PoolSettings {
    fn pool(&self, app: &App) -> Result<PoolConfig> {
        let workers = self
            .workers
            .or_else(|| app.config.as_ref().map(|config| config.workers().get()))
            .unwrap_or(1);
        let mut builder = PoolConfig::builder(WorkerCount::Fixed(nonzero("workers", workers)?))
            .process_model(self.process_model);
        if let Some(queue) = self.queue {
            builder = builder.queue(nonzero("queue", queue)?);
        }
        if let Some(max_requests) = self.max_requests {
            builder = builder.max_requests(nonzero("max_requests", max_requests)?);
        }
        let configured = app
            .config
            .as_ref()
            .and_then(|config| config.limits().request_timeout);
        if let Some(timeout) = self.limits.request_timeout.or(configured) {
            builder = builder.request_timeout(timeout);
        }
        builder.build().map_err(|error| {
            ServeError::with_source(ServeErrorKind::Pool, error.to_string(), error).into()
        })
    }
}

/// How many of `workers` start traced, checked against the pool and the
/// app's trace selection.
fn traced_worker_count(traced: u32, workers: usize, selected: bool) -> Result<usize> {
    if !selected {
        return Err(missing_trace_patterns("traced_workers"));
    }
    match usize::try_from(traced) {
        Ok(traced) if (1..=workers).contains(&traced) => Ok(traced),
        _ => Err(ServeError::without_source(
            ServeErrorKind::Pool,
            format!("traced_workers must be from 1 to the worker count ({workers}), not {traced}"),
        )
        .into()),
    }
}

fn missing_trace_patterns(setting: &str) -> crate::Error {
    ServeError::without_source(
        ServeErrorKind::Pool,
        format!(
            "{setting} needs a trace selection: call App::trace, or set [serve.trace] in ripht.toml"
        ),
    )
    .into()
}

fn nonzero(name: &str, value: u32) -> Result<super::NonZeroU32> {
    super::NonZeroU32::new(value).ok_or_else(|| {
        ServeError::without_source(ServeErrorKind::Pool, format!("{name} must be at least one"))
            .into()
    })
}

fn ensure_parent() -> Result<()> {
    if super::is_worker_process() {
        return Err(ServeError::without_source(
            ServeErrorKind::WorkerDispatch,
            "Call ripht::advanced::serve::run_application_worker for this PHP build's worker.",
        )
        .into());
    }
    Ok(())
}

fn ensure_clean_shutdown(outcome: crate::ShutdownOutcome) -> Result<()> {
    if outcome.abandoned_request_ids.is_empty() {
        return Ok(());
    }
    Err(ServeError::without_source(
        ServeErrorKind::RequestsAbandoned,
        format!(
            "{} PHP requests could not finish during shutdown.",
            outcome.abandoned_request_ids.len()
        ),
    )
    .into())
}

#[derive(Clone, Serialize, Deserialize)]
struct LinkedWorkerInit {
    root: PathBuf,
    environment: Option<Vec<(OsString, OsString)>>,
    php_ini: Vec<PhpIniEntry>,
}

/// The engine configuration of `app` when this process is a linked worker that
/// has not dispatched yet.
pub(crate) fn undispatched_worker_config(
    app: &App,
    php_ini: &[PhpIniEntry],
) -> Result<Option<ripht_php_sapi::SapiConfig>> {
    if !is_linked_worker() {
        return Ok(None);
    }
    let settings = super::WorkerSettings::from_env()?;
    Ok(Some(linked_worker_config(Some(app), &settings, php_ini)))
}

/// The engine configuration a linked worker of `app` starts with.
fn linked_worker_config(
    app: Option<&App>,
    settings: &super::WorkerSettings,
    php_ini: &[PhpIniEntry],
) -> ripht_php_sapi::SapiConfig {
    let config = super::worker_closing_entries(
        php_ini::apply(
            super::serving_sapi_config()
                .function_tracing(settings.function_tracing)
                .server_environment(true),
            php_ini,
        ),
        settings,
    );
    match app {
        Some(app) => app.with_transforms(config),
        None => config,
    }
}

impl LinkedWorkerInit {
    fn apply(self) -> std::result::Result<(), ApplicationWorkerBootstrapError> {
        std::env::set_current_dir(ripht_php_sapi::php_path(&self.root))?;
        let Some(environment) = self.environment else {
            return Ok(());
        };
        if environment.iter().any(|(key, value)| {
            let key = key.as_encoded_bytes();
            key.is_empty()
                || key.contains(&b'=')
                || key.contains(&0)
                || value.as_encoded_bytes().contains(&0)
        }) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid PHP worker environment",
            )
            .into());
        }
        crate::process_env::while_single_threaded(|| {
            let previous: Vec<_> = std::env::vars_os().map(|(key, _)| key).collect();
            for key in previous {
                // PHP's curl extension fails to start without `SystemRoot`.
                #[cfg(windows)]
                if key.eq_ignore_ascii_case("SystemRoot") {
                    continue;
                }
                // SAFETY: the worker bootstrap is single-threaded.
                unsafe { std::env::remove_var(key) };
            }
            for (key, value) in environment {
                if is_reserved_env(&key) {
                    continue;
                }
                // SAFETY: the worker bootstrap is single-threaded.
                unsafe { std::env::set_var(key, value) };
            }
        })
        .map_err(ApplicationWorkerBootstrapError::WorkerEnvironment)
    }
}

fn linked_runtime()
-> std::result::Result<WorkerRuntimeIdentity, ripht_host::WorkerRuntimeIdentityError> {
    let version = ripht_php_sapi::PHP_VERSION;
    WorkerRuntimeIdentity::try_new(format!("linked-php:{version}"), version, Vec::new())
}

fn linked_command(function_tracing: bool, fingerprint: &str) -> Result<WorkerCommand> {
    #[cfg(target_os = "linux")]
    let executable = PathBuf::from("/proc/self/exe");
    #[cfg(not(target_os = "linux"))]
    let executable = std::env::current_exe().map_err(ServeError::io)?;
    let runtime = linked_runtime()
        .map_err(|error| ServeError::with_source(ServeErrorKind::Host, error.to_string(), error))?;
    let command = WorkerCommand::new(executable).map_err(ServeError::host_runtime)?;
    #[cfg(target_os = "macos")]
    let command = command.pin_executable().map_err(ServeError::host_runtime)?;
    let mut command = command
        .current_dir(std::env::current_dir().map_err(ServeError::io)?)
        .replace_envs(std::env::vars_os().filter(|(key, _)| !is_reserved_env(key)))
        .env(ripht_php_worker::WORKER_ENV, ripht_php_worker::WORKER_TOKEN)
        .env(LINKED_WORKER_ENV, "1")
        .env(APP_SERVER_WORKER_ENV, "1")
        .function_tracing(function_tracing)
        .runtime_identity(runtime)
        .extension_fingerprint(fingerprint);
    let mut args = std::env::args_os();
    #[cfg(unix)]
    if let Some(arg0) = args.next() {
        command = command.arg0(arg0);
    }
    // A Windows process's program name is its executable path.
    #[cfg(windows)]
    args.next();
    for arg in args {
        command = command.arg(arg);
    }
    Ok(command)
}

/// Whether Ripht started this process, as a PHP worker or as a PHP child.
///
/// Both run this program's `main` again. Ask before `main` reads the program's
/// own arguments, and when the answer is `true`, call [`dispatch_with`] and
/// nothing else. The worker program of a separate PHP build calls
/// [`run_application_worker`](super::run_application_worker) there.
#[must_use]
pub fn is_worker_or_child() -> bool {
    super::is_worker_process() || is_php_child()
}

fn is_linked_worker() -> bool {
    super::is_worker_process()
        && std::env::var_os(LINKED_WORKER_ENV).is_some_and(|value| value == "1")
}

/// Runs this process as a linked PHP worker when spawned by [`AppServer`] or
/// [`AppPool`], for apps with no custom Rust functions, classes, transforms, or
/// extensions.
///
/// Call this at the top of synchronous `main`, before spawning any threads or
/// starting Tokio. Returns `Ok(true)` in a worker after it has finished serving
/// requests (so `main` should return immediately), and `Ok(false)` in the
/// parent server process.
///
/// Files and sockets opened before this call stay open in the worker. Forked
/// workers share them with each other.
///
/// If your app registers `App::function`, `App::class`, `App::transform`,
/// [`App::extensions`], or `App::children`, use [`dispatch_with`] instead so
/// workers register the exact same set as the server.
///
/// # Errors
///
/// Returns an error if worker startup fails or another thread was already
/// spawned before this call.
pub fn dispatch() -> Result<bool> {
    dispatch_linked(None)
}

/// Runs this process as a linked PHP worker when spawned by [`AppServer`] or
/// [`AppPool`], registering the Rust functions, classes, transforms, extensions,
/// and child boot settings configured on `app`.
///
/// Call this at the top of synchronous `main`, before spawning any threads,
/// binding listeners, or starting Tokio. Returns `Ok(true)` in a worker after
/// it has finished serving (return immediately from `main`), and `Ok(false)` in
/// the parent process.
///
/// Because workers re-execute `main`, anything before this call runs in workers
/// too: keep it cheap and write logs to stderr (stdout carries worker protocol
/// frames). Files and sockets opened before this call stay open in the worker,
/// and forked workers share them with each other.
///
/// Launch programs that must run before this call from the main thread: on Linux,
/// one launched from another thread keeps a thread running until it exits, and
/// the worker then refuses to start.
///
/// A request sent before this call runs in every worker too and starts its PHP,
/// with the settings the worker serves with. That PHP has read its `php.ini`
/// before [`App::env_vars`] can set `PHPRC`. A worker cannot start when the
/// program used PHP without the app before this call, as `ripht::run` does.
///
/// # Errors
///
/// Returns an error if extension building, PHP engine startup, or worker
/// execution fails, or if another thread already exists when removing worker
/// environment markers.
pub fn dispatch_with(app: &App) -> Result<bool> {
    dispatch_linked(Some(app))
}

fn dispatch_linked(app: Option<&App>) -> Result<bool> {
    #[cfg(feature = "native")]
    if is_php_child() {
        let app = app.filter(|app| app.children.is_some()).ok_or_else(|| {
            ServeError::without_source(
                ServeErrorKind::WorkerDispatch,
                "linked children require dispatch_with and App::children",
            )
        })?;
        let registered = app
            .extensions
            .as_ref()
            .ok_or_else(|| {
                ServeError::without_source(
                    ServeErrorKind::Application,
                    "App::children requires RuntimeFloorExtension",
                )
            })?
            .build()
            .map_err(ApplicationWorkerError::configure)?;
        let functions = crate::php_function::register_all(&app.functions)
            .map_err(ApplicationWorkerError::configure)?;
        let classes = crate::php_function::register_classes(&app.classes)
            .map_err(ApplicationWorkerError::configure)?;
        crate::extension::floor::EngineProcess::enter_child(
            registered,
            app.with_transforms(ripht_php_sapi::SapiConfig::new()),
            functions,
            classes,
        );
    }
    if !is_linked_worker() {
        return Ok(false);
    }
    let settings = take_worker_markers()?;
    #[cfg(feature = "native")]
    let held_streams = std::env::var_os(HELD_STREAMS_WORKER_ENV).is_some_and(|value| value == "1");
    crate::process_env::remove_while_single_threaded(&[LINKED_WORKER_ENV, HELD_STREAMS_WORKER_ENV])
        .map_err(ApplicationWorkerError::environment)?;
    let registered = match app.and_then(|app| app.extensions.as_ref()) {
        Some(extensions) => Some(
            extensions
                .build()
                .map_err(ApplicationWorkerError::configure)?,
        ),
        None => None,
    };
    #[cfg(feature = "native")]
    let registered = match held_streams {
        true => Some(with_held_streams(registered).map_err(ApplicationWorkerError::configure)?),
        false => registered,
    };

    let registration = linked_registration(app, registered.as_ref())?;
    #[cfg(feature = "native")]
    if let Some(registered) = registered
        && !registered.linked_natives().is_empty()
    {
        return extension_worker(app, registered, settings, registration, held_streams)
            .map(|()| true);
    }
    let worker = PhpWorker::new(move |mut init: LinkedWorkerInit| {
        let php_ini = std::mem::take(&mut init.php_ini);
        init.apply()?;
        let config = linked_worker_config(app, &settings, &php_ini);
        crate::app::configure_linked_worker(app, &php_ini, config)?;
        let started = ripht_php_sapi::Engine::start();
        php_ini::check(&php_ini, &started)?;
        started?;
        Ok::<_, ApplicationWorkerBootstrapError>(WorkerEngine::new(linked_runtime()?))
    });
    let worker = worker
        .drain_on_signal(true)
        .extension_fingerprint(registration.fingerprint);
    worker.serve().map_err(ApplicationWorkerError::worker)?;
    Ok(true)
}

/// A linked worker whose extensions run in it: the runtime floor, duplex
/// endpoints, offload jobs or extension native functions.
#[cfg(feature = "native")]
fn extension_worker(
    app: Option<&App>,
    registered: crate::extension::RegisteredExtensions,
    settings: super::WorkerSettings,
    registration: LinkedRegistration,
    held_streams: bool,
) -> Result<()> {
    let process = crate::extension::floor::EngineProcess::enter_parent(registered)
        .map_err(ApplicationWorkerError::configure)?;
    let functions = app.map_or(&[][..], |app| &app.functions);
    let typed =
        crate::php_function::register_all(functions).map_err(ApplicationWorkerError::configure)?;
    let classes = crate::php_function::register_classes(app.map_or(&[][..], |app| &app.classes))
        .map_err(ApplicationWorkerError::configure)?;
    if let Some(boot) = registration.children {
        process
            .child_boot(boot)
            .map_err(ApplicationWorkerError::configure)?;
    }
    let engine = &process;
    let worker = PhpWorker::new(move |mut init: LinkedWorkerInit| {
        // `publish` is a PHP function, and PHP takes none after it started.
        if held_streams && crate::app::has_configured_php() {
            return Err(ApplicationWorkerBootstrapError::HeldStreamsAfterRequest);
        }
        let php_ini = std::mem::take(&mut init.php_ini);
        init.apply()?;
        let started = engine.start_with(
            linked_worker_config(app, &settings, &php_ini),
            typed,
            classes,
        );
        php_ini::check(&php_ini, &started)?;
        match started {
            Err(crate::extension::floor::EngineProcessError::Engine(
                ripht_php_sapi::SapiError::AlreadyConfigured
                | ripht_php_sapi::SapiError::AlreadyInitialized,
            )) => return Err(ApplicationWorkerBootstrapError::PhpStartedBeforeServing),
            started => started?,
        }
        Ok::<_, ApplicationWorkerBootstrapError>(WorkerEngine::new(linked_runtime()?))
    })
    .drain_on_signal(true)
    .extension_fingerprint(registration.fingerprint);
    // Windows has no capability runtime.
    #[cfg(unix)]
    let worker = worker.request_scope(process.capability_scopes());
    let worker = match process.floor() {
        Some(floor) => worker
            .on_ready(floor.worker_ready())
            .after_request(floor.request_reset()),
        None => worker,
    };
    worker.serve().map_err(ApplicationWorkerError::worker)?;
    Ok(())
}

/// The app's extensions with the built-in one that registers
/// `Ripht\Stream\Native\publish`.
#[cfg(feature = "native")]
fn with_held_streams(
    registered: Option<crate::extension::RegisteredExtensions>,
) -> std::result::Result<crate::extension::RegisteredExtensions, crate::extension::ExtensionError> {
    registered
        .unwrap_or_default()
        .with_builtin(crate::extension::held_streams::HeldStreamsExtension)
}

/// The caller-facing error for a linked server that failed to start. Its workers
/// had `startup_timeout` to be ready.
fn linked_start_error(error: ripht_host::ServeError, startup_timeout: Duration) -> ServeError {
    if let ripht_host::ServeError::Runtime(ripht_host::RuntimeError::ExtensionMismatch { .. }) =
        &error
    {
        return ServeError::with_source(
            ServeErrorKind::Host,
            format!(
                "{error}. Register the same App::function, App::class, App::extensions and App::children, and the same App::transform calls in the same order, in every process before run() or dispatch_with(&app)."
            ),
            error,
        );
    }
    if let ripht_host::ServeError::Runtime(ripht_host::RuntimeError::WorkerStartupFailed(_)) =
        &error
    {
        return ServeError::with_source(ServeErrorKind::WorkerNotReady, error.to_string(), error);
    }
    if let ripht_host::ServeError::Runtime(ripht_host::RuntimeError::StartupTimeout) = &error {
        return ServeError::worker_startup_timeout(error, startup_timeout);
    }
    let cleanup_failed = matches!(
        &error,
        ripht_host::ServeError::Cleanup { .. }
            | ripht_host::ServeError::Runtime(ripht_host::RuntimeError::Cleanup { .. })
    );
    if !cleanup_failed && observed_protocol_failure(&error) {
        return ServeError::with_source(
            ServeErrorKind::WorkerNotReady,
            format!(
                "PHP worker was not ready: {error}. It exited or wrote to stdout before its handshake: check its stderr for details."
            ),
            error,
        );
    }
    ServeError::host(error)
}

/// A linked worker boots the child program it announces to the host.
struct LinkedRegistration {
    fingerprint: String,
    #[cfg(feature = "native")]
    children: Option<crate::extension::floor::ChildBoot>,
}

fn linked_registration(
    app: Option<&App>,
    registered: Option<&crate::extension::RegisteredExtensions>,
) -> Result<LinkedRegistration> {
    let mut parts = Vec::new();
    #[cfg(feature = "native")]
    let children = if let Some(app) = app {
        parts.push(crate::php_function::fingerprint(
            &app.functions,
            &app.classes,
        ));
        if let Some(boot) = &app.children {
            if !registered.is_some_and(|set| set.has_floor()) {
                return Err(ServeError::without_source(
                    ServeErrorKind::Application,
                    "App::children requires RuntimeFloorExtension",
                )
                .into());
            }
            let mut boot = boot.clone().resolve(app.root(), true).map_err(|error| {
                ServeError::with_source(ServeErrorKind::Application, error.to_string(), error)
            })?;
            if app.embedded {
                boot.embedded_cache = app.root().parent().map(Into::into);
            }
            parts.push(boot.fingerprint(app.root()));
            Some(boot)
        } else {
            None
        }
    } else {
        None
    };
    #[cfg(feature = "transform")]
    if let Some(app) = app {
        parts.push(crate::transform::fingerprint(&app.transforms));
    }
    #[cfg(not(any(feature = "native", feature = "transform")))]
    let _ = app;
    if let Some(registered) = registered {
        parts.push(crate::extension::fingerprint::worker_fingerprint(
            registered,
        ));
    }
    parts.retain(|part| !part.is_empty());
    Ok(LinkedRegistration {
        fingerprint: parts.join("|"),
        #[cfg(feature = "native")]
        children,
    })
}

#[cfg(test)]
mod start_error_tests {
    use ripht_host::RuntimeError;

    use super::*;

    const LIMIT: Duration = Duration::from_millis(1500);

    fn start_error(error: RuntimeError) -> ServeError {
        linked_start_error(ripht_host::ServeError::Runtime(error), LIMIT)
    }

    fn mismatch() -> RuntimeError {
        RuntimeError::ExtensionMismatch {
            expected: "echo@1.0.0;jobs@1.0.0".to_owned(),
            actual: "echo@1.0.0".to_owned(),
        }
    }

    #[test]
    fn a_mismatch_with_failed_cleanup_stays_a_cleanup_error() {
        let error = start_error(RuntimeError::Cleanup {
            operation: Box::new(mismatch()),
            cleanup: Box::new(RuntimeError::UnexpectedEof),
        });
        assert_eq!(error.kind(), ServeErrorKind::WorkerCleanup);
    }

    #[test]
    fn a_worker_that_misses_the_startup_limit_is_told_apart() {
        let build_error = ServeError::php_build_host(
            ripht_host::ServeError::Runtime(RuntimeError::StartupTimeout),
            LIMIT,
        );

        for error in [start_error(RuntimeError::StartupTimeout), build_error] {
            assert_eq!(error.kind(), ServeErrorKind::WorkerNotReady);
            assert!(
                error
                    .to_string()
                    .starts_with("A PHP worker was not ready within 1.5s. "),
                "{error}"
            );
        }
    }

    #[test]
    fn a_worker_gone_before_its_init_frame_is_not_ready() {
        let error = start_error(RuntimeError::Io(std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        )));
        assert_eq!(error.kind(), ServeErrorKind::WorkerNotReady);
        assert!(error.to_string().contains("broken pipe"), "{error}");
    }

    #[test]
    fn a_worker_exit_with_failed_cleanup_stays_a_cleanup_error() {
        let error = start_error(RuntimeError::Cleanup {
            operation: Box::new(RuntimeError::UnexpectedEof),
            cleanup: Box::new(RuntimeError::UnexpectedEof),
        });
        assert_eq!(error.kind(), ServeErrorKind::WorkerCleanup);
        assert!(error.to_string().contains("cleanup"), "{error}");
    }

    #[cfg(feature = "native")]
    #[test]
    fn children_that_cannot_start_fail_with_the_reason_s_error() {
        use crate::extension::floor::{ChildBoot, EngineProcessError, RuntimeFloorExtension};

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("composer.json"), "{}").unwrap();
        let app = App::discover(root.path())
            .unwrap()
            .children(ChildBoot::new("vendor/autoload.php", "Mail::send"));
        let registered = crate::extension::ExtensionSet::new()
            .add(RuntimeFloorExtension)
            .build()
            .unwrap();

        let error = linked_registration(Some(&app), Some(&registered))
            .err()
            .expect("the autoload file is missing");

        let crate::Error::Serve(error) = error else {
            panic!("{error}");
        };
        let source = error.get_ref().expect("the child boot's error");
        assert!(source.is::<EngineProcessError>(), "{source:?}");
    }
}

/// Rolling workers when watched files change.
#[cfg(feature = "watch")]
mod reload {
    #[cfg(target_os = "macos")]
    use std::collections::BTreeMap;
    use std::collections::BTreeSet;
    #[cfg(target_os = "macos")]
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc as std_mpsc;
    #[cfg(target_os = "macos")]
    use std::time::SystemTime;
    use std::time::{Duration, Instant};

    use ripht_host::watch::{
        Batcher, ChangeKind, Error, FilesystemEvent, FilesystemEventKind, FilesystemWatcher, Mode,
    };
    use tokio::sync::mpsc;

    use super::super::{HostControl, ServeError, ServeErrorKind, WorkerCount};
    use crate::{Result, RollRequest};

    const QUIET_WINDOW: Duration = Duration::from_millis(150);
    const LONGEST_BATCH: Duration = Duration::from_secs(1);

    type Event = std::result::Result<FilesystemEvent, Error>;

    /// A watcher registered on every path, waiting for the server it rolls.
    pub(super) struct Watch {
        running: Option<Running>,
    }

    struct Running {
        changes: Changes,
        events: mpsc::UnboundedReceiver<Event>,
        /// Dropping it ends the thread that owns the watcher.
        watcher: std_mpsc::Sender<()>,
        request: RollRequest,
    }

    impl Watch {
        /// Registers `paths` before any worker starts, so a missing directory
        /// fails startup.
        pub(super) fn start(
            paths: Vec<PathBuf>,
            root: &Path,
            workers: WorkerCount,
        ) -> Result<Self> {
            if paths.is_empty() {
                return Ok(Self { running: None });
            }
            // The watcher's events and errors name these paths to the user.
            let paths: Vec<PathBuf> = paths
                .into_iter()
                .map(|path| ripht_php_sapi::php_path(&root.join(path)).into_owned())
                .collect();
            let changes = Changes::new(&paths);
            let (events_tx, events) = mpsc::unbounded_channel();
            let (watcher, stop) = std_mpsc::channel();
            let (registered_tx, registered) = std_mpsc::channel();
            std::thread::Builder::new()
                .name("ripht-reload-watch".to_owned())
                .spawn(move || own_watcher(paths, events_tx, &registered_tx, &stop))
                .map_err(ServeError::io)?;
            registered
                .recv()
                .map_err(|_| {
                    ServeError::without_source(
                        ServeErrorKind::Watch,
                        "the file watcher stopped before it started",
                    )
                })?
                .map_err(|error| {
                    ServeError::with_source(ServeErrorKind::Watch, error.to_string(), error)
                })?;
            let request = match workers {
                WorkerCount::Fixed(workers) => RollRequest::default().max_unavailable(workers),
                _ => RollRequest::default(),
            };

            Ok(Self {
                running: Some(Running {
                    changes,
                    events,
                    watcher,
                    request,
                }),
            })
        }

        /// Rolls the server's workers after each batch of changes until it
        /// stops.
        pub(super) fn roll_on_change(self, control: HostControl) {
            if let Some(running) = self.running {
                tokio::spawn(running.roll_on_change(control));
            }
        }
    }

    impl Running {
        async fn roll_on_change(mut self, control: HostControl) {
            let mut changes = self.changes;
            let mut starts = Starts::new();
            let stopped = control.wait();
            tokio::pin!(stopped);

            loop {
                let due = changes.batcher.next_deadline().or(starts.quiet_at);
                tokio::select! {
                    _ = &mut stopped => break,
                    event = self.events.recv() => match event {
                        Some(Ok(event)) => changes.record(event),
                        Some(Err(error)) => tracing::warn!(
                            target: "ripht::server",
                            event = "server.reload_watch_failed",
                            error = %error,
                            "the file watcher reported an error: {error}"
                        ),
                        None => break,
                    },
                    () = sleep_until(due), if due.is_some() => {
                        if !changes.batcher.is_empty() && !changes.finish(&mut starts) {
                            continue;
                        }
                        let began = Instant::now();
                        if let Err(error) = control.roll_workers(self.request).await {
                            tracing::warn!(
                                target: "ripht::server",
                                event = "server.roll_failed",
                                error = %error,
                                "PHP workers were not replaced: {error}"
                            );
                        }
                        starts.end(began);
                    }
                }
            }
            drop(self.watcher);
        }
    }

    /// One batch of changed files.
    struct Changes {
        batcher: Batcher,
        began: Instant,
        created: BTreeSet<PathBuf>,
        #[cfg(target_os = "macos")]
        registered: SystemTime,
        #[cfg(target_os = "macos")]
        roots: BTreeMap<PathBuf, (u64, u64)>,
    }

    impl Changes {
        fn new(watched: &[PathBuf]) -> Self {
            #[cfg(not(target_os = "macos"))]
            let _ = watched;
            #[cfg(target_os = "macos")]
            let roots = {
                let mut roots = BTreeMap::new();
                for path in watched {
                    if let Ok(metadata) = path.symlink_metadata()
                        && metadata.is_dir()
                    {
                        roots.insert(path.clone(), (metadata.dev(), metadata.ino()));
                    }
                }
                roots
            };
            Self {
                batcher: Batcher::with_windows(QUIET_WINDOW, LONGEST_BATCH),
                began: Instant::now(),
                created: BTreeSet::new(),
                #[cfg(target_os = "macos")]
                registered: SystemTime::now(),
                #[cfg(target_os = "macos")]
                roots,
            }
        }

        // FSEvents can report an existing directory's creation after its children change.
        #[cfg(target_os = "macos")]
        fn predates_watch(&self, path: &Path, created: bool) -> bool {
            let Ok(metadata) = path.symlink_metadata() else {
                return false;
            };
            if metadata.is_dir() {
                return created && self.roots.get(path) == Some(&(metadata.dev(), metadata.ino()));
            }
            changed_before(&metadata, self.registered)
        }

        fn record(&mut self, event: FilesystemEvent) {
            // Linux reports every open, including a request reading a watched file.
            if event.kind == FilesystemEventKind::Accessed && !event.needs_rescan {
                return;
            }
            let now = Instant::now();
            if self.batcher.is_empty() {
                self.began = now;
            }
            if event.needs_rescan {
                self.batcher.request_rescan(now);
                return;
            }
            if event.kind == FilesystemEventKind::Created {
                self.created.extend(event.paths.iter().cloned());
            }
            for path in event.paths {
                // FSEvents can pair a creation from before registration with a new deletion.
                #[cfg(target_os = "macos")]
                if event.kind == FilesystemEventKind::Deleted {
                    self.created.remove(&path);
                }
                self.batcher.record(path, ChangeKind::Changed, now);
            }
        }

        /// Whether the finished batch requires a worker reload.
        fn finish(&mut self, starts: &mut Starts) -> bool {
            let batch = self.batcher.finish();
            let created = std::mem::take(&mut self.created);
            // A lost edit can leave its directory's timestamps unchanged.
            if batch.needs_rescan {
                return true;
            }
            // A temporary file's rename can arrive in a later batch than its creation.
            let mut files = BTreeSet::new();
            for change in batch.changes {
                let path = change.path;
                let was_created = created.contains(&path);
                #[cfg(target_os = "macos")]
                if self.predates_watch(&path, was_created) {
                    continue;
                }
                if was_created && !path.exists() {
                    self.created.insert(path);
                } else {
                    files.insert(path);
                }
            }
            starts.need_reload(self.began, files)
        }
    }

    #[cfg(target_os = "macos")]
    fn changed_before(metadata: &std::fs::Metadata, before: SystemTime) -> bool {
        let changed = Duration::new(metadata.ctime() as u64, metadata.ctime_nsec() as u32);
        before
            .duration_since(SystemTime::UNIX_EPOCH)
            .is_ok_and(|time| changed <= time)
    }

    /// What changed while the workers started: a file someone saved, which they
    /// may have read too early, or one that every start writes. Reloading for the
    /// second kind would never end.
    struct Starts {
        ended: Instant,
        #[cfg(target_os = "macos")]
        ready_at: SystemTime,
        took: Duration,
        /// The files that changed during the last start.
        changed: BTreeSet<PathBuf>,
        /// The files that changed during the start before it.
        changed_before: BTreeSet<PathBuf>,
        /// The files that changed during two starts in a row. The start after
        /// `quiet_at` tells the kinds apart: it changes what every start writes.
        recurring: BTreeSet<PathBuf>,
        quiet_at: Option<Instant>,
    }

    impl Starts {
        fn new() -> Self {
            Self {
                ended: Instant::now(),
                #[cfg(target_os = "macos")]
                ready_at: SystemTime::now(),
                took: Duration::ZERO,
                changed: BTreeSet::new(),
                changed_before: BTreeSet::new(),
                recurring: BTreeSet::new(),
                quiet_at: None,
            }
        }

        fn end(&mut self, began: Instant) {
            self.ended = Instant::now();
            #[cfg(target_os = "macos")]
            {
                self.ready_at = SystemTime::now();
            }
            self.took = self.ended - began;
            self.recurring.retain(|file| self.changed.contains(file));
            if self
                .quiet_at
                .take()
                .is_some_and(|quiet_at| began < quiet_at)
            {
                self.recurring.clear();
            }
            self.changed_before = std::mem::take(&mut self.changed);
        }

        #[cfg(target_os = "macos")]
        fn changed_before_ready(&self, path: &Path) -> bool {
            path.symlink_metadata()
                .is_ok_and(|metadata| changed_before(&metadata, self.ready_at))
        }

        /// Whether the workers need another start now for `files`, whose first
        /// change was seen at `began`.
        fn need_reload(&mut self, began: Instant, files: BTreeSet<PathBuf>) -> bool {
            if files.is_empty() {
                return false;
            }
            let during_start = began <= self.ended + QUIET_WINDOW;
            // FSEvents can deliver a write well after the workers are ready.
            #[cfg(target_os = "macos")]
            let during_start =
                during_start || files.iter().all(|file| self.changed_before_ready(file));
            let repeated = during_start && files.is_subset(&self.changed_before);
            let recurring = files.is_subset(&self.recurring);
            let waiting = self.quiet_at.is_some();
            let reported = files.is_subset(&self.changed);
            if during_start {
                self.changed.extend(files.iter().cloned());
            }

            if during_start && recurring && !waiting {
                if !reported {
                    let files = named(&files);
                    tracing::warn!(
                        target: "ripht::server",
                        event = "reload.file_ignored",
                        files,
                        "{files} changed again during reload; skipping further reloads for these paths. Watch source directories only."
                    );
                }
                return false;
            }
            if repeated || (recurring && waiting) {
                self.recurring.extend(files);
                // Saves that hit two starts in a row are less than a start apart.
                self.quiet_at = Some(Instant::now() + self.took.max(LONGEST_BATCH));
                return false;
            }
            true
        }
    }

    /// The first of `files`, and how many more there are.
    fn named(files: &BTreeSet<PathBuf>) -> String {
        const NAMED: usize = 5;

        let mut names: Vec<_> = files
            .iter()
            .take(NAMED)
            .map(|file| file.display().to_string())
            .collect();
        if files.len() > NAMED {
            names.push(format!("{} more", files.len() - NAMED));
        }
        names.join(", ")
    }

    async fn sleep_until(deadline: Option<Instant>) {
        if let Some(deadline) = deadline {
            tokio::time::sleep_until(deadline.into()).await;
        }
    }

    /// Owns the watcher, which may not leave its thread, until `stop` closes.
    fn own_watcher(
        paths: Vec<PathBuf>,
        events: mpsc::UnboundedSender<Event>,
        registered: &std_mpsc::Sender<std::result::Result<(), Error>>,
        stop: &std_mpsc::Receiver<()>,
    ) {
        let watcher = FilesystemWatcher::native(move |event| {
            let _ = events.send(event);
        })
        .and_then(|mut watcher| {
            for path in &paths {
                watcher.watch(path, Mode::Recursive)?;
            }
            Ok(watcher)
        });
        match watcher {
            Ok(watcher) => {
                let _ = registered.send(Ok(()));
                let _ = stop.recv();
                drop(watcher);
            }
            Err(error) => {
                let _ = registered.send(Err(error));
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn files(names: &[&str]) -> BTreeSet<PathBuf> {
            names.iter().map(PathBuf::from).collect()
        }

        fn changed(kind: FilesystemEventKind, path: impl Into<PathBuf>) -> FilesystemEvent {
            FilesystemEvent::new(kind, vec![path.into()])
        }

        #[test]
        fn a_missing_directory_fails_with_the_watcher_s_error() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().canonicalize().unwrap();

            let error = Watch::start(vec!["routes".into()], &root, WorkerCount::Auto)
                .err()
                .expect("nothing to watch");

            let crate::Error::Serve(error) = error else {
                panic!("{error}");
            };
            let source = error.get_ref().expect("the watcher's error");
            assert!(source.is::<ripht_host::watch::Error>(), "{source:?}");
            let named = format!("[{:?}]", ripht_php_sapi::php_path(&root).join("routes"));
            assert!(error.to_string().ends_with(&named), "{error}");
        }

        #[test]
        fn a_read_is_not_a_change_and_a_write_is() {
            let mut changes = Changes::new(&[]);

            changes.record(changed(FilesystemEventKind::Accessed, "web.php"));
            assert!(changes.batcher.is_empty());

            changes.record(changed(FilesystemEventKind::WriteClosed, "web.php"));
            let mut starts = Starts::new();
            assert!(changes.finish(&mut starts));
            assert_eq!(starts.changed, files(&["web.php"]));
        }

        #[test]
        fn a_file_that_came_and_went_is_not_a_change_and_a_deleted_one_is() {
            let mut changes = Changes::new(&[]);

            changes.record(changed(FilesystemEventKind::Created, "cache.tmp"));
            changes.record(changed(FilesystemEventKind::Renamed, "cache.tmp"));
            changes.record(changed(FilesystemEventKind::Deleted, "web.php"));

            let mut starts = Starts::new();
            assert!(changes.finish(&mut starts));
            assert_eq!(starts.changed, files(&["web.php"]));
        }

        #[test]
        fn a_temporary_file_can_disappear_before_its_rename_is_reported() {
            let mut changes = Changes::new(&[]);
            changes.record(changed(FilesystemEventKind::Created, "cache.tmp"));
            assert!(!changes.finish(&mut Starts::new()));
            changes.record(changed(FilesystemEventKind::Renamed, "cache.tmp"));
            changes.record(changed(FilesystemEventKind::Changed, "cache.tmp"));
            changes.record(changed(FilesystemEventKind::Renamed, "cache.php"));
            let mut starts = Starts::new();
            assert!(changes.finish(&mut starts));
            assert_eq!(starts.changed, files(&["cache.php"]));
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn a_delayed_creation_cannot_hide_a_deletion() {
            let directory = tempfile::tempdir().unwrap();
            let routes = directory.path().join("routes.php");

            for separate_batches in [true, false] {
                std::fs::write(&routes, "routes").unwrap();
                let mut changes = Changes::new(&[directory.path().to_path_buf()]);
                let mut starts = Starts::new();
                std::fs::remove_file(&routes).unwrap();
                changes.record(changed(FilesystemEventKind::Created, &routes));
                if separate_batches {
                    assert!(!changes.finish(&mut starts));
                }
                changes.record(changed(FilesystemEventKind::Deleted, &routes));
                changes.record(changed(FilesystemEventKind::Changed, &routes));
                assert!(changes.finish(&mut starts));
            }
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn a_late_edit_uses_the_wall_clock_at_readiness() {
            let directory = tempfile::tempdir().unwrap();
            let routes = directory.path().join("routes.php");
            let mut starts = Starts::new();
            std::fs::write(&routes, "routes").unwrap();
            starts.ended = Instant::now();
            assert!(!starts.changed_before_ready(&routes));
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn a_late_creation_before_registration_does_not_start_workers_again() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let routes = root.join("routes.php");
            std::fs::write(&routes, "first").unwrap();
            let mut changes = Changes::new(&[root.to_path_buf()]);
            let cache = root.join("cache.php");
            std::fs::write(&cache, "cache").unwrap();
            let mut starts = Starts::new();

            for path in [root, routes.as_path()] {
                changes.record(changed(FilesystemEventKind::Created, path));
                changes.record(changed(FilesystemEventKind::Changed, path));
            }
            assert!(!changes.finish(&mut starts));
            changes.record(changed(FilesystemEventKind::Changed, &routes));
            assert!(!changes.finish(&mut starts));
            changes.record(changed(FilesystemEventKind::Renamed, cache));
            assert!(changes.finish(&mut starts));
            starts.end(Instant::now());
            std::fs::write(&routes, "second").unwrap();
            changes.record(changed(FilesystemEventKind::Created, &routes));
            changes.record(changed(FilesystemEventKind::Changed, &routes));
            assert!(changes.finish(&mut starts));
            starts.end(Instant::now());
            std::fs::remove_file(&routes).unwrap();
            changes.record(changed(FilesystemEventKind::Deleted, routes));
            changes.began = starts.ended + LONGEST_BATCH;
            assert!(changes.finish(&mut starts));
        }

        #[cfg(target_os = "macos")]
        #[test]
        fn a_late_notification_still_identifies_a_write_during_startup() {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("cache.php");
            let cache = BTreeSet::from([path.clone()]);
            std::fs::write(&path, "cache").unwrap();
            let mut starts = Starts::new();
            let late = starts.ended + LONGEST_BATCH;
            assert!(!starts.need_reload(late, BTreeSet::new()));
            assert!(starts.need_reload(late, cache.clone()));
            std::fs::write(&path, "second").unwrap();
            starts.end(starts.ended);
            assert!(!starts.need_reload(late, cache.clone()));
            std::fs::write(&path, "third").unwrap();
            starts.end(starts.quiet_at.unwrap());

            let log = directory.path().join("reload.log");
            let subscriber = tracing_subscriber::fmt()
                .with_writer(std::fs::File::create(&log).unwrap())
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                assert!(!starts.need_reload(late, cache.clone()));
                assert!(!starts.need_reload(late, cache.clone()));
            });
            let warnings = std::fs::read_to_string(log).unwrap();
            assert_eq!(warnings.matches("reload.file_ignored").count(), 1);
            assert!(starts.quiet_at.is_none());
            std::fs::write(&path, "an edit after startup").unwrap();
            assert!(starts.need_reload(late, cache));
        }

        #[test]
        fn every_rescan_reloads_when_a_child_is_edited_in_place() {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path();
            let file = root.join("routes.php");
            std::fs::write(&file, "first").unwrap();
            let modified = root.metadata().unwrap().modified().unwrap();
            let mut changes = Changes::new(&[]);
            let mut starts = Starts::new();

            for (content, mut event) in [
                (
                    "one",
                    FilesystemEvent::new(FilesystemEventKind::Other, Vec::new()),
                ),
                ("two", changed(FilesystemEventKind::Changed, root)),
                ("three", changed(FilesystemEventKind::Accessed, root)),
            ] {
                std::fs::write(&file, content).unwrap();
                assert_eq!(root.metadata().unwrap().modified().unwrap(), modified);
                #[cfg(target_os = "macos")]
                assert!(starts.changed_before_ready(root));
                event.needs_rescan = true;
                changes.record(event);
                changes.began = starts.ended + LONGEST_BATCH;
                assert!(changes.batcher.next_deadline().is_some());
                assert!(changes.finish(&mut starts));
                assert!(starts.changed.is_empty());
                assert!(changes.batcher.is_empty());
                starts.end(Instant::now());
            }
        }

        #[test]
        fn a_file_that_a_start_after_a_quiet_time_changes_needs_no_reload() {
            let mut starts = Starts::new();
            let during = starts.ended;

            assert!(starts.need_reload(during, files(&["cache.php"])));
            starts.end(during);
            assert!(!starts.need_reload(during, files(&["cache.php"])));
            starts.end(starts.quiet_at.expect("a quiet time"));
            assert!(!starts.need_reload(during, files(&["cache.php"])));
            assert_eq!(starts.quiet_at, None);

            assert!(starts.need_reload(during, files(&["cache.php", "web.php"])));
            starts.end(during);
            assert!(!starts.need_reload(during, files(&["cache.php"])));
            assert_eq!(starts.quiet_at, None);
            let later = starts.ended + QUIET_WINDOW * 2;
            assert!(starts.need_reload(later, files(&["cache.php"])));

            starts.end(during);
            starts.end(during);
            assert!(starts.need_reload(during, files(&["cache.php"])));
        }

        #[test]
        fn a_file_saved_until_the_next_reload_is_not_ignored() {
            let mut starts = Starts::new();
            let during = starts.ended;
            let later = during + QUIET_WINDOW * 2;
            starts.need_reload(during, files(&["web.php"]));
            starts.end(during);
            starts.took = Duration::from_secs(5);
            starts.need_reload(during, files(&["web.php"]));
            let quiet_at = starts.quiet_at;

            assert!(quiet_at > Some(during + starts.took));
            assert!(!starts.need_reload(later, files(&["web.php"])));
            assert!(starts.quiet_at > quiet_at);

            assert!(starts.need_reload(later, files(&["routes.php"])));
            starts.end(during);
            assert!(!starts.need_reload(during, files(&["web.php"])));
            assert!(starts.quiet_at.is_some());
        }
    }
}
