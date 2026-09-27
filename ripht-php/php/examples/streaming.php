<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * STREAMING — the Channel primitive, non-Consumer. A producer streams items into a
 * bounded channel; because the buffer is bounded it BACKPRESSURES the producer
 * (it parks until a consumer drains), so a fast producer can't outrun a slow
 * consumer or blow memory. Then `select` fans in across two channels, taking from
 * whichever is ready and dropping each as it closes. Straight-line, no async/await.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/streaming.php
 *   composer -d php run example:streaming
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\ChannelClosed;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

/**
 * @return array{streamed_count: int, streamed_sum: int, fanned: list<string>}
 */
function streaming_demo(): array
{
    $streamedCount = 0;
    $streamedSum = 0;
    $fanned = [];

    new Runtime()->run(static function (Context $c) use (&$streamedCount, &$streamedSum, &$fanned): void {
        /** 1) Bounded producer/consumer: capacity 2 backpressures the producer. */
        $queue = $c->channel(2);
        /** @var list<int> $collected */
        $collected = [];
        $c->parallel([
            static function (Context $x) use ($queue): void {
                for ($n = 1; $n <= 8; $n++) {
                    /** Parks here when the buffer is full. */
                    $queue->send($n * $n);
                }
                $queue->close();
            },
            static function (Context $x) use ($queue, &$collected): void {
                $draining = true;
                while ($draining) {
                    try {
                        $value = $queue->receive();
                        if (is_int($value)) {
                            $collected[] = $value;
                        }
                    } catch (ChannelClosed) {
                        $draining = false;
                    }
                }
            },
        ]);
        $streamedCount = count($collected);
        $streamedSum = array_sum($collected);

        /** 2) select fan-in: pull from whichever source is ready, drop each on close. */
        $left = $c->channel(2);
        $right = $c->channel(2);
        $c->parallel([
            static function (Context $x) use ($left): void {
                $left->send('L1');
                $left->send('L2');
                $left->close();
            },
            static function (Context $x) use ($right): void {
                $right->send('R1');
                $right->close();
            },
            static function (Context $x) use ($c, $left, $right, &$fanned): void {
                $open = ['left' => $left, 'right' => $right];
                while ($open !== []) {
                    $ready = $c->select(...array_values($open));
                    if ($ready->closed) {
                        $open = array_filter($open, static fn ($channel): bool => $channel !== $ready->channel);

                        continue;
                    }
                    if (is_string($ready->value)) {
                        $fanned[] = $ready->value;
                    }
                }
            },
        ]);
        sort($fanned);
    });

    return [
        'streamed_count' => $streamedCount,
        'streamed_sum' => $streamedSum,
        'fanned' => $fanned,
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(streaming_demo(), JSON_PRETTY_PRINT), "\n";
}
