<?php

declare(strict_types=1);

namespace Ripht;

/**
 * A control-flow early return, NOT a failure. Throwing `Unwind($value)` from
 * anywhere inside a work unwinds the stack straight to the supervision frame and
 * settles the work as `Completed($value)` — the same outcome as returning
 * `$value`, but reachable from deep in a call tree without threading a return
 * through every frame.
 *
 * It is the mechanism's ONE sanctioned non-local success: `runFramed` catches it
 * before the generic `Throwable` (which becomes `Threw`), so an `Unwind` never
 * reads as a fault. ripht-php stays agnostic about what `$value` MEANS — the
 * consumer classifies the resulting `Completed` exactly as it would any other
 * (e.g. as a `Result::ok($value)`). The unit's spawned children are still
 * awaited (structured close), because an `Unwind` is a success, not a cancel — a
 * bare `Unwind` is NOT a way to race siblings and cancel the losers; that is an
 * explicit first-wins combinator, never a plain early return.
 *
 * It extends `\Error`, not `\Exception`, so an application's `catch (\Exception)` between
 * the throw and the frame never swallows the early return.
 */
final class Unwind extends \Error
{
    public function __construct(
        public readonly mixed $value = null,
    ) {
        parent::__construct('Ripht\\Unwind is a control-flow signal; it is caught by the supervision frame');
    }
}
