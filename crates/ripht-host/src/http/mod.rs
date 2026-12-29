//! HTTP routing, static file serving, and PHP response streaming.
//!
//! - [`host_router`] builds an axum `Router` that serves static files directly
//!   from disk and dispatches PHP requests to a [`HostRuntime`](crate::HostRuntime).
//! - [`HostRouterConfig`] sets request/response size limits, an optional
//!   status endpoint, and held Server-Sent Events streams.
//! - [`static_response`] streams a resolved [`StaticPlan`] with `ETag`,
//!   `Last-Modified`, byte ranges, and precompressed `.br`/`.gz`/`.zst`
//!   support.
//! - [`Connection`] carries client/local socket addresses and TLS status into
//!   request handlers so PHP receives `REMOTE_ADDR`, `SERVER_PORT`, and `HTTPS`.

use std::ffi::OsStr;
use std::fmt;
use std::fs::Metadata;
use std::io;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::{Component, Path};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::connect_info::Connected;
use axum::extract::{ConnectInfo, State};
use axum::http::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, ALLOW, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE,
    CONTENT_TYPE, DATE, ETAG, EXPECT, IF_MATCH, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE,
    IF_UNMODIFIED_SINCE, LAST_MODIFIED, LOCATION, RANGE, RETRY_AFTER, TRAILER, TRANSFER_ENCODING,
    VARY,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode, Uri, Version};
use axum::response::Response;
use axum::serve::IncomingStream;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, OpenOptions};
use http_body::{Body as HttpBody, Frame as HttpFrame, SizeHint};
use http_body_util::BodyExt;
use http_range::{HttpRange, HttpRangeParseError};
use serde::Serialize;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, SeekFrom};
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::io::ReaderStream;

use crate::access::{AccessObserver, ObservedBody};
use crate::host::{DispatchOrigin, OwnedDispatch};
use crate::resolver::StaticSource;
use crate::runtime::NoDelayTcpListener;
use crate::stream::{HeldStreams, Hold, HoldAttempt, HoldPermit, StreamHub, is_channel};
use crate::write_deadline::WriteDeadlineListener;
use crate::{
    AdmissionError, HostSnapshot, PhpPlan, RequestOutcome, RequestRoute, RouterDecline,
    RuntimeAdapter, RuntimeError, ServePlan, ServeRequest, SharedHostRuntime, StaticPlan,
    TrustedProxies,
};
use ripht_php_protocol::{
    DEFAULT_RESPONSE_BUFFER_LIMIT, FrameBytes, WorkerControlAction, WorkerResponseFrame,
    is_event_stream,
};

const STREAM_CHUNK_SIZE: usize = 64 * 1024;
/// The response header that grants a held stream.
const RIPHT_STREAM: &str = "ripht-stream";

mod config;
mod connection;
mod request_body;
mod router;
mod static_files;

pub use config::{DynamicRequest, HostRouterConfig, HostRouterConfigError, StatusBody};
pub use connection::Connection;
pub use router::{host_router, php_log_time};
pub use static_files::{StaticFileError, static_response};

use config::*;
use connection::*;
use request_body::*;
use static_files::*;

#[cfg(test)]
mod tests;
