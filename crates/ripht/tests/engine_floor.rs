//! The runtime floor's engine entry, fork, preamble, and shutdown, end to end.
//!
//! The cases fork the engine process. The ones that read Unix process state
//! (stdin, key-file modes, `SIGPIPE`) run on Unix only; the rest run everywhere.

#[path = "engine_floor/cases.rs"]
mod cases;

use cases::main;
