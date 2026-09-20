//! roadmap item spike: can a PHP native call blocked inside an active worker
//! request send a request to the host and receive the host's reply, without
//! corrupting the response framing, delaying `Control` frames, or breaking
//! deadline, client-close, or shutdown handling?
//!
//! PASS needs all seven conditions in the work order; any one KILL condition
//! ends the synchronous design. The verdict and its measurements live in
//! `VERDICT.txt` beside this crate.
//!
//! # How the fixture layers on protocol v6 without editing it
//!
//! Protocol v6 has no worker-initiated frame and no mid-request host reply,
//! and the production readers refuse a frame kind they do not know. So the
//! spike carries two spike-private kinds on the existing length-prefixed JSON
//! codec and leaves the production crates untouched:
//!
//! - worker to host, on the worker's response transport, interleaved with the
//!   production response frames: `host_request` and `wait_ended`
//!   ([`frames::SpikeWorkerFrame`]);
//! - host to worker, on stdin: `host_reply` ([`frames::SpikeHostFrame`]).
//!
//! Stdin reaches the production `WorkerInput` reader through [`mailbox::spawn_demux`],
//! which peels `host_reply` frames off and forwards every other frame byte for
//! byte. A production protocol v7 would make `host_reply` a `WorkerInputFrame`
//! variant instead, and the demux thread would disappear into `read_inputs`.

pub mod census;
pub mod frames;
pub mod host_call;
pub mod mailbox;
pub mod output;
