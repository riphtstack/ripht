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
            'bare_closure' => static fn (): int => 1,
            'generator' => (static function (): \Generator {
                yield 1;
            })(),
            'weak_map' => new \WeakMap(),
            'empty_object' => new Bare(),
            'public_object' => new Pair(1, 2),
            'stdclass_closure' => (object) ['id' => 1, 'run' => static fn (): int => 1],
            'serializes_closure' => new SerializesClosure(),
            'serialize_fails' => new SerializeFails(),
            'nested_serializable' => new Segment(new Point(1, 2), new Point(3, 4)),
            'stdclass_scalars' => (object) ['id' => 1, 'name' => 'one', 'ratio' => 0.5, 'on' => true, 'none' => null],
            'nested_arrays' => ['a' => [1, [2, [3, ['deep' => true]]]], 'b' => []],
            'bad_utf8' => ['name' => "caf\xe9"],
            'bad_utf8_key' => ["k\xff" => 1],
            'multibyte' => ['café' => 'naïve ✓ 日本', 'emoji' => '🚀'],
            default => throw new \InvalidArgumentException("unknown sample: {$this->sample}"),
        };
    }
}
