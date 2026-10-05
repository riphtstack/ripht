<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The ONE place the `ripht_std_stream` native is touched (the containment boundary,
 * SURFACE.md § Layering) — the standard-stream sibling of {@see Reactor} and
 * {@see Forking}. It hands back the request's opaque handle over a process standard
 * descriptor (0=stdin, 1=stdout, 2=stderr), which the floor registers in the reactor;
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
     * The request's opaque reactor handle over standard `$which` (0=stdin,
     * 1=stdout, 2=stderr). The floor DUPs the std fd on the first call and keeps
     * the handle, so repeated calls return the same handle until it is closed or
     * the request ends.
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
