<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The ONE place the `ripht_std_stream` native is touched (the containment boundary,
 * SURFACE.md § Layering) — the standard-stream sibling of {@see Reactor} and
 * {@see Forking}. It registers a duplicate of a process standard descriptor
 * (0=stdin, 1=stdout, 2=stderr) in the reactor and hands back the opaque handle;
 * a native refusal (an invalid `which`, a dup/fcntl failure) raises
 * {@see ReactorFault}, never a value leaking past this boundary. Nothing else in
 * the library calls `ripht_std_stream` directly.
 *
 * The returned handle is an ordinary reactor handle — the SAME opaque int a
 * socketpair or `ripht_net_connect` returns — so `ripht_fd_arm`/`poll`/`read`/
 * `write`/`close` (and therefore {@see \Ripht\Io}) all apply unchanged.
 *
 * @internal
 */
final class Std
{
    /**
     * Register a reactor handle over standard `$which` (0=stdin, 1=stdout,
     * 2=stderr) and return its opaque handle. Each call DUPs the std fd afresh in
     * Rust, so the caller ({@see \Ripht\Std}) memoizes to dup once per stream per
     * process rather than leaking a descriptor on every call.
     */
    public function stream(int $which): int
    {
        $result = ripht_std_stream($which);
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('std_stream: ' . ($result['reason'] ?? 'unknown'));
        }

        return $result['handle'];
    }
}
