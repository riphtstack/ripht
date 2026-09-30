<?php

declare(strict_types=1);

namespace Ripht\Fixtures;

use Ripht\Contract\Context;
use Ripht\Contract\Runnable;

/**
 * Returns the named sample value, so one unit covers every value shape whose crossing
 * a deterministic and a real crossing must reply to identically.
 */
final readonly class ReturnsSample implements Runnable
{
    public function __construct(
        public string $sample,
    ) {}

    public function __invoke(Context $context): mixed
    {
        return match ($this->sample) {
            'float' => 2.0,
            'negative_zero' => -0.0,
            'enum' => Heat::Hot,
            'nested' => ['outer' => ['point' => new Point(1, 2), 'list' => [1, 2.5, 'three']]],
            'closure' => ['run' => static fn (): int => 1],
            'infinite' => ['ratio' => INF],
            default => throw new \InvalidArgumentException("unknown sample: {$this->sample}"),
        };
    }
}
