<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/**
 * One visible row of a {@see Tree} — the reducer flattens the tree (honoring the expanded set) into
 * these; the engine draws the indent and the expand/leaf marker from `depth`/`expandable`/`expanded`.
 * Mirrors the Rust engine's `TreeNode`.
 */
final readonly class TreeNode
{
    public function __construct(
        public string $label,
        public int $depth,
        public bool $expandable = false,
        public bool $expanded = false,
    ) {}
}
