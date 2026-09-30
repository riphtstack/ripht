<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Config\Redact as ConfigRedact;

/**
 * The shape of a config slice with none of its values: every key kept, every leaf value
 * replaced by {@see ConfigRedact::MASK}, a nested array reduced the same way. `AppEntry` and
 * `Boot` return it from `__debugInfo`, so `var_dump` and `print_r` show which keys an app was
 * given and never what they hold.
 *
 * @internal
 */
final class Redact
{
    /**
     * @param array<array-key, mixed> $values
     * @return array<array-key, mixed>
     */
    public static function shape(array $values): array
    {
        return array_map(
            static fn (mixed $value): mixed => is_array($value) ? self::shape($value) : ConfigRedact::MASK,
            $values,
        );
    }
}
