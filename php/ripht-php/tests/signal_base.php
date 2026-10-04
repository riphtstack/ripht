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
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Completed;
use Ripht\Runtime\CancelSignal;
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

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
