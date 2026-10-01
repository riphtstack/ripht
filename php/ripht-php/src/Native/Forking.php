<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * The one place the `ripht_process_*` natives are touched (the containment boundary,
 * SURFACE.md § Layering) — the Rust-owned-forking sibling of {@see Reactor}. It spawns a
 * fresh sibling process and hands back the parent-end reactor handle plus the child
 * pid; the caller ({@see \Ripht\Runtime\Context::runProcess}) writes the init frame
 * over the handle, parks on it for the reply, and reaps the pid. Kill and reap act on
 * exactly a pid {@see run} returned, and a spawned child ends itself with
 * {@see hardExit}. A native refusal (spawn failure, current-exe unavailable, a pid the
 * floor did not spawn) raises {@see ReactorFault} — never a value leaking past this
 * boundary.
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

    /** Kill the spawned child `$pid` (`SIGKILL` on Unix, its process handle on Windows); a child already reaped is left alone. */
    public function kill(int $pid): void
    {
        $result = ripht_process_kill($pid);
        if (($result['ok'] ?? false) !== true) {
            throw ReactorFault::refused('process_kill', $result['reason'] ?? 'unknown');
        }
    }

    /**
     * Wait for the spawned child `$pid` to end and reap it: its exit status, the signal
     * that ended it, or neither when it was reaped before.
     *
     * @return array{exit?: int, signal?: int}
     */
    public function reap(int $pid): array
    {
        $result = ripht_process_reap($pid);
        if (($result['ok'] ?? false) !== true) {
            throw ReactorFault::refused('process_reap', $result['reason'] ?? 'unknown');
        }
        unset($result['ok']);

        return $result;
    }

    /** End this process at once, without PHP shutdown or engine teardown. */
    public function hardExit(): never
    {
        ripht_process_hard_exit();
    }
}
