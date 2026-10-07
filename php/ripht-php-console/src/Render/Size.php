<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Exception\InvalidArgument;

/**
 * How much of a {@see Layout}'s direction one pane takes: a share of the room left after the fixed
 * and fitting panes, an exact number of columns (in a row) or lines (in a column), or as much as its
 * content takes. Mirrors the Rust engine's `Size`.
 */
final readonly class Size
{
    /** The largest share or extent the wire carries. */
    public const int MAX = 65535;

    private function __construct(
        public SizeKind $kind,
        public int $amount,
    ) {
    }

    /** A share of the room left, in proportion to the other panes' shares. */
    public static function grow(int $share = 1): self
    {
        return new self(SizeKind::Grow, self::bounded($share, 'share'));
    }

    /** Exactly `$cells` columns (in a row) or lines (in a column). */
    public static function fixed(int $cells): self
    {
        return new self(SizeKind::Fixed, self::bounded($cells, 'size'));
    }

    /** As many columns (in a row) or lines (in a column) as the pane's content takes; `amount` is unused. */
    public static function fit(): self
    {
        return new self(SizeKind::Fit, 0);
    }

    private static function bounded(int $amount, string $what): int
    {
        if ($amount < 0 || $amount > self::MAX) {
            throw InvalidArgument::value("layout {$what}", 'must be between 0 and ' . self::MAX . ", got {$amount}");
        }

        return $amount;
    }
}
