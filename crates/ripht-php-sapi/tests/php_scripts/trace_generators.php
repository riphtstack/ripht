<?php

declare(strict_types=1);

namespace Generated;

function step(int $by): int
{
    return $by + 1;
}

function rows(int $count): \Generator
{
    while ($count > 0) {
        step(1);
        yield $count;
        $count = $count > 1 ? $count - 1 : 0.0;
    }

    return 'done';
}

function failing(): \Generator
{
    yield 1;
    throw new \RuntimeException('failed');
}

function guarded(): \Generator
{
    try {
        yield 1;
    } finally {
        step(1);
    }
}

foreach (rows(2) as $row) {
}

try {
    foreach (failing() as $row) {
    }
} catch (\RuntimeException) {
}

$dropped = guarded();
$dropped->current();
unset($dropped);

step(1);
