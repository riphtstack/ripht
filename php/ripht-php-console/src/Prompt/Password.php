<?php

declare(strict_types=1);

namespace Ripht\Console\Prompt;

/**
 * A password prompt — an {@see Input} with masking on. A thin named factory: the behavior (the reducer,
 * the run loop) is `Input`'s; only the render masks each character. Returns the entered string.
 */
final class Password
{
    /** Build a masked input from the scope's carried terminal capability. */
    public static function fromEnv(mixed $carried, string $label): Input
    {
        return Input::fromEnv($carried, $label, mask: true);
    }
}
