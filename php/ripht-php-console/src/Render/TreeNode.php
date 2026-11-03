<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * One visible row of a {@see Tree} — the reducer flattens the tree (honoring the expanded set) into
 * these; the engine draws the indent and the expand/leaf marker from `depth`/`expandable`/`expanded`.
 * Mirrors the Rust engine's `TreeNode`.
 */
final readonly class TreeNode
{
    private const int MAX_DEPTH = 500;

    public function __construct(
        public string $label,
        public int $depth,
        public bool $expandable = false,
        public bool $expanded = false,
    ) {
        Validation::utf8('label', $label);
        if ($depth < 0 || $depth > self::MAX_DEPTH) {
            throw InvalidArgument::value('depth', 'must be between 0 and ' . self::MAX_DEPTH);
        }
        if ($expanded && !$expandable) {
            throw InvalidArgument::value('expanded', 'requires an expandable node');
        }
    }
}
