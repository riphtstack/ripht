use super::*;

/// Builds an axum `Router` that serves static files directly and dispatches
/// PHP requests to `runtime` through `adapter_factory`.
///
/// `adapter_factory` runs once per dynamic request to create a fresh
/// [`RuntimeAdapter`]. Ordinary PHP responses are buffered and sent with a
/// `Content-Length` header once PHP finishes (or calls `fastcgi_finish_request()`).
/// Responses with `Content-Type: text/event-stream` stream chunks as PHP
/// calls `flush()`, and can be handed off to [`StreamHub`] when
/// [`HostRouterConfig::held_streams`] is enabled.
///
/// Pool and routing errors map to clean HTTP status codes: full queue or
/// draining -> `503`, request timeout -> `504`, oversized request body -> `413`,
/// worker crash -> `502`. Serve the router with [`serve_router`](crate::serve_router)
/// or any axum server using `into_make_service_with_connect_info::<Connection>()`.
///
/// # Examples
///
/// ```
/// use std::num::NonZeroUsize;
/// use ripht_host::{HostRouterConfig, host_router};
/// # fn demo<I, P, A>(runtime: ripht_host::SharedHostRuntime<I, P>, factory: impl Fn() -> A + Clone + Send + Sync + 'static)
/// # where I: Clone + serde::Serialize + Send + Sync + 'static, P: serde::Serialize + Send + Sync + 'static,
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
    P: Serialize + Send + Sync + 'static,
    F: Fn() -> A + Clone + Send + Sync + 'static,
    A: RuntimeAdapter<DynamicRequest, Payload = P> + Send + 'static,
    A::Response: Send + 'static,
{
    let status_path = config.status_path.clone();
    let response_buffer_limit = config.response_buffer_limit;
    let response_buffer_budget = config
        .response_buffer_budget
        .unwrap_or(response_buffer_limit);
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
        body_limit: config.body_limit,
        response_buffer_limit,
        response_buffer_budget: Arc::new(ResponseBufferBudget::new(response_buffer_budget.get())),
        status_body: config.status_body.clone(),
        streams,
    };
    let mut router =
        Router::<HostRouterState<I, P, F>>::new().fallback(route_host_request::<I, P, F, A>);

    if let Some(path) = status_path {
        router = router.route(&path, axum::routing::get(host_status::<I, P, F>));
    }

    router.with_state(state)
}

async fn host_status<I, P, F>(
    State(state): State<HostRouterState<I, P, F>>,
    request: Request<Body>,
) -> Response
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
    F: Clone + Send + Sync + 'static,
{
    let request_id = match state.runtime.next_request_id() {
        Ok(request_id) => request_id,
        Err(error) => return runtime_error_response(error),
    };
    let observer = AccessObserver::new(
        request_id,
        request.method().as_str(),
        request.uri().path(),
        state.runtime.fact_publisher(),
    );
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

    finalize_response(false, response, observer)
}

async fn route_host_request<I, P, F, A>(
    State(state): State<HostRouterState<I, P, F>>,
    request: Request<Body>,
) -> Response
where
    I: Clone + Serialize + Send + Sync + 'static,
    P: Serialize + Send + Sync + 'static,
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
    let authority = parts.uri.authority().cloned();
    let target_scheme = parts.uri.scheme().cloned();
    let connection = parts
        .extensions
        .get::<ConnectInfo<Connection>>()
        .and_then(|facts| facts.0.metadata());
    let uri = parts
        .uri
        .path_and_query()
        .map_or("/", |path| path.as_str())
        .to_string();
    let path = parts.uri.path().to_string();
    let request_id = match state.runtime.next_request_id() {
        Ok(request_id) => request_id,
        Err(error) => return runtime_error_response(error),
    };
    let observer = AccessObserver::new(
        request_id,
        method.as_str(),
        &path,
        state.runtime.fact_publisher(),
    );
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
        observer.set_route(RequestRoute::RequestError);
        observer.mark_rejected();
        observer.mark_dispatch_terminal(None);
        return finalize_response(
            is_head,
            request_body_error_response(RequestBodyError::DeclaredTrailers),
            observer,
        );
    }

    let plan = state.runtime.resolve(&serve_request);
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
            let reservation = match state.runtime.try_reserve() {
                Ok(reservation) => reservation,
                Err(error) => {
                    observer.mark_runtime_error(&error);
                    observer.mark_dispatch_terminal(None);
                    return finalize_response(is_head, runtime_error_response(error), observer);
                }
            };
            let body = match tokio::time::timeout_at(
                reservation.deadline(),
                collect_dynamic_body(body, state.body_limit.get()),
            )
            .await
            {
                Ok(Ok(body)) => body,
                Ok(Err(error)) => {
                    observer.mark_rejected();
                    observer.mark_dispatch_terminal(None);
                    return finalize_response(
                        is_head,
                        request_body_error_response(error),
                        observer,
                    );
                }
                Err(_) => {
                    observer.mark_runtime_error(&RuntimeError::RequestTimeout);
                    observer.mark_dispatch_terminal(None);
                    return finalize_response(is_head, body_timeout_response(), observer);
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
                body,
            };

            let dispatch = state
                .runtime
                .begin_dispatch_reserved(
                    request_id,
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
                    observer.mark_dispatch_terminal(None);
                    runtime_error_response(error)
                });
            match dispatch {
                Ok(dispatch) => {
                    prepare_dynamic_response(
                        dispatch,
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
            php_error_page(StatusCode::NOT_FOUND, &uri.to_string())
        }
        ServePlan::NotFound => {
            observer.set_route(route_kind);
            text_response(StatusCode::NOT_FOUND, "not found\n")
        }
        ServePlan::MethodNotAllowed { allow } => {
            observer.set_route(route_kind);
            let mut response = if development {
                php_error_page(StatusCode::METHOD_NOT_ALLOWED, &uri.to_string())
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
                return "unknown time, can't be fetched".to_string();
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
            return "unknown time, can't be fetched".to_string();
        }
        std::ffi::CStr::from_bytes_until_nul(&buffer)
            .unwrap_or_default()
            .to_string_lossy()
            .trim_end_matches('\n')
            .to_owned()
    }
}

#[derive(Debug)]
pub(super) enum RequestBodyError {
    DeclaredTrailers,
    ActualTrailers,
    Read(Box<dyn std::error::Error + Send + Sync>),
}

async fn collect_dynamic_body(body: Body, limit: usize) -> Result<Bytes, RequestBodyError> {
    let collected = Limited::new(body, limit)
        .collect()
        .await
        .map_err(RequestBodyError::Read)?;

    if collected.trailers().is_some() {
        return Err(RequestBodyError::ActualTrailers);
    }

    Ok(collected.to_bytes())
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
    Aborted,
}

async fn prepare_dynamic_response<A>(
    mut dispatch: OwnedDispatch<DynamicRequest, A>,
    is_head: bool,
    response_buffer_limit: usize,
    response_buffer_budget: Arc<ResponseBufferBudget>,
    decline: Option<DeclinedRequest>,
    streams: &StreamGrants,
) -> Response
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let Some(frame) = dispatch.next_frame().await else {
        return match dispatch.finish().await {
            Ok(_) => runtime_error_response(projection_error("worker omitted response head")),
            Err(error) => runtime_error_response(error),
        };
    };
    if let Err(error) = dispatch.emit(&frame) {
        return finalize_failed_dispatch(dispatch, error).await;
    }
    if matches!(frame, WorkerResponseFrame::ResponseAbort { .. }) {
        tokio::spawn(complete_background_dispatch(dispatch, None));
        return runtime_error_response(projection_error("worker aborted response delivery"));
    }
    if matches!(frame, WorkerResponseFrame::RouterDeclined { .. }) {
        tokio::spawn(complete_background_dispatch(dispatch, None));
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
    let mut head = match project_response_head(status, headers) {
        Ok(head) => head,
        Err(error) => return finalize_failed_dispatch(dispatch, error).await,
    };

    if head.streaming
        && !is_head
        && !matches!(
            head.status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
    {
        head.headers.remove(CONTENT_LENGTH);
        head.content_length = None;
        let hold = match granted_channel(&head, is_head).and_then(|channel| streams.hold(&channel))
        {
            Some(HoldAttempt::Held(hold, permit)) => Some((hold, permit)),
            Some(HoldAttempt::Refused) => {
                send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                tokio::spawn(complete_background_dispatch(dispatch, None));
                return held_stream_refused_response();
            }
            Some(HoldAttempt::Closed) | None => None,
        };
        return start_streaming_response(dispatch, head, hold);
    }
    prepare_buffered_response(
        dispatch,
        head,
        is_head,
        response_buffer_limit,
        response_buffer_budget,
    )
    .await
}

async fn prepare_buffered_response<A>(
    mut dispatch: OwnedDispatch<DynamicRequest, A>,
    head: ProjectedHead,
    is_head: bool,
    response_buffer_limit: usize,
    response_buffer_budget: Arc<ResponseBufferBudget>,
) -> Response
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    let mut body = Vec::new();
    let mut buffer_lease = ResponseBufferLease::new(response_buffer_budget);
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
            BufferedResponseError::Aborted => {
                tokio::spawn(complete_background_dispatch(dispatch, None));
                runtime_error_response(projection_error("worker aborted response delivery"))
            }
        };
    }

    if let Err(error) = validate_buffered_body(&head, &body) {
        return finalize_failed_dispatch(dispatch, error).await;
    }

    let mut head = head;
    set_buffered_content_length(&mut head, body.len());
    let suppress_body = is_head
        || matches!(
            head.status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        );
    let response_body = if suppress_body {
        drop(buffer_lease);
        tokio::spawn(complete_background_dispatch(dispatch, None));
        Body::empty()
    } else {
        let (body, incomplete) = OrdinaryResponseBody::with_lease(Bytes::from(body), buffer_lease);
        tokio::spawn(complete_background_dispatch(dispatch, Some(incomplete)));
        Body::new(body)
    };
    response_from_head(head, response_body)
}

async fn collect_buffered_body<A>(
    dispatch: &mut OwnedDispatch<DynamicRequest, A>,
    head: &ProjectedHead,
    response_buffer_limit: usize,
    buffer_lease: &mut ResponseBufferLease,
    body: &mut Vec<u8>,
) -> Result<(), BufferedResponseError>
where
    A: RuntimeAdapter<DynamicRequest> + Send + 'static,
    A::Response: Send + 'static,
{
    loop {
        let Some(frame) = dispatch.next_frame().await else {
            return Err(BufferedResponseError::Projection(projection_error(
                "worker response ended before response_end",
            )));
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
                buffer_lease
                    .try_reserve(bytes.len())
                    .map_err(BufferedResponseError::Projection)?;
                body.extend_from_slice(&bytes);
            }
            WorkerResponseFrame::Flush { .. } if !head.streaming => {
                return Err(BufferedResponseError::Projection(projection_error(
                    "ordinary response emitted a flush barrier",
                )));
            }
            WorkerResponseFrame::Flush { .. } => {}
            WorkerResponseFrame::ResponseEnd { .. } => return Ok(()),
            WorkerResponseFrame::ResponseAbort { .. } => {
                return Err(BufferedResponseError::Aborted);
            }
            // The worker transport answers a `HostRequest` or a `HostCall` and never forwards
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

fn validate_buffered_body(head: &ProjectedHead, body: &[u8]) -> Result<(), RuntimeError> {
    if head.status != StatusCode::NOT_MODIFIED
        && let Some(length) = head.content_length
        && length != body.len()
    {
        return Err(projection_error(
            "response content-length does not match buffered body",
        ));
    }
    if matches!(
        head.status,
        StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED | StatusCode::RESET_CONTENT
    ) && !body.is_empty()
    {
        return Err(projection_error(
            "body is forbidden for this response status",
        ));
    }
    Ok(())
}

fn set_buffered_content_length(head: &mut ProjectedHead, body_length: usize) {
    if head.content_length.is_none()
        && !matches!(
            head.status,
            StatusCode::NO_CONTENT | StatusCode::NOT_MODIFIED
        )
    {
        head.headers.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&body_length.to_string()).expect("response length"),
        );
    }
}

/// The channel `head` grants a hold on, or `None` when it grants none.
///
/// Logs a grant it refuses for its headers; a status or method that can't hold
/// is refused silently.
pub(super) fn granted_channel(head: &ProjectedHead, is_head: bool) -> Option<String> {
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
    if is_head || head.status != StatusCode::OK || !head.streaming {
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

/// The answer to a grant past `max_streams`, in place of PHP's response.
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
                if let Some(hold) = hold.take() {
                    tokio::spawn(hold.serve(body_tx));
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
    complete_background_dispatch(dispatch, None).await;
}

pub(super) fn project_response_head(
    status: u16,
    fields: Vec<(String, String)>,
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

    let mut headers = HeaderMap::new();
    let mut content_length = None;
    let mut content_type_seen = false;
    let mut grants = Vec::new();
    for (name, value) in fields {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| projection_error("worker response header name is invalid"))?;
        if name == RIPHT_STREAM {
            grants.push(
                HeaderValue::from_str(&value)
                    .map_err(|_| projection_error("worker response header value is invalid"))?,
            );
            continue;
        }
        if is_forbidden_response_header(&name) {
            return Err(projection_error(
                "worker response contains connection metadata",
            ));
        }
        let value = HeaderValue::from_str(&value)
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
        headers.append(name, value);
    }

    let streaming = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("text/event-stream"));
    match status {
        StatusCode::NO_CONTENT if content_length.is_some() => {
            return Err(projection_error(
                "204 response cannot declare content-length",
            ));
        }
        StatusCode::RESET_CONTENT if content_length.is_some_and(|length| length != 0) => {
            return Err(projection_error("205 response content-length must be zero"));
        }
        _ => {}
    }

    Ok(ProjectedHead {
        status,
        headers,
        content_length,
        streaming,
        grants,
    })
}

fn is_forbidden_response_header(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "connection"
            | "proxy-connection"
            | "keep-alive"
            | "transfer-encoding"
            | "upgrade"
            | "te"
            | "trailer"
    )
}

fn response_from_head(head: ProjectedHead, body: Body) -> Response {
    let mut response = Response::new(body);
    *response.status_mut() = head.status;
    *response.headers_mut() = head.headers;
    response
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
    send_control(dispatch.control(), WorkerControlAction::HostAbort).await;
    tokio::spawn(complete_background_dispatch(dispatch, None));

    runtime_error_response(error)
}

async fn send_control(control: Option<crate::WorkerRequestControl>, action: WorkerControlAction) {
    if let Some(control) = control {
        let _ = control.send(action).await;
    }
}

// The notification covers bytes Hyper never requested. Socket failure after Hyper
// pulls the final chunk is outside the `http_body` completion boundary.
pub(super) struct OrdinaryResponseBody {
    remaining: Bytes,
    incomplete: Option<tokio::sync::oneshot::Sender<bool>>,
    buffer_lease: Option<ResponseBufferLease>,
}

impl OrdinaryResponseBody {
    #[cfg(test)]
    pub(super) fn new(frame: Bytes) -> (Self, tokio::sync::oneshot::Receiver<bool>) {
        Self::with_optional_lease(frame, None)
    }

    pub(super) fn with_lease(
        frame: Bytes,
        buffer_lease: ResponseBufferLease,
    ) -> (Self, tokio::sync::oneshot::Receiver<bool>) {
        Self::with_optional_lease(frame, Some(buffer_lease))
    }

    fn with_optional_lease(
        frame: Bytes,
        buffer_lease: Option<ResponseBufferLease>,
    ) -> (Self, tokio::sync::oneshot::Receiver<bool>) {
        let (incomplete, receiver) = tokio::sync::oneshot::channel();

        (
            Self {
                remaining: frame,
                incomplete: Some(incomplete),
                buffer_lease,
            },
            receiver,
        )
    }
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

impl Drop for OrdinaryResponseBody {
    fn drop(&mut self) {
        if let Some(incomplete) = self.incomplete.take() {
            let _ = incomplete.send(!self.remaining.is_empty());
        }
    }
}

async fn complete_background_dispatch<Request, A>(
    mut dispatch: OwnedDispatch<Request, A>,
    mut body_incomplete: Option<tokio::sync::oneshot::Receiver<bool>>,
) where
    A: RuntimeAdapter<Request>,
{
    loop {
        let next = if let Some(receiver) = body_incomplete.as_mut() {
            tokio::select! {
                frame = dispatch.next_frame() => frame,
                result = receiver => {
                    body_incomplete = None;
                    if result == Ok(true) {
                        send_control(dispatch.control(), WorkerControlAction::ClientClosed).await;
                    }
                    continue;
                }
            }
        } else {
            dispatch.next_frame().await
        };
        let Some(frame) = next else {
            break;
        };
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
