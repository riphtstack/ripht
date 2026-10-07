<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/**
 * A short visual separator, optionally carrying the verdict for the block that follows it
 * (a {@see RuleStatus}). A bare rule (`status: null`) is just a divider. Mirrors the Rust
 * engine's `Element::Rule`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Rule implements Element
{
    public ElementKind $kind { get => ElementKind::Rule; }

    public function __construct(
        public readonly ?RuleStatus $status = null,
    ) {
    }
}
