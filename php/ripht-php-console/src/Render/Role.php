<?php

declare(strict_types=1);

namespace Ripht\Console\Render;

/**
 * The role one styled part of a {@see Text} is drawn in. The engine's theme decides what each role
 * looks like, as it does for {@see Tone}, so a consumer never names a color. Mirrors the Rust engine's
 * `Role`.
 *
 * Backed by the lowercase wire token the Rust decoder matches on, which is also the markup tag in
 * {@see Text::markup()}.
 */
enum Role: string
{
    case Plain = 'plain';
    case Accent = 'accent';
    case Muted = 'muted';
    case Success = 'success';
    case Info = 'info';
    case Warn = 'warn';
    case Error = 'error';
    case Prompt = 'prompt';
    case Strong = 'strong';
}
