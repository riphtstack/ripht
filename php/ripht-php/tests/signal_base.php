<?php

declare(strict_types=1);

/**
 * The two control signals, `CancelSignal` and `Unwind`, extend `\Error`, so an application's
 * `catch (\Exception)` between the throw and the supervision frame lets them through:
 *
 *   1) neither class is an `\Exception`; both are `\Error`s;
 *   2) an `Unwind` thrown inside `try { … } catch (\Exception)` still settles `Completed`;
 *   3) a fiber parked inside `try { … } catch (\Exception)` under a deadline still settles
 *      `Cancelled(Deadline)`, and the catch block never runs.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/signal_base.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Context;
use Ripht\Contract\Completion;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Completed;
use Ripht\Runtime\CancelSignal;
use Ripht\Runtime\Context as RuntimeContext;
use Ripht\Runtime\Runtime;
use Ripht\Time;
use Ripht\Unwind;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/** 1) Both signals are `\Error`s and neither is an `\Exception`. */
foreach ([CancelSignal::class, Unwind::class] as $class) {
    $assert(is_subclass_of($class, \Error::class), "signal_is_an_error: {$class} extends \\Error");
    $assert(!is_subclass_of($class, \Exception::class), "signal_is_not_an_exception: {$class} is not an \\Exception");
}

/** 2) `catch (\Exception)` does not stop an `Unwind` on its way to the frame. */
$swallowed = [];
$unwound = Runtime::deterministic()->run(static function (Context $c) use (&$swallowed): array {
    return $c->parallel([
        static function (Context $x) use (&$swallowed): mixed {
            try {
                throw new Unwind('early');
            } catch (\Exception $caught) {
                $swallowed[] = $caught::class;

                return 'swallowed';
            }
        },
    ]);
});
$assert(
    $unwound[0] instanceof Completed && $unwound[0]->value === 'early',
    'unwind_passes_catch_exception: the work settled Completed(early)',
);
$assert($swallowed === [], 'unwind_passes_catch_exception: the catch (\\Exception) block never ran');

/** 3) `catch (\Exception)` around a park does not stop the deadline's `CancelSignal`. */
$swallowed = [];
$cancelled = Runtime::deterministic()->run(static function (Context $c) use (&$swallowed): array {
    return $c->withDeadline(0.05)->parallel([
        static function (Context $x) use (&$swallowed): string {
            try {
                Time::sleep(30.0);
            } catch (\Exception $caught) {
                $swallowed[] = $caught::class;
            }

            return 'kept running';
        },
    ]);
});
$assert(
    $cancelled[0] instanceof Cancelled && $cancelled[0]->cause === CancelCause::Deadline,
    'cancel_passes_catch_exception: the parked work settled Cancelled(Deadline)',
);
$assert($swallowed === [], 'cancel_passes_catch_exception: the catch (\\Exception) block never ran');

/** 4) The public context contract reports the effective cause at the reading scope. */
$causes = Runtime::deterministic()->run(static function (Context $c): array {
    $parent = $c->child();
    $child = $parent->child();
    $deadline = $c->withDeadline(0.01);
    $before = $child->effectiveCancelCause();

    $parent->cancel();
    Time::sleep(0.02);

    return [
        $before,
        $parent->effectiveCancelCause(),
        $child->effectiveCancelCause(),
        $deadline->effectiveCancelCause(),
    ];
});
$assert(
    $causes === [null, CancelCause::Explicit, CancelCause::ParentCancel, CancelCause::Deadline],
    'effective_cancel_cause: null, explicit, inherited, and deadline causes are public',
);

/** 5) A direct cancel keeps its cause when that context's later deadline elapses. */
$precedence = Runtime::deterministic()->run(static function (Context $c): array {
    $explicit = $c->withDeadline(0.01);
    $interrupt = $c->withDeadline(0.01);
    /** @var RuntimeContext $sibling */
    $sibling = $c->withDeadline(0.01);

    $explicit->cancel();
    $interrupt->interrupt();
    $sibling->cancelWith(CancelCause::SiblingFault);
    Time::sleep(0.02);

    return [
        $explicit->effectiveCancelCause(),
        $interrupt->effectiveCancelCause(),
        $sibling->effectiveCancelCause(),
    ];
});
$assert(
    $precedence === [CancelCause::Explicit, CancelCause::Interrupt, CancelCause::SiblingFault],
    'effective_cancel_cause: a direct cause outranks the same context deadline',
);

/** 6) An already elapsed own deadline outranks a later explicit cancel. */
$deadlineFirst = Runtime::deterministic()->run(static function (Context $c): CancelCause {
    $deadline = $c->withDeadline(0.01);

    Time::sleep(0.02);
    $deadline->cancel();

    return $deadline->effectiveCancelCause() ?? CancelCause::Explicit;
});
$assert(
    $deadlineFirst === CancelCause::Deadline,
    'effective_cancel_cause: an elapsed deadline survives a later explicit cancel',
);

/** 7) Framed and root reap hooks see the cancellation that caused the unwind. */
$reaped = [];
Runtime::deterministic()->run(static function (Context $c) use (&$reaped): void {
    $deadline = $c->withDeadline(0.01);
    $deadline->parallel([
        static function (Context $child) use (&$reaped): void {
            $child->onReap(static function (Completion $completion) use ($child, &$reaped): void {
                assert($completion instanceof Cancelled);
                $reaped['deadline'] = [$completion->cause, $child->effectiveCancelCause()];
            });
            Time::sleep(1.0);
        },
    ]);
});

foreach ([CancelCause::Interrupt, CancelCause::Terminate] as $cause) {
    try {
        Runtime::deterministic()->run(static function (Context $c) use ($cause, &$reaped): void {
            $c->onReap(static function (Completion $completion) use ($c, $cause, &$reaped): void {
                assert($completion instanceof Cancelled);
                $reaped[strtolower($cause->name)] = [$completion->cause, $c->effectiveCancelCause()];
            });
            /** @var RuntimeContext $c */
            $c->cancelWith($cause);
            $c->checkpoint();
        });
    } catch (CancelSignal $signal) {
        $assert($signal->cause === $cause, "root_reap_cause: {$cause->name} leaves run unchanged");
    }
}
$assert(
    $reaped === [
        'deadline' => [CancelCause::Deadline, CancelCause::Deadline],
        'interrupt' => [CancelCause::Interrupt, CancelCause::Interrupt],
        'terminate' => [CancelCause::Terminate, CancelCause::Terminate],
    ],
    'root_reap_cause: Deadline, Interrupt, and Terminate survive framed/root teardown: '
        . json_encode(array_map(
            static fn (array $pair): array => array_map(static fn (CancelCause $cause): string => $cause->name, $pair),
            $reaped,
        )),
);

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
