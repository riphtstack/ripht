<?php

declare(strict_types=1);

namespace Ripht\Testing;

use Ripht\Contract\Completion;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\HostFault;
use Ripht\Outcome\Threw;

/**
 * Thin, general assertions over a settled {@see Completion} for tests — a few lines each
 * over the completion's own `$ok`/`$threw`/`$cancelled`/`$hostFaulted` readers and
 * `value()`/`err()`. It is NOT a test framework and carries no framework concept: a plain
 * PHP app on ripht-php uses it to check a `runProcess`/`parallel` outcome without pulling
 * in a runner. Each assertion throws a `\LogicException` naming the EXPECTED and ACTUAL
 * outcome on mismatch, so a failure reads at a glance.
 *
 * Faking a dependency needs NO mock framework and no helper here — the override IS the
 * test seam. Build the far `Env` with the fake in place and hand it to the scope with
 * `$context->withCarried($fakeEnv)` (or a test `Comproot` that builds the `Env` from a
 * test `configSnapshot`), then run the unit under that scope. That is the EXACT path
 * production uses: a unit always resolves its dependencies from the carried `Env` at
 * dispatch, so a test drives the real resolution and the outcome reflects the fake. These
 * assertions then check that outcome.
 */
final class Outcome
{
    /**
     * Assert the completion SUCCEEDED.
     *
     * @throws \LogicException when the completion is not `Completed`
     */
    public static function assertOk(Completion $completion): void
    {
        if (!$completion->ok) {
            throw new \LogicException('expected a Completed outcome, got ' . self::describe($completion));
        }
    }

    /**
     * Assert success and PULL the value in one step, for a caller that then asserts on it.
     *
     * @throws \LogicException when the completion is not `Completed`
     */
    public static function value(Completion $completion): mixed
    {
        self::assertOk($completion);

        return $completion->value();
    }

    /**
     * Assert the unit body THREW, optionally of an exact class.
     *
     * @param ?class-string $class the expected thrown class, or null to accept any
     *
     * @throws \LogicException when the completion is not `Threw`, or its class differs
     */
    public static function assertThrew(Completion $completion, ?string $class = null): void
    {
        if (!$completion instanceof Threw) {
            throw new \LogicException('expected a Threw outcome, got ' . self::describe($completion));
        }
        if ($class !== null && $completion->class !== $class) {
            throw new \LogicException(sprintf(
                'expected a Threw of %s, got %s: %s',
                $class,
                $completion->class,
                $completion->message,
            ));
        }
    }

    /**
     * Assert the unit was CANCELLED, optionally with an exact cause.
     *
     * @throws \LogicException when the completion is not `Cancelled`, or its cause differs
     */
    public static function assertCancelled(Completion $completion, ?CancelCause $cause = null): void
    {
        if (!$completion instanceof Cancelled) {
            throw new \LogicException('expected a Cancelled outcome, got ' . self::describe($completion));
        }
        if ($cause !== null && $completion->cause !== $cause) {
            throw new \LogicException(sprintf(
                'expected a Cancelled(%s), got Cancelled(%s)',
                $cause->name,
                $completion->cause->name,
            ));
        }
    }

    /**
     * Assert the host/reactor faulted — a mechanism failure, distinct from a unit throw.
     *
     * @throws \LogicException when the completion is not `HostFault`
     */
    public static function assertHostFault(Completion $completion): void
    {
        if (!$completion instanceof HostFault) {
            throw new \LogicException('expected a HostFault outcome, got ' . self::describe($completion));
        }
    }

    /** A one-line description of a settled completion for an assertion message: its status, plus its failure message when it failed. */
    private static function describe(Completion $completion): string
    {
        return $completion->ok
            ? $completion->status->name
            : $completion->status->name . ' (' . $completion->err() . ')';
    }
}
