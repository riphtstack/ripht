<?php

declare(strict_types=1);

namespace Ripht\Console\Session;

use Ripht\Console\Contract\Inbound;

/**
 * One frame a capture session drew: the plain text of everything rendered before the flush whose id
 * is `$seq`.
 */
final readonly class CapturedFrame implements Inbound
{
    public function __construct(
        public int $seq,
        public string $text,
    ) {
    }
}
