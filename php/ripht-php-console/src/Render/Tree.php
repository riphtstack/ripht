<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;
use Ripht\Console\Exception\InvalidArgument;
use Ripht\Console\Validation;

/**
 * A navigable tree: the visible nodes (flattened by the reducer, honoring the expanded set) and the
 * active row. The engine owns the indent, the expand/collapse and leaf markers, and the highlight.
 * Mirrors the Rust engine's `Element::Tree`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Tree implements Element
{
    public ElementKind $kind { get => ElementKind::Tree; }

    /** @param list<TreeNode> $nodes */
    public function __construct(
        public readonly array $nodes,
        public readonly int $cursor,
    ) {
        Validation::instances('nodes', $nodes, TreeNode::class);
        if ($cursor < 0 || ($nodes === [] ? $cursor !== 0 : $cursor >= count($nodes))) {
            throw InvalidArgument::value('cursor', 'must index the visible nodes');
        }
    }
}
