<?php

declare(strict_types=1);

// PHPStan stubs for the frozen `ripht_*` native contract (CONTRACT.md). These
// functions are registered at runtime by the host (the sandbox host now, ripht/P1
// later); they are NOT autoloaded and NOT executed here. This file only tells the
// analyzer their signatures and exact return shapes, so `Ripht\Native\*` — the one
// place natives are touched — types at PHPStan level max.
//
// Every native returns an associative array: an `ok` shape on success, or the
// shared refusal shape `{protocol, kind: 'refused', reason}` (no `ok` key). The
// adapter branches on `($r['ok'] ?? false) === true`.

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

/** @return array{ok: true, handle: int}|array{protocol: int, kind: string, reason: string} */
function ripht_offload_thread(int $work_units): array {}

/** @return array{ok: true, handle: int}|array{protocol: int, kind: string, reason: string} */
function ripht_net_connect(string $host, int $port, bool $tls): array {}

/** @return array{ok: true}|array{protocol: int, kind: string, reason: string} */
function ripht_net_connect_result(int $handle): array {}
