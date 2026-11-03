<?php

declare(strict_types=1);

namespace Ripht\Console\Exception;

use Ripht\Console\Contract\Element;

final class LogicFault extends \LogicException implements Failure
{
    public static function element(
        Element $element,
    ): self {
        return new self('no wire encoding for element: ' . $element::class);
    }

    public static function captureOnly(): self
    {
        return new self('frames are only drawn by a capture session');
    }

    public static function consoleImplementation(): self
    {
        return new self('the session did not provide a DuplexConsole');
    }

    public static function treeSelection(): self
    {
        return new self('the tree submitted without an active node');
    }

    public static function outputBuffer(
        string $reason,
        ?\Throwable $previous = null,
    ): self {
        return new self("console output buffer {$reason}", 0, $previous);
    }
}
