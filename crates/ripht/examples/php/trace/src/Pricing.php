<?php

declare(strict_types=1);

namespace Acme\TraceDemo;

use Acme\TraceDemo\Internal\Format;
use PDO;

final class Pricing
{
    public function __construct(private readonly PDO $db)
    {
    }

    /**
     * @return array{sku: string, label: string, quantity: int, totalCents: int}
     */
    public function quote(string $sku, int $quantity): array
    {
        $statement = $this->db->prepare('SELECT unit_cents FROM catalog WHERE sku = :sku');
        $statement->execute([':sku' => $sku]);
        $row = $statement->fetch(PDO::FETCH_ASSOC);
        $unitCents = is_array($row) ? (int) $row['unit_cents'] : 0;

        return [
            'sku' => $sku,
            'label' => Format::pad($sku),
            'quantity' => $quantity,
            'totalCents' => $unitCents * $quantity,
        ];
    }
}
