use super::*;

/// How long the rest of an unread body is still taken off the connection.
const DISCARD_TIME: Duration = Duration::from_secs(30);
/// How long that waits for the client's next bytes.
const DISCARD_GAP: Duration = Duration::from_secs(5);

/// What one request body may cost the server.
#[derive(Clone)]
pub(super) struct RequestBodyLimits {
    pub(super) size: usize,
    /// The longest wait for the client's next bytes.
    pub(super) timeout: Duration,
    pub(super) budget: Arc<ByteBudget>,
}

/// A request body in memory, counted in the server's budget until dropped.
pub(super) struct RequestBody {
    pub(super) bytes: Bytes,
    pub(super) lease: ByteLease,
}

/// Why a request's body was not read to its end.
#[derive(Debug)]
pub(super) enum RequestBodyError {
    Trailers,
    TooLarge,
    BudgetExhausted,
    TimedOut,
    Read,
}

impl RequestBodyError {
    pub(super) fn outcome(&self) -> RequestOutcome {
        match self {
            Self::Trailers | Self::TooLarge | Self::Read => RequestOutcome::Rejected,
            Self::BudgetExhausted => RequestOutcome::BodyBudgetExhausted,
            Self::TimedOut => RequestOutcome::Timeout,
        }
    }

    pub(super) fn response(&self) -> Response {
        let (status, message) = match self {
            Self::Trailers => (
                StatusCode::BAD_REQUEST,
                "request trailers are not supported\n",
            ),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "request body too large\n"),
            Self::BudgetExhausted => (
                StatusCode::SERVICE_UNAVAILABLE,
                "too many uploads in progress\n",
            ),
            Self::TimedOut => (StatusCode::REQUEST_TIMEOUT, "request body timed out\n"),
            Self::Read => (StatusCode::BAD_REQUEST, "invalid request body\n"),
        };
        let mut response = text_response(status, message);
        if matches!(self, Self::BudgetExhausted) {
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from_static("5"));
        }

        response
    }
}

/// Reads the whole body, or refuses it at the first byte over a limit.
pub(super) async fn read_request_body(
    mut body: Body,
    headers: &HeaderMap,
    limits: &RequestBodyLimits,
) -> Result<RequestBody, RequestBodyError> {
    if body.size_hint().lower() > limits.size as u64 {
        discard_unread_body(body, headers);
        return Err(RequestBodyError::TooLarge);
    }

    let mut bytes = Vec::new();
    let mut lease = ByteLease::new(limits.budget.clone());
    loop {
        let frame = match tokio::time::timeout(limits.timeout, body.frame()).await {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(_))) => return Err(RequestBodyError::Read),
            Ok(None) => break,
            Err(_) => return Err(RequestBodyError::TimedOut),
        };
        let Ok(chunk) = frame.into_data() else {
            return Err(RequestBodyError::Trailers);
        };
        let refusal = if chunk.len() > limits.size - bytes.len() {
            RequestBodyError::TooLarge
        } else if !lease.try_reserve(chunk.len()) {
            RequestBodyError::BudgetExhausted
        } else {
            bytes.extend_from_slice(&chunk);
            continue;
        };
        discard_body(body);
        return Err(refusal);
    }

    Ok(RequestBody {
        bytes: Bytes::from(bytes),
        lease,
    })
}

/// Discards a body nothing has read from yet.
///
/// A client that expects `100 Continue` may never send its body once it has the
/// response, so what follows could be the next request: that connection closes.
pub(super) fn discard_unread_body(body: Body, headers: &HeaderMap) {
    if !body.is_end_stream() && !headers.contains_key(EXPECT) {
        discard_body(body);
    }
}

/// Takes the rest of a body off the connection in the background. A client cut
/// off while it sends may never see the response.
fn discard_body(mut body: Body) {
    tokio::spawn(tokio::time::timeout(DISCARD_TIME, async move {
        while let Ok(Some(Ok(_))) = tokio::time::timeout(DISCARD_GAP, body.frame()).await {}
    }));
}
