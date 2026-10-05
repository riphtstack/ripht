<?php

declare(strict_types=1);

namespace Ripht\Runtime;

/**
 * A fiber's entry in the scheduler's binding map: the context it runs under, and how many
 * times it resumed from a park while bound to it. The count moves onto the context's chain
 * when the binding ends ({@see Context::absorbWakes}), so a resume costs one increment here.
 *
 * @internal
 */
final class Binding
{
    public int $wakes = 0;

    public function __construct(
        public readonly Context $context,
    ) {}
}
