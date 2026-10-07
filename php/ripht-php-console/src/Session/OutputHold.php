<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

/**
 * A bounded holder for script output while a console session is open. Pure: no runtime, no terminal.
 *
 * While a session is open the terminal belongs to the Rust handler, which draws the live region. A
 * stray `echo` written to the same terminal would interleave with that drawing and corrupt it, so the
 * session installs {@see self::hold()} as an output-buffer handler: every chunk is kept here and nothing
 * reaches the terminal. The held bytes are written once the session has closed and the terminal is
 * PHP's again.
 *
 * Memory stays bounded: past `$capacity` bytes the rest is counted and dropped, and
 * {@see self::overflowed()} turns true so the session can fail the next console call instead of
 * losing output silently.
 */
final class OutputHold
{
    /** The default bound on held output, in bytes (1 MiB). */
    public const int CAPACITY = 1024 * 1024;

    private string $held = '';

    private int $dropped = 0;

    public function __construct(
        private readonly int $capacity = self::CAPACITY,
    ) {
    }

    /**
     * Keeps as much of `$chunk` as fits under the capacity and counts the rest as dropped. Always
     * returns `''`, so the output buffer this handles passes nothing on to the terminal.
     */
    public function hold(string $chunk): string
    {
        $kept = substr($chunk, 0, max(0, $this->capacity - strlen($this->held)));
        $this->held .= $kept;
        $this->dropped += strlen($chunk) - strlen($kept);

        return '';
    }

    public function held(): string
    {
        return $this->held;
    }

    public function dropped(): int
    {
        return $this->dropped;
    }

    public function overflowed(): bool
    {
        return $this->dropped > 0;
    }
}
