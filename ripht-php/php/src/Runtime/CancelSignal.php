<?php

declare(strict_types=1);

namespace Ripht\Runtime;

use Ripht\Contract\CancelCause;

/**
 * Delivered INTO a parked fiber as an event: the scheduler resumes a fiber whose
 * context was cancelled with this value, and the park (`parkOnTimer` /
 * `parkOnReadable`) re-throws it. It unwinds the work body through `finally`
 * blocks — so `onReap` teardown still runs — and `runFramed` turns it into a
 * `Cancelled` completion. Never a poll: cancellation is a wake, not a flag the
 * primitive spins on.
 */
final class CancelSignal extends \Exception
{
    public function __construct(
        public readonly CancelCause $cause,
        public readonly ?string $detail = null,
    ) {
        parent::__construct('ripht: context cancelled (' . $cause->name . ')');
    }
}
