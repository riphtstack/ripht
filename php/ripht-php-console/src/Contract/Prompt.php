<?php

declare(strict_types=1);

namespace Ripht\Console\Contract;

use Ripht\Contract\Context;

/**
 * A prompt component: an in-process unit that reads terminal events and returns a value.
 *
 * NOT a `Ripht\Contract\Runnable` (§1) — a prompt holds a live event channel that can't cross a
 * `runProcess` fork. A single prompt is CALLED directly (`Input::fromEnv(...)->run($ctx)` returns its
 * value, fiber-parking so other work runs); concurrency is `Context::parallel([...])`, whose
 * `Completion`s carry the returned values. Cancellation unwinds `run` as a `CancelSignal`, observed
 * as `Cancelled`: a parent cancel with its own cause, and a Ctrl-C with cause `Interrupt`.
 *
 * @template T
 */
interface Prompt
{
    /**
     * Read events and return the entered/chosen value; parks on the event channel until submitted.
     *
     * @return T
     */
    public function run(Context $ctx): mixed;
}
