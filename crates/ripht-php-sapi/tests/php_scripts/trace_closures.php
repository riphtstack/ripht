<?php

declare(strict_types=1);

namespace Closures;

function apply(\Closure $closure, int|string $value): void
{
    $closure($value);
}

function run(): void
{
    apply(fn (int $value): int => $value, 7);
    apply(fn (string $value): string => $value, 'seven');

    $kept = [];
    foreach ([1, 2, 3] as $value) {
        $kept[] = $closure = fn (int $value): float => $value / 2;
        $closure($value);
    }
}

run();
