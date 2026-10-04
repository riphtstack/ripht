<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Outcome\CancelCause;

/**
 * Delivered INTO a parked fiber as an event: the scheduler resumes a fiber whose
 * context was cancelled with this value, and the park (`parkOnTimer` /
 * `parkOnReadable`) re-throws it. It unwinds the work body through `finally`
 * blocks — so `onReap` teardown still runs — and `runFramed` turns it into a
 * `Cancelled` completion. One that reaches `$main` is rethrown from `Runtime::run`,
 * so a caller of `run()` can catch it and read its `cause`; left uncaught, one whose
 * cause is `Interrupt` or `Terminate` ends the process quietly with 130 or 143. Never a poll:
 * cancellation is a wake, not a flag the primitive spins on.
 *
 * It extends `\Error`, not `\Exception`, so an application's `catch (\Exception)` never
 * swallows a cancellation: only `catch (\Throwable)`, `catch (\Error)`, or a catch that
 * names `CancelSignal` stops it.
 */
final class CancelSignal extends \Error
{
    public function __construct(
        public readonly CancelCause $cause,
        public readonly ?string $detail = null,
    ) {
        parent::__construct('ripht: context cancelled (' . $cause->name . ')');
    }
}
