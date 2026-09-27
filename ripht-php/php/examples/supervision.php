<?php

declare(strict_types=1);

namespace Ripht\Examples;

/**
 * SUPERVISION — the 4-case Completion + cancel-as-event, non-Consumer. A batch runs
 * under a deadline: the slow work is cancelled (Cancelled(Deadline)); a throwing
 * work becomes Threw and cancels its live siblings (Cancelled(SiblingFault)); an
 * onReap hook runs on every path for cleanup. This is how a consumer branches the
 * raw Completion — the mechanism catches, the consumer classifies. No async/await.
 *
 * Run (from the ripht-php crate root):
 *   ./target/debug/run_php php/examples/supervision.php
 *   composer -d php run example:supervision
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Cancelled;
use Ripht\Contract\Completed;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Contract\Threw;
use Ripht\Runtime\Runtime;
use Ripht\Time;

/**
 * @return array{deadline: string, fault: array{thrower: string, sibling: string}, reaped: int}
 */
function supervision_demo(): array
{
    $classify = static fn (Completion $c): string => match (true) {
        $c instanceof Completed => 'ok',
        $c instanceof Cancelled => 'cancelled:' . $c->cause->name,
        $c instanceof Threw => 'threw:' . $c->class,
        default => 'hostfault',
    };

    /** A deadline cancels a slow work; onReap still runs on the cancel path. */
    $deadline = 'unknown';
    $reaped = 0;
    new Runtime()->run(static function (Context $c) use (&$deadline, &$reaped, $classify): void {
        $results = $c->withDeadline(0.02)->parallel([
            static function (Context $x) use (&$reaped): string {
                $x->onReap(static function (Completion $_c) use (&$reaped): void {
                    /** Runs even though this work is cancelled. */
                    $reaped++;
                });
                /** Far past the 20ms deadline. */
                Time::sleep(1.0);

                return 'never';
            },
        ]);
        $deadline = $classify($results[0]);
    });

    /** A fault in a batch cancels the live sibling. */
    $thrower = 'unknown';
    $sibling = 'unknown';
    new Runtime()->run(static function (Context $c) use (&$thrower, &$sibling, $classify): void {
        $results = $c->parallel([
            static function (Context $x): string {
                /** Long sleeper — must be cancelled, not awaited. */
                Time::sleep(1.0);

                return 'never';
            },
            static function (Context $x): string {
                Time::sleep(0.01);

                throw new \RuntimeException('boom');
            },
        ]);
        $sibling = $classify($results[0]);
        $thrower = $classify($results[1]);
    });

    return [
        'deadline' => $deadline,
        'fault' => ['thrower' => $thrower, 'sibling' => $sibling],
        'reaped' => $reaped,
    ];
}

if ((get_included_files()[0] ?? '') === __FILE__) {
    echo json_encode(supervision_demo(), JSON_PRETTY_PRINT), "\n";
}
