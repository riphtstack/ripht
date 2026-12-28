//! The two streams a program writes to, kept apart so a pipe receives the answer alone.

/// Which of the two streams output goes to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stream {
    /// The answer. Goes to stdout, survives a pipe.
    Answer,
    /// Everything reported about producing it. Goes to stderr.
    Commentary,
}
