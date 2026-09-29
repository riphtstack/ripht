<?php

declare(strict_types=1);

/**
 * C22 — the teardown-fault diagnostic sink. A throwing `onReap` hook must never be
 * rethrown (teardown must complete), but its fault is now RECORDED to the Runtime's
 * `onTeardownFault` sink as a value instead of being silently dropped. Regression
 * guard for the record-don't-drop inconsistency where `reap()` swallowed a throwing
 * teardown hook at the mechanism level.
 *
 * The sink receives a `FaultSnapshot` (recorded value, args-dropped — never the live
 * throwable), the reaping `Context`, and the `Completion` being reaped. It is
 * observability only: teardown still attempts and completes every hook, in LIFO order.
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c22_teardown_fault -- --test-threads=1
 *   ./target/debug/run_php php/tests/c22_teardown_fault.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Outcome\FaultSnapshot;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * A) OBSERVABLE: a scope whose `onReap` throws delivers the fault to the sink as a
 *    FaultSnapshot carrying the right class/message, the reaping scope, and the
 *    completion being reaped (a clean-drained child reaps `Completed`, so ok === true).
 */
$seen = null;
$scopeRef = null;
new Runtime(
    onTeardownFault: static function (int $scope, FaultSnapshot $fault, Completion $completion) use (&$seen): void {
        $seen = [
            'is_snapshot' => $fault instanceof FaultSnapshot,
            'is_throwable' => $fault instanceof \Throwable,
            'scope_is_int' => is_int($scope),
            'class' => $fault->class,
            'message' => $fault->message,
            'scope_id' => $scope,
            'completion_ok' => $completion->ok,
        ];
    },
)->run(static function (Context $root) use (&$scopeRef): void {
    $scope = $root->child();
    $scopeRef = $scope;
    $scope->onReap(static function (Completion $completion): void {
        throw new \RuntimeException('reap-boom');
    });
});
$assert($seen !== null && $seen['is_snapshot'] === true, 'sink receives a FaultSnapshot value');
$assert($seen !== null && $seen['is_throwable'] === false, 'sink does NOT receive a live Throwable');
$assert($seen !== null && $seen['scope_is_int'] === true, 'the sink receives an int scope discriminator, not a Context object');
$assert($seen !== null && $seen['class'] === 'RuntimeException', 'the snapshot preserves the throwable class');
$assert($seen !== null && $seen['message'] === 'reap-boom', 'the snapshot preserves the throwable message');
$assert($seen !== null && $scopeRef !== null && $seen['scope_id'] === spl_object_id($scopeRef), 'the scope discriminator is the reaping scope spl_object_id');
$assert($seen !== null && $seen['completion_ok'] === true, 'the sink receives the completion being reaped');

/**
 * A2) DISCRIMINATOR IS PER-SCOPE: two sibling scopes each with a throwing `onReap` deliver
 *     two DISTINCT int discriminators, so a consumer can correlate faults to their scope.
 */
$ids = [];
new Runtime(
    onTeardownFault: static function (int $scope, FaultSnapshot $fault, Completion $completion) use (&$ids): void {
        $ids[] = $scope;
    },
)->run(static function (Context $root): void {
    $one = $root->child();
    $one->onReap(static function (): void {
        throw new \RuntimeException('boom-one');
    });
    $two = $root->child();
    $two->onReap(static function (): void {
        throw new \RuntimeException('boom-two');
    });
});
$assert(count($ids) === 2 && $ids[0] !== $ids[1], 'each faulting scope yields a distinct int discriminator (got: ' . implode(',', $ids) . ')');

/**
 * B) TEARDOWN COMPLETES EVERY HOOK: with several `onReap` hooks where the first-EXECUTED
 *    (last-registered, LIFO) one throws, every later hook STILL runs and BOTH throws are
 *    recorded — reap does not rethrow, so the surrounding run completes normally.
 */
$ran = [];
$recorded = [];
new Runtime(
    onTeardownFault: static function (int $scope, FaultSnapshot $fault, Completion $completion) use (&$recorded): void {
        $recorded[] = $fault->message;
    },
)->run(static function (Context $root) use (&$ran): void {
    $scope = $root->child();
    /** Registered first -> runs LAST (LIFO). */
    $scope->onReap(static function () use (&$ran): void {
        $ran[] = 'first';
    });
    $scope->onReap(static function (): void {
        throw new \RuntimeException('boom-middle');
    });
    $scope->onReap(static function () use (&$ran): void {
        $ran[] = 'third';
    });
    /** Registered last -> runs FIRST (LIFO). */
    $scope->onReap(static function (): void {
        throw new \RuntimeException('boom-last');
    });
});
$assert(in_array('first', $ran, true) && in_array('third', $ran, true), 'every non-throwing hook still runs when earlier-executed hooks throw');
$assert($recorded === ['boom-last', 'boom-middle'], 'each throwing hook is recorded, in LIFO execution order (got: ' . implode(',', $recorded) . ')');

/**
 * C) DEEP SUBTREE: a throwing `onReap` on a GRANDCHILD scope reaches the SAME inherited
 *    sink — the sink is copied down the whole tree exactly like `onScopeDerived`.
 */
$deepSeen = null;
new Runtime(
    onTeardownFault: static function (int $scope, FaultSnapshot $fault, Completion $completion) use (&$deepSeen): void {
        $deepSeen = $fault->message;
    },
)->run(static function (Context $root): void {
    $grandchild = $root->child()->child();
    $grandchild->onReap(static function (): void {
        throw new \RuntimeException('deep-boom');
    });
});
$assert($deepSeen === 'deep-boom', 'a throwing onReap on a deep child reaches the inherited sink');

/**
 * D) NO SINK = OLD BEHAVIOR: with `onTeardownFault` null, a throwing hook is still
 *    swallowed (no throw escapes) and later hooks still run — back-compat preserved.
 */
$nullSinkLaterRan = false;
new Runtime()->run(static function (Context $root) use (&$nullSinkLaterRan): void {
    $scope = $root->child();
    /** Registered first -> runs LAST (after the throwing hook). */
    $scope->onReap(static function () use (&$nullSinkLaterRan): void {
        $nullSinkLaterRan = true;
    });
    $scope->onReap(static function (): void {
        throw new \RuntimeException('null-sink-boom');
    });
});
$assert($nullSinkLaterRan === true, 'null sink: throwing hook swallowed, later hook still runs (back-compat)');

/**
 * E) SINK THAT ITSELF THROWS: an `onTeardownFault` that throws does NOT break teardown —
 *    its own throw is contained (the one acceptable drop), remaining hooks still run, the
 *    run completes.
 */
$sinkThrowsLaterRan = false;
$sinkThrowCalls = 0;
new Runtime(
    onTeardownFault: static function (int $scope, FaultSnapshot $fault, Completion $completion) use (&$sinkThrowCalls): void {
        $sinkThrowCalls++;

        throw new \LogicException('sink-boom');
    },
)->run(static function (Context $root) use (&$sinkThrowsLaterRan): void {
    $scope = $root->child();
    /** Registered first -> runs LAST. */
    $scope->onReap(static function () use (&$sinkThrowsLaterRan): void {
        $sinkThrowsLaterRan = true;
    });
    $scope->onReap(static function (): void {
        throw new \RuntimeException('hook-boom');
    });
});
$assert($sinkThrowsLaterRan === true && $sinkThrowCalls === 1, 'a throwing sink does not break teardown; later hooks still run');

/**
 * F) SYNCHRONOUS + PROMPT RETURN: the sink fires INLINE in the LIFO teardown sequence and
 *    teardown resumes the moment it returns. The interleaved log proves the sink runs
 *    between the throwing hook and the next hook — not deferred, not async. (The guard
 *    handles a throwing sink; the no-block CONTRACT — SURFACE.md — handles a hanging one,
 *    which ripht cannot enforce inside a consumer Closure.)
 */
$syncLog = [];
new Runtime(
    onTeardownFault: static function (int $scope, FaultSnapshot $fault, Completion $completion) use (&$syncLog): void {
        $syncLog[] = 'sink:' . $fault->message;
    },
)->run(static function (Context $root) use (&$syncLog): void {
    $scope = $root->child();
    /** Registered first -> runs LAST (after the sink returns). */
    $scope->onReap(static function () use (&$syncLog): void {
        $syncLog[] = 'hookA';
    });
    $scope->onReap(static function (): void {
        throw new \RuntimeException('sync-boom');
    });
});
$assert($syncLog === ['sink:sync-boom', 'hookA'], 'sink fires synchronously inline; teardown resumes on its prompt return (got: ' . implode(',', $syncLog) . ')');

/**
 * G) EGRESS-SAFE FRAMES: the snapshot's frames carry code locations ONLY — every frame has
 *    exactly file/line/function, so `getTrace()`'s argument VALUES can never ride along (the
 *    same drop B3 makes for `Threw`). A throw from inside a function that took a secret arg
 *    must not surface that arg through the diagnostic.
 */
$framesShape = null;
new Runtime(
    onTeardownFault: static function (int $scope, FaultSnapshot $fault, Completion $completion) use (&$framesShape): void {
        $onlyLocationKeys = true;
        foreach ($fault->frames as $frame) {
            if (array_keys($frame) !== ['file', 'line', 'function']) {
                $onlyLocationKeys = false;
            }
        }
        $framesShape = ['count' => count($fault->frames), 'only_location_keys' => $onlyLocationKeys];
    },
)->run(static function (Context $root): void {
    $scope = $root->child();
    $throwWithSecret = static function (string $secret): void {
        throw new \RuntimeException('egress-boom');
    };
    $scope->onReap(static function () use ($throwWithSecret): void {
        $throwWithSecret('super-secret-password');
    });
});
$assert($framesShape !== null && $framesShape['count'] >= 1, 'the snapshot captured at least the throw-site frame');
$assert($framesShape !== null && $framesShape['only_location_keys'] === true, 'snapshot frames carry file/line/function only — no args (egress-safe)');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
