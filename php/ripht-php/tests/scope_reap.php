<?php

declare(strict_types=1);

/**
 * `onReap` on a DERIVED scope node (`child`/`withCarried`/`withDeadline`) fires
 * when that scope reaps: cascaded LIFO from its creating scope, `Completed` on a
 * clean drain and `Cancelled` when the scope was cancelled. A bare scope node's
 * `reapHooks` run exactly like a run-framed leaf's. `forgetReap` withdraws the most
 * recently registered matching hook before the scope reaps, and does nothing once it does.
 *
 * Run (from php/ripht-php): `composer test` runs every stage; this one alone:
 *   bin/ripht run tests/scope_reap.php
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
 *    the subtree drains, for a bare `withCarried` node.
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

/**
 * E) `forgetReap` withdraws the most recent registration of the same hook; an absent hook
 *    is ignored; the hooks left fire LIFO.
 */
$withdrawn = [];
new Runtime()->run(static function (Context $root) use (&$withdrawn): void {
    $scope = $root->child();
    $a = static function () use (&$withdrawn): void {
        $withdrawn[] = 'a';
    };
    $b = static function () use (&$withdrawn): void {
        $withdrawn[] = 'b';
    };
    $c = static function () use (&$withdrawn): void {
        $withdrawn[] = 'c';
    };
    $scope->onReap($a);
    $scope->onReap($b);
    $scope->onReap($a);
    $scope->onReap($c);
    $scope->forgetReap($a);
    $scope->forgetReap(static function (): void {});
});
$assert($withdrawn === ['c', 'b', 'a'], 'forgetReap withdrew the latest matching hook and kept LIFO order (got: ' . implode(',', $withdrawn) . ')');

/** F) `forgetReap` from a hook while the scope reaps leaves the remaining hooks to run. */
$reaping = [];
new Runtime()->run(static function (Context $root) use (&$reaping): void {
    $scope = $root->child();
    $later = static function () use (&$reaping): void {
        $reaping[] = 'later';
    };
    $scope->onReap($later);
    $scope->onReap(static function () use ($scope, $later, &$reaping): void {
        $reaping[] = 'first';
        $scope->forgetReap($later);
    });
});
$assert($reaping === ['first', 'later'], 'forgetReap during the reap withdrew nothing (got: ' . implode(',', $reaping) . ')');

echo json_encode(['ok' => $failures === [], 'failures' => $failures], JSON_PRETTY_PRINT), "\n";
exit($failures === [] ? 0 : 1);
