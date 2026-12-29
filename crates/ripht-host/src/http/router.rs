use super::*;

/// Builds an axum `Router` that serves static files directly and dispatches
/// PHP requests to `runtime` through `adapter_factory`.
///
/// `adapter_factory` runs once per dynamic request to create a fresh
/// [`RuntimeAdapter`]. Ordinary PHP responses are buffered and sent with a
/// `Content-Length` header once PHP finishes (or calls `fastcgi_finish_request()`).
/// Responses with `Content-Type: text/event-stream` stream chunks as PHP
/// calls `flush()`, and can be handed off to [`StreamHub`] when
/// [`HostRouterConfig::held_streams`] is enabled. `HEAD` on an event stream
/// receives its response as soon as PHP has sent its headers, and the script stops as if its
/// client had left. An ordinary page responds to `HEAD` when it would respond to `GET`.
///
/// Pool and routing errors map to clean HTTP status codes: full queue or
/// draining -> `503`, request timeout -> `504`, oversized request body -> `413`,
/// stalled request body -> `408`, worker crash -> `502`. Serve the router with
/// [`serve_router`](crate::serve_router) or any axum server using
/// `into_make_service_with_connect_info::<Connection>()`.
///
/// The limits and timeouts of `config` are not checked here. Starting a
/// [`ServerBuilder`](crate::ServerBuilder) checks them.
///
/// # Examples
///
/// ```
/// use std::num::NonZeroUsize;
/// use ripht_host::{HostRouterConfig, host_router};
/// # fn demo<I, P, A>(runtime: ripht_host::SharedHostRuntime<I, P>, factory: impl Fn() -> A + Clone + Send + Sync + 'static)
/// # where I: Clone + serde::Serialize + Send + Sync + 'static, P: serde::Serialize + ripht_host::FrameBytes + Send + Sync + 'static,
/// #       A: ripht_host::RuntimeAdapter<ripht_host::DynamicRequest, Payload = P> + Send + 'static, A::Response: Send + 'static {
/// let limit = NonZeroUsize::new(8 * 1024 * 1024).expect("8 MiB");
/// let config = HostRouterConfig::new(limit);
/// let router = host_router(runtime, factory, config);
/// # let _ = router;
/// # }
/// ```
pub fn host_router<I, P, F, A>(
    runtime: SharedHostRuntime<I, P>,
    adapter_factory: F,
    config: HostRouterConfig,
) -> Router
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest, Payload = P> + Send + 'static,
    A::Response: Send + 'static,
{
    let status_path = config.status_path.clone();
    let request_body_limits = config.request_body_limits();
    let response_buffer_budget = config.response_budget();
    let streams = match config.held_streams {
        Some(limits) => {
            let streams = runtime.streams();

            streams.enable(limits);
            StreamGrants::Held(streams)
        }
        None => StreamGrants::Off(Arc::default()),
    };
    let state = HostRouterState {
        runtime,
        adapter_factory,
        request_body_limits,
        response_buffer_limit: config.response_buffer_limit,
        response_buffer_budget,
        status_body: config.status_body.clone(),
        streams,
        trusted_proxies: Arc::new(config.trusted_proxies),
    };
    let mut router =
        Router::<HostRouterState<I, P, F>>::new().fallback(route_host_request::<I, P, F, A>);

    if let Some(path) = status_path {
        router = router.route(&path, axum::routing::any(host_status::<I, P, F>));
    }

    router.with_state(state)
}

async fn host_status<I, P, F>(
    State(state): State<HostRouterState<I, P, F>>,
    request: Request<Body>,
) -> Response
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
    F: Clone + Send + Sync + 'static,
{
    let (parts, body) = request.into_parts();
    let is_head = parts.method == Method::HEAD;
    let observer = match state.runtime.observe(&parts) {
        Ok(observer) => observer,
        Err(error) => return runtime_error_response(error),
    };
    discard_unread_body(body, &parts.headers).await;
    if !is_head && parts.method != Method::GET {
        observer.set_route(RequestRoute::MethodNotAllowed);
        observer.mark_dispatch_terminal(None);
        let mut response = text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n");
        response
            .headers_mut()
            .insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
        return finalize_response(is_head, response, observer);
    }
    observer.set_route(RequestRoute::Status);
    let (response_status, body) = match state.runtime.snapshot() {
        Ok(snapshot) => {
            let body = match state.status_body.as_ref() {
                Some(render) => render(&snapshot),
                None => serde_json::json!({
                    "phase": snapshot.phase().as_str(),
                    "queued": snapshot.queued(),
                    "background_failures": snapshot.background_failures(),
                    "workers": snapshot.workers().iter().map(|worker| serde_json::json!({
                        "slot_id": worker.slot_id,
                        "generation": worker.generation.get(),
                        "pid": worker.pid,
                        "state": worker.state.as_str(),
                        "request_count": worker.request_count,
                        "last_request_id": worker.last_request_id,
                        "prespawned_children": worker.prespawned_children,
                    })).collect::<Vec<_>>(),
                }),
            };
            observer.mark_dispatch_terminal(None);
            (StatusCode::OK, body.to_string())
        }
        Err(_) => {
            let error = RuntimeError::SupervisorClosed;
            observer.mark_dispatch_terminal(Some(&error));
            (
                StatusCode::SERVICE_UNAVAILABLE,
                serde_json::json!({"error": "host status unavailable"}).to_string(),
            )
        }
    };
    let length = body.len();
    let mut response = Response::builder()
        .status(response_status)
        .body(Body::from(body))
        .expect("status response is valid");
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CONTENT_LENGTH, header_value(length.to_string()));

    finalize_response(is_head, response, observer)
}

async fn route_host_request<I, P, F, A>(
    State(state): State<HostRouterState<I, P, F>>,
    request: Request<Body>,
) -> Response
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + FrameBytes + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest, Payload = P> + Send + 'static,
    A::Response: Send + 'static,
{
    let (mut parts, body) = request.into_parts();
    // Hyper already applied request `Transfer-Encoding` while framing the body
    // stream, so the header describes listener transport state, not the fully
    // decoded body delivered to workers. Forwarding it would hand PHP an
    // HTTP_TRANSFER_ENCODING fact that contradicts the buffered body.
    //
    // Stripping is safe only because hyper rejects requests whose transfer
    // codings it cannot fully decode — a removed header can never mask an
    // un-decoded body. Re-verify that invariant on any hyper major upgrade.
    parts.headers.remove(TRANSFER_ENCODING);
    let method = parts.method.clone();
    let version = parts.version;
    let mut authority = parts.uri.authority().cloned();
    let mut target_scheme = parts.uri.scheme().cloned();
    let mut connection = parts
        .extensions
        .get::<ConnectInfo<Connection>>()
        .and_then(|facts| facts.0.metadata());
    let uri = parts
        .uri
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .to_string();
    let path = parts.uri.path().to_string();
    let observer = match state.runtime.observe(&parts) {
        Ok(observer) => observer,
        Err(error) => return runtime_error_response(error),
    };
    let accept_encoding = parts
        .headers
        .get_all(ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect::<Vec<_>>()
        .join(",");
    let serve_request = ServeRequest {
        method: method.as_str().to_string(),
        uri: uri.clone(),
        accept_encoding,
    };
    let is_head = method == Method::HEAD;

    if parts.headers.contains_key(TRAILER) {
        let error = RequestBodyError::Trailers;
        discard_unread_body(body, &parts.headers).await;
        observer.set_route(RequestRoute::RequestError);
        observer.record_failure(error.outcome());
        observer.mark_dispatch_terminal(None);
        return finalize_response(is_head, error.response(), observer);
    }
    if let Err(error) = state.trusted_proxies.project(
        &mut parts.headers,
        &mut connection,
        &mut authority,
        &mut target_scheme,
    ) {
        discard_unread_body(body, &parts.headers).await;
        observer.set_route(RequestRoute::RequestError);
        observer.mark_rejected();
        observer.mark_dispatch_terminal(None);
        let response = text_response(StatusCode::BAD_REQUEST, format!("{error}\n"));
        return finalize_response(is_head, response, observer);
    }

    // The file lookups stay on this thread, like nginx's: on a local disk,
    // handing them to a blocking thread costs as much as they do.
    let plan = match state.runtime.resolve(&serve_request) {
        // Only a Rust route can open a tunnel.
        ServePlan::PhpFrontController(_) | ServePlan::PhpScriptFile(_)
            if method == Method::CONNECT =>
        {
            ServePlan::MethodNotAllowed {
                allow: "GET, HEAD, POST, PUT, PATCH, DELETE, OPTIONS",
            }
        }
        plan => plan,
    };
    let development = state.runtime.is_development_server();
    let logged = development.then(|| {
        (
            connection.as_ref().map(|metadata| metadata.remote_addr()),
            method.clone(),
            uri.clone(),
        )
    });
    let route_kind = match &plan {
        ServePlan::StaticFile(_) => RequestRoute::Static,
        ServePlan::PhpFrontController(_) => RequestRoute::FrontController,
        ServePlan::PhpScriptFile(_) => RequestRoute::ScriptFile,
        ServePlan::Redirect { .. } => RequestRoute::Redirect,
        ServePlan::NotFound => RequestRoute::NotFound,
        ServePlan::MethodNotAllowed { .. } => RequestRoute::MethodNotAllowed,
        ServePlan::NotAcceptable => RequestRoute::NotAcceptable,
        ServePlan::BadRequest(_) => RequestRoute::BadRequest,
        ServePlan::Forbidden(_) => RequestRoute::Forbidden,
    };
    let body = if route_kind.needs_php() {
        body
    } else {
        discard_unread_body(body, &parts.headers).await;
        Body::empty()
    };
    let response = match plan {
        ServePlan::StaticFile(plan) => {
            observer.set_route(route_kind);
            static_response(plan, &method, &parts.headers)
                .await
                .unwrap_or_else(|error| {
                    if error.is_server_failure() {
                        observer.mark_server_error();
                    } else {
                        observer.mark_rejected();
                    }
                    static_error_response(error)
                })
        }
        ServePlan::PhpFrontController(plan) | ServePlan::PhpScriptFile(plan) => {
            observer.set_route(route_kind);
            let arrival = match state.runtime.arrive() {
                Ok(arrival) => arrival,
                Err(error) => {
                    discard_unread_body(body, &parts.headers).await;
                    observer.mark_runtime_error(&error);
                    observer.mark_not_running();
                    return finalize_response(is_head, runtime_error_response(error), observer);
                }
            };
            let read = tokio::select! {
                biased;
                read = read_request_body(body, &parts.headers, &state.request_body_limits) => read,
                () = state.runtime.arrivals_canceled() => {
                    let error = RuntimeError::RequestCanceled;

                    observer.mark_runtime_error(&error);
                    observer.mark_not_running();
                    return finalize_response(is_head, runtime_error_response(error), observer);
                }
            };
            let RequestBody { bytes, lease } = match read {
                Ok(body) => body,
                // Nobody receives a response, so the observer ends without one.
                Err(error @ RequestBodyError::ClientLeft) => return error.response(),
                Err(error) => {
                    observer.record_failure(error.outcome());
                    observer.mark_not_running();
                    return finalize_response(is_head, error.response(), observer);
                }
            };
            let reservation = match state.runtime.try_reserve(arrival) {
                Ok(reservation) => reservation,
                Err(error) => {
                    observer.mark_runtime_error(&error);
                    observer.mark_not_running();
                    return finalize_response(is_head, runtime_error_response(error), observer);
                }
            };
            // A router that declines leaves the request to the host.
            let decline = plan
                .development
                .as_ref()
                .and_then(|development| development.router.as_ref())
                .filter(|router| !router.runs_script_on_decline())
                .map(|router| DeclinedRequest {
                    decline: router.declined.clone(),
                    method: method.clone(),
                    headers: parts.headers.clone(),
                    request_uri: plan.request_uri.clone(),
                });
            let sampled = state.runtime.samples(&parts);
            let dynamic = DynamicRequest {
                plan,
                method,
                version,
                authority,
                target_scheme,
                connection,
                uri,
                path,
                headers: parts.headers,
                body: bytes,
            };

            let dispatch = state
                .runtime
                .begin_dispatch_reserved(
                    observer.request_id(),
                    reservation,
                    dynamic,
                    (state.adapter_factory)(),
                    DispatchOrigin::Http {
                        observer: observer.clone(),
                        sampled,
                    },
                )
                .await
                .map_err(|error| {
                    observer.mark_runtime_error(&error);
                    observer.mark_not_running();
                    runtime_error_response(error)
                });
            // A worker has the body now.
            drop(lease);
            match dispatch {
                Ok(dispatch) => {
                    prepare_dynamic_response(
                        dispatch,
                        &observer,
                        is_head,
                        state.response_buffer_limit.get(),
                        state.response_buffer_budget.clone(),
                        decline,
                        &state.streams,
                    )
                    .await
                }
                Err(response) => response,
            }
        }
        ServePlan::Redirect { status, location } => {
            observer.set_route(route_kind);
            redirect_response(status, &location)
        }
        ServePlan::NotFound if development => {
            observer.set_route(route_kind);
            php_error_page(StatusCode::NOT_FOUND, &uri)
        }
        ServePlan::NotFound => {
            observer.set_route(route_kind);
            text_response(StatusCode::NOT_FOUND, "not found\n")
        }
        ServePlan::MethodNotAllowed { allow } => {
            observer.set_route(route_kind);
            let mut response = if development {
                php_error_page(StatusCode::METHOD_NOT_ALLOWED, &uri)
            } else {
                text_response(StatusCode::METHOD_NOT_ALLOWED, "method not allowed\n")
            };

            response.headers_mut().insert(ALLOW, header_value(allow));

            response
        }
        ServePlan::NotAcceptable => {
            observer.set_route(route_kind);
            text_response(StatusCode::NOT_ACCEPTABLE, "not acceptable\n")
        }
        ServePlan::BadRequest(_) => {
            observer.set_route(route_kind);
            text_response(StatusCode::BAD_REQUEST, "bad request\n")
        }
        ServePlan::Forbidden(_) => {
            observer.set_route(route_kind);
            text_response(StatusCode::FORBIDDEN, "forbidden\n")
        }
    };

    if !route_kind.needs_php() {
        observer.mark_dispatch_terminal(None);
    }
    if let Some((remote, method, uri)) = logged {
        log_development_request(remote, response.status(), &method, &uri);
    }

    finalize_response(is_head, response, observer)
}

/// php's development-server request line on stderr
/// (`php_cli_server_log_response`): `[date] address:port [status]: METHOD uri`.
fn log_development_request(
    remote: Option<SocketAddr>,
    status: StatusCode,
    method: &Method,
    uri: &str,
) {
    use std::io::Write as _;

    let client = remote.map_or_else(|| "unknown".to_string(), |address| address.to_string());
    let _ = writeln!(
        std::io::stderr().lock(),
        "[{}] {client} [{}]: {method} {uri}",
        php_log_time(),
        status.as_u16()
    );
}

/// Formats the current local time the same way PHP's built-in development
/// server writes request timestamps (for example `"Tue Nov  3 08:23:01 2026"`).
pub fn php_log_time() -> String {
    #[cfg(unix)]
    {
        // SAFETY: `time` and `localtime_r` write only the locals passed, and
        // `strftime` writes at most `buffer.len()` bytes into `buffer`.
        unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut local = std::mem::MaybeUninit::<libc::tm>::zeroed();
            if libc::localtime_r(&now, local.as_mut_ptr()).is_null() {
                return "unknown time, cannot be fetched".to_string();
            }
            let mut buffer = [0u8; 64];
            let written = libc::strftime(
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                c"%a %b %e %H:%M:%S %Y".as_ptr(),
                local.as_ptr(),
            );
            String::from_utf8_lossy(&buffer[..written]).into_owned()
        }
    }
    #[cfg(windows)]
    {
        unsafe extern "C" {
            // The CRT's `ctime_s`, which php's development server calls on Windows.
            fn _ctime64_s(buffer: *mut std::ffi::c_char, size: usize, time: *const i64) -> i32;
        }
        let now: i64 = std::time::UNIX_EPOCH.elapsed().map_or(0, |elapsed| {
            elapsed.as_secs().try_into().unwrap_or(i64::MAX)
        });
        let mut buffer = [0u8; 52];
        // SAFETY: `_ctime64_s` reads `now` and writes at most `buffer.len()`
        // bytes, NUL included, into `buffer`.
        if unsafe { _ctime64_s(buffer.as_mut_ptr().cast(), buffer.len(), &now) } != 0 {
            return "unknown time, cannot be fetched".to_string();
        }
        std::ffi::CStr::from_bytes_until_nul(&buffer)
            .unwrap_or_default()
            .to_string_lossy()
            .trim_end_matches('\n')
            .to_owned()
    }
}

pub(super) struct ProjectedHead {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) content_length: Option<usize>,
    pub(super) streaming: bool,
    /// Every `Ripht-Stream` value, lifted out of `headers`.
    pub(super) grants: Vec<HeaderValue>,
}

enum BufferedResponseError {
    Projection(RuntimeError),
    Aborted(WorkerAbortReason),
    /// The worker stopped before the end of its response.
    Unfinished,
}

async fn prepare_dynamic_response<A>(
    mut dispatch: OwnedDispatch<DynamicRequest, A>,
    observer: &AccessObserver,
    is_head: bool,
    response_buffer_limit: usize,
    response_buffer_budget: Arc<ByteBudget>,
    decline: Option<DeclinedRequest>,
    streams: &StreamGrants,
) -> Response
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let Some(frame) = dispatch.next_frame().await else {
        return unfinished_response(dispatch).await;
    };
    if let Err(error) = dispatch.emit(&frame) {
        return finalize_failed_dispatch(dispatch, error).await;
    }
    if let WorkerResponseFrame::ResponseAbort { reason, .. } = frame {
        tokio::spawn(complete_background_dispatch(dispatch));
        return aborted_response(reason);
    }
    if matches!(frame, WorkerResponseFrame::RouterDeclined { .. }) {
        tokio::spawn(complete_background_dispatch(dispatch));
        return match decline {
            Some(decline) => decline.respond().await,
            None => runtime_error_response(projection_error(
                "worker declined a request that has no router",
            )),
        };
    }
    let WorkerResponseFrame::Head {
        status, headers, ..
    } = frame
    else {
        return finalize_failed_dispatch(
            dispatch,
            projection_error("worker response did not start with headers"),
        )
        .await;
    };
    let head = match project_response_head(status, headers) {
        Ok(head) => head,
        Err(error) => return finalize_failed_dispatch(dispatch, error).await,
    };

    if is_head {
        if head.streaming {
            end_script(dispatch, observer).await;
        } else {
            tokio::spawn(complete_background_dispatch(dispatch));
        }
        return response_from_head(head, Body::empty());
    }
    if head.streaming && sends_body(head.status) {
        let hold = match granted_channel(&head).and_then(|channel| streams.hold(&channel)) {
            Some(HoldAttempt::Held(hold, permit)) => Some((hold, permit)),
            Some(HoldAttempt::Refused) => {
                observer.mark_rejected();
                end_script(dispatch, observer).await;
                return held_stream_refused_response();
            }
            Some(HoldAttempt::Closed) | None => None,
        };
        return start_streaming_response(dispatch, head, hold);
    }
    prepare_buffered_response(
        dispatch,
        head,
        response_buffer_limit,
        response_buffer_budget,
    )
    .await
}

/// Stops a script whose stream nobody receives, as if its client had left. It may
/// never end by itself.
async fn end_script<A>(dispatch: OwnedDispatch<DynamicRequest, A>, observer: &AccessObserver)
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    observer.mark_script_ended();
    send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
    tokio::spawn(complete_background_dispatch(dispatch));
}

async fn prepare_buffered_response<A>(
    mut dispatch: OwnedDispatch<DynamicRequest, A>,
    mut head: ProjectedHead,
    response_buffer_limit: usize,
    response_buffer_budget: Arc<ByteBudget>,
) -> Response
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let mut body = Vec::new();
    let mut buffer_lease = ByteLease::new(response_buffer_budget);
    if let Err(error) = collect_buffered_body(
        &mut dispatch,
        &head,
        response_buffer_limit,
        &mut buffer_lease,
        &mut body,
    )
    .await
    {
        return match error {
            BufferedResponseError::Projection(error) => {
                finalize_failed_dispatch(dispatch, error).await
            }
            BufferedResponseError::Aborted(reason) => {
                tokio::spawn(complete_background_dispatch(dispatch));
                aborted_response(reason)
            }
            BufferedResponseError::Unfinished => unfinished_response(dispatch).await,
        };
    }

    if !sends_body(head.status) {
        tokio::spawn(complete_background_dispatch(dispatch));
        return response_from_head(head, Body::empty());
    }
    match head.content_length {
        Some(length) if length != body.len() => {
            let error = projection_error("response content-length does not match buffered body");
            return finalize_failed_dispatch(dispatch, error).await;
        }
        Some(_) => {}
        None => {
            head.headers
                .insert(CONTENT_LENGTH, HeaderValue::from(body.len()));
        }
    }
    tokio::spawn(complete_background_dispatch(dispatch));

    response_from_head(
        head,
        Body::new(OrdinaryResponseBody {
            remaining: Bytes::from(body),
            buffer_lease: Some(buffer_lease),
        }),
    )
}

async fn collect_buffered_body<A>(
    dispatch: &mut OwnedDispatch<DynamicRequest, A>,
    head: &ProjectedHead,
    response_buffer_limit: usize,
    buffer_lease: &mut ByteLease,
    body: &mut Vec<u8>,
) -> Result<(), BufferedResponseError>
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    loop {
        let Some(frame) = dispatch.next_frame().await else {
            return Err(BufferedResponseError::Unfinished);
        };
        if let Err(error) = dispatch.emit(&frame) {
            return Err(BufferedResponseError::Projection(error));
        }
        match frame {
            // Unreachable, and present for exhaustiveness. `ResponseSequence`
            // admits a trace only once the response is terminal, and this loop
            // has already returned by then. The frame still reaches the observer
            // through `dispatch.emit` above, on the drain that follows.
            WorkerResponseFrame::TraceSelectionRefused { .. }
            | WorkerResponseFrame::Trace { .. } => {}
            WorkerResponseFrame::Body { bytes, .. } => {
                let next = body.len().checked_add(bytes.len());
                if next.is_none_or(|next| next > response_buffer_limit) {
                    return Err(BufferedResponseError::Projection(projection_error(
                        "ordinary response exceeds host buffer limit",
                    )));
                }
                if !buffer_lease.try_reserve(bytes.len()) {
                    return Err(BufferedResponseError::Projection(
                        RuntimeError::ResponseBufferExhausted,
                    ));
                }
                body.extend_from_slice(&bytes);
            }
            WorkerResponseFrame::Flush { .. } if !head.streaming => {
                return Err(BufferedResponseError::Projection(projection_error(
                    "ordinary response emitted a flush barrier",
                )));
            }
            WorkerResponseFrame::Flush { .. } => {}
            WorkerResponseFrame::ResponseEnd { .. } => return Ok(()),
            WorkerResponseFrame::ResponseAbort { reason, .. } => {
                return Err(BufferedResponseError::Aborted(reason));
            }
            // The worker transport handles a `HostRequest` or a `HostCall` and never forwards
            // it, and `emit` above refuses one that arrives anyway; the arm
            // keeps the match exhaustive and fails the response like any other
            // out-of-sequence frame.
            WorkerResponseFrame::Head { .. }
            | WorkerResponseFrame::RouterDeclined { .. }
            | WorkerResponseFrame::HostRequest { .. }
            | WorkerResponseFrame::HostCall { .. }
            | WorkerResponseFrame::ChildrenReady { .. }
            | WorkerResponseFrame::RequestDone { .. } => {
                return Err(BufferedResponseError::Projection(projection_error(
                    "worker response sequence is invalid",
                )));
            }
        }
    }
}

/// The channel `head` grants a hold on, or `None` when it grants none.
///
/// Logs a grant it refuses for its headers; a status that cannot hold is refused
/// silently.
pub(super) fn granted_channel(head: &ProjectedHead) -> Option<String> {
    let refused = |reason: &str| {
        tracing::warn!(
            target: "ripht::stream",
            event = "stream.grant_refused",
            reason,
            "Ripht-Stream grant refused; nothing is held",
        );
    };
    let [grant] = head.grants.as_slice() else {
        if head.grants.len() > 1 {
            refused("the response carries more than one Ripht-Stream header");
        }
        return None;
    };
    if head.status != StatusCode::OK || !head.streaming {
        return None;
    }
    let mut encodings = head.headers.get_all(CONTENT_ENCODING).iter();
    let plain = match (encodings.next(), encodings.next()) {
        (None, _) => true,
        (Some(encoding), None) => encoding
            .to_str()
            .is_ok_and(|encoding| encoding.trim().eq_ignore_ascii_case("identity")),
        (Some(_), Some(_)) => false,
    };
    if !plain {
        refused("the response has a Content-Encoding other than identity");
        return None;
    }
    let channel = grant.to_str().ok().filter(|channel| is_channel(channel));
    if channel.is_none() {
        refused("the channel is not 1 to 164 bytes of letters, digits and _ - = @ , . ;");
    }

    channel.map(str::to_owned)
}

/// The response to a grant past `max_streams`, in place of PHP's response.
fn held_stream_refused_response() -> Response {
    let mut response = text_response(StatusCode::SERVICE_UNAVAILABLE, "too many held streams\n");

    response
        .headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from_static("5"));
    response
}

fn start_streaming_response<A>(
    dispatch: OwnedDispatch<DynamicRequest, A>,
    head: ProjectedHead,
    hold: Option<(Hold, HoldPermit)>,
) -> Response
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let (body_tx, body_rx) = tokio::sync::mpsc::channel(1);
    let (hold, permit) = hold.unzip();
    tokio::spawn(pump_streaming_response(dispatch, body_tx, hold));
    let body = Body::from_stream(StreamingBody {
        frames: ReceiverStream::new(body_rx),
        _permit: permit,
    });

    response_from_head(head, body)
}

/// A streaming response's frames, and the held-stream permit that lives as
/// long as the body.
struct StreamingBody {
    frames: ReceiverStream<Result<Bytes, io::Error>>,
    _permit: Option<HoldPermit>,
}

impl tokio_stream::Stream for StreamingBody {
    type Item = Result<Bytes, io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.frames).poll_next(context)
    }
}

async fn pump_streaming_response<A>(
    mut dispatch: OwnedDispatch<DynamicRequest, A>,
    body_tx: tokio::sync::mpsc::Sender<Result<Bytes, io::Error>>,
    mut hold: Option<Hold>,
) where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let mut client_closed = false;
    let mut response_ended = false;
    let mut terminal = false;
    let mut host_abort_sent = false;
    loop {
        let next = if client_closed {
            dispatch.next_frame().await
        } else {
            tokio::select! {
                frame = dispatch.next_frame() => frame,
                () = body_tx.closed() => {
                    client_closed = true;
                    hold = None;
                    send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                    continue;
                }
            }
        };
        let Some(frame) = next else {
            if !client_closed {
                let _ = body_tx
                    .send(Err(projection_io_error(
                        "worker response ended before response_end",
                    )))
                    .await;
            }
            break;
        };
        if let Err(error) = dispatch.emit(&frame) {
            send_control(dispatch.control(), WorkerControlAction::HostAbort).await;
            let failures = dispatch.background_failures();
            let error = dispatch.abort_cleanup(error).await;
            failures.record();
            let _ = body_tx.send(Err(runtime_io_error(error))).await;
            return;
        }
        match frame {
            // As in the buffered path: unreachable here, kept for
            // exhaustiveness, observed on the drain that follows.
            WorkerResponseFrame::TraceSelectionRefused { .. }
            | WorkerResponseFrame::Trace { .. } => {}
            WorkerResponseFrame::Body { bytes, .. } if !client_closed => {
                if body_tx.send(Ok(Bytes::from(bytes))).await.is_err() {
                    client_closed = true;
                    hold = None;
                    send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                }
            }
            WorkerResponseFrame::Flush { .. } if !client_closed => {
                if body_tx.send(Ok(Bytes::new())).await.is_err() {
                    client_closed = true;
                    hold = None;
                    send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                }
            }
            WorkerResponseFrame::Body { .. } | WorkerResponseFrame::Flush { .. } => {}
            WorkerResponseFrame::ResponseEnd { .. } => {
                response_ended = true;
                match hold.take() {
                    Some(hold) => {
                        tokio::spawn(hold.serve(body_tx));
                    }
                    None => drop(body_tx),
                }
                break;
            }
            WorkerResponseFrame::ResponseAbort { .. } => {
                terminal = true;
                let _ = body_tx
                    .send(Err(projection_io_error("worker aborted response delivery")))
                    .await;
                break;
            }
            // As in the buffered path, the worker transport consumes a
            // `HostRequest` before any frame reaches this match; it is listed
            // so a new frame kind cannot fall through.
            WorkerResponseFrame::Head { .. }
            | WorkerResponseFrame::RouterDeclined { .. }
            | WorkerResponseFrame::HostRequest { .. }
            | WorkerResponseFrame::HostCall { .. }
            | WorkerResponseFrame::ChildrenReady { .. }
            | WorkerResponseFrame::RequestDone { .. } => {
                send_control(dispatch.control(), WorkerControlAction::HostAbort).await;
                host_abort_sent = true;
                let _ = body_tx
                    .send(Err(projection_io_error(
                        "worker response sequence is invalid",
                    )))
                    .await;
                break;
            }
        }
    }

    if !response_ended && !terminal && !host_abort_sent {
        send_control(dispatch.control(), WorkerControlAction::HostAbort).await;
    }
    complete_background_dispatch(dispatch).await;
}

pub(super) fn project_response_head(
    status: u16,
    fields: Vec<(String, Vec<u8>)>,
) -> Result<ProjectedHead, RuntimeError> {
    let status = StatusCode::from_u16(status)
        .map_err(|_| projection_error("worker response status is invalid"))?;
    if status.is_informational() {
        return Err(projection_error("final response cannot be informational"));
    }
    if status.as_u16() >= 600 {
        return Err(projection_error(
            "final response status is outside HTTP range",
        ));
    }

    let streaming = is_event_stream(&fields);
    let too_many = |_| projection_error("worker response has too many headers");
    let mut headers = HeaderMap::new();
    let mut content_length = None;
    let mut content_type_seen = false;
    let mut grants = Vec::new();
    for (name, value) in fields {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| projection_error("worker response header name is invalid"))?;
        if name == RIPHT_STREAM {
            grants.push(
                HeaderValue::from_bytes(&value)
                    .map_err(|_| projection_error("worker response header value is invalid"))?,
            );
            continue;
        }
        if name == TRANSFER_ENCODING {
            return Err(projection_error("worker response has a transfer coding"));
        }
        if is_connection_header(&name) {
            tracing::debug!(
                target: "ripht::server",
                event = "response.header_dropped",
                header = %name,
                "PHP response header is not sent; the server manages the connection",
            );
            continue;
        }
        let value = HeaderValue::from_bytes(&value)
            .map_err(|_| projection_error("worker response header value is invalid"))?;
        if name == CONTENT_LENGTH {
            if content_length.is_some() {
                return Err(projection_error("response content-length is duplicated"));
            }
            let text = value
                .to_str()
                .map_err(|_| projection_error("response content-length is not text"))?;
            if text.is_empty()
                || !text.bytes().all(|byte| byte.is_ascii_digit())
                || (text.len() > 1 && text.starts_with('0'))
            {
                return Err(projection_error("response content-length is not canonical"));
            }
            content_length = Some(
                text.parse::<usize>()
                    .map_err(|_| projection_error("response content-length is too large"))?,
            );
        }
        if name == CONTENT_TYPE {
            if content_type_seen {
                return Err(projection_error("response content-type is duplicated"));
            }
            content_type_seen = true;
        }
        headers.try_append(name, value).map_err(too_many)?;
    }
    // Inserting into a full map panics, and the server adds headers of its own.
    headers.try_reserve(8).map_err(too_many)?;

    if status == StatusCode::RESET_CONTENT {
        headers.insert(CONTENT_LENGTH, HeaderValue::from(0));
    } else if status == StatusCode::NO_CONTENT || streaming {
        headers.remove(CONTENT_LENGTH);
    }

    Ok(ProjectedHead {
        status,
        headers,
        content_length,
        streaming,
        grants,
    })
}

fn is_connection_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection" | "proxy-connection" | "keep-alive" | "upgrade" | "te" | "trailer"
    )
}

fn response_from_head(head: ProjectedHead, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = head.status;
    *response.headers_mut() = head.headers;
    response
}

/// Returns a response for a worker that aborted delivery.
fn aborted_response(reason: WorkerAbortReason) -> Response {
    runtime_error_response(match reason {
        WorkerAbortReason::DeadlineExceeded => RuntimeError::RequestTimeout,
        WorkerAbortReason::HostAbort => RuntimeError::RequestCanceled,
        WorkerAbortReason::ClientClosed | WorkerAbortReason::SinkFailure => {
            projection_error("worker aborted response delivery")
        }
    })
}

/// Returns a response for a worker whose frames ended too early, with why it stopped.
async fn unfinished_response<Request, A>(dispatch: OwnedDispatch<Request, A>) -> Response
where
    A: RuntimeAdapter<Request>,
{
    let error = dispatch
        .finish()
        .await
        .err()
        .unwrap_or_else(|| projection_error("worker response ended before response_end"));

    runtime_error_response(error)
}

async fn finalize_failed_dispatch<Request: 'static, A>(
    dispatch: OwnedDispatch<Request, A>,
    error: RuntimeError,
) -> Response
where
    A: RuntimeAdapter<Request> + Send + 'static,
    A::Response: Send + 'static,
{
    dispatch.mark_runtime_error(&error);
    if let RuntimeError::ResponseProjection(reason) = &error {
        tracing::warn!(
            target: "ripht::server",
            event = "response.refused",
            request_id = dispatch.request_id().map(|id| id.get()),
            "{reason}"
        );
    }
    send_control(dispatch.control(), WorkerControlAction::HostAbort).await;
    tokio::spawn(complete_background_dispatch(dispatch));

    runtime_error_response(error)
}

async fn send_control(control: Option<crate::WorkerRequestControl>, action: WorkerControlAction) {
    if let Some(control) = control {
        let _ = control.send(action).await;
    }
}

pub(super) struct OrdinaryResponseBody {
    pub(super) remaining: Bytes,
    pub(super) buffer_lease: Option<ByteLease>,
}

impl HttpBody for OrdinaryResponseBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _context: &mut Context<'_>,
    ) -> Poll<Option<Result<HttpFrame<Self::Data>, Self::Error>>> {
        if self.remaining.is_empty() {
            self.buffer_lease.take();
            return Poll::Ready(None);
        }
        let length = self.remaining.len().min(STREAM_CHUNK_SIZE);
        let bytes = self.remaining.split_to(length);

        Poll::Ready(Some(Ok(HttpFrame::data(bytes))))
    }

    fn is_end_stream(&self) -> bool {
        self.remaining.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.remaining.len() as u64)
    }
}

async fn complete_background_dispatch<Request, A>(mut dispatch: OwnedDispatch<Request, A>)
where
    A: RuntimeAdapter<Request>,
{
    while let Some(frame) = dispatch.next_frame().await {
        if let Err(error) = dispatch.emit(&frame) {
            let failures = dispatch.background_failures();
            let _ = dispatch.abort_cleanup(error).await;
            failures.record();
            return;
        }
    }
    let failures = dispatch.background_failures();
    if dispatch.finish().await.is_err() {
        failures.record();
    }
}

fn projection_error(message: &'static str) -> RuntimeError {
    RuntimeError::ResponseProjection(message)
}

fn projection_io_error(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn runtime_io_error(error: RuntimeError) -> io::Error {
    io::Error::other(error)
}
