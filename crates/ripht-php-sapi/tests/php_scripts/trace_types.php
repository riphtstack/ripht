<?php

declare(strict_types=1);

namespace Typed;

final class Invoice
{
    public function __construct(public readonly int $cents)
    {
    }
}

function greet(string $name): string
{
    return "Hello, {$name}";
}

function total(Invoice $invoice, ?float $tax = null, int ...$fees): int
{
    return $invoice->cents + array_sum($fees);
}

function refuse(): void
{
    throw new \RuntimeException('refused');
}

greet('Ana');
greet('Mira');
total(new Invoice(1200));
total(new Invoice(800), 0.2, 50, 75);
try {
    refuse();
} catch (\RuntimeException) {
}
