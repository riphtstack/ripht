<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

/**
 * One node of the tree a {@see Tree} prompt navigates: a label, the value it yields when chosen, and
 * its children. The consumer builds this nested structure; the prompt flattens the currently-visible
 * nodes for the engine and returns the chosen node's value.
 *
 * @template T
 */
final readonly class TreeItem
{
    /**
     * @param T                    $value
     * @param list<TreeItem<T>>    $children
     */
    public function __construct(
        public string $label,
        public mixed $value,
        public array $children = [],
    ) {}
}
