<?php

declare(strict_types=1);

namespace Acme\TraceDemo;

final readonly class LineItem
{
    public function __construct(
        public string $sku,
        public int $quantity,
    ) {
    }
}

final class Checkout
{
    public function __construct(private readonly Pricing $pricing)
    {
    }

    public function submit(LineItem $item): string
    {
        $quote = $this->pricing->quote($item->sku, $item->quantity);

        return json_encode($quote, JSON_THROW_ON_ERROR);
    }
}
