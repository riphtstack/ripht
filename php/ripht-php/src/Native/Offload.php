<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The ONE place the `ripht_offload_call` native is touched (the containment boundary,
 * SURFACE.md § Layering) — the offload sibling of {@see Duplex} and {@see Memory}. It queues a
 * NAMED Rust job with a copy of the input and hands back the opaque reactor handle its one reply
 * is read from; a native refusal (an unregistered job name, a socketpair failure, a pool that
 * cannot start) raises {@see ReactorFault}. Nothing else in the library calls
 * `ripht_offload_call` directly.
 *
 * @internal
 */
final class Offload
{
    /**
     * Queue `$job` with `$input` and return the reactor handle the reply is read from. The job set
     * and what its input means are host policy — ripht carries opaque bytes each way.
     */
    public function call(string $job, string $input): int
    {
        $result = ripht_offload_call($job, $input);
        if (($result['ok'] ?? false) !== true) {
            throw ReactorFault::refused('offload_call', $result['reason'] ?? 'unknown');
        }

        return $result['handle'];
    }
}
