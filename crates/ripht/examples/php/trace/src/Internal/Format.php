<?php

declare(strict_types=1);

namespace Acme\TraceDemo\Internal;

final class Format
{
    public static function pad(string $label, int $width = 12): string
    {
        return str_pad($label, $width);
    }
}
