<?php

declare(strict_types=1);

/**
 * C3 — supervision Context: the 4-case Completion + cancel-as-event.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c3_supervision -- --test-threads=1
 *   ./target/debug/run_php php/tests/c3_supervision.php     # direct, no env vars needed
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Cancelled;
use Ripht\Contract\CancelCause;
use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Contract\HostFault;
use Ripht\Contract\Threw;
use Ripht\Io;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * A) HostFault is DISTINCT from Threw. A reactor refusal (arming an invalid
 *    handle) is host/infra, not the unit body — it surfaces as HostFault. Run in
 *    isolation so no sibling-fault cancellation muddies the classification.
 */
$host = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static function (Context $x): string {
        /** Invalid handle -> ReactorFault -> HostFault. */
        return Io::read(999999);
    },
]));
$threw = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static function (Context $x): string {
        throw new \RuntimeException('app-level');
    },
]));
$assert($host[0] instanceof HostFault, 'a reactor refusal surfaces as HostFault, not Threw');
$assert(
    $threw[0] instanceof Threw && $threw[0]->class === 'RuntimeException',
    'a unit-body throw surfaces as Threw',
);

/**
 * B) A deadline releases a parked fiber as an EVENT -> Cancelled(Deadline). The
 *    work parks on a 1s sleep under a 20ms deadline; it must wake at ~20ms, never
 *    hang for the full second.
 */
$t0 = hrtime(true);
$deadlined = new Runtime()->run(static function (Context $c): array {
    return $c->withDeadline(0.02)->parallel([
        static function (Context $x): string {
            Time::sleep(1.0);

            return 'never';
        },
    ]);
});
$elapsedMs = (hrtime(true) - $t0) / 1_000_000;
$assert(
    $deadlined[0] instanceof Cancelled && $deadlined[0]->cause === CancelCause::Deadline,
    'a deadline releases the parked fiber as Cancelled(Deadline)',
);
$assert($elapsedMs < 500.0, "the deadline fired (~20ms), the 1s sleep did not hang (elapsed {$elapsedMs}ms)");

/**
 * C) A fault in parallel cancels live siblings: the throwing work is Threw, the
 *    parked sleeper releases as Cancelled(SiblingFault) — proving cancel-as-event
 *    reaches a fiber parked deep in a primitive.
 */
$sib = new Runtime()->run(static fn (Context $c): array => $c->parallel([
    static function (Context $x): string {
        /** Long sleeper; must be cancelled, not awaited. */
        Time::sleep(1.0);

        return 'never';
    },
    static function (Context $x): string {
        Time::sleep(0.01);

        throw new \RuntimeException('boom');
    },
]));
$assert($sib[1] instanceof Threw, 'the faulting sibling is Threw');
$assert(
    $sib[0] instanceof Cancelled && $sib[0]->cause === CancelCause::SiblingFault,
    'the live sibling released as Cancelled(SiblingFault)',
);

/** D) onReap runs LIFO, is un-skippable even on a throw, and sees the completion. */
$order = [];
$seen = null;
new Runtime()->run(static function (Context $c) use (&$order, &$seen): array {
    return $c->parallel([
        static function (Context $x) use (&$order, &$seen): string {
            $x->onReap(static function (Completion $comp) use (&$order, &$seen): void {
                $order[] = 'first';
                $seen = $comp;
            });
            $x->onReap(static function (Completion $comp) use (&$order): void {
                $order[] = 'second';
            });

            throw new \LogicException('teardown must still run');
        },
    ]);
});
$assert($order === ['second', 'first'], 'onReap ran LIFO on the throw path (got: ' . implode(',', $order) . ')');
$assert($seen instanceof Threw, 'onReap received the raw Threw completion');

/** E) Every Completion carries monotonic start/end marks. */
$assert(
    $threw[0] instanceof Completion && $threw[0]->endedNs >= $threw[0]->startedNs,
    'a completion carries monotonic started/ended marks',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
