<?php

declare(strict_types=1);

namespace Ripht\Console\Terminal;

use Ripht\Console\Contract\TerminalEvent;
use Ripht\Console\Exception\InvalidArgument;

/**
 * A key press: EITHER a named {@see KeyCode} (`$code` set, `$char` null) OR a printable
 * character (`$char` set, `$code` null) — exactly one is non-null. The modifier flags
 * are always present. Ctrl-C surfaces here (`$char === 'c'`, `$ctrl === true`) and §8 of
 * the surface translates it to a Context cancellation while a prompt owns raw mode.
 *
 * Not a `readonly class`: the `$kind` tag is a virtual property hook and PHP forbids
 * hooks on readonly, so immutability lives on each stored `readonly` promoted property —
 * the same pattern as ripht-php's Completion variants.
 */
final class KeyEvent implements TerminalEvent
{
    public TerminalEventKind $kind { get => TerminalEventKind::Key; }

    public function __construct(
        public readonly ?KeyCode $code,
        public readonly ?string $char,
        public readonly bool $ctrl = false,
        public readonly bool $alt = false,
        public readonly bool $shift = false,
        public readonly bool $meta = false,
        /** In a capture session, the id of the press this key answers; null from a terminal. */
        public readonly ?int $seq = null,
    ) {
        if (($code === null) === ($char === null)) {
            throw InvalidArgument::value('key', 'must contain exactly one code or character');
        }
        if ($char !== null && (!mb_check_encoding($char, 'UTF-8') || mb_strlen($char, 'UTF-8') !== 1)) {
            throw InvalidArgument::value('char', 'must be one UTF-8 character');
        }
        if ($seq !== null && $seq < 0) {
            throw InvalidArgument::value('seq', 'must be nonnegative');
        }
    }
}
