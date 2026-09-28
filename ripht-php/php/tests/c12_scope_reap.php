<?php

declare(strict_types=1);

/**
 * C12 — `onReap` on a DERIVED scope node (`child`/`withCarried`/`withDeadline`)
 * fires when that scope reaps: cascaded LIFO from its creating scope, `Completed`
 * on a clean drain and `Cancelled` when the scope was cancelled. Regression guard
 * for the defect where a bare scope node's `reapHooks` were collected then silently
 * abandoned (only run-framed leaves reaped).
 *
 * Run (from the ripht-php crate root):
 *   cargo test --test stage_c12_scope_reap -- --test-threads=1
 *   ./target/debug/run_php php/tests/c12_scope_reap.php
 */

require __DIR__ . '/../vendor/autoload.php';

use Ripht\Contract\Completion;
use Ripht\Contract\Context;
use Ripht\Runtime\Runtime;

$failures = [];
$assert = static function (bool $cond, string $label) use (&$failures): void {
    if (!$cond) {
        $failures[] = $label;
    }
};

/**
 * A) A carried scope with a spawned work: its `onReap` fires with `Completed` once
 *    the subtree drains — the exact case a bare `withCarried` node dropped before.
 */
$carriedReap = null;
new Runtime()->run(static function (Context $root) use (&$carriedReap): void {
    $scope = $root->withCarried('env');
    $scope->onReap(static function (Completion $completion) use (&$carriedReap): void {
        $carriedReap = $completion;
    });
    $scope->spawn(static function (Context $inner): void {});
});
$assert($carriedReap instanceof Completion && $carriedReap->ok, 'onReap on a carried scope fires with Completed');

/** B) A CHILDLESS child() scope (no spawns) still reaps at run-end via the cascade. */
$childlessReaped = false;
new Runtime()->run(static function (Context $root) use (&$childlessReaped): void {
    $root->child()->onReap(static function (Completion $completion) use (&$childlessReaped): void {
        $childlessReaped = true;
    });
});
$assert($childlessReaped === true, 'onReap on a childless child() scope fires at run-end');

/** C) Nested scopes reap INNER-before-outer — the cascade is LIFO down the tree. */
$order = [];
new Runtime()->run(static function (Context $root) use (&$order): void {
    $outer = $root->child();
    $outer->onReap(static function (Completion $completion) use (&$order): void {
        $order[] = 'outer';
    });
    $inner = $outer->child();
    $inner->onReap(static function (Completion $completion) use (&$order): void {
        $order[] = 'inner';
    });
});
$assert($order === ['inner', 'outer'], 'nested scope reap cascades inner-before-outer (got: ' . implode(',', $order) . ')');

/** D) A cancelled scope reaps with `Cancelled`, not `Completed`. */
$cancelledReap = null;
new Runtime()->run(static function (Context $root) use (&$cancelledReap): void {
    $scope = $root->child();
    $scope->onReap(static function (Completion $completion) use (&$cancelledReap): void {
        $cancelledReap = $completion;
    });
    $scope->cancel();
});
$assert($cancelledReap instanceof Completion && $cancelledReap->cancelled, 'a cancelled scope reaps with Cancelled');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
