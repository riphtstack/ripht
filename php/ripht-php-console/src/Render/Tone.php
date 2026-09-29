<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/**
 * What a piece of output means, independent of how it is colored. The conventional
 * terminal meanings are fixed here so a tool's accent is never red/yellow/green/blue:
 * telling an error from a note must not require learning a palette. The engine owns the
 * color for every tone, so no consumer ever names a hex. Mirrors the Rust engine's `Tone`.
 *
 * Backed by the lowercase wire token the Rust render-intent decoder matches on.
 */
enum Tone: string
{
    case Success = 'success';
    case Info = 'info';
    case Warn = 'warn';
    case Error = 'error';
    case Muted = 'muted';
    case Prompt = 'prompt';
}
