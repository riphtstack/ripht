<?php

declare(strict_types=1);

namespace Ripht\Console\Native;

/**
 * A fault at the terminal/native boundary — no `Console` capability in the scope, a raw-mode failure,
 * a render-intent the engine refused. Distinct from a unit throwing: a consumer routes it the way it
 * routes a `HostFault`, not as a prompt's own outcome.
 */
final class ConsoleFault extends \RuntimeException
{
    /** No `Console` was carried into the scope a prompt was dispatched in. */
    public static function noConsole(): self
    {
        return new self(
            'no Console capability in scope; dispatch the prompt where a Console is carried '
            . '(e.g. $ctx->withCarried($env)) or pass one to fromEnv()',
        );
    }
}
