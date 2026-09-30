<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/**
 * How much of a {@see Layout}'s direction one pane takes: a share of the room left after the fixed
 * panes, or an exact number of columns (in a row) or lines (in a column). Mirrors the Rust engine's
 * `Size`.
 */
final readonly class Size
{
    /** The largest share or extent the wire carries. */
    public const int MAX = 65535;

    private function __construct(
        public bool $grows,
        public int $amount,
    ) {}

    /** A share of the room left, in proportion to the other panes' shares. */
    public static function grow(int $share = 1): self
    {
        return new self(true, self::bounded($share, 'share'));
    }

    /** Exactly `$cells` columns (in a row) or lines (in a column). */
    public static function fixed(int $cells): self
    {
        return new self(false, self::bounded($cells, 'size'));
    }

    private static function bounded(int $amount, string $what): int
    {
        if ($amount < 0 || $amount > self::MAX) {
            throw new \InvalidArgumentException("a layout {$what} must be between 0 and " . self::MAX . ", got {$amount}");
        }

        return $amount;
    }
}
