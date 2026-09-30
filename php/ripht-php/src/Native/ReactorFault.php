<?php

declare(strict_types=1);

namespace Ripht\Native;

/**
 * A refusal from the `ripht_*` native boundary (the reactor could not perform the
 * operation: `unknown_handle`, `reactor_not_open`, a poller error). This is an
 * INFRASTRUCTURE failure of the host, not application code throwing — the
 * mechanism raises it, and the supervision layer maps it to a `HostFault`
 * completion, never a unit-body `Threw`. Kept distinct from every application
 * exception for exactly that routing. Public, unlike the `Native\*` adapters: it escapes
 * {@see \Ripht\Duplex}, {@see \Ripht\Net}, and {@see \Ripht\Offload}, so a consumer may catch it.
 */
final class ReactorFault extends \RuntimeException
{
    /** A native refused `$operation` with `$reason`. */
    public static function refused(string $operation, string $reason): self
    {
        return new self("{$operation}: {$reason}");
    }
}
