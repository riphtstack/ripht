//! Lifecycle phases whose timeouts the host enforces.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Lifecycle phase named by [`RuntimeError::DeadlineOverflow`](crate::RuntimeError::DeadlineOverflow).
pub enum TimeoutPhase {
    /// Worker process spawn and readiness handshake.
    Startup,
    /// End-to-end execution of one PHP request.
    Request,
}
