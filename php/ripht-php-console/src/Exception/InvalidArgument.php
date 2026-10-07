<?php

declare(strict_types=1);

namespace Ripht\Console\Exception;

final class InvalidArgument extends \InvalidArgumentException implements Failure
{
    public static function value(
        string $name,
        string $reason,
        ?\Throwable $previous = null,
    ): self {
        return new self("{$name} {$reason}", 0, $previous);
    }

    public static function markup(string $reason, ?\Throwable $previous = null): self
    {
        return new self("console text markup: {$reason}", 0, $previous);
    }
}
