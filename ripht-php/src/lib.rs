//! ripht-php — the Rust host half (contract-first sandbox).
//!
//! Registers the frozen `ripht_*` native contract (CONTRACT.md) — the fd
//! reactor, the CPU offload, and the process-events wait, promoted verbatim from
//! the proven reactor-wait-bridge spike — and provides a `host` helper to run a
//! PHP entrypoint. The ripht-php LIBRARY is PHP (see `php/`, namespace `Ripht\`);
//! it calls these natives only through its own `Ripht\Native\*` adapters.
//!
//! This host is the contract-first bridge: when P1 registers these natives inside
//! `ripht`, the host is swapped out with zero change to the PHP library.

pub mod duplex;
pub mod fingerprint;
pub mod host;
pub mod native;
pub mod protocol;
pub mod reactor;
