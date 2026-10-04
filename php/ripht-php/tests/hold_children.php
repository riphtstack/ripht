<?php

declare(strict_types=1);

/**
 * `Context::awaitCancel` in a crossing child, on the real host. A child has no signal watch
 * (the host frames signals to the process that observes them), so a hold there ends only by
 * the parent cancelling the crossing or by a fault:
 *   1) a_child_hold_nothing_can_end_faults — no deadline, no watch: the child settles
 *      `HostFault('hold_unwakeable')` and the parent is not held up
 *   2) a_parent_deadline_does_not_make_a_child_hold_wakeable — the child still faults at once; the
 *      deadline is the parent's, the child has no watch to wake on
 *   3) a_grandchild_hold_faults_through_a_declared_app — a child booted from a declared app
 *      crosses again into a holding grandchild; both settle `hold_unwakeable`
 *   4) a_child_hold_under_its_own_deadline_is_released — `withDeadline` inside the child ends the
 *      hold with `Cancelled(Deadline)` after about that long
 *
 * The `hold_unwakeable` expectations here describe today's child, which registers no wake source. They
 * are not permanent: the SURFACE ruling on `Context::awaitCancel` (2026-10-04) says the planned
 * child-death row (F-P41) registers one, and that row updates these cases deliberately.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/hold_children.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\AppEntry;
use Ripht\Apps;
use Ripht\Contract\Context;
use Ripht\Fixtures\Holds;
use Ripht\Outcome\Cancelled;
use Ripht\Outcome\CancelCause;
use Ripht\Outcome\Completed;
use Ripht\Outcome\HostFault;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

$apps = new Apps(main: new AppEntry(__DIR__ . '/fixtures/boot/nests.php'));

$case = 'a_child_hold_nothing_can_end_faults';
try {
    $t0 = hrtime(true);
    $result = new Runtime(apps: $apps)->run(static fn (Context $c): mixed => $c->runProcess(new Holds()));
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $inner = $result instanceof Completed ? $result->value : $result;
    $assert($result instanceof HostFault || $inner instanceof HostFault, "{$case}: settles a HostFault (got " . get_debug_type($result) . ')');
    $reason = $result instanceof HostFault ? $result->reason : ($inner instanceof HostFault ? $inner->reason : '');
    $assert($reason === 'hold_unwakeable', "{$case}: reason hold_unwakeable (got {$reason})");
    $assert($elapsedMs < 10_000.0, "{$case}: the parent was not held up (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'a_parent_deadline_does_not_make_a_child_hold_wakeable';
try {
    $slots = new Runtime(apps: $apps)->run(static fn (Context $c): array => $c->withDeadline(5.0)->parallelProcess([new Holds()]));
    $slot = $slots[0] ?? null;
    $assert($slot instanceof HostFault && $slot->reason === 'hold_unwakeable', "{$case}: the child faults at once (got " . ($slot instanceof HostFault ? $slot->reason : get_debug_type($slot)) . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'a_grandchild_hold_faults_through_a_declared_app';
try {
    $result = new Runtime(apps: $apps)->run(static fn (Context $c): mixed => $c->runProcess(new Holds(below: true)));
    $assert($result instanceof HostFault && $result->reason === 'hold_unwakeable', "{$case}: the nested hold settles hold_unwakeable, never hangs (got " . ($result instanceof HostFault ? $result->reason : get_debug_type($result)) . ')');
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

$case = 'a_child_hold_under_its_own_deadline_is_released';
try {
    $t0 = hrtime(true);
    $result = new Runtime(apps: $apps)->run(static fn (Context $c): mixed => $c->runProcess(new Holds(deadline: 0.3)));
    $elapsedMs = (hrtime(true) - $t0) / 1_000_000;
    $assert($result instanceof Cancelled && $result->cause === CancelCause::Deadline, "{$case}: Cancelled(Deadline) (got " . get_debug_type($result) . ')');
    $assert($elapsedMs >= 250.0 && $elapsedMs < 10_000.0, "{$case}: released at the child's deadline (elapsed {$elapsedMs} ms)");
} catch (\Throwable $error) {
    $failures[] = "{$case}: threw " . $error::class . ": {$error->getMessage()}";
}

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
