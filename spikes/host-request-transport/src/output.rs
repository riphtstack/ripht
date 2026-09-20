//! The worker's response transport, shared by the production response session
//! and the native call.

use std::fs::File;
use std::io::{self, Write};
use std::sync::Arc;

use ripht_php_protocol::DEFAULT_FRAME_LIMIT;
use serde::Serialize;

/// One writer over the worker's private response descriptor.
///
/// The production worker keeps its equivalent private to `worker.rs`, so the
/// spike's serve loop owns this copy and hands a clone to both
/// `WorkerResponseSession` (production frames) and the native (spike frames).
/// Nothing locks it: PHP runs on one thread at a time, so a native never
/// writes while a sink is mid-frame.
#[derive(Clone)]
pub struct SharedOutput(Arc<File>);

impl SharedOutput {
    /// Wraps the descriptor that carries response frames.
    pub fn new(file: File) -> Self {
        Self(Arc::new(file))
    }

    /// Writes one length-prefixed JSON frame as a single buffer.
    ///
    /// `ripht_php_protocol::write_frame` issues the prefix, the body, and a
    /// flush as separate writes. Two writers on two threads would interleave
    /// inside a frame. This method sends one buffer so the private frames stay
    /// whole; it does not make the production frames safe against a second
    /// thread, and the spike does not rely on that.
    ///
    /// # Errors
    ///
    /// Serialization failure, a frame above the protocol limit, or a failed
    /// write.
    pub fn write_private<T: Serialize>(&self, frame: &T) -> io::Result<()> {
        let body = serde_json::to_vec(frame).map_err(io::Error::other)?;

        if body.len() > DEFAULT_FRAME_LIMIT {
            return Err(io::Error::other("private frame exceeds the frame limit"));
        }

        let length = u32::try_from(body.len()).map_err(io::Error::other)?;
        let mut buffer = Vec::with_capacity(4 + body.len());

        buffer.extend_from_slice(&length.to_be_bytes());
        buffer.extend_from_slice(&body);

        (&*self.0).write_all(&buffer)
    }
}

impl Write for SharedOutput {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        (&*self.0).write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&*self.0).flush()
    }
}
