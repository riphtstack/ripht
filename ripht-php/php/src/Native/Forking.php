<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The one place the `ripht_process_run` native is touched (the containment boundary,
 * SURFACE.md § Layering) — the Rust-owned-forking sibling of {@see Reactor}. It spawns a
 * fresh sibling process and hands back the parent-end reactor handle plus the child
 * pid; the caller ({@see \Ripht\Runtime\Context::runProcess}) writes the init frame
 * over the handle, parks on it for the reply, and reaps the pid. A native refusal
 * (spawn failure, current-exe unavailable) raises {@see ReactorFault} — never a value
 * leaking past this boundary.
 *
 * @internal
 */
final class Forking
{
    /**
     * Spawn a fresh sibling and return its parent-end handle and pid.
     *
     * @return array{handle: int, pid: int}
     */
    public function run(): array
    {
        $result = ripht_process_run();
        if (($result['ok'] ?? false) !== true) {
            throw new ReactorFault('process_run: ' . ($result['reason'] ?? 'unknown'));
        }

        return ['handle' => $result['handle'], 'pid' => $result['pid']];
    }
}
