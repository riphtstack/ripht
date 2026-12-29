use std::error::Error;
use std::iter::successors;

use tokio::sync::watch;
use tokio::time::Instant;

use super::*;

/// How many body timeouts an upload may take for a hundredth of the size limit
/// before it has to make room for others.
const SLOW_AFTER_TIMEOUTS: u32 = 5;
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
    /// Signals each upload refused because the budget is used up.
    pub(super) refusals: watch::Sender<()>,
}

/// A request body in memory, counted in the server's budget until dropped.
pub(super) struct RequestBody {
    pub(super) bytes: Bytes,
    pub(super) lease: ByteLease,
}

/// Why a request's body was not read to its end.
#[derive(Debug)]
pub(super) enum RequestBodyError {
    TransferCoding,
    Trailers,
    TooLarge,
    BudgetExhausted,
    TimedOut,
    ClientLeft,
    Malformed,
}

impl From<axum::Error> for RequestBodyError {
    /// Hyper gives a body it cannot decode, such as a broken chunk, one of these
    /// two kinds. Any other error is the connection's end.
    fn from(error: axum::Error) -> Self {
        let malformed = successors(error.source(), |&error| error.source())
            .filter_map(|error| error.downcast_ref::<io::Error>())
            .any(|error| {
                matches!(
                    error.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData
                )
            });

        if malformed {
            Self::Malformed
        } else {
            Self::ClientLeft
        }
    }
}

impl RequestBodyError {
    /// Why the server does not read the body these `headers` declare, if it does
    /// not. Hyper decodes the transfer coding `chunked`, and accepts others before it.
    pub(super) fn declared(headers: &HeaderMap) -> Option<Self> {
        let mut codings = headers.get_all(TRANSFER_ENCODING).iter();
        let decoded = codings
            .next()
            .is_none_or(|coding| coding.as_bytes().eq_ignore_ascii_case(b"chunked"))
            && codings.next().is_none();

        if !decoded {
            Some(Self::TransferCoding)
        } else if headers.contains_key(TRAILER) {
            Some(Self::Trailers)
        } else {
            None
        }
    }

    pub(super) fn outcome(&self) -> RequestOutcome {
        match self {
            Self::TransferCoding | Self::Trailers | Self::TooLarge | Self::Malformed => {
                RequestOutcome::Rejected
            }
            Self::ClientLeft => RequestOutcome::ClientClosed,
            Self::BudgetExhausted => RequestOutcome::RequestBodyBudgetExhausted,
            Self::TimedOut => RequestOutcome::Timeout,
        }
    }

    pub(super) fn response(&self) -> Response {
        let (status, message) = match self {
            Self::TransferCoding => (
                StatusCode::NOT_IMPLEMENTED,
                "request transfer encoding is not supported\n",
            ),
            Self::Trailers => (
                StatusCode::BAD_REQUEST,
                "request trailers are not supported\n",
            ),
            Self::TooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "request body too large\n"),
            Self::BudgetExhausted => (
                StatusCode::SERVICE_UNAVAILABLE,
                "server busy reading request bodies\n",
            ),
            Self::TimedOut => (StatusCode::REQUEST_TIMEOUT, "request body timed out\n"),
            Self::ClientLeft | Self::Malformed => {
                (StatusCode::BAD_REQUEST, "invalid request body\n")
            }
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
        discard_unread_body(body, headers).await;
        return Err(RequestBodyError::TooLarge);
    }

    let mut bytes = Vec::new();
    let mut lease = ByteLease::new(limits.budget.clone());
    let slow_after = limits.timeout.saturating_mul(SLOW_AFTER_TIMEOUTS);
    let mut kept_up_at = Instant::now();
    let mut kept_up_bytes = 0;
    let mut refusals = limits.refusals.subscribe();
    loop {
        let read = tokio::select! {
            biased;
            () = refusal_after(&mut refusals, kept_up_at, slow_after) => {
                discard_body(body);
                return Err(RequestBodyError::TimedOut);
            }
            read = tokio::time::timeout(limits.timeout, body.frame()) => read,
        };
        let frame = match read {
            Ok(Some(Ok(frame))) => frame,
            Ok(Some(Err(error))) => return Err(error.into()),
            Ok(None) => break,
            Err(_) => {
                drop_body(body).await;
                return Err(RequestBodyError::TimedOut);
            }
        };
        let Ok(chunk) = frame.into_data() else {
            return Err(RequestBodyError::Trailers);
        };
        let refusal = if chunk.len() > limits.size - bytes.len() {
            RequestBodyError::TooLarge
        } else if !lease.try_reserve(chunk.len()) {
            limits.refusals.send_replace(());
            RequestBodyError::BudgetExhausted
        } else {
            bytes.extend_from_slice(&chunk);
            if bytes.len() - kept_up_bytes >= limits.size / 100 {
                kept_up_at = Instant::now();
                kept_up_bytes = bytes.len();
            }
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

/// Waits for the first refusal more than `time` after `start`.
async fn refusal_after(refusals: &mut watch::Receiver<()>, start: Instant, time: Duration) {
    loop {
        refusals
            .changed()
            .await
            .expect("the limits keep the sender");
        if start.elapsed() > time {
            return;
        }
    }
}

/// Discards a body nothing has read from yet.
///
/// A client that expects `100 Continue` may never send its body once it has the
/// response, so what follows could be the next request: that connection closes.
pub(super) async fn discard_unread_body(body: Body, headers: &HeaderMap) {
    if body.is_end_stream() {
        return;
    }
    if headers.contains_key(EXPECT) {
        drop_body(body).await;
    } else {
        discard_body(body);
    }
}

/// Drops the rest of a body, which closes an HTTP/1.1 connection. Hyper gets to
/// see that before the response, so it sends `Connection: close`.
async fn drop_body(body: Body) {
    drop(body);
    tokio::task::yield_now().await;
}

/// Takes the rest of a body off the connection in the background. A client cut
/// off while it sends may never see the response.
fn discard_body(mut body: Body) {
    tokio::spawn(tokio::time::timeout(DISCARD_TIME, async move {
        while let Ok(Some(Ok(_))) = tokio::time::timeout(DISCARD_GAP, body.frame()).await {}
    }));
}
