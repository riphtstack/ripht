<?php

declare(strict_types=1);

/**
 * `Context::checkpoint()`: a cooperative cancellation point for work that never parks.
 *
 *   1) on a live context it returns and throws nothing;
 *   2) on a cancelled one it throws `CancelSignal` with the exact cause: `Deadline`,
 *      `Explicit`, `ParentCancel`, `Interrupt`, `Terminate`, and `SiblingFault`;
 *   3) inside a framed work the signal settles that work `Cancelled` with its cause, the
 *      same as a park's.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/checkpoint.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Runtime\CancelSignal;
use Ripht\Runtime\Context as RuntimeContext;
use Ripht\Runtime\Runtime;
use Ripht\Time;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** The signal `checkpoint()` throws on `$context`, or null when it returns. */
$signalOf = static function (Context $context): ?CancelSignal {
    try {
        $context->checkpoint();
    } catch (CancelSignal $signal) {
        return $signal;
    }

    return null;
};

$signals = Runtime::deterministic()->run(static function (Context $c) use ($signalOf): array {
    $live = $signalOf($c->child());

    $deadlined = $c->withDeadline(0.01);
    Time::sleep(0.02);

    $explicit = $c->child();
    $explicit->cancel();

    $parent = $c->child();
    $descendant = $parent->child();
    $parent->cancel();

    $interrupted = $c->child();
    $interrupted->interrupt();

    $terminated = $c->child();
    if ($terminated instanceof RuntimeContext) {
        $terminated->cancelWith(CancelCause::Terminate);
    }

    return [
        'live' => $live,
        'deadline' => $signalOf($deadlined),
        'explicit' => $signalOf($explicit),
        'parent' => $signalOf($descendant),
        'interrupt' => $signalOf($interrupted),
        'terminate' => $signalOf($terminated),
    ];
});

$assert($signals['live'] === null, 'live_context_returns: checkpoint() threw nothing');
foreach ([
    'deadline' => CancelCause::Deadline,
    'explicit' => CancelCause::Explicit,
    'parent' => CancelCause::ParentCancel,
    'interrupt' => CancelCause::Interrupt,
    'terminate' => CancelCause::Terminate,
] as $case => $cause) {
    $signal = $signals[$case];
    $assert(
        $signal instanceof CancelSignal && $signal->cause === $cause,
        "checkpoint_carries_cause_{$case}: threw CancelSignal({$cause->name}), got "
            . ($signal === null ? 'nothing' : $signal->cause->name),
    );
    $assert($signal === null || $signal->detail === null, "checkpoint_carries_cause_{$case}: no detail");
}

/**
 * `SiblingFault` through the real path: the sibling throws, `parallel` cancels the
 * survivor, the survivor swallows its park's signal and reaches `checkpoint()`, which
 * throws again with the same cause; the frame settles it `Cancelled(SiblingFault)`.
 */
$reached = [];
$results = Runtime::deterministic()->run(static function (Context $c) use (&$reached): array {
    return $c->parallel([
        static function (Context $x) use (&$reached): string {
            try {
                Time::sleep(1.0);
            } catch (CancelSignal) {
                $reached[] = 'park-released';
            }
            $x->checkpoint();
            $reached[] = 'past-checkpoint';

            return 'not reached';
        },
        static function (Context $x): never {
            Time::sleep(0.01);
            throw new \RuntimeException('sibling failed');
        },
    ]);
});
$assert(
    $results[0] instanceof Cancelled && $results[0]->cause === CancelCause::SiblingFault,
    'checkpoint_carries_cause_sibling_fault: the survivor settled Cancelled(SiblingFault)',
);
$assert(
    $reached === ['park-released'],
    'checkpoint_carries_cause_sibling_fault: checkpoint() threw after the park (' . implode(',', $reached) . ')',
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
