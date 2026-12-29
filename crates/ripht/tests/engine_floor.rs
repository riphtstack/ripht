//! The runtime floor's engine entry, PHP children, preamble, and shutdown, end to end.
//!
//! Each case runs in a process of its own. The ones that read Unix process state
//! (stdin, key-file modes, `SIGPIPE`) run on Unix only; the rest run everywhere.

#[path = "engine_floor/cases.rs"]
mod cases;

use cases::main;
