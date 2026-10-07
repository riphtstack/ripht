<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

use Ripht\Console\Contract\Element;

/**
 * A subordinate body line under the element that names it (a diagnostic message beneath its
 * location, say). Mirrors the Rust engine's `Element::Child`.
 *
 * Not a `readonly class` — the `$kind` hook forbids it; each stored property is `readonly`.
 */
final class Child implements Element
{
    public ElementKind $kind { get => ElementKind::Child; }

    public function __construct(
        public readonly Text $text,
    ) {
    }
}
