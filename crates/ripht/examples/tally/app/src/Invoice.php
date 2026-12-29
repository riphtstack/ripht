<?php

declare(strict_types=1);

namespace Tally;

use function sprintf;

/**
 * A sample invoice: the same number has the same customer and total each time.
 */
final readonly class Invoice
{
    private const array CUSTOMERS = ['Cedar Cable', 'Pine Pumps', 'Maple Metal'];

    private function __construct(
        public int $number,
        public string $customer,
        public int $cents,
    ) {
    }

    public static function numbered(int $number): self
    {
        return new self($number, self::CUSTOMERS[$number % 3], 2_000 + $number * 25);
    }

    public function total(): string
    {
        return sprintf('%.2f', $this->cents / 100);
    }
}
