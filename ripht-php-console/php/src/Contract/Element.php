<?php

declare(strict_types=1);

namespace Ripht\Console\Contract;

use Ripht\Console\Render\ElementKind;

/**
 * One node of a render-intent tree. A component computes interaction state and builds an
 * `Element` tree (the mirror of the Rust engine's `element.rs`); the tree is emitted as a
 * versioned wire value and the Rust engine turns it into width-aware, unicode-correct
 * bytes. PHP never builds ANSI.
 *
 * A CLOSED, sealed vocabulary: the only implementations are the variant classes in
 * `Ripht\Console\Render`. A consumer composes from the ratified variant set and NEVER
 * subclasses `Element` — inventing a render primitive is mechanism (a ratified addition to
 * {@see ElementKind} + the surface), not a consumer extension. Branch on `$kind`, then read
 * the matching variant's fields — the same idiom as {@see TerminalEvent} and `Completion`.
 */
interface Element
{
    public ElementKind $kind { get; }
}
