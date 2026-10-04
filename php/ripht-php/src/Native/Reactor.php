<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The ONLY place the `ripht_*` fd-reactor / offload natives are touched (the
 * containment boundary named in SURFACE.md § Layering). It hands the Scheduler typed
 * values and raises {@see ReactorFault} on any native refusal — no consumer, and
 * nothing else in the library, ever calls a `ripht_*` function directly.
 *
 * Handles are opaque integers minted by the reactor; PHP never sees a raw fd.
 * The process-global poller is opened once, lazily.
 *
 * Ordering invariant: `read`/`write`/`disarm`/`close`/`connectResult` assume the
 * poller is already open — it is opened by whichever of `pipe`/`connect`/`offload`
 * minted the handle they operate on, so they do not re-open it themselves.
 *
 * @internal
 */
final class Reactor
{
    private bool $open = false;

    /** Polls issued with no timeout (blocking until an event), and with one; see {@see pollCounts}. */
    private int $unboundedPolls = 0;

    private int $boundedPolls = 0;

    private int $longestBoundNs = 0;

    private function ensureOpen(): void
    {
        if ($this->open) {
            return;
        }
        $result = ripht_fd_open();
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fd_open: ' . ($result['reason'] ?? 'unknown'));
        }
        $this->open = true;
    }

    /**
     * Mint a connected socket pair; returns its opaque read/write handles.
     *
     * @return array{read: int, write: int}
     */
    public function pipe(): array
    {
        $this->ensureOpen();
        $result = ripht_fd_socketpair();
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fd_socketpair: ' . ($result['reason'] ?? 'unknown'));
        }

        return ['read' => $result['read'], 'write' => $result['write']];
    }

    /**
     * Connect outbound in Rust and return the opaque reactor handle (arm/read/
     * write/close apply, exactly like a socket-pair handle). TLS is
     * unsupported — a refusal there raises `ReactorFault`.
     */
    public function connect(string $host, int $port, bool $tls): int
    {
        $this->ensureOpen();
        $result = ripht_net_connect($host, $port, $tls);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('net_connect: ' . ($result['reason'] ?? 'unknown'));
        }

        return $result['handle'];
    }

    /**
     * Confirm the outcome of a connect initiated by {@see connect}: reads the
     * socket's pending `SO_ERROR` and raises `ReactorFault` if the connection
     * failed. Call it only AFTER a writable readiness event on the handle — before
     * the socket is writable `SO_ERROR` is still `0` and this would report a
     * premature success.
     */
    public function connectResult(int $handle): void
    {
        $result = ripht_net_connect_result($handle);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('net_connect_result: ' . ($result['reason'] ?? 'unknown'));
        }
    }

    public function arm(int $handle, bool $readable, bool $writable): void
    {
        $this->ensureOpen();
        $result = ripht_fd_arm($handle, $readable, $writable);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fd_arm: ' . ($result['reason'] ?? 'unknown'));
        }
    }

    public function disarm(int $handle): void
    {
        $result = ripht_fd_disarm($handle);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fd_disarm: ' . ($result['reason'] ?? 'unknown'));
        }
    }

    /**
     * Block until a handle is ready or the (nullable) relative-ns timeout elapses;
     * `null` blocks indefinitely. Returns the readiness facts.
     *
     * @return list<array{handle: int, readable: bool, writable: bool}>
     */
    public function poll(?int $timeoutNs): array
    {
        $this->ensureOpen();
        if ($timeoutNs === null) {
            $this->unboundedPolls++;
        } else {
            $this->boundedPolls++;
            $this->longestBoundNs = max($this->longestBoundNs, $timeoutNs);
        }
        $result = ripht_fd_poll($timeoutNs);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fd_poll: ' . ($result['reason'] ?? 'unknown'));
        }

        return $result['events'];
    }

    /**
     * How the loop has polled so far: with no timeout, with one, and the longest timeout in
     * nanoseconds. Lets a test see that a hold blocks without a bound.
     *
     * @return array{unbounded: int, bounded: int, longestBoundNs: int}
     */
    public function pollCounts(): array
    {
        return ['unbounded' => $this->unboundedPolls, 'bounded' => $this->boundedPolls, 'longestBoundNs' => $this->longestBoundNs];
    }

    public function read(int $handle, int $max): string
    {
        $result = ripht_fd_read($handle, $max);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fd_read: ' . ($result['reason'] ?? 'unknown'));
        }

        return $result['data'];
    }

    public function write(int $handle, string $data): int
    {
        $result = ripht_fd_write($handle, $data);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fd_write: ' . ($result['reason'] ?? 'unknown'));
        }

        return $result['written'];
    }

    public function close(int $handle): void
    {
        $result = ripht_fd_close($handle);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fd_close: ' . ($result['reason'] ?? 'unknown'));
        }
    }

    /**
     * Half-close a socket handle's write side (`SHUT_WR`): the far side reads EOF while
     * this side keeps reading. A std-stream handle refuses with `not_socket`.
     */
    public function shutdownWrite(int $handle): void
    {
        $result = ripht_fd_shutdown_write($handle);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('fd_shutdown_write: ' . ($result['reason'] ?? 'unknown'));
        }
    }

    /**
     * Offload `$workUnits` iterations of a pure-Rust busy loop to a detached OS
     * thread (OFF the carrier thread, never entering the engine). Returns the read
     * handle that becomes readable when the thread finishes — arm + park on it.
     */
    public function offload(int $workUnits): int
    {
        $this->ensureOpen();
        $result = ripht_offload_thread($workUnits);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('offload_thread: ' . ($result['reason'] ?? 'unknown'));
        }

        return $result['handle'];
    }
}
