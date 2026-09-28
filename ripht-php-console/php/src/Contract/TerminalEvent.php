<?php

declare(strict_types=1);

namespace Ripht\Console\Contract;

use Ripht\Console\Terminal\TerminalEventKind;

/**
 * One event read from the terminal-event channel — a key, a mouse action, a resize, a
 * focus change, a paste, or an interrupt. The channel is a plain `Ripht\Channel` fed by
 * the reactor (kernel-woken, zero-poll); a prompt parks on `receive()` and gets these.
 *
 * Sealed: the only implementations are the variant classes in this namespace, each
 * carrying its own typed, non-null fields. A consumer branches on `$kind` (a
 * {@see TerminalEventKind}) and then reads the matching variant's fields, exactly as it
 * reads a `Completion`. A single event class with nullable-per-kind fields would force
 * null checks the sealed form avoids.
 */
interface TerminalEvent
{
    public TerminalEventKind $kind { get; }
}
