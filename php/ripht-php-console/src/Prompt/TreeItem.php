<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

use Ripht\Console\Validation;

/**
 * One node of the tree a {@see Tree} prompt navigates: a label, the value it yields when chosen, and
 * its children. The consumer builds this nested structure; the prompt flattens the currently-visible
 * nodes for the engine and returns the chosen node's value.
 *
 * @template T
 */
final readonly class TreeItem
{
    public string $label;

    /** @var list<TreeItem<T>> */
    public array $children;

    /** @var T */
    public mixed $value;

    /**
     * @param T                    $value
     * @param list<TreeItem<T>>    $children
     */
    public function __construct(
        string $label,
        mixed $value,
        array $children = [],
    ) {
        Validation::utf8('tree item label', $label);
        $this->label = $label;
        $this->value = $value;
        $this->children = Validation::instances('tree item children', $children, self::class);
    }
}
