<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/** A verdict carried by a short structural separator (a {@see Rule}). Mirrors the Rust engine's `RuleStatus`. */
final readonly class RuleStatus
{
    public function __construct(
        public Tone $tone,
        public string $subject,
        public ?string $detail = null,
    ) {}
}
