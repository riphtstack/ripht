<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * A PLAIN PHP app on ripht-php — NOT Consumer. There is no Unit, no outcome model,
 * no Frame, no finish anywhere here: just the general mechanism. It fetches several
 * sources concurrently (I/O latency parks the fiber; others run), CPU-processes each
 * OFF the carrier thread, and aggregates — straight-line, no async/await. This is
 * the generality proof: any PHP app gets Swoole-style transparent scheduling.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/plain_app.php
 *   composer -d php run example
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completed;
use Ripht\Contract\Context;
use Ripht\Cpu;
use Ripht\Runtime\Runtime;
use Ripht\Time;

/**
 * @return array{sources: int, total_len: int, concurrent: bool}
 */
function plain_app_demo(): array
{
    $t0 = hrtime(true);

    /** @var array{sources: int, total_len: int} $summary */
    $summary = new Runtime()->run(static function (Context $c): array {
        $sources = ['alpha', 'beta', 'gamma', 'delta'];

        $works = array_map(
            static fn (string $name): callable => static function (Context $x) use ($name): array {
                /** Simulate I/O latency — parks; other fibers run. */
                Time::sleep(0.02);
                /** CPU work OFF the carrier thread. */
                Cpu::run(3_000_000);
                return ['source' => $name, 'len' => strlen($name)];
            },
            $sources,
        );

        $completions = $c->parallel($works);

        $total = 0;
        foreach ($completions as $completion) {
            if ($completion instanceof Completed && is_array($completion->value)) {
                $len = $completion->value['len'] ?? 0;
                if (is_int($len)) {
                    $total += $len;
                }
            }
        }

        return ['sources' => count($sources), 'total_len' => $total];
    });

    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;

    return [
        'sources' => $summary['sources'],
        'total_len' => $summary['total_len'],
        /**
         * Four 20ms fetches finishing well under their 80ms serial sum proves they
         * ran concurrently — transparent scheduling, no await.
         */
        'concurrent' => $elapsedMs < 60.0,
    ];
}

/** Auto-run only when executed directly (not when required by a test). */
if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(plain_app_demo(), JSON_PRETTY_PRINT), "\n";
}
