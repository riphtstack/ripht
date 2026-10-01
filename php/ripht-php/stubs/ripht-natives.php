<?php

declare(strict_types=1);

/**
 * PHPStan stubs for the frozen `ripht_*` native contract (CONTRACT.md). The `ripht`
 * runtime floor registers these functions at runtime; they are NOT autoloaded and NOT
 * executed here. This file only tells the analyzer their signatures and exact return
 * shapes, so `Ripht\Native\*` — the one place natives are touched — types at PHPStan
 * level max.
 *
 * Every native returns an associative array: an `ok` shape on success, or the shared
 * refusal shape `{protocol, kind: 'refused', reason}` (no `ok` key). The adapter
 * branches on `($r['ok'] ?? false) === true`.
 */

/** @return array{ok: true}|array{protocol: int, kind: string, reason: string} */
function ripht_fd_open(): array {}

/** @return array{ok: true, read: int, write: int}|array{protocol: int, kind: string, reason: string} */
function ripht_fd_socketpair(): array {}

/** @return array{ok: true}|array{protocol: int, kind: string, reason: string} */
function ripht_fd_arm(int $handle, bool $readable, bool $writable): array {}

/** @return array{ok: true}|array{protocol: int, kind: string, reason: string} */
function ripht_fd_disarm(int $handle): array {}

/** @return array{ok: true, events: list<array{handle: int, readable: bool, writable: bool}>}|array{protocol: int, kind: string, reason: string} */
function ripht_fd_poll(?int $timeout_ns = null): array {}

/** @return array{ok: true, data: string}|array{protocol: int, kind: string, reason: string} */
function ripht_fd_read(int $handle, int $max): array {}

/** @return array{ok: true, written: int}|array{protocol: int, kind: string, reason: string} */
function ripht_fd_write(int $handle, string $data): array {}

/** @return array{ok: true}|array{protocol: int, kind: string, reason: string} */
function ripht_fd_close(int $handle): array {}

/** @return array{ok: true}|array{protocol: int, kind: string, reason: string} */
function ripht_fd_shutdown_write(int $handle): array {}

/**
 * Std-streaming: register a DUP of a process standard descriptor
 * (0=stdin, 1=stdout, 2=stderr) as an opaque reactor handle usable with the fd ops.
 *
 * @return array{ok: true, handle: int}|array{protocol: int, kind: string, reason: string}
 */
function ripht_std_stream(int $which): array {}

/** @return array{ok: true, handle: int}|array{protocol: int, kind: string, reason: string} */
function ripht_offload_thread(int $work_units): array {}

/** @return array{ok: true, handle: int}|array{protocol: int, kind: string, reason: string} */
function ripht_net_connect(string $host, int $port, bool $tls): array {}

/** @return array{ok: true}|array{protocol: int, kind: string, reason: string} */
function ripht_net_connect_result(int $handle): array {}

/**
 * Rust-owned forking: spawn a fresh sibling process over an inherited socketpair and
 * return the parent-end reactor handle plus the child pid. PHP writes the init frame
 * over `handle`, parks on it for the reply, and reaps `pid`.
 *
 * @return array{ok: true, handle: int, pid: int}|array{protocol: int, kind: string, reason: string}
 */
function ripht_process_run(): array {}

/**
 * Kill exactly `$pid`, a child `ripht_process_run` spawned and this process has not
 * reaped: `SIGKILL` on Unix, `TerminateProcess` on its process handle on Windows. A pid
 * reaped here answers `{ok: true}` and is not signaled; any other pid is refused
 * `unknown_process`.
 *
 * @return array{ok: true}|array{protocol: int, kind: string, reason: string}
 */
function ripht_process_kill(int $pid): array {}

/**
 * Wait for exactly `$pid`, a child `ripht_process_run` spawned, and reap it: `exit` when
 * it exited, `signal` when a signal ended it, neither when it was reaped before. Any other
 * pid is refused `unknown_process` without a wait.
 *
 * @return array{ok: true, exit?: int, signal?: int}|array{protocol: int, kind: string, reason: string}
 */
function ripht_process_reap(int $pid): array {}

/** End this process at once: SIGKILL to itself, with no PHP shutdown or engine teardown. */
function ripht_process_hard_exit(): never {}

/**
 * Duplex: open a persistent bidirectional channel to a NAMED Rust endpoint, minting
 * a socketpair and handing one end to the endpoint's handler thread; returns the opaque
 * reactor handle for the PHP end (`ripht_fd_arm`/`poll`/`read`/`write`/`close` all apply).
 * The endpoint set and frame schema are consumer policy; ripht carries opaque bytes.
 * Refuses `unknown_endpoint` for an unregistered name.
 *
 * @return array{ok: true, handle: int}|array{protocol: int, kind: string, reason: string}
 */
function ripht_duplex_open(string $endpoint): array {}

/**
 * Operation fingerprint: mint a per-message HMAC over the canonical wire body.
 * Refuses `secret_unavailable` when no secret is installed (fail-closed).
 *
 * @return array{ok: true, fp: string}|array{protocol: int, kind: string, reason: string}
 */
function ripht_fingerprint_mint(string $canonical_body): array {}

/**
 * Operation fingerprint: recompute the MAC over the canonical body and
 * CONSTANT-TIME compare to `$fp`. `{ok: true}` on a match, else a refusal with reason
 * `fingerprint_invalid` or `secret_unavailable`.
 *
 * @return array{ok: true}|array{protocol: int, kind: string, reason: string}
 */
function ripht_fingerprint_verify(string $canonical_body, string $fp): array {}

/**
 * Process memory: the resident set size of the whole process and its peak, in bytes, plus
 * the Rust heap counters (`rust_used`, `rust_allocations`, `rust_allocated_total`) when the
 * host binary installs the counting allocator. Refuses `rss_unavailable: <os error>` when the
 * kernel read fails.
 *
 * @return array{ok: true, rss: int, peak_rss: int, rust_used?: int, rust_allocations?: int, rust_allocated_total?: int}|array{protocol: int, kind: string, reason: string}
 */
function ripht_process_memory(): array {}

/**
 * Offload jobs: queue the NAMED Rust job with a copy of `$input`; the returned handle becomes
 * readable with the one reply (`[0x00][bytes]` ok, `[0x01][message]` job error, `[0x02]` panic),
 * then EOF. Refuses `unknown_job`, a socketpair reason, or `offload_queue: <reason>`.
 *
 * @return array{ok: true, handle: int}|array{protocol: int, kind: string, reason: string}
 */
function ripht_offload_call(string $job, string $input): array {}
